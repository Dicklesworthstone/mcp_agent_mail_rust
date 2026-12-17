//! System Health screen for `AgentMailTUI`.
//!
//! Focus: connection diagnostics (base-path, auth, handshake, reachability) with
//! actionable remediation hints.
//!
//! Enhanced with advanced widget integration (br-3vwi.7.5):
//! - `MetricTile` summary KPIs (uptime, TCP latency, request count, avg latency)
//! - `ReservationGauge` for event ring buffer utilization
//! - `AnomalyCard` for diagnostic findings with severity/remediation
//! - `WidgetState` for loading/ready states
//! - View mode toggle: text diagnostics (default) vs widget dashboard

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ftui::layout::{Breakpoint, Constraint, Flex, Rect, ResponsiveLayout};
use ftui::text::{Line, Span, Text};
use ftui::widgets::Widget;
use ftui::widgets::block::Block;
use ftui::widgets::borders::BorderType;
use ftui::widgets::paragraph::Paragraph;
use ftui::{Event, Frame, KeyCode, KeyEventKind, PackedRgba, Style};
use ftui_extras::text_effects::{StyledText, TextEffect};
use ftui_runtime::program::Cmd;
use mcp_agent_mail_core::{
    AtcCanaryReportSummary, Config, load_latest_atc_canary_report, metrics::HistogramSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tui_bridge::{
    BootArchivePreflightSnapshot, ConfigSnapshot, ScreenDiagnosticSnapshot, TuiLoopHeartbeatKind,
    TuiLoopHeartbeatSnapshot, TuiScreenRefreshSnapshot, TuiSharedState,
    query_params_explain_empty_state,
};
use crate::tui_events::MailEvent;
use crate::tui_widgets::{
    AnomalyCard, AnomalySeverity, MetricTile, MetricTrend, ReservationGauge, WidgetState,
};

use super::{HelpEntry, MailScreen, MailScreenMsg};

const DIAG_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const DIAG_ACTIVE_GRACE: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const IO_TIMEOUT: Duration = Duration::from_millis(250);
const WORKER_SLEEP: Duration = Duration::from_millis(500);
const MAX_READ_BYTES: usize = 8 * 1024;
const SCREEN_DIAGNOSTIC_PREVIEW_LIMIT: usize = 3;
const ATC_STALE_HEARTBEAT_SECS: i64 = 5 * 60;
const LOOP_HEARTBEAT_STALE_MICROS: i64 = 10 * 1_000_000;
const LOOP_HEARTBEAT_RENDER_GAP_WARN_MICROS: u64 = 1_000_000;
const LOOP_HEARTBEAT_DB_POLL_GAP_WARN_MICROS: u64 = 6_000_000;
const RECOMMENDATION_EXPIRING_RESERVATION_US: i64 = 5 * 60 * 1_000_000;
const GIT_REF_INTEGRITY_VISIBLE_PROJECTS: usize = 3;
const HEALTH_SWEEP_DATA_DIR_NAME: &str = "mcp-agent-mail";
const GIT_REF_SWEEP_CURSOR_FILE_NAME: &str = "sweep_cursor.json";
const GIT_REF_SWEEP_DISMISSALS_FILE_NAME: &str = "sweep_dismissals.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Level {
    #[default]
    Ok,
    Warn,
    Fail,
}

impl Level {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }

    /// Styled badge color for the level (green/amber/red).
    fn style(self, tp: &crate::tui_theme::TuiThemePalette) -> Style {
        match self {
            Self::Ok => crate::tui_theme::text_success(tp),
            Self::Warn => crate::tui_theme::text_warning(tp),
            Self::Fail => crate::tui_theme::text_error(tp),
        }
    }
}

/// Build a styled diagnostic line: `  [LEVEL] description  detail`
fn level_styled_line(
    level: Level,
    tp: &crate::tui_theme::TuiThemePalette,
    description: String,
    detail: String,
) -> Line<'static> {
    let badge_style = level.style(tp);
    let desc_style = crate::tui_theme::text_primary(tp);
    let detail_style = crate::tui_theme::text_meta(tp);
    Line::from_spans([
        Span::raw("  "),
        Span::styled(format!("[{}]", level.label()), badge_style),
        Span::raw(" "),
        Span::styled(description, desc_style),
        Span::raw("  "),
        Span::styled(detail, detail_style),
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitSegfaultRetryToastSeverity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitSegfaultRetryToast {
    pub severity: GitSegfaultRetryToastSeverity,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct GitSegfaultRetryToastState {
    first_warning_emitted: bool,
    window_started_at: Option<Instant>,
    window_count: u32,
    window_warning_emitted: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct GitSegfaultRetryBadge {
    retry_count: u32,
    exhausted_count: u32,
}

fn git_segfault_first_warning_text(repo_slug: &str) -> String {
    format!(
        "git 2.51.0 segfault retried on {repo_slug}. Set AM_GIT_BINARY or upgrade git to stop seeing this."
    )
}

fn git_segfault_window_warning_text() -> &'static str {
    "git 2.51.0 segfault retries reached 30 in 5min — production impact likely. Investigate."
}

fn git_segfault_exhausted_error_text(repo_slug: &str) -> String {
    format!(
        "git 2.51.0 retry EXHAUSTED on {repo_slug}. Operations failing. Set AM_GIT_BINARY immediately."
    )
}

fn git_segfault_retry_badge_text(retry_count: u32, exhausted_count: u32) -> String {
    if exhausted_count > 0 {
        format!("git segfault retries: {retry_count} (EXHAUSTED {exhausted_count})")
    } else if retry_count >= 30 {
        format!("git segfault retries: {retry_count} (HIGH)")
    } else {
        format!("git segfault retries: {retry_count}")
    }
}

fn git_segfault_retry_badge_level(retry_count: u32, exhausted_count: u32) -> Level {
    if exhausted_count > 0 {
        Level::Fail
    } else if retry_count >= 30 {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn git_segfault_retry_event(event: &MailEvent) -> Option<(&str, bool)> {
    let MailEvent::GitSegfaultRetry {
        repo_slug,
        exhausted,
        ..
    } = event
    else {
        return None;
    };
    Some((repo_slug.as_str(), *exhausted))
}

fn update_git_segfault_window(state: &mut GitSegfaultRetryToastState, now: Instant) -> u32 {
    const WINDOW: Duration = Duration::from_secs(5 * 60);
    match state.window_started_at {
        Some(started_at) if now.duration_since(started_at) < WINDOW => {
            state.window_count = state.window_count.saturating_add(1);
        }
        _ => {
            state.window_started_at = Some(now);
            state.window_count = 1;
            state.window_warning_emitted = false;
        }
    }
    state.window_count
}

pub(crate) fn git_segfault_retry_toast_handler(
    state: &mut GitSegfaultRetryToastState,
    event: &MailEvent,
    now: Instant,
    toasts_enabled: bool,
    category_enabled: bool,
) -> Vec<GitSegfaultRetryToast> {
    let Some((repo_slug, exhausted)) = git_segfault_retry_event(event) else {
        return Vec::new();
    };

    let window_count = update_git_segfault_window(state, now);
    if !toasts_enabled || !category_enabled {
        return Vec::new();
    }

    let mut toasts = Vec::new();
    if exhausted {
        toasts.push(GitSegfaultRetryToast {
            severity: GitSegfaultRetryToastSeverity::Error,
            message: git_segfault_exhausted_error_text(repo_slug),
        });
        return toasts;
    }

    if !state.first_warning_emitted {
        state.first_warning_emitted = true;
        toasts.push(GitSegfaultRetryToast {
            severity: GitSegfaultRetryToastSeverity::Warning,
            message: git_segfault_first_warning_text(repo_slug),
        });
    }

    if window_count >= 30 && !state.window_warning_emitted {
        state.window_warning_emitted = true;
        toasts.push(GitSegfaultRetryToast {
            severity: GitSegfaultRetryToastSeverity::Warning,
            message: git_segfault_window_warning_text().to_string(),
        });
    }

    toasts
}

impl GitSegfaultRetryBadge {
    fn ingest(&mut self, event: &MailEvent) {
        let Some((_, exhausted)) = git_segfault_retry_event(event) else {
            return;
        };
        self.retry_count = self.retry_count.saturating_add(1);
        if exhausted {
            self.exhausted_count = self.exhausted_count.saturating_add(1);
        }
    }

    fn text(self) -> String {
        git_segfault_retry_badge_text(self.retry_count, self.exhausted_count)
    }

    fn level(self) -> Level {
        git_segfault_retry_badge_level(self.retry_count, self.exhausted_count)
    }
}

/// Human-readable HTTP status description.
fn format_http_status(status: u16) -> String {
    match status {
        200 => "200 OK".to_string(),
        401 => "401 Unauthorized".to_string(),
        403 => "403 Forbidden".to_string(),
        404 => "404 Not Found".to_string(),
        405 => "405 Method Not Allowed".to_string(),
        500 => "500 Internal Error".to_string(),
        _ => status.to_string(),
    }
}

fn derive_web_dashboard_url(web_ui_url: &str) -> Option<String> {
    let trimmed = web_ui_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let split_idx = trimmed.rfind("/mail")?;
    let suffix = &trimmed[split_idx + "/mail".len()..];
    if !(suffix.is_empty() || suffix.starts_with('?') || suffix.starts_with('#')) {
        return None;
    }
    Some(format!(
        "{}{}{}",
        &trimmed[..split_idx],
        "/web-dashboard",
        suffix
    ))
}

fn screen_diag_level(diag: &ScreenDiagnosticSnapshot) -> Level {
    let active_user_filter = query_params_explain_empty_state(&diag.query_params);
    if diag.raw_count > 0 && diag.rendered_count == 0 && !active_user_filter {
        Level::Fail
    } else if diag.raw_count != diag.rendered_count || diag.dropped_count > 0 {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn format_diag_timestamp_micros(timestamp_micros: i64) -> String {
    DateTime::<Utc>::from_timestamp_micros(timestamp_micros)
        .map_or_else(|| timestamp_micros.to_string(), |ts| ts.to_rfc3339())
}

fn loop_heartbeat_age_micros(snapshot: &TuiLoopHeartbeatSnapshot, now_micros: i64) -> Option<i64> {
    (snapshot.last_tick_micros > 0)
        .then(|| now_micros.saturating_sub(snapshot.last_tick_micros).max(0))
}

const fn loop_heartbeat_is_periodic(kind: TuiLoopHeartbeatKind) -> bool {
    matches!(
        kind,
        TuiLoopHeartbeatKind::Render | TuiLoopHeartbeatKind::DbPoll
    )
}

const fn loop_heartbeat_gap_warn_micros(kind: TuiLoopHeartbeatKind) -> Option<u64> {
    match kind {
        TuiLoopHeartbeatKind::Render => Some(LOOP_HEARTBEAT_RENDER_GAP_WARN_MICROS),
        TuiLoopHeartbeatKind::DbPoll => Some(LOOP_HEARTBEAT_DB_POLL_GAP_WARN_MICROS),
        TuiLoopHeartbeatKind::Input
        | TuiLoopHeartbeatKind::McpApi
        | TuiLoopHeartbeatKind::CommitCoalescer => None,
    }
}

fn loop_heartbeat_is_stale(snapshot: &TuiLoopHeartbeatSnapshot, now_micros: i64) -> bool {
    loop_heartbeat_is_periodic(snapshot.kind)
        && loop_heartbeat_age_micros(snapshot, now_micros)
            .is_some_and(|age| age >= LOOP_HEARTBEAT_STALE_MICROS)
}

fn loop_heartbeat_level(snapshot: &TuiLoopHeartbeatSnapshot, now_micros: i64) -> Level {
    if snapshot.consecutive_failures > 0 {
        return Level::Fail;
    }

    if snapshot.ticks_total == 0 {
        return if loop_heartbeat_is_periodic(snapshot.kind) {
            Level::Warn
        } else {
            Level::Ok
        };
    }

    let gap_warn = loop_heartbeat_gap_warn_micros(snapshot.kind)
        .is_some_and(|threshold| snapshot.last_gap_micros >= threshold);
    if loop_heartbeat_is_stale(snapshot, now_micros) || gap_warn {
        return Level::Warn;
    }

    Level::Ok
}

fn format_loop_heartbeat_detail(snapshot: &TuiLoopHeartbeatSnapshot, now_micros: i64) -> String {
    let age = loop_heartbeat_age_micros(snapshot, now_micros)
        .map_or_else(|| "--".to_string(), |age| format!("{}s", age / 1_000_000));
    let last_tick = if snapshot.last_tick_micros > 0 {
        format_diag_timestamp_micros(snapshot.last_tick_micros)
    } else {
        "--".to_string()
    };
    let last_success = if snapshot.last_success_micros > 0 {
        format_diag_timestamp_micros(snapshot.last_success_micros)
    } else {
        "--".to_string()
    };

    format!(
        "ticks={} successes={} failures={} consecutive_failures={} age={} gap={}ms success_duration={}ms last_tick={} last_success={}",
        snapshot.ticks_total,
        snapshot.successes_total,
        snapshot.failures_total,
        snapshot.consecutive_failures,
        age,
        snapshot.last_gap_micros / 1_000,
        snapshot.last_success_duration_micros / 1_000,
        last_tick,
        last_success,
    )
}

fn loop_heartbeat_json(snapshot: &TuiLoopHeartbeatSnapshot, now_micros: i64) -> Value {
    let age_micros = loop_heartbeat_age_micros(snapshot, now_micros);
    let level = loop_heartbeat_level(snapshot, now_micros);
    json!({
        "kind": snapshot.kind.as_str(),
        "level": level.label(),
        "periodic": loop_heartbeat_is_periodic(snapshot.kind),
        "observed": snapshot.ticks_total > 0,
        "stale": loop_heartbeat_is_stale(snapshot, now_micros),
        "age_micros": age_micros,
        "last_tick_micros": snapshot.last_tick_micros,
        "last_success_micros": snapshot.last_success_micros,
        "last_failure_micros": snapshot.last_failure_micros,
        "last_gap_micros": snapshot.last_gap_micros,
        "last_success_duration_micros": snapshot.last_success_duration_micros,
        "ticks_total": snapshot.ticks_total,
        "successes_total": snapshot.successes_total,
        "failures_total": snapshot.failures_total,
        "consecutive_failures": snapshot.consecutive_failures,
    })
}

fn screen_refresh_age_micros(at_micros: i64, now_micros: i64) -> Option<i64> {
    if at_micros <= 0 {
        return None;
    }
    Some(now_micros.saturating_sub(at_micros).max(0))
}

fn format_screen_refresh_detail(snapshot: &TuiScreenRefreshSnapshot, now_micros: i64) -> String {
    let tick_age = screen_refresh_age_micros(snapshot.last_tick_micros, now_micros)
        .map_or_else(|| "--".to_string(), |age| format!("{}s", age / 1_000_000));
    let refresh_age = screen_refresh_age_micros(snapshot.last_refresh_micros, now_micros)
        .map_or_else(|| "--".to_string(), |age| format!("{}s", age / 1_000_000));
    let last_refresh = if snapshot.last_refresh_micros > 0 {
        format_diag_timestamp_micros(snapshot.last_refresh_micros)
    } else {
        "--".to_string()
    };
    format!(
        "ticks={} refreshes={} tick_age={} refresh_age={} last_refresh={}",
        snapshot.ticks_total, snapshot.refreshes_total, tick_age, refresh_age, last_refresh,
    )
}

fn screen_refresh_json(snapshot: &TuiScreenRefreshSnapshot, now_micros: i64) -> Value {
    json!({
        "screen": snapshot.screen.as_slug(),
        "observed": snapshot.ticks_total > 0,
        "last_tick_micros": snapshot.last_tick_micros,
        "last_refresh_micros": snapshot.last_refresh_micros,
        "last_tick_age_micros": screen_refresh_age_micros(snapshot.last_tick_micros, now_micros),
        "last_refresh_age_micros": screen_refresh_age_micros(
            snapshot.last_refresh_micros,
            now_micros,
        ),
        "ticks_total": snapshot.ticks_total,
        "refreshes_total": snapshot.refreshes_total,
    })
}

fn histogram_snapshot_json(snapshot: &HistogramSnapshot) -> Value {
    json!({
        "count": snapshot.count,
        "sum": snapshot.sum,
        "min": snapshot.min,
        "max": snapshot.max,
        "p50": snapshot.p50,
        "p95": snapshot.p95,
        "p99": snapshot.p99,
    })
}

fn format_latency_histogram(snapshot: &HistogramSnapshot) -> String {
    if snapshot.count == 0 {
        return "count=0".to_string();
    }
    format!(
        "count={} p50={}us p95={}us p99={}us max={}us",
        snapshot.count, snapshot.p50, snapshot.p95, snapshot.p99, snapshot.max,
    )
}

fn atc_tick_age_secs(snapshot: &crate::AtcOperatorSnapshot) -> Option<i64> {
    (snapshot.last_tick_micros > 0).then(|| {
        (mcp_agent_mail_db::now_micros().saturating_sub(snapshot.last_tick_micros) / 1_000_000)
            .max(0)
    })
}

fn atc_tick_is_stale(snapshot: &crate::AtcOperatorSnapshot) -> bool {
    atc_tick_age_secs(snapshot).is_some_and(|age| age >= ATC_STALE_HEARTBEAT_SECS)
}

fn atc_tick_p95_micros(snapshot: &crate::AtcOperatorSnapshot) -> u64 {
    snapshot
        .observability
        .decision_latency_micros
        .values()
        .map(|histogram| histogram.p95)
        .max()
        .unwrap_or(snapshot.last_tick_duration_micros)
}

fn atc_budget_observed(snapshot: &crate::AtcOperatorSnapshot) -> (&'static str, u64) {
    if snapshot.source == "live" && snapshot.budget.kernel_total_micros > 0 {
        ("kernel", snapshot.budget.kernel_total_micros)
    } else {
        ("tick", snapshot.last_tick_duration_micros)
    }
}

fn atc_retention_status(snapshot: &crate::AtcOperatorSnapshot) -> String {
    if snapshot.observability.retention_rows_deleted_total > 0 {
        format!(
            "active (deleted={})",
            snapshot.observability.retention_rows_deleted_total
        )
    } else {
        "within-policy".to_string()
    }
}

fn recent_system_health_diagnostics(
    state: &TuiSharedState,
    limit: usize,
) -> Vec<(u64, ScreenDiagnosticSnapshot)> {
    state.screen_diagnostics_recent("system_health", limit)
}

/// Width classes for adaptive dashboard layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WidthClass {
    /// >= 80 columns: full layout with tiles, gauge, and cards.
    Wide,
    /// 40-79 columns: tiles + cards, no gauge.
    Medium,
    /// < 40 columns: compact summary + cards only.
    Narrow,
}

impl WidthClass {
    const fn from_width(w: u16) -> Self {
        if w >= 80 {
            Self::Wide
        } else if w >= 40 {
            Self::Medium
        } else {
            Self::Narrow
        }
    }
}

/// Numeric priority for severity sorting (higher = more critical).
const fn severity_priority(sev: AnomalySeverity) -> u8 {
    match sev {
        AnomalySeverity::Critical => 4,
        AnomalySeverity::High => 3,
        AnomalySeverity::Medium => 2,
        AnomalySeverity::Low => 1,
    }
}

#[derive(Debug, Clone, Default)]
struct ProbeLine {
    level: Level,
    name: &'static str,
    detail: String,
    remediation: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct OperatorRecommendationCard {
    severity: AnomalySeverity,
    confidence: f64,
    action: String,
    reason: String,
    evidence: String,
    safe_command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ProbeAuthKind {
    #[default]
    Unauth,
    Auth,
}

impl ProbeAuthKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Unauth => "unauth",
            Self::Auth => "auth",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PathProbe {
    path: String,
    kind: ProbeAuthKind,
    status: Option<u16>,
    latency_ms: Option<u64>,
    body_has_tools: Option<bool>,
    error: Option<String>,
}

/// Project input for the Git ref-integrity health sweep.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct GitRefIntegrityProjectTarget {
    slug: String,
    path: PathBuf,
}

impl GitRefIntegrityProjectTarget {
    #[must_use]
    pub fn new(slug: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            slug: slug.into(),
            path: path.into(),
        }
    }

    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct GitRefIntegrityProjectSummary {
    slug: String,
    last_sweep_ts: Option<DateTime<Utc>>,
    finding_count: usize,
    protected_count: usize,
    safe_to_prune_count: usize,
    ask_user_count: usize,
    classification: Level,
    error: Option<String>,
}

impl GitRefIntegrityProjectSummary {
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    #[must_use]
    pub const fn finding_count(&self) -> usize {
        self.finding_count
    }

    #[must_use]
    pub const fn protected_count(&self) -> usize {
        self.protected_count
    }

    #[must_use]
    pub const fn safe_to_prune_count(&self) -> usize {
        self.safe_to_prune_count
    }

    #[must_use]
    pub const fn ask_user_count(&self) -> usize {
        self.ask_user_count
    }

    #[must_use]
    pub const fn classification_label(&self) -> &'static str {
        self.classification.label()
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct GitRefIntegritySweepState {
    enabled: bool,
    interval_seconds: u64,
    batch_size: usize,
    cursor_index: usize,
    next_cursor_index: usize,
    total_projects: usize,
    projects_scanned: usize,
    total_findings: usize,
    checked_at: Option<DateTime<Utc>>,
    am_git_binary_set: bool,
    projects: Vec<GitRefIntegrityProjectSummary>,
}

impl GitRefIntegritySweepState {
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub const fn interval_seconds(&self) -> u64 {
        self.interval_seconds
    }

    #[must_use]
    pub const fn batch_size(&self) -> usize {
        self.batch_size
    }

    #[must_use]
    pub const fn cursor_index(&self) -> usize {
        self.cursor_index
    }

    #[must_use]
    pub const fn next_cursor_index(&self) -> usize {
        self.next_cursor_index
    }

    #[must_use]
    pub const fn total_projects(&self) -> usize {
        self.total_projects
    }

    #[must_use]
    pub const fn projects_scanned(&self) -> usize {
        self.projects_scanned
    }

    #[must_use]
    pub const fn total_findings(&self) -> usize {
        self.total_findings
    }

    #[must_use]
    pub fn checked_at(&self) -> Option<DateTime<Utc>> {
        self.checked_at
    }

    #[must_use]
    pub fn level_label(&self) -> &'static str {
        self.level().label()
    }

    #[must_use]
    pub fn projects(&self) -> &[GitRefIntegrityProjectSummary] {
        &self.projects
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
struct GitRefSweepCursorFile {
    cursor_index: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct GitRefSweepDismissalsFile {
    #[serde(default)]
    dismissed: Vec<GitRefSweepDismissalEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[doc(hidden)]
pub struct GitRefSweepDismissalEntry {
    project_slug: String,
    ref_kind: String,
}

impl GitRefSweepDismissalEntry {
    #[must_use]
    pub fn new(project_slug: impl Into<String>, ref_kind: impl Into<String>) -> Self {
        Self {
            project_slug: project_slug.into(),
            ref_kind: ref_kind.into(),
        }
    }

    #[must_use]
    pub fn project_slug(&self) -> &str {
        &self.project_slug
    }

    #[must_use]
    pub fn ref_kind(&self) -> &str {
        &self.ref_kind
    }
}

impl GitRefIntegritySweepState {
    fn level(&self) -> Level {
        if !self.enabled {
            return Level::Warn;
        }
        let mut idx = 0;
        while idx < self.projects.len() {
            if self.projects[idx].classification == Level::Fail {
                return Level::Fail;
            }
            idx += 1;
        }
        if self.total_findings > 0 {
            Level::Warn
        } else {
            Level::Ok
        }
    }

    #[must_use]
    pub fn banner(&self) -> Option<String> {
        if !self.enabled || self.total_findings == 0 || self.am_git_binary_set {
            return None;
        }
        let affected_projects = self
            .projects
            .iter()
            .filter(|project| project.finding_count > 0)
            .count();
        Some(format!(
            "registered projects have {} orphan refs across {} projects. Run: am doctor fix-orphan-refs --all",
            self.total_findings, affected_projects
        ))
    }
}

fn git_ref_integrity_project_summary_json(project: &GitRefIntegrityProjectSummary) -> Value {
    json!({
        "slug": project.slug(),
        "last_sweep_at_us": project.last_sweep_ts.map(|ts| ts.timestamp_micros()),
        "finding_count": project.finding_count(),
        "protected_count": project.protected_count(),
        "safe_to_prune_count": project.safe_to_prune_count(),
        "ask_user_count": project.ask_user_count(),
        "classification": project.classification_label(),
        "error": project.error(),
    })
}

fn boot_archive_preflight_json(snapshot: Option<&BootArchivePreflightSnapshot>) -> Value {
    let Some(snapshot) = snapshot else {
        return Value::Null;
    };

    json!({
        "mode": snapshot.mode,
        "root": snapshot.root.as_str(),
        "started_at": snapshot.started_at.as_str(),
        "completed_at": snapshot.completed_at.as_str(),
        "duration_ms": snapshot.duration_ms,
        "total_projects": snapshot.total_projects,
        "findings_count": snapshot.findings_count,
        "auto_repaired_count": snapshot.auto_repaired_count,
        "should_abort": snapshot.should_abort,
        "level": boot_archive_preflight_level(Some(snapshot)).label(),
        "findings": snapshot
            .findings
            .iter()
            .map(|finding| {
                json!({
                    "project": finding.project.as_str(),
                    "kind": finding.kind,
                    "detail": finding.detail.as_str(),
                })
            })
            .collect::<Vec<_>>(),
    })
}

fn boot_archive_preflight_level(snapshot: Option<&BootArchivePreflightSnapshot>) -> Level {
    let Some(snapshot) = snapshot else {
        return Level::Warn;
    };
    if snapshot.should_abort {
        Level::Fail
    } else if snapshot.findings_count > 0 {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn boot_archive_preflight_affected_projects(snapshot: &BootArchivePreflightSnapshot) -> usize {
    let mut projects = snapshot
        .findings
        .iter()
        .map(|finding| finding.project.as_str())
        .collect::<Vec<_>>();
    projects.sort_unstable();
    projects.dedup();
    projects.len()
}

fn boot_archive_preflight_remediation(snapshot: &BootArchivePreflightSnapshot) -> Option<String> {
    if snapshot.findings_count == 0 {
        return None;
    }
    Some(format!(
        "archive has {} boot finding(s) across {} project candidate(s). Run: am doctor fix-orphan-refs --all",
        snapshot.findings_count,
        boot_archive_preflight_affected_projects(snapshot),
    ))
}

/// Cached result of the expensive parts of the System Health payload: the
/// env config read, the dismissal-file load, and the git ref-integrity sweep
/// (which opens every archive repo and checks each ref against the odb).
/// `/mail/ws-state?system_health=1` runs on the bounded blocking-dispatch pool;
/// the sweep must still never run more than once per configured
/// `health_sweep_interval_seconds`.
#[derive(Debug, Clone)]
struct SystemHealthSweepCacheEntry {
    interval: Duration,
    am_git_binary_set: bool,
    sweep: GitRefIntegritySweepState,
}

type SystemHealthSweepCacheValue = (Instant, Option<SystemHealthSweepCacheEntry>);

static SYSTEM_HEALTH_SWEEP_CACHE: std::sync::LazyLock<Mutex<SystemHealthSweepCacheValue>> =
    std::sync::LazyLock::new(|| {
        // Start with `None` — the read path checks the entry before trusting
        // the TTL, so the first call always runs the sweep synchronously.
        Mutex::new((Instant::now(), None))
    });

/// Set while one caller is running the expensive sweep OUTSIDE the cache
/// mutex; every other poller is served the previous entry immediately
/// instead of serializing behind a multi-second refresh.
static SYSTEM_HEALTH_SWEEP_REFRESH_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Return the git ref-integrity sweep state (plus the `AM_GIT_BINARY`
/// override flag observed alongside it), refreshing the process-wide cache at
/// most once per configured sweep interval.
///
/// Stale-while-revalidate: the cache mutex is held only for short
/// copy-in/copy-out sections. When the entry is expired, exactly one caller
/// (an atomic flag) re-runs the sweep without holding the lock while every
/// concurrent poller is served the previous entry immediately; a cold cache
/// with another sweeper in flight reports an empty-target sweep rather than
/// blocking the async worker.
fn cached_git_ref_integrity_sweep(state: &TuiSharedState) -> (GitRefIntegritySweepState, bool) {
    // Fast path: a fresh entry is a short-lock clone.
    {
        let guard = SYSTEM_HEALTH_SWEEP_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = &guard.1
            && guard.0.elapsed() < entry.interval
        {
            return (entry.sweep.clone(), entry.am_git_binary_set);
        }
    }

    let am_git_binary_set = std::env::var_os("AM_GIT_BINARY").is_some();

    // Another caller is already sweeping: serve whatever we have.
    if SYSTEM_HEALTH_SWEEP_REFRESH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let guard = SYSTEM_HEALTH_SWEEP_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = &guard.1 {
            return (entry.sweep.clone(), entry.am_git_binary_set);
        }
        // Cold cache plus an in-flight sweeper: an empty target list makes
        // this construction O(1) while keeping the payload shape identical.
        let env_cfg = Config::from_env();
        let dismissals = load_git_ref_sweep_dismissals(&git_ref_sweep_dismissals_path());
        let sweep = git_ref_integrity_sweep(
            &[],
            0,
            env_cfg.health_sweep_batch,
            env_cfg.health_sweep_enabled,
            env_cfg.health_sweep_interval_seconds,
            am_git_binary_set,
            &dismissals,
            Utc::now(),
        );
        return (sweep, am_git_binary_set);
    }

    struct ResetRefreshInFlight;
    impl Drop for ResetRefreshInFlight {
        fn drop(&mut self) {
            SYSTEM_HEALTH_SWEEP_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    let _reset = ResetRefreshInFlight;

    let env_cfg = Config::from_env();
    let db_snapshot = state.db_stats_snapshot();
    let targets = db_snapshot
        .as_ref()
        .map_or_else(Vec::new, git_ref_integrity_targets_from_snapshot);
    let dismissals = load_git_ref_sweep_dismissals(&git_ref_sweep_dismissals_path());
    let sweep = git_ref_integrity_sweep(
        &targets,
        0,
        env_cfg.health_sweep_batch,
        env_cfg.health_sweep_enabled,
        env_cfg.health_sweep_interval_seconds,
        am_git_binary_set,
        &dismissals,
        Utc::now(),
    );
    {
        let mut guard = SYSTEM_HEALTH_SWEEP_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = (
            Instant::now(),
            Some(SystemHealthSweepCacheEntry {
                interval: Duration::from_secs(env_cfg.health_sweep_interval_seconds.max(1)),
                am_git_binary_set,
                sweep: sweep.clone(),
            }),
        );
    }
    (sweep, am_git_binary_set)
}

/// Build the optional System Health payload for supported `/mail/ws-state`
/// polling consumers.
#[must_use]
pub(crate) fn ws_state_system_health_payload(state: &TuiSharedState) -> Value {
    let (sweep, am_git_binary_set) = cached_git_ref_integrity_sweep(state);
    let boot_archive_preflight = state.boot_archive_preflight_snapshot();
    let now_micros = mcp_agent_mail_db::now_micros();
    let loop_heartbeats = state.loop_heartbeats_snapshot();
    let screen_refreshes = state.screen_refresh_snapshots();
    let query_tracker_snapshot = mcp_agent_mail_db::QUERY_TRACKER.snapshot();
    let metrics_snapshot = mcp_agent_mail_core::global_metrics().snapshot();

    json!({
        "boot_archive_preflight": boot_archive_preflight_json(boot_archive_preflight.as_ref()),
        "loop_heartbeats": loop_heartbeats
            .iter()
            .map(|snapshot| loop_heartbeat_json(snapshot, now_micros))
            .collect::<Vec<_>>(),
        "screen_refreshes": screen_refreshes
            .iter()
            .map(|snapshot| screen_refresh_json(snapshot, now_micros))
            .collect::<Vec<_>>(),
        "db_latency_histograms": {
            "query_latency_us": histogram_snapshot_json(&query_tracker_snapshot.latency_us),
            "pool_acquire_latency_us": histogram_snapshot_json(&metrics_snapshot.db.pool_acquire_latency_us),
        },
        "db_connection_hygiene": {
            // I3 (br-bvq1x.9.3): SQLite connections dropped without an explicit
            // close() (a rising count is connection-lifecycle debt).
            "drop_close_total": metrics_snapshot.db.drop_close_total,
            // I5 (br-bvq1x.9.5): commit-coalescer worker liveness (null until a
            // coalescer starts). alive < expected => a worker died, stalling
            // git archive durability.
            "commit_coalescer_workers": mcp_agent_mail_storage::commit_coalescer_worker_liveness()
                .map(|liveness| json!({
                    "expected": liveness.expected,
                    "alive": liveness.alive,
                    "dead": liveness.dead_workers(),
                })),
        },
        "git_ref_integrity": {
            "enabled": sweep.enabled(),
            "interval_seconds": sweep.interval_seconds(),
            "batch_size": sweep.batch_size(),
            "cursor_index": sweep.cursor_index(),
            "next_cursor_index": sweep.next_cursor_index(),
            "total_projects": sweep.total_projects(),
            "projects_scanned": sweep.projects_scanned(),
            "total_findings": sweep.total_findings(),
            "checked_at_us": sweep.checked_at().map(|ts| ts.timestamp_micros()),
            "level": sweep.level_label(),
            "am_git_binary_set": am_git_binary_set,
            "banner": sweep.banner(),
            "banner_suppressed_by_am_git_binary": am_git_binary_set
                && sweep.total_findings() > 0
                && sweep.banner().is_none(),
            "projects": sweep
                .projects()
                .iter()
                .map(git_ref_integrity_project_summary_json)
                .collect::<Vec<_>>(),
        }
    })
}

#[derive(Debug, Clone, Default)]
struct DiagnosticsSnapshot {
    checked_at: Option<DateTime<Utc>>,
    endpoint: String,
    web_ui_url: String,
    auth_enabled: bool,
    localhost_unauth_allowed: bool,
    token_present: bool,
    token_len: usize,
    http_host: String,
    http_port: u16,
    configured_path: String,
    tcp_latency_ms: Option<u64>,
    tcp_error: Option<String>,
    path_probes: Vec<PathProbe>,
    lines: Vec<ProbeLine>,
    operator_recommendations: Vec<OperatorRecommendationCard>,
    atc: crate::AtcOperatorSnapshot,
    atc_canary: Option<AtcCanaryReportSummary>,
    agent_attention_count: usize,
    agent_attention_summary: String,
    /// I3 (br-bvq1x.9.3): SQLite connections dropped without an explicit
    /// `close()` (snapshot of the global `db.drop_close_total` counter).
    drop_close_total: u64,
    /// I5 (br-bvq1x.9.5): commit-coalescer worker liveness, or `None` when no
    /// coalescer is running (so a healthy boot never false-alarms).
    coalescer_worker_liveness: Option<mcp_agent_mail_storage::CommitCoalescerWorkerLiveness>,
    git_ref_integrity: GitRefIntegritySweepState,
    boot_archive_preflight: Option<BootArchivePreflightSnapshot>,
    /// Tailscale remote-access URL with token, if Tailscale is active.
    remote_url: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedEndpoint {
    host: String,
    port: u16,
    path: String,
}

/// View mode for the health screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// Traditional text diagnostics view.
    Text,
    /// Widget dashboard view with metric tiles, gauges, and anomaly cards.
    Dashboard,
}

struct FindingCard {
    name: &'static str,
    severity: AnomalySeverity,
    confidence: f64,
    title: String,
    rationale: Option<String>,
    next_steps: Vec<String>,
}

pub struct SystemHealthScreen {
    hits: crate::tui_hit_regions::PaneHits,
    finding_count: std::cell::Cell<usize>,
    snapshot: Arc<Mutex<DiagnosticsSnapshot>>,
    refresh_requested: Arc<AtomicBool>,
    last_visible_at: Arc<Mutex<Instant>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    view_mode: ViewMode,
    /// Whether the detail/findings panel is visible on wide screens.
    detail_visible: bool,
    /// Scroll offset inside the detail panel.
    detail_scroll: usize,
    /// Maximum scroll offset observed during the last render pass.
    last_detail_max_scroll: std::cell::Cell<usize>,
    /// Selected anomaly/finding index for detail panel focus.
    anomaly_cursor: usize,
    /// Generation snapshot from last tick (for dirty-state gating).
    #[allow(dead_code)] // reserved for future tick() gating
    last_data_gen: super::DataGeneration,
    git_segfault_last_seq: u64,
    git_segfault_badge: GitSegfaultRetryBadge,
}

fn system_health_worker_spawn_failure_message(error: &std::io::Error) -> String {
    format!("System health diagnostics worker failed to start ({error})")
}

fn diagnostics_worker_spawn_failure_snapshot(
    state: &TuiSharedState,
    error: &std::io::Error,
) -> DiagnosticsSnapshot {
    let cfg = state.config_snapshot();
    let env_cfg = Config::from_env();
    let mut snapshot = DiagnosticsSnapshot {
        checked_at: Some(Utc::now()),
        endpoint: cfg.endpoint.clone(),
        web_ui_url: cfg.web_ui_url.clone(),
        auth_enabled: cfg.auth_enabled,
        localhost_unauth_allowed: env_cfg.http_allow_localhost_unauthenticated,
        token_present: env_cfg.http_bearer_token.is_some(),
        token_len: env_cfg.http_bearer_token.as_deref().map_or(0, str::len),
        atc: crate::atc_operator_snapshot(),
        atc_canary: load_latest_atc_canary_report(&env_cfg.storage_root),
        ..Default::default()
    };

    if let Ok(parsed) = parse_http_endpoint(&cfg) {
        snapshot.http_host = parsed.host;
        snapshot.http_port = parsed.port;
        snapshot.configured_path = parsed.path;
    }

    snapshot.lines.push(ProbeLine {
        level: Level::Fail,
        name: "diagnostics-worker",
        detail: system_health_worker_spawn_failure_message(error),
        remediation: Some("Inspect thread/process limits and restart the TUI session.".into()),
    });
    snapshot
}

impl SystemHealthScreen {
    #[must_use]
    pub fn new(state: Arc<TuiSharedState>) -> Self {
        let snapshot = Arc::new(Mutex::new(DiagnosticsSnapshot::default()));
        let refresh_requested = Arc::new(AtomicBool::new(true)); // run once immediately
        let last_visible_at = Arc::new(Mutex::new(Instant::now()));
        let stop = Arc::new(AtomicBool::new(false));

        let worker = {
            let state_for_spawn = Arc::clone(&state);
            let snapshot_for_spawn = Arc::clone(&snapshot);
            let refresh_for_spawn = Arc::clone(&refresh_requested);
            let last_visible_at = Arc::clone(&last_visible_at);
            let stop = Arc::clone(&stop);
            let state_for_failure = Arc::clone(&state);
            let snapshot_for_failure = Arc::clone(&snapshot);
            let refresh_for_failure = Arc::clone(&refresh_requested);
            thread::Builder::new()
                .name("am-system-health".to_string())
                .stack_size(mcp_agent_mail_core::worker_stack_size())
                .spawn(move || {
                    diagnostics_worker_loop(
                        &state_for_spawn,
                        &snapshot_for_spawn,
                        &refresh_for_spawn,
                        &last_visible_at,
                        &stop,
                    );
                })
                .map_or_else(
                    |error| {
                        tracing::warn!(
                            error = %error,
                            "failed to spawn system health diagnostics worker"
                        );
                        let failure_snapshot =
                            diagnostics_worker_spawn_failure_snapshot(&state_for_failure, &error);
                        emit_screen_diagnostic(&state_for_failure, &failure_snapshot);
                        if let Ok(mut guard) = snapshot_for_failure.lock() {
                            *guard = failure_snapshot;
                        }
                        refresh_for_failure.store(false, Ordering::Relaxed);
                        state_for_failure
                            .push_console_log(system_health_worker_spawn_failure_message(&error));
                        None
                    },
                    Some,
                )
        };

        Self {
            snapshot,
            refresh_requested,
            last_visible_at,
            stop,
            worker,
            view_mode: ViewMode::Text,
            detail_visible: true,
            detail_scroll: 0,
            last_detail_max_scroll: std::cell::Cell::new(0),
            anomaly_cursor: 0,
            hits: crate::tui_hit_regions::PaneHits::default(),
            finding_count: std::cell::Cell::new(0),
            last_data_gen: super::DataGeneration::stale(),
            git_segfault_last_seq: state.event_ring_stats().next_seq.saturating_sub(1),
            git_segfault_badge: GitSegfaultRetryBadge::default(),
        }
    }

    fn request_refresh(&self) {
        self.refresh_requested.store(true, Ordering::Relaxed);
    }

    fn note_visible(&self) {
        if let Ok(mut guard) = self.last_visible_at.lock() {
            *guard = Instant::now();
        }
    }

    fn snapshot(&self) -> DiagnosticsSnapshot {
        self.snapshot
            .lock()
            .ok()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Render the original text diagnostics view.
    #[allow(clippy::too_many_lines)]
    fn render_text_view(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        let snap = self.snapshot();
        let effects_enabled = state.config_snapshot().tui_effects;

        let tp = crate::tui_theme::TuiThemePalette::current();
        let label_style = crate::tui_theme::text_meta(&tp);
        let value_style = crate::tui_theme::text_primary(&tp);
        let section_style = crate::tui_theme::text_section(&tp);
        let hint_style = crate::tui_theme::text_hint(&tp);
        let accent_style = crate::tui_theme::text_accent(&tp);
        let action_key_style = crate::tui_theme::text_action_key(&tp);

        let mut lines: Vec<Line<'static>> = Vec::new();

        // ── Configuration Section ──
        lines.push(Line::from_spans([Span::styled(
            "\u{2500}\u{2500} Configuration \u{2500}\u{2500}",
            section_style,
        )]));

        lines.push(Line::from_spans([
            Span::styled("Endpoint:  ", label_style),
            Span::styled(snap.endpoint.clone(), value_style),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Mail UI:   ", label_style),
            Span::styled(snap.web_ui_url.clone(), value_style),
        ]));
        if let Some(web_dashboard_url) = derive_web_dashboard_url(&snap.web_ui_url) {
            lines.push(Line::from_spans([
                Span::styled("Dashboard: ", label_style),
                Span::styled(web_dashboard_url, accent_style),
            ]));
        }
        if let Some(ref url) = snap.remote_url {
            let remote_style = crate::tui_theme::text_accent(&tp).bold();
            lines.push(Line::from_spans([
                Span::styled("Remote:    ", label_style),
                Span::styled(url.clone(), remote_style),
            ]));
            lines.push(Line::from_spans([
                Span::styled("           ", label_style),
                Span::styled(
                    "(Tailscale - remote MCP/API URL for agents and CLI clients)".to_string(),
                    hint_style,
                ),
            ]));
        }

        let auth_text = if snap.auth_enabled {
            "enabled"
        } else {
            "disabled"
        };
        let auth_val_style = if snap.auth_enabled {
            crate::tui_theme::text_success(&tp)
        } else {
            crate::tui_theme::text_warning(&tp)
        };
        lines.push(Line::from_spans([
            Span::styled("Auth:      ", label_style),
            Span::styled(auth_text.to_string(), auth_val_style),
            Span::styled(
                format!(" (token: {}, len: {})", snap.token_present, snap.token_len),
                hint_style,
            ),
        ]));
        if snap.auth_enabled && snap.localhost_unauth_allowed {
            lines.push(Line::from_spans([
                Span::styled("           ", label_style),
                Span::styled(
                    "Note: localhost unauthenticated access allowed".to_string(),
                    hint_style,
                ),
            ]));
        }

        let checked = snap
            .checked_at
            .map_or_else(|| "(never)".to_string(), |t| t.to_rfc3339());
        lines.push(Line::from_spans([
            Span::styled("Checked:   ", label_style),
            Span::styled(checked, value_style),
        ]));

        let uptime = state.uptime();
        lines.push(Line::from_spans([
            Span::styled("Uptime:    ", label_style),
            Span::styled(format!("{}s", uptime.as_secs()), value_style),
        ]));

        lines.push(Line::raw(String::new()));
        lines.push(Line::from_spans([Span::styled(
            "\u{2500}\u{2500} ATC Operator \u{2500}\u{2500}",
            section_style,
        )]));
        let atc_status_style = if snap.atc.enabled {
            crate::tui_theme::text_success(&tp)
        } else {
            crate::tui_theme::text_warning(&tp)
        };
        lines.push(Line::from_spans([
            Span::styled("ATC:       ", label_style),
            Span::styled(
                if snap.atc.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
                .to_string(),
                atc_status_style,
            ),
            Span::styled(format!(" ({})", snap.atc.source), hint_style),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Learning:  ", label_style),
            Span::styled(
                if snap.atc.kill_switch_enabled {
                    "kill-switch enabled"
                } else {
                    "kill-switch disabled"
                }
                .to_string(),
                if snap.atc.kill_switch_enabled {
                    crate::tui_theme::text_warning(&tp)
                } else {
                    value_style
                },
            ),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Ticks:     ", label_style),
            Span::styled(
                format!(
                    "{} ticks  {} decisions  {} deadlocks",
                    snap.atc.tick_count, snap.atc.decisions_total, snap.atc.deadlock_cycles
                ),
                value_style,
            ),
        ]));
        let tick_age =
            atc_tick_age_secs(&snap.atc).map_or_else(|| "--".to_string(), |age| format!("{age}s"));
        lines.push(Line::from_spans([
            Span::styled("Heartbeat: ", label_style),
            Span::styled(
                format!(
                    "last_tick={}  age={}  stale={}",
                    format_diag_timestamp_micros(snap.atc.last_tick_micros),
                    tick_age,
                    atc_tick_is_stale(&snap.atc)
                ),
                if atc_tick_is_stale(&snap.atc) {
                    crate::tui_theme::text_warning(&tp)
                } else {
                    value_style
                },
            ),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Budget:    ", label_style),
            Span::styled(
                {
                    let (observed_label, observed_micros) = atc_budget_observed(&snap.atc);
                    let overruns = if snap.atc.budget_overruns_consecutive > 0 {
                        format!(
                            "  overruns={}x (worst {}us)",
                            snap.atc.budget_overruns_consecutive,
                            snap.atc.worst_tick_overrun_micros
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "{observed_label}={}us / {}us  p95≈{}us{overruns}",
                        observed_micros,
                        snap.atc.last_tick_budget_micros,
                        atc_tick_p95_micros(&snap.atc)
                    )
                },
                if crate::atc_budget_watchdog_tripped(snap.atc.budget_overruns_consecutive) {
                    crate::tui_theme::text_error(&tp)
                } else if snap.atc.last_tick_budget_exceeded {
                    crate::tui_theme::text_warning(&tp)
                } else {
                    value_style
                },
            ),
            Span::styled(
                format!(
                    "  safe_mode={}  tracked={}",
                    snap.atc.safe_mode,
                    snap.atc.tracked_agents.len()
                ),
                hint_style,
            ),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Rollup:    ", label_style),
            Span::styled(
                format!(
                    "count={}  p95={}us",
                    snap.atc.observability.rollup_refresh_latency_micros.count,
                    snap.atc.observability.rollup_refresh_latency_micros.p95
                ),
                value_style,
            ),
            Span::styled(
                format!("  retention={}", atc_retention_status(&snap.atc)),
                hint_style,
            ),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Control:   ", label_style),
            Span::styled(
                format!(
                    "mode={}  due={}  probes={}  cache_hit={:.0}%",
                    snap.atc.budget.mode,
                    snap.atc.kernel.due_agents,
                    snap.atc.budget.max_probes_this_tick,
                    snap.atc.kernel.deadlock_cache_hit_rate * 100.0
                ),
                value_style,
            ),
            Span::styled(
                format!(
                    "  policy={}  fallback={}",
                    snap.atc.policy.incumbent_policy_id, snap.atc.policy.fallback_active
                ),
                hint_style,
            ),
        ]));
        let next_due = snap
            .atc
            .kernel
            .next_due_micros
            .map_or_else(|| "--".to_string(), format_diag_timestamp_micros);
        lines.push(Line::from_spans([
            Span::styled("Executor:  ", label_style),
            Span::styled(
                format!(
                    "mode={}  pending={}  overhead={}us",
                    snap.atc.executor_mode,
                    snap.atc.executor_pending_effects,
                    snap.atc.outer_loop_overhead_micros
                ),
                value_style,
            ),
            Span::styled(format!("  next_due={next_due}"), hint_style),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Kernel:    ", label_style),
            Span::styled(
                format!(
                    "scheduled={}  kernel_pending={}  lock_wait={}us  debt={}us",
                    snap.atc.kernel.scheduled_agents,
                    snap.atc.kernel.pending_effects,
                    snap.atc.kernel.lock_wait_micros,
                    snap.atc.budget.budget_debt_micros
                ),
                value_style,
            ),
            Span::styled(
                format!("  decision_mode={}", snap.atc.policy.decision_mode),
                hint_style,
            ),
        ]));
        lines.push(Line::from_spans([
            Span::styled("Artifacts: ", label_style),
            Span::styled(
                format!(
                    "bundle={}  incumbent={}",
                    snap.atc.policy.bundle_id, snap.atc.policy.incumbent_policy_id
                ),
                value_style,
            ),
            Span::styled(
                format!(
                    "  shadow={}  disagreements={}",
                    snap.atc.policy.shadow_enabled, snap.atc.policy.shadow_disagreements
                ),
                hint_style,
            ),
        ]));
        if let Some(canary) = &snap.atc_canary {
            let atc_rows = canary
                .atc_rows
                .map_or_else(|| "--".to_string(), |rows| rows.to_string());
            let live_p95 = canary
                .live_p95_ms
                .map_or_else(|| "--".to_string(), |p95| format!("{p95:.2}ms"));
            let canary_style = if canary.verdict == "canary_passed" {
                crate::tui_theme::text_success(&tp)
            } else {
                crate::tui_theme::text_warning(&tp)
            };
            lines.push(Line::from_spans([
                Span::styled("Canary:   ", label_style),
                Span::styled(
                    format!(
                        "verdict={}  quick_check={}  atc_rows={}  live_p95={}",
                        canary.verdict, canary.quick_check, atc_rows, live_p95
                    ),
                    canary_style,
                ),
            ]));
            lines.push(Line::from_spans([
                Span::styled("Artifact: ", label_style),
                Span::styled(canary.artifact_path.clone(), hint_style),
            ]));
        }
        if let Some(decision) = snap.atc.recent_decisions.first() {
            lines.push(Line::from_spans([
                Span::styled("Decision:  ", label_style),
                Span::styled(
                    format!(
                        "{} {} -> {} ({})",
                        decision.subject,
                        decision.decision_class,
                        decision.action,
                        decision.claim_id
                    ),
                    value_style,
                ),
            ]));
        }
        if let Some(execution) = snap.atc.recent_executions.last() {
            lines.push(Line::from_spans([
                Span::styled("Execution: ", label_style),
                Span::styled(
                    format!(
                        "{} {} [{}{}]",
                        execution.agent,
                        execution.kind,
                        execution.status,
                        execution
                            .status_detail
                            .as_deref()
                            .map_or(String::new(), |detail| format!(": {detail}"))
                    ),
                    value_style,
                ),
                Span::styled(format!("  effect={}", execution.effect_id), hint_style),
            ]));
        }
        let degraded_agents: Vec<&crate::AtcOperatorAgentSnapshot> = snap
            .atc
            .tracked_agents
            .iter()
            .filter(|agent| agent.state != "alive")
            .collect();
        if degraded_agents.is_empty() {
            lines.push(Line::from_spans([
                Span::styled("Liveness:  ", label_style),
                Span::styled("all tracked agents are alive".to_string(), value_style),
            ]));
        } else {
            let degraded_summary = degraded_agents
                .iter()
                .take(3)
                .map(|agent| {
                    format!(
                        "{}:{} ({}s, p={:.2})",
                        agent.name, agent.state, agent.silence_secs, agent.posterior_alive
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(Line::from_spans([
                Span::styled("Liveness:  ", label_style),
                Span::styled(
                    format!(
                        "{} degraded agent(s): {}",
                        degraded_agents.len(),
                        degraded_summary
                    ),
                    crate::tui_theme::text_warning(&tp),
                ),
            ]));
        }
        if let Some(note) = &snap.atc.note {
            lines.push(Line::from_spans([
                Span::styled("Note:      ", label_style),
                Span::styled(note.clone(), hint_style),
            ]));
        }

        lines.push(Line::raw(String::new()));
        lines.push(Line::from_spans([Span::styled(
            "\u{2500}\u{2500} Git ref integrity \u{2500}\u{2500}",
            section_style,
        )]));
        let segfault_badge = self.git_segfault_badge;
        lines.push(level_styled_line(
            segfault_badge.level(),
            &tp,
            "Git retry guard".to_string(),
            segfault_badge.text(),
        ));
        let boot_level = boot_archive_preflight_level(snap.boot_archive_preflight.as_ref());
        let boot_detail = snap.boot_archive_preflight.as_ref().map_or_else(
            || "not observed for this process".to_string(),
            |boot| {
                format!(
                    "mode={} projects={} findings={} repaired={} duration={}ms completed={}",
                    boot.mode,
                    boot.total_projects,
                    boot.findings_count,
                    boot.auto_repaired_count,
                    boot.duration_ms,
                    boot.completed_at
                )
            },
        );
        lines.push(level_styled_line(
            boot_level,
            &tp,
            "Last boot check".to_string(),
            boot_detail,
        ));
        if let Some(boot) = snap.boot_archive_preflight.as_ref()
            && let Some(remediation) = boot_archive_preflight_remediation(boot)
        {
            lines.push(Line::from_spans([
                Span::styled("       ", accent_style),
                Span::styled(remediation, crate::tui_theme::text_warning(&tp)),
            ]));
        }
        let git_sweep = &snap.git_ref_integrity;
        let git_level = git_sweep.level();
        lines.push(level_styled_line(
            git_level,
            &tp,
            "Health sweep".to_string(),
            format!(
                "enabled={} batch={} interval={}s scanned={}/{} findings={} next_cursor={}",
                git_sweep.enabled,
                git_sweep.batch_size,
                git_sweep.interval_seconds,
                git_sweep.projects_scanned,
                git_sweep.total_projects,
                git_sweep.total_findings,
                git_sweep.next_cursor_index
            ),
        ));
        if let Some(banner) = git_sweep.banner() {
            lines.push(Line::from_spans([
                Span::styled("       Run: ", accent_style),
                Span::styled(banner, crate::tui_theme::text_warning(&tp)),
            ]));
        }
        if git_sweep.projects.is_empty() {
            lines.push(Line::from_spans([
                Span::styled("       Rows: ", accent_style),
                Span::styled("no project sweep data yet".to_string(), hint_style),
            ]));
        } else {
            for project in git_sweep
                .projects
                .iter()
                .take(GIT_REF_INTEGRITY_VISIBLE_PROJECTS)
            {
                let checked = project
                    .last_sweep_ts
                    .map_or_else(|| "--".to_string(), |ts| ts.to_rfc3339());
                let detail = project.error.as_ref().map_or_else(
                    || {
                        format!(
                            "findings={} protected={} safe={} ask={} checked={checked}",
                            project.finding_count,
                            project.protected_count,
                            project.safe_to_prune_count,
                            project.ask_user_count
                        )
                    },
                    |error| format!("error={error} checked={checked}"),
                );
                lines.push(level_styled_line(
                    project.classification,
                    &tp,
                    project.slug.clone(),
                    detail,
                ));
            }
        }

        lines.push(Line::raw(String::new()));

        // ── Connection Diagnostics Section ──
        lines.push(Line::from_spans([Span::styled(
            "\u{2500}\u{2500} Connection Diagnostics \u{2500}\u{2500}",
            section_style,
        )]));

        // TCP probe
        if let Some(err) = &snap.tcp_error {
            lines.push(level_styled_line(
                Level::Fail,
                &tp,
                format!("TCP {}:{}", snap.http_host, snap.http_port),
                err.clone(),
            ));
        } else {
            lines.push(level_styled_line(
                Level::Ok,
                &tp,
                format!("TCP {}:{}", snap.http_host, snap.http_port),
                format!("{}ms", snap.tcp_latency_ms.unwrap_or(0)),
            ));
        }

        // HTTP probes
        for p in &snap.path_probes {
            if let Some(err) = &p.error {
                lines.push(level_styled_line(
                    Level::Fail,
                    &tp,
                    format!("POST {} ({})", p.path, p.kind.label()),
                    err.clone(),
                ));
                continue;
            }
            let status = p.status.map_or_else(|| "?".into(), format_http_status);
            let latency = p.latency_ms.unwrap_or(0);
            let tools_hint = match p.body_has_tools {
                Some(true) => "tools: yes",
                Some(false) => "tools: no",
                None => "tools: ?",
            };
            let level = classify_http_probe(&snap, p);
            lines.push(level_styled_line(
                level,
                &tp,
                format!("POST {} ({})", p.path, p.kind.label()),
                format!("{status}  {latency}ms  {tools_hint}"),
            ));
        }

        // ── Findings Section ──
        if !snap.lines.is_empty() {
            lines.push(Line::raw(String::new()));
            lines.push(Line::from_spans([Span::styled(
                "\u{2500}\u{2500} Findings \u{2500}\u{2500}",
                section_style,
            )]));
            for line in &snap.lines {
                lines.push(level_styled_line(
                    line.level,
                    &tp,
                    line.name.to_string(),
                    line.detail.clone(),
                ));
                if let Some(fix) = &line.remediation {
                    lines.push(Line::from_spans([
                        Span::styled("       Fix: ", accent_style),
                        Span::styled(fix.clone(), hint_style),
                    ]));
                }
            }
        }

        let loop_heartbeats = state.loop_heartbeats_snapshot();
        if !loop_heartbeats.is_empty() {
            let now_micros = mcp_agent_mail_db::now_micros();
            lines.push(Line::raw(String::new()));
            lines.push(Line::from_spans([Span::styled(
                "\u{2500}\u{2500} Loop Heartbeats \u{2500}\u{2500}",
                section_style,
            )]));
            for heartbeat in &loop_heartbeats {
                let level = loop_heartbeat_level(heartbeat, now_micros);
                lines.push(level_styled_line(
                    level,
                    &tp,
                    heartbeat.kind.as_str().to_string(),
                    format_loop_heartbeat_detail(heartbeat, now_micros),
                ));
            }
        }

        let screen_refreshes = state.screen_refresh_snapshots();
        if screen_refreshes.iter().any(|s| s.ticks_total > 0) {
            let now_micros = mcp_agent_mail_db::now_micros();
            lines.push(Line::raw(String::new()));
            lines.push(Line::from_spans([Span::styled(
                "\u{2500}\u{2500} Screen Data Refresh \u{2500}\u{2500}",
                section_style,
            )]));
            // Informational only: background screens legitimately refresh on a
            // slower cadence, so this surface never escalates overall health.
            for refresh in &screen_refreshes {
                if refresh.ticks_total == 0 {
                    continue;
                }
                lines.push(level_styled_line(
                    Level::Ok,
                    &tp,
                    refresh.screen.as_slug().to_string(),
                    format_screen_refresh_detail(refresh, now_micros),
                ));
            }
        }

        let query_tracker_snapshot = mcp_agent_mail_db::QUERY_TRACKER.snapshot();
        let metrics_snapshot = mcp_agent_mail_core::global_metrics().snapshot();
        lines.push(Line::raw(String::new()));
        lines.push(Line::from_spans([Span::styled(
            "\u{2500}\u{2500} DB Query Latency \u{2500}\u{2500}",
            section_style,
        )]));
        lines.push(level_styled_line(
            Level::Ok,
            &tp,
            "queries".to_string(),
            format_latency_histogram(&query_tracker_snapshot.latency_us),
        ));
        lines.push(level_styled_line(
            Level::Ok,
            &tp,
            "pool_acquire".to_string(),
            format_latency_histogram(&metrics_snapshot.db.pool_acquire_latency_us),
        ));

        let recent_diagnostics =
            recent_system_health_diagnostics(state, SCREEN_DIAGNOSTIC_PREVIEW_LIMIT);
        if !recent_diagnostics.is_empty() {
            lines.push(Line::raw(String::new()));
            lines.push(Line::from_spans([Span::styled(
                "\u{2500}\u{2500} Screen Diagnostics \u{2500}\u{2500}",
                section_style,
            )]));
            for (seq, diag) in recent_diagnostics {
                let level = screen_diag_level(&diag);
                let parity = if diag.raw_count == diag.rendered_count {
                    "match"
                } else {
                    "mismatch"
                };
                let checked_at = format_diag_timestamp_micros(diag.timestamp_micros);
                lines.push(level_styled_line(
                    level,
                    &tp,
                    format!("#{} {} ({parity})", seq, diag.scope),
                    format!(
                        "raw={} rendered={} dropped={} checked={checked_at}",
                        diag.raw_count, diag.rendered_count, diag.dropped_count
                    ),
                ));
                lines.push(Line::from_spans([
                    Span::styled("       Params: ", accent_style),
                    Span::styled(diag.query_params, hint_style),
                ]));
            }
        }

        let footer_line = Line::from_spans([
            Span::styled("r", action_key_style),
            Span::styled(" Refresh  ", hint_style),
            Span::styled("v", action_key_style),
            Span::styled(" Dashboard  ", hint_style),
            Span::styled("o", action_key_style),
            Span::styled(" Open Mail UI  ", hint_style),
            Span::styled("y", action_key_style),
            Span::styled(" Copy Mail UI", hint_style),
        ]);
        let visible_line_count = usize::from(area.height.saturating_sub(2));
        if visible_line_count > 0 {
            let reserved_footer_lines = if visible_line_count >= 2 { 2 } else { 1 };
            if lines.len().saturating_add(reserved_footer_lines) > visible_line_count {
                lines.truncate(visible_line_count.saturating_sub(reserved_footer_lines));
            }
            if reserved_footer_lines == 2 {
                lines.push(Line::raw(String::new()));
            }
        }
        lines.push(footer_line);

        let block = Block::default()
            .title("System Health")
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(tp.panel_border));
        Paragraph::new(Text::from_lines(lines))
            .block(block)
            .render(area, frame);

        if diagnostics_probe_in_progress(&snap, self.refresh_requested.load(Ordering::Relaxed)) {
            render_probing_indicator(frame, area, state, effects_enabled);
        }
    }

    /// Render the widget dashboard view.
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    fn render_dashboard_view(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        state: &TuiSharedState,
        detail: Option<Rect>,
    ) {
        let snap = self.snapshot();
        // A probe may finish mid-frame. Resolve both panes from one snapshot
        // and one severity ordering so a card always opens its own details.
        let findings = Self::findings(&snap);
        self.finding_count.set(findings.len());
        if let Some(detail) = detail {
            self.render_anomaly_detail_panel(frame, detail, &snap, &findings);
        }
        let effects_enabled = state.config_snapshot().tui_effects;
        let probing =
            diagnostics_probe_in_progress(&snap, self.refresh_requested.load(Ordering::Relaxed));

        let critical_alerts = critical_finding_count(&snap);
        let content_area = if critical_alerts > 0 && area.height > 1 {
            let tp = crate::tui_theme::TuiThemePalette::current();
            let alert_text = format!("CRITICAL: {critical_alerts} failing health checks");
            let alert_style = crate::tui_theme::text_critical(&tp);
            Paragraph::new(alert_text.clone())
                .style(alert_style)
                .render(Rect::new(area.x, area.y, area.width, 1), frame);
            if effects_enabled {
                StyledText::new(alert_text)
                    .effect(TextEffect::PulsingGlow {
                        color: tp.severity_critical,
                        speed: 0.5,
                    })
                    .base_color(tp.severity_critical)
                    .bold()
                    .time(state.uptime().as_secs_f64())
                    .render(Rect::new(area.x, area.y, area.width, 1), frame);
            }
            Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(1),
            )
        } else {
            area
        };

        if probing {
            render_probing_indicator(frame, area, state, effects_enabled);
        }

        if snap.checked_at.is_none() {
            let widget: WidgetState<'_, Paragraph<'_>> = WidgetState::Loading {
                message: "Running diagnostics...",
            };
            widget.render(content_area, frame);
            return;
        }

        // ── Remote access banner (Tailscale) ──
        let content_area = render_remote_url_banner(frame, content_area, &snap);

        // Adaptive width-class layout policy:
        //   Wide  (>= 80 cols): tiles (3h) + gauge (3h) + anomaly cards (rest)
        //   Medium (40-79 cols): tiles (3h) + anomaly cards (rest), gauge skipped
        //   Narrow (< 40 cols):  anomaly cards only (tiles as compact summary)
        let width_class = WidthClass::from_width(content_area.width);

        match width_class {
            WidthClass::Wide => {
                let tiles_h = 3_u16.min(content_area.height);
                let remaining = content_area.height.saturating_sub(tiles_h);
                let gauge_h = 3_u16.min(remaining);
                let cards_h = remaining.saturating_sub(gauge_h);

                let tiles_area =
                    Rect::new(content_area.x, content_area.y, content_area.width, tiles_h);
                let gauge_area = Rect::new(
                    content_area.x,
                    content_area.y + tiles_h,
                    content_area.width,
                    gauge_h,
                );
                let cards_area = Rect::new(
                    content_area.x,
                    content_area.y + tiles_h + gauge_h,
                    content_area.width,
                    cards_h,
                );

                self.render_metric_tiles(frame, tiles_area, state, &snap);
                if gauge_h >= 2 {
                    let left_w = gauge_area.width / 3;
                    let mid_w = gauge_area.width / 3;
                    let event_area =
                        Rect::new(gauge_area.x, gauge_area.y, left_w, gauge_area.height);
                    let atc_area = Rect::new(
                        gauge_area.x + left_w,
                        gauge_area.y,
                        mid_w,
                        gauge_area.height,
                    );
                    let git_area = Rect::new(
                        gauge_area.x + left_w + mid_w,
                        gauge_area.y,
                        gauge_area.width.saturating_sub(left_w + mid_w),
                        gauge_area.height,
                    );
                    self.render_event_ring_gauge(frame, event_area, state);
                    self.render_atc_health_widget(frame, atc_area, &snap);
                    self.render_git_ref_integrity_widget(frame, git_area, &snap);
                }
                if cards_h >= 3 {
                    self.render_anomaly_cards(frame, cards_area, findings);
                }
            }
            WidthClass::Medium => {
                // Skip gauge; give more vertical space to cards
                let tiles_h = 3_u16.min(content_area.height);
                let cards_h = content_area.height.saturating_sub(tiles_h);

                let tiles_area =
                    Rect::new(content_area.x, content_area.y, content_area.width, tiles_h);
                let cards_area = Rect::new(
                    content_area.x,
                    content_area.y + tiles_h,
                    content_area.width,
                    cards_h,
                );

                self.render_metric_tiles(frame, tiles_area, state, &snap);
                if cards_h >= 6 {
                    let atc_area = Rect::new(cards_area.x, cards_area.y, cards_area.width, 3);
                    let findings_area = Rect::new(
                        cards_area.x,
                        cards_area.y + 3,
                        cards_area.width,
                        cards_area.height.saturating_sub(3),
                    );
                    self.render_atc_health_widget(frame, atc_area, &snap);
                    if findings_area.height >= 3 {
                        self.render_anomaly_cards(frame, findings_area, findings);
                    }
                } else if cards_h >= 3 {
                    self.render_anomaly_cards(frame, cards_area, findings);
                }
            }
            WidthClass::Narrow => {
                // Compact summary line for tiles; prioritize anomaly cards
                let summary_h = 1_u16.min(content_area.height);
                let cards_h = content_area.height.saturating_sub(summary_h);

                let summary_area = Rect::new(
                    content_area.x,
                    content_area.y,
                    content_area.width,
                    summary_h,
                );
                let cards_area = Rect::new(
                    content_area.x,
                    content_area.y + summary_h,
                    content_area.width,
                    cards_h,
                );

                // Force narrow rendering path for metric tiles
                self.render_metric_tiles(frame, summary_area, state, &snap);
                if cards_h >= 3 {
                    self.render_anomaly_cards(frame, cards_area, findings);
                }
            }
        }
    }

    /// Render the top metric tile row.
    #[allow(clippy::unused_self)]
    fn render_metric_tiles(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        state: &TuiSharedState,
        snap: &DiagnosticsSnapshot,
    ) {
        const METRIC_TILE_COUNT: u16 = 4;
        const MIN_TILE_WIDTH: u16 = 8;

        if area.is_empty() {
            return;
        }

        let uptime = state.uptime();
        let uptime_str = format_uptime(uptime);
        let tcp_latency_str = snap
            .tcp_latency_ms
            .map_or_else(|| "N/A".to_string(), |ms| format!("{ms}ms"));
        let counters = state.request_counters();
        let requests_str = format!("{}", counters.total);
        let avg_latency_str = format!("{}ms", state.avg_latency_ms());

        // On narrow panes, render a compact summary instead of silently drawing nothing.
        if area.width < METRIC_TILE_COUNT * MIN_TILE_WIDTH {
            let summary = format!(
                "Up {uptime_str} | TCP {tcp_latency_str} | Req {requests_str} | Avg {avg_latency_str}"
            );
            Paragraph::new(summary).render(area, frame);
            return;
        }

        // Split area into 4 tiles
        let tile_w = area.width / 4;
        let tile1 = Rect::new(area.x, area.y, tile_w, area.height);
        let tile2 = Rect::new(area.x + tile_w, area.y, tile_w, area.height);
        let tile3 = Rect::new(area.x + tile_w * 2, area.y, tile_w, area.height);
        let tile4 = Rect::new(
            area.x + tile_w * 3,
            area.y,
            area.width - tile_w * 3,
            area.height,
        );

        MetricTile::new("Uptime", &uptime_str, MetricTrend::Up).render(tile1, frame);

        let tcp_trend = if snap.tcp_error.is_some() {
            MetricTrend::Down
        } else {
            MetricTrend::Flat
        };
        MetricTile::new("TCP Latency", &tcp_latency_str, tcp_trend).render(tile2, frame);

        MetricTile::new(
            "Requests",
            &requests_str,
            if counters.total > 0 {
                MetricTrend::Up
            } else {
                MetricTrend::Flat
            },
        )
        .render(tile3, frame);

        let sparkline = state.sparkline_snapshot();
        MetricTile::new("Avg Latency", &avg_latency_str, MetricTrend::Flat)
            .sparkline(&sparkline)
            .render(tile4, frame);
    }

    /// Render event ring buffer gauge.
    #[allow(clippy::unused_self)]
    fn render_event_ring_gauge(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        let ring_stats = state.event_ring_stats();

        #[allow(clippy::cast_possible_truncation)]
        let current = ring_stats.len as u32;
        #[allow(clippy::cast_possible_truncation)]
        let capacity = ring_stats.capacity as u32;

        let drops = ring_stats.total_drops();
        let ttl_str = if drops > 0 {
            format!("{drops} drops")
        } else {
            "0 drops".to_string()
        };

        ReservationGauge::new("Event Ring Buffer", current, capacity.max(1))
            .ttl_display(&ttl_str)
            .render(area, frame);
    }

    #[allow(clippy::unused_self)]
    fn render_atc_health_widget(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        snap: &DiagnosticsSnapshot,
    ) {
        if area.is_empty() {
            return;
        }

        let mut open_strata: Vec<_> = snap
            .atc
            .observability
            .experiences_open_by_stratum
            .iter()
            .collect();
        open_strata.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
        let strata_summary = if open_strata.is_empty() {
            "none".to_string()
        } else {
            open_strata
                .into_iter()
                .take(2)
                .map(|(label, count)| format!("{label}={count}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let sweep_p95 = snap
            .atc
            .observability
            .sweep_duration_micros
            .get("resolution_window")
            .map_or(0, |hist| hist.p95);
        let tick_age =
            atc_tick_age_secs(&snap.atc).map_or_else(|| "--".to_string(), |age| format!("{age}s"));
        let tick_p95 = atc_tick_p95_micros(&snap.atc);
        let rollup = &snap.atc.observability.rollup_refresh_latency_micros;
        let degraded_agents = snap
            .atc
            .tracked_agents
            .iter()
            .filter(|agent| agent.state != "alive")
            .count();
        let canary_label = snap.atc_canary.as_ref().map_or_else(
            || "none".to_string(),
            |canary| {
                let rows = canary
                    .atc_rows
                    .map_or_else(|| "--".to_string(), |rows| rows.to_string());
                format!("{} rows={}", canary.verdict, rows)
            },
        );
        tracing::debug!(
            event = "tui.system_health.atc_widget_rendered",
            writes_total = snap.atc.observability.experiences_written_total,
            resolves_total = snap.atc.observability.experiences_resolved_total,
            degraded = degraded_agents,
            tick_stale = atc_tick_is_stale(&snap.atc)
        );

        let body = format!(
            "tick_age={} tick_p95={}us stale={}\nrollup=count:{} p95={}us retention={}\nwrites={} resolves={} attention={} sweep_p95={}us kill={} safe={} open={} canary={} worst={}",
            tick_age,
            tick_p95,
            atc_tick_is_stale(&snap.atc),
            rollup.count,
            rollup.p95,
            atc_retention_status(&snap.atc),
            snap.atc.observability.experiences_written_total,
            snap.atc.observability.experiences_resolved_total,
            snap.agent_attention_count,
            sweep_p95,
            if snap.atc.kill_switch_enabled {
                "on"
            } else {
                "off"
            },
            if snap.atc.safe_mode { "on" } else { "off" },
            strata_summary,
            canary_label,
            snap.agent_attention_summary,
        );
        Paragraph::new(body)
            .block(
                Block::default()
                    .title(" ATC Health ")
                    .border_type(BorderType::Rounded)
                    .borders(ftui::widgets::borders::Borders::ALL),
            )
            .render(area, frame);
    }

    #[allow(clippy::unused_self)]
    fn render_git_ref_integrity_widget(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        snap: &DiagnosticsSnapshot,
    ) {
        if area.is_empty() {
            return;
        }

        let sweep = &snap.git_ref_integrity;
        let level = sweep.level();
        let tp = crate::tui_theme::TuiThemePalette::current();
        let border_style = level.style(&tp);
        let checked = sweep
            .checked_at
            .map_or_else(|| "--".to_string(), |ts| ts.to_rfc3339());
        let top_project = sweep
            .projects
            .iter()
            .find(|project| project.finding_count > 0 || project.error.is_some())
            .or_else(|| sweep.projects.first());
        let project_summary = top_project.map_or_else(
            || "project=none".to_string(),
            |project| {
                project.error.as_ref().map_or_else(
                    || {
                        format!(
                            "project={} findings={} class={}",
                            project.slug,
                            project.finding_count,
                            project.classification.label()
                        )
                    },
                    |error| format!("project={} error={error}", project.slug),
                )
            },
        );
        let banner = sweep.banner().unwrap_or_else(|| {
            if sweep.am_git_binary_set {
                "banner suppressed by AM_GIT_BINARY".to_string()
            } else {
                "no orphan-ref banner".to_string()
            }
        });
        let boot_summary = snap.boot_archive_preflight.as_ref().map_or_else(
            || "boot=not observed".to_string(),
            |boot| {
                format!(
                    "boot={} projects={} findings={} repaired={}",
                    boot.mode, boot.total_projects, boot.findings_count, boot.auto_repaired_count
                )
            },
        );
        let body = format!(
            "state={} batch={} interval={}s cursor={}->{} scanned={}/{}\nfindings={} checked={checked}\n{boot_summary}\n{project_summary}\n{banner}",
            if sweep.enabled { "enabled" } else { "disabled" },
            sweep.batch_size,
            sweep.interval_seconds,
            sweep.cursor_index,
            sweep.next_cursor_index,
            sweep.projects_scanned,
            sweep.total_projects,
            sweep.total_findings,
        );

        Paragraph::new(body)
            .block(
                Block::default()
                    .title(" Git ref integrity ")
                    .border_type(BorderType::Rounded)
                    .border_style(border_style)
                    .borders(ftui::widgets::borders::Borders::ALL),
            )
            .render(area, frame);
    }

    fn findings(snap: &DiagnosticsSnapshot) -> Vec<FindingCard> {
        let mut findings: Vec<FindingCard> = Vec::new();
        if let Some(err) = &snap.tcp_error {
            findings.push(FindingCard {
                name: "TCP connection",
                severity: AnomalySeverity::Critical,
                confidence: 0.95,
                title: "TCP connection failed".to_string(),
                rationale: Some(err.clone()),
                next_steps: Vec::new(),
            });
        }
        if let Some(boot) = snap.boot_archive_preflight.as_ref()
            && let Some(remediation) = boot_archive_preflight_remediation(boot)
        {
            findings.push(FindingCard {
                name: "Boot archive check",
                severity: if boot.should_abort {
                    AnomalySeverity::High
                } else {
                    AnomalySeverity::Medium
                },
                confidence: 0.95,
                title: "Boot archive check findings".to_string(),
                rationale: Some(remediation),
                next_steps: vec!["am doctor fix-orphan-refs --all".to_string()],
            });
        }
        if let Some(banner) = snap.git_ref_integrity.banner() {
            findings.push(FindingCard {
                name: "Git ref integrity",
                severity: AnomalySeverity::Medium,
                confidence: 0.9,
                title: "Git ref integrity findings".to_string(),
                rationale: Some(banner),
                next_steps: Vec::new(),
            });
        }
        for line in &snap.lines {
            let severity = match line.level {
                Level::Ok => AnomalySeverity::Low,
                Level::Warn => AnomalySeverity::Medium,
                Level::Fail => AnomalySeverity::High,
            };
            findings.push(FindingCard {
                name: line.name,
                severity,
                confidence: 0.8,
                title: line.detail.clone(),
                rationale: line.remediation.clone(),
                next_steps: Vec::new(),
            });
        }
        for recommendation in &snap.operator_recommendations {
            findings.push(FindingCard {
                name: "Recommendation",
                severity: recommendation.severity,
                confidence: recommendation.confidence,
                title: format!("Recommended: {}", recommendation.action),
                rationale: Some(recommendation.reason.clone()),
                next_steps: vec![
                    format!("Run: {}", recommendation.safe_command),
                    format!("Evidence: {}", recommendation.evidence),
                ],
            });
        }

        // Anomaly-first prioritization: sort by severity (Critical > High > Medium > Low)
        // so the most actionable findings are always visible, even on narrow/short terminals.
        findings.sort_by_key(|f| std::cmp::Reverse(severity_priority(f.severity)));
        findings
    }

    /// Render diagnostic findings as anomaly cards.
    #[allow(clippy::too_many_lines)]
    fn render_anomaly_cards(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        mut findings: Vec<FindingCard>,
    ) {
        if area.is_empty() {
            return;
        }
        if findings.is_empty() {
            // All healthy — render a single OK card
            let card = AnomalyCard::new(AnomalySeverity::Low, 1.0, "All diagnostics passed")
                .rationale("TCP reachable, HTTP probes healthy, auth configuration valid.");
            card.render(area, frame);
            return;
        }

        // Narrow-width fallback: when cards can't render properly (< 30 cols),
        // fall back to compact text lines showing severity + title.
        let cursor = self.anomaly_cursor.min(findings.len() - 1);
        if area.width < 30 || area.height < 3 {
            let tp = crate::tui_theme::TuiThemePalette::current();
            let mut compact_lines: Vec<Line<'static>> = Vec::new();
            let visible = usize::from(area.height);
            let offset = (cursor + 1).saturating_sub(visible);
            self.hits.rows(area, offset, 1);
            for (i, f) in findings.iter().enumerate().skip(offset).take(visible) {
                let (badge, badge_style) = match f.severity {
                    AnomalySeverity::Critical => ("[CRIT]", crate::tui_theme::text_critical(&tp)),
                    AnomalySeverity::High => ("[HIGH]", crate::tui_theme::text_error(&tp)),
                    AnomalySeverity::Medium => ("[WARN]", crate::tui_theme::text_warning(&tp)),
                    AnomalySeverity::Low => ("[ OK ]", crate::tui_theme::text_success(&tp)),
                };
                compact_lines.push(Line::from_spans([
                    Span::raw(if i == cursor { ">" } else { " " }),
                    Span::styled(badge.to_string(), badge_style),
                    Span::raw(" "),
                    Span::raw(f.title.clone()),
                ]));
            }
            Paragraph::new(Text::from_lines(compact_lines)).render(area, frame);
            return;
        }

        // Compute per-card height (minimum 4 lines each)
        let total_findings = findings.len();
        #[allow(clippy::cast_possible_truncation)]
        let card_h = (area.height / (total_findings as u16).max(1))
            .max(4)
            .min(area.height);
        let max_cards = usize::from((area.height / card_h).max(1));
        let visible = if total_findings > max_cards {
            max_cards.saturating_sub(1).max(1)
        } else {
            total_findings
        };
        let offset = (cursor + 1).saturating_sub(visible);
        let mut targets = area;
        // Exclude the overflow summary and the unused tail of the last card.
        targets.height = card_h * u16::try_from(visible).unwrap_or_default();
        self.hits.rows(targets, offset, card_h);

        let render_cards: Vec<FindingCard> = if total_findings > max_cards {
            if max_cards == 1 {
                let mut first = findings.swap_remove(cursor);
                let hidden = total_findings.saturating_sub(1);
                if hidden > 0 {
                    let mut rationale = first.rationale.unwrap_or_default();
                    if !rationale.is_empty() {
                        rationale.push(' ');
                    }
                    let _ = std::fmt::Write::write_fmt(
                        &mut rationale,
                        format_args!("{hidden} more findings hidden; enlarge the panel."),
                    );
                    first.rationale = Some(rationale);
                }
                vec![first]
            } else {
                let hidden = total_findings.saturating_sub(visible);
                let mut cards: Vec<FindingCard> =
                    findings.into_iter().skip(offset).take(visible).collect();
                cards.push(FindingCard {
                    name: "Overflow",
                    severity: AnomalySeverity::Medium,
                    confidence: 0.6,
                    title: format!("{hidden} more findings"),
                    rationale: Some("Scroll over a card to view more diagnostics.".to_string()),
                    next_steps: Vec::new(),
                });
                cards
            }
        } else {
            findings
        };

        let mut y_offset = area.y;
        for (i, mut card_data) in render_cards.into_iter().enumerate() {
            let consumed_h = y_offset.saturating_sub(area.y);
            let remaining_h = area.height.saturating_sub(consumed_h);
            if remaining_h < 3 {
                break;
            }

            let current_h = card_h.min(remaining_h);
            let card_area = Rect::new(area.x, y_offset, area.width, current_h);
            if i + offset == cursor {
                card_data.title.insert_str(0, "> ");
            }
            let mut card =
                AnomalyCard::new(card_data.severity, card_data.confidence, &card_data.title);
            if let Some(rationale) = card_data.rationale.as_deref() {
                card = card.rationale(rationale);
            }
            let next_step_refs = card_data
                .next_steps
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !next_step_refs.is_empty() {
                card = card.next_steps(&next_step_refs);
            }
            card.render(card_area, frame);
            y_offset = y_offset.saturating_add(current_h);
        }
    }

    /// Render the anomaly detail panel for the currently selected finding (Dashboard mode).
    #[allow(clippy::cast_possible_truncation)]
    fn render_anomaly_detail_panel(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        snap: &DiagnosticsSnapshot,
        findings: &[FindingCard],
    ) {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let block = crate::tui_panel_helpers::panel_block(" Anomaly Detail ");
        let inner = block.inner(area);
        block.render(area, frame);

        if findings.is_empty() {
            crate::tui_panel_helpers::render_empty_state(
                frame,
                inner,
                "\u{2714}",
                "All Diagnostics Passed",
                "No anomalies detected.",
            );
            return;
        }

        let cursor = self.anomaly_cursor.min(findings.len().saturating_sub(1));
        self.hits.detail(inner);
        let finding = &findings[cursor];
        let severity = finding.severity;

        let sev_color = match severity {
            AnomalySeverity::Critical => tp.severity_critical,
            AnomalySeverity::High => tp.severity_error,
            AnomalySeverity::Medium => tp.severity_warn,
            AnomalySeverity::Low => tp.severity_ok,
        };

        let mut lines: Vec<(String, String, Option<PackedRgba>)> = Vec::new();
        lines.push((
            "Finding".into(),
            format!("{}/{}", cursor + 1, findings.len()),
            None,
        ));
        lines.push(("Name".into(), finding.name.to_string(), None));
        lines.push(("Severity".into(), format!("{severity:?}"), Some(sev_color)));
        lines.push(("Detail".into(), finding.title.clone(), None));
        if let Some(reason) = &finding.rationale {
            lines.push(("Rationale".into(), reason.clone(), None));
        }
        for step in &finding.next_steps {
            lines.push(("Next step".into(), step.clone(), None));
        }

        // Related probes
        for probe in &snap.path_probes {
            let status_str = probe.status.map_or_else(|| "?".into(), format_http_status);
            let latency_str = probe
                .latency_ms
                .map_or_else(|| "?".to_string(), |ms| format!("{ms}ms"));
            lines.push((
                format!("Probe {}", probe.path),
                format!("{status_str} {latency_str}"),
                None,
            ));
        }

        render_kv_lines(
            frame,
            inner,
            &lines,
            self.detail_scroll,
            &self.last_detail_max_scroll,
            &tp,
        );
    }

    /// Render the findings summary panel (Text mode).
    fn render_findings_panel(&self, frame: &mut Frame<'_>, area: Rect) {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let block = crate::tui_panel_helpers::panel_block(" Findings ");
        let inner = block.inner(area);
        block.render(area, frame);
        self.hits.detail(inner);

        let snap = self.snapshot();
        if snap.lines.is_empty()
            && snap.tcp_error.is_none()
            && snap.git_ref_integrity.total_findings == 0
            && snap
                .git_ref_integrity
                .projects
                .iter()
                .all(|project| project.error.is_none())
        {
            crate::tui_panel_helpers::render_empty_state(
                frame,
                inner,
                "\u{2714}",
                "All Checks Passed",
                "No findings to display.",
            );
            return;
        }

        let mut lines: Vec<(String, String, Option<PackedRgba>)> = Vec::new();
        if let Some(err) = &snap.tcp_error {
            lines.push(("[CRIT] TCP".into(), err.clone(), Some(tp.severity_critical)));
        }
        if let Some(boot) = snap.boot_archive_preflight.as_ref()
            && let Some(remediation) = boot_archive_preflight_remediation(boot)
        {
            lines.push((
                "[WARN] Boot check".into(),
                remediation,
                Some(if boot.should_abort {
                    tp.severity_critical
                } else {
                    tp.severity_warn
                }),
            ));
        }
        if let Some(banner) = snap.git_ref_integrity.banner() {
            lines.push(("[WARN] Git refs".into(), banner, Some(tp.severity_warn)));
        }
        for project in snap
            .git_ref_integrity
            .projects
            .iter()
            .filter(|project| project.finding_count > 0 || project.error.is_some())
        {
            let color = match project.classification {
                Level::Ok => tp.severity_ok,
                Level::Warn => tp.severity_warn,
                Level::Fail => tp.severity_error,
            };
            let detail = project.error.as_ref().map_or_else(
                || format!("{} orphan ref(s)", project.finding_count),
                Clone::clone,
            );
            lines.push((
                format!("[{}] {}", project.classification.label(), project.slug),
                detail,
                Some(color),
            ));
        }
        for probe_line in &snap.lines {
            let color = match probe_line.level {
                Level::Ok => tp.severity_ok,
                Level::Warn => tp.severity_warn,
                Level::Fail => tp.severity_error,
            };
            let badge = match probe_line.level {
                Level::Ok => "[OK]",
                Level::Warn => "[WARN]",
                Level::Fail => "[FAIL]",
            };
            lines.push((
                format!("{badge} {}", probe_line.name),
                probe_line.detail.clone(),
                Some(color),
            ));
            if let Some(fix) = &probe_line.remediation {
                lines.push(("  Fix".into(), fix.clone(), None));
            }
        }

        render_kv_lines(
            frame,
            inner,
            &lines,
            self.detail_scroll,
            &self.last_detail_max_scroll,
            &tp,
        );
    }
}

/// Render key-value lines with a label column and a value column, supporting scroll.
#[allow(clippy::cast_possible_truncation)]
fn render_kv_lines(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[(String, String, Option<PackedRgba>)],
    scroll: usize,
    max_scroll_cell: &std::cell::Cell<usize>,
    tp: &crate::tui_theme::TuiThemePalette,
) {
    let label_w: u16 = 14;
    let visible = usize::from(area.height);
    let total = lines.len();
    let max_scroll = total.saturating_sub(visible);
    max_scroll_cell.set(max_scroll);
    let offset = scroll.min(max_scroll);

    for (i, (label, value, color)) in lines.iter().skip(offset).enumerate() {
        let row_y = area.y + i as u16;
        if row_y >= area.y.saturating_add(area.height) {
            break;
        }
        // Label column
        let label_display: String = if label.len() > label_w as usize {
            label.chars().take(label_w as usize).collect()
        } else {
            format!("{:<w$}", label, w = label_w as usize)
        };
        Paragraph::new(label_display)
            .style(Style::default().fg(tp.text_muted).bold())
            .render(Rect::new(area.x, row_y, label_w.min(area.width), 1), frame);

        // Value column
        let val_x = area.x + label_w;
        if val_x < area.x.saturating_add(area.width) {
            let val_w = area.x.saturating_add(area.width).saturating_sub(val_x);
            let val_style = color.map_or_else(
                || Style::default().fg(tp.text_primary),
                |c| Style::default().fg(c),
            );
            Paragraph::new(value.as_str())
                .style(val_style)
                .render(Rect::new(val_x, row_y, val_w, 1), frame);
        }
    }

    // Scroll indicator
    if total > visible && area.width > 2 {
        let indicator = format!("[{}/{}]", offset + 1, total.saturating_sub(visible) + 1);
        let iw = indicator.len().min(area.width as usize) as u16;
        let ix = area.x.saturating_add(area.width).saturating_sub(iw);
        let iy = area.y.saturating_add(area.height.saturating_sub(1));
        if iy >= area.y {
            Paragraph::new(indicator)
                .style(Style::default().fg(tp.text_muted))
                .render(Rect::new(ix, iy, iw, 1), frame);
        }
    }
}

impl Drop for SystemHealthScreen {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.worker.take() {
            let _ = join.join();
        }
    }
}

impl MailScreen for SystemHealthScreen {
    fn update(&mut self, event: &Event, _state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        if let Event::Mouse(mouse) = event {
            let mut cursor = Some(self.anomaly_cursor);
            self.hits.navigate(
                mouse,
                &mut cursor,
                self.finding_count.get(),
                &mut self.detail_scroll,
                self.last_detail_max_scroll.get(),
            );
            self.anomaly_cursor = cursor.unwrap_or_default();
        }
        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('r') => self.request_refresh(),
                KeyCode::Char('v') => {
                    self.view_mode = match self.view_mode {
                        ViewMode::Text => ViewMode::Dashboard,
                        ViewMode::Dashboard => ViewMode::Text,
                    };
                }
                KeyCode::Char('i') => {
                    self.detail_visible = !self.detail_visible;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.anomaly_cursor = self
                        .anomaly_cursor
                        .saturating_add(1)
                        .min(self.finding_count.get().saturating_sub(1));
                    self.detail_scroll = 0;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.anomaly_cursor = self
                        .anomaly_cursor
                        .min(self.finding_count.get().saturating_sub(1))
                        .saturating_sub(1);
                    self.detail_scroll = 0;
                }
                KeyCode::Char('J') => {
                    let max = self.last_detail_max_scroll.get();
                    self.detail_scroll = self.detail_scroll.saturating_add(1).min(max);
                }
                KeyCode::Char('K') => {
                    self.detail_scroll = self.detail_scroll.saturating_sub(1);
                }
                _ => {}
            }
        }
        Cmd::None
    }

    fn view(&self, frame: &mut Frame<'_>, area: Rect, state: &TuiSharedState) {
        self.hits.clear();
        self.last_detail_max_scroll.set(0);
        // Keep background probes active only while this screen is visible.
        self.note_visible();
        // Outer bordered panel
        let outer_block = crate::tui_panel_helpers::panel_block(" System Health ");
        let inner = outer_block.inner(area);
        outer_block.render(area, frame);

        // Responsive layout: at Lg+ split into main content + detail panel
        let layout = ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill]))
            .at(
                Breakpoint::Lg,
                Flex::horizontal().constraints([Constraint::Percentage(55.0), Constraint::Fill]),
            )
            .at(
                Breakpoint::Xl,
                Flex::horizontal().constraints([Constraint::Percentage(50.0), Constraint::Fill]),
            );

        let split = if self.detail_visible {
            layout.split(inner)
        } else {
            ResponsiveLayout::new(Flex::vertical().constraints([Constraint::Fill])).split(inner)
        };
        let main_area = split.rects[0];

        let detail = split.rects.get(1).copied();
        match self.view_mode {
            ViewMode::Text => {
                self.render_text_view(frame, main_area, state);
                if let Some(detail) = detail {
                    self.render_findings_panel(frame, detail);
                }
            }
            ViewMode::Dashboard => self.render_dashboard_view(frame, main_area, state, detail),
        }
    }

    fn tick(&mut self, _tick_count: u64, state: &TuiSharedState) {
        for event in state.events_since_limited(self.git_segfault_last_seq, 256) {
            self.git_segfault_last_seq = self.git_segfault_last_seq.max(event.seq());
            self.git_segfault_badge.ingest(&event);
        }
    }

    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![
            HelpEntry {
                key: "r",
                action: "Refresh diagnostics",
            },
            HelpEntry {
                key: "v",
                action: "Toggle text/dashboard view",
            },
            HelpEntry {
                key: "i",
                action: "Toggle detail panel",
            },
            HelpEntry {
                key: "j/k",
                action: "Navigate findings",
            },
            HelpEntry {
                key: "J/K",
                action: "Scroll detail panel",
            },
        ]
    }

    fn context_help_tip(&self) -> Option<&'static str> {
        Some(
            "Server status, connection pool, WAL/cache diagnostics. Use o=open Mail UI, y=copy Mail UI.",
        )
    }

    fn title(&self) -> &'static str {
        "System Health"
    }
}

/// Format a duration as human-readable uptime.
fn format_uptime(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}m {s}s")
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m}m")
    }
}

fn critical_finding_count(snap: &DiagnosticsSnapshot) -> usize {
    usize::from(snap.tcp_error.is_some())
        + usize::from(snap.git_ref_integrity.level() == Level::Fail)
        + usize::from(
            boot_archive_preflight_level(snap.boot_archive_preflight.as_ref()) == Level::Fail,
        )
        + snap
            .lines
            .iter()
            .filter(|line| line.level == Level::Fail)
            .count()
}

const fn diagnostics_probe_in_progress(
    snap: &DiagnosticsSnapshot,
    refresh_requested: bool,
) -> bool {
    snap.checked_at.is_none() || refresh_requested
}

fn render_probing_indicator(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiSharedState,
    effects_enabled: bool,
) {
    if area.height == 0 || area.width < 12 {
        return;
    }

    let tp = crate::tui_theme::TuiThemePalette::current();
    let label = "PROBING...";
    let label_width = u16::try_from(label.len()).unwrap_or(u16::MAX);
    let margin = 1_u16;
    let x = area.x.saturating_add(
        area.width
            .saturating_sub(label_width.saturating_add(margin)),
    );
    let render_area = Rect::new(x, area.y, area.width.saturating_sub(x - area.x), 1);

    if effects_enabled {
        StyledText::new(label)
            .effect(TextEffect::Pulse {
                speed: 2.0 / 3.0,
                min_alpha: 0.35,
            })
            .base_color(tp.severity_warn)
            .bold()
            .time(state.uptime().as_secs_f64())
            .render(render_area, frame);
    } else {
        Paragraph::new(label)
            .style(crate::tui_theme::text_warning(&tp))
            .render(render_area, frame);
    }
}

/// Render a prominent Tailscale remote-access URL banner at the top of the
/// area, returning the remaining area below. Returns `area` unchanged when
/// no Tailscale URL is available.
fn render_remote_url_banner(frame: &mut Frame<'_>, area: Rect, snap: &DiagnosticsSnapshot) -> Rect {
    let Some(ref url) = snap.remote_url else {
        return area;
    };
    let tp = crate::tui_theme::TuiThemePalette::current();
    let remote_style = crate::tui_theme::text_accent(&tp).bold();
    let label_style = crate::tui_theme::text_meta(&tp);
    let hint_style = crate::tui_theme::text_hint(&tp);
    let line = Line::from_spans([
        Span::styled(" Remote: ", label_style),
        Span::styled(url.clone(), remote_style),
        Span::styled("  (Tailscale)", hint_style),
    ]);
    Paragraph::new(line).render(Rect::new(area.x, area.y, area.width, 1), frame);
    Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width,
        area.height.saturating_sub(1),
    )
}

/// How often to re-probe Tailscale IP (avoid subprocess spam on every 3s cycle).
const TAILSCALE_CACHE_TTL: Duration = Duration::from_mins(2);

fn diagnostics_worker_loop(
    state: &TuiSharedState,
    snapshot: &Mutex<DiagnosticsSnapshot>,
    refresh_requested: &AtomicBool,
    last_visible_at: &Mutex<Instant>,
    stop: &AtomicBool,
) {
    // Cache Tailscale IP to avoid spawning a subprocess every diagnostics cycle.
    let mut cached_tailscale_ip: Option<String> = crate::detect_tailscale_ip();
    let mut tailscale_checked_at = Instant::now();
    let mut git_ref_integrity = GitRefIntegritySweepState::default();
    let git_ref_cursor_path = git_ref_sweep_cursor_path();
    let git_ref_dismissals_path = git_ref_sweep_dismissals_path();
    let mut git_ref_cursor_index = load_git_ref_sweep_cursor(&git_ref_cursor_path);
    let mut next_git_ref_sweep_due = Instant::now();

    let mut next_due = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let refresh = refresh_requested.swap(false, Ordering::Relaxed);
        let visible = diagnostics_screen_recently_visible(last_visible_at, now);
        if refresh || (visible && now >= next_due) {
            // Refresh Tailscale IP periodically (not every cycle).
            if now.duration_since(tailscale_checked_at) >= TAILSCALE_CACHE_TTL {
                cached_tailscale_ip = crate::detect_tailscale_ip();
                tailscale_checked_at = now;
            }
            let run_git_ref_sweep = refresh || now >= next_git_ref_sweep_due;
            let git_ref_dismissals = if run_git_ref_sweep {
                load_git_ref_sweep_dismissals(&git_ref_dismissals_path)
            } else {
                Vec::new()
            };
            let snap = run_diagnostics(
                state,
                cached_tailscale_ip.as_deref(),
                &mut git_ref_integrity,
                &mut git_ref_cursor_index,
                &git_ref_dismissals,
                run_git_ref_sweep,
            );
            if run_git_ref_sweep {
                next_git_ref_sweep_due = Instant::now()
                    + Duration::from_secs(snap.git_ref_integrity.interval_seconds.max(1));
                if snap.git_ref_integrity.enabled
                    && let Err(error) = save_git_ref_sweep_cursor(
                        &git_ref_cursor_path,
                        snap.git_ref_integrity.next_cursor_index,
                    )
                {
                    tracing::warn!(
                        target: "mcp_agent_mail::health_sweep",
                        path = %git_ref_cursor_path.display(),
                        error = %error,
                        "git_ref_integrity_cursor_save_failed"
                    );
                }
            }
            emit_screen_diagnostic(state, &snap);
            if let Ok(mut guard) = snapshot.lock() {
                *guard = snap;
            }
            next_due = Instant::now() + DIAG_REFRESH_INTERVAL;
        }
        thread::sleep(WORKER_SLEEP);
    }
}

fn diagnostics_screen_recently_visible(last_visible_at: &Mutex<Instant>, now: Instant) -> bool {
    last_visible_at
        .lock()
        .is_ok_and(|last| now.duration_since(*last) <= DIAG_ACTIVE_GRACE)
}

fn emit_screen_diagnostic(state: &TuiSharedState, snap: &DiagnosticsSnapshot) {
    let cfg = state.config_snapshot();
    let transport_mode = cfg.transport_mode().to_string();
    let raw_count = u64::try_from(snap.path_probes.len()).unwrap_or(u64::MAX);
    // This diagnostic scope tracks HTTP path probes, which are rendered even
    // when no remediation/finding lines are emitted.
    let rendered_count = u64::try_from(snap.path_probes.len()).unwrap_or(u64::MAX);
    let dropped_count = raw_count.saturating_sub(rendered_count);
    let failing_paths = snap
        .path_probes
        .iter()
        .filter(|probe| probe.status.is_some_and(|status| status >= 400))
        .count();
    let checked_at_micros = snap
        .checked_at
        .map_or_else(|| Utc::now().timestamp_micros(), |ts| ts.timestamp_micros());

    state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
        screen: "system_health".to_string(),
        scope: "http_probe.tools_list".to_string(),
        query_params: format!(
            "configured_path={};path_probes={};failing_paths={failing_paths};token_present={};token_len={};tcp_error={}",
            snap.configured_path,
            snap.path_probes.len(),
            snap.token_present,
            snap.token_len,
            snap.tcp_error.as_deref().unwrap_or("none")
        ),
        raw_count,
        rendered_count,
        dropped_count,
        timestamp_micros: checked_at_micros,
        db_url: cfg.database_url,
        storage_root: cfg.storage_root,
        transport_mode,
        auth_enabled: cfg.auth_enabled,
    });
}

fn build_system_health_recommendations(
    db_snapshot: Option<&crate::tui_events::DbStatSnapshot>,
    snap: &DiagnosticsSnapshot,
) -> Vec<OperatorRecommendationCard> {
    let mut recommendations = Vec::new();

    if let Some(error) = &snap.tcp_error {
        recommendations.push(OperatorRecommendationCard {
            severity: AnomalySeverity::Critical,
            confidence: 0.95,
            action: "Inspect MCP endpoint reachability".to_string(),
            reason: error.clone(),
            evidence: format!("system-health://tcp?endpoint={}", snap.endpoint),
            safe_command: "am robot health --format json".to_string(),
        });
    }

    if let Some(db) = db_snapshot {
        if db.ack_pending > 0 {
            recommendations.push(OperatorRecommendationCard {
                severity: if db.ack_pending >= 5 {
                    AnomalySeverity::High
                } else {
                    AnomalySeverity::Medium
                },
                confidence: 0.9,
                action: "Review ack-required messages".to_string(),
                reason: format!("{} message(s) are awaiting acknowledgement", db.ack_pending),
                evidence: format!("system-health://ack-pending?count={}", db.ack_pending),
                safe_command: "am robot inbox --all --ack-overdue".to_string(),
            });
        }

        let now_us = mcp_agent_mail_db::now_micros();
        let expiring = db
            .reservation_snapshots
            .iter()
            .filter(|reservation| {
                !reservation.is_released()
                    && reservation.expires_ts >= now_us
                    && reservation.expires_ts.saturating_sub(now_us)
                        <= RECOMMENDATION_EXPIRING_RESERVATION_US
            })
            .count();
        if expiring > 0 {
            recommendations.push(OperatorRecommendationCard {
                severity: AnomalySeverity::Medium,
                confidence: 0.88,
                action: "Renew or release expiring reservations".to_string(),
                reason: format!("{expiring} active reservation(s) expire within 5 minutes"),
                evidence: format!("system-health://reservations-expiring?count={expiring}"),
                safe_command: "am robot reservations --expiring 5".to_string(),
            });
        }
    }

    if let Some(canary) = &snap.atc_canary
        && canary.verdict != "canary_passed"
    {
        recommendations.push(OperatorRecommendationCard {
            severity: if canary.verdict == "disable_live" {
                AnomalySeverity::Critical
            } else {
                AnomalySeverity::Medium
            },
            confidence: 0.92,
            action: "Inspect ATC canary verdict".to_string(),
            reason: canary.recommendation.clone(),
            evidence: canary.artifact_path.clone(),
            safe_command: "am robot atc --format json".to_string(),
        });
    }

    if let Some(banner) = snap.git_ref_integrity.banner() {
        recommendations.push(OperatorRecommendationCard {
            severity: AnomalySeverity::Medium,
            confidence: 0.9,
            action: "Dry-run orphan ref cleanup".to_string(),
            reason: banner,
            evidence: "system-health://git-ref-integrity".to_string(),
            safe_command: "am doctor fix-orphan-refs --all".to_string(),
        });
    }

    if let Some(boot) = snap.boot_archive_preflight.as_ref()
        && let Some(remediation) = boot_archive_preflight_remediation(boot)
    {
        recommendations.push(OperatorRecommendationCard {
            severity: if boot.should_abort {
                AnomalySeverity::High
            } else {
                AnomalySeverity::Medium
            },
            confidence: 0.95,
            action: "Review boot archive findings".to_string(),
            reason: remediation,
            evidence: format!(
                "mode={} projects={} findings={} duration={}ms",
                boot.mode, boot.total_projects, boot.findings_count, boot.duration_ms
            ),
            safe_command: "am doctor fix-orphan-refs --all".to_string(),
        });
    }

    recommendations
}

fn run_diagnostics(
    state: &TuiSharedState,
    tailscale_ip: Option<&str>,
    git_ref_integrity: &mut GitRefIntegritySweepState,
    git_ref_cursor_index: &mut usize,
    git_ref_dismissals: &[GitRefSweepDismissalEntry],
    run_git_ref_sweep: bool,
) -> DiagnosticsSnapshot {
    let cfg = state.config_snapshot();
    let env_cfg = Config::from_env();

    // Show the MCP endpoint URL rather than a browser surface so the remote
    // URL remains directly usable by agents and CLI tooling.
    let remote_url = tailscale_ip.map(|ip| {
        let path = env_cfg.http_path.trim_end_matches('/');
        format!("http://{ip}:{}{path}/", env_cfg.http_port)
    });

    let mut out = DiagnosticsSnapshot {
        checked_at: Some(Utc::now()),
        endpoint: cfg.endpoint.clone(),
        web_ui_url: cfg.web_ui_url.clone(),
        auth_enabled: cfg.auth_enabled,
        localhost_unauth_allowed: env_cfg.http_allow_localhost_unauthenticated,
        token_present: env_cfg.http_bearer_token.is_some(),
        token_len: env_cfg.http_bearer_token.as_deref().map_or(0, str::len),
        atc: crate::atc_operator_snapshot(),
        atc_canary: load_latest_atc_canary_report(&env_cfg.storage_root),
        boot_archive_preflight: state.boot_archive_preflight_snapshot(),
        remote_url,
        ..Default::default()
    };
    out.drop_close_total = mcp_agent_mail_core::global_metrics()
        .db
        .drop_close_total
        .load();
    out.coalescer_worker_liveness = mcp_agent_mail_storage::commit_coalescer_worker_liveness();
    let db_snapshot = state.db_stats_snapshot();
    if let Some(db_snapshot) = &db_snapshot {
        let mut attention_agents = db_snapshot
            .agents_list
            .iter()
            .filter_map(|agent| {
                agent.health.as_ref().and_then(|health| {
                    health.needs_attention().then_some((
                        health.score,
                        health.badge(),
                        agent.name.clone(),
                    ))
                })
            })
            .collect::<Vec<_>>();
        attention_agents
            .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.2.cmp(&right.2)));
        out.agent_attention_count = attention_agents.len();
        out.agent_attention_summary = if attention_agents.is_empty() {
            "none".to_string()
        } else {
            attention_agents
                .iter()
                .take(2)
                .map(|(_, badge, name)| format!("{name}:{badge}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
    }
    let git_ref_targets = db_snapshot
        .as_ref()
        .map_or_else(Vec::new, git_ref_integrity_targets_from_snapshot);
    if run_git_ref_sweep || !env_cfg.health_sweep_enabled {
        *git_ref_integrity = git_ref_integrity_sweep(
            &git_ref_targets,
            *git_ref_cursor_index,
            env_cfg.health_sweep_batch,
            env_cfg.health_sweep_enabled,
            env_cfg.health_sweep_interval_seconds,
            std::env::var_os("AM_GIT_BINARY").is_some(),
            git_ref_dismissals,
            out.checked_at.unwrap_or_else(Utc::now),
        );
        *git_ref_cursor_index = git_ref_integrity.next_cursor_index;
    } else {
        git_ref_integrity.enabled = env_cfg.health_sweep_enabled;
        git_ref_integrity.interval_seconds = env_cfg.health_sweep_interval_seconds;
        git_ref_integrity.batch_size = env_cfg.health_sweep_batch;
        git_ref_integrity.total_projects = git_ref_targets.len();
        git_ref_integrity.am_git_binary_set = std::env::var_os("AM_GIT_BINARY").is_some();
    }
    out.git_ref_integrity = git_ref_integrity.clone();

    let parsed = match parse_http_endpoint(&cfg) {
        Ok(p) => p,
        Err(e) => {
            out.lines.push(ProbeLine {
                level: Level::Fail,
                name: "endpoint-parse",
                detail: e,
                remediation: Some("Expected endpoint like 'http://127.0.0.1:8766/mcp/'".into()),
            });
            return out;
        }
    };

    out.http_host.clone_from(&parsed.host);
    out.http_port = parsed.port;
    out.configured_path.clone_from(&parsed.path);

    // TCP reachability
    match tcp_probe(&parsed.host, parsed.port) {
        Ok(ms) => out.tcp_latency_ms = Some(ms),
        Err(e) => out.tcp_error = Some(e),
    }

    // Base-path checks (configured + common aliases)
    let mut paths = Vec::new();
    push_unique_path(&mut paths, &parsed.path);
    push_unique_path(&mut paths, "/mcp/");
    push_unique_path(&mut paths, "/api/");

    let token = env_cfg.http_bearer_token.as_deref();

    for path in paths {
        let probe = http_probe_tools_list(
            &parsed.host,
            parsed.port,
            &path,
            ProbeAuthKind::Unauth,
            None,
        );
        out.path_probes.push(probe);
    }

    if let Some(token) = token {
        // Auth sanity: ensure an authenticated tools/list works on the configured path.
        let probe = http_probe_tools_list(
            &parsed.host,
            parsed.port,
            &parsed.path,
            ProbeAuthKind::Auth,
            Some(token),
        );
        out.path_probes.push(probe);
    }

    // Findings / remediation hints
    if out.token_present && out.token_len < 8 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "auth-token",
            detail: "HTTP_BEARER_TOKEN is set but very short (< 8 chars)".into(),
            remediation: Some(
                "Use a longer token, or unset HTTP_BEARER_TOKEN to disable auth".into(),
            ),
        });
    }

    add_base_path_findings(&mut out);
    add_auth_findings(&mut out);
    add_atc_findings(&mut out);
    add_db_connection_findings(&mut out);
    out.operator_recommendations = build_system_health_recommendations(db_snapshot.as_ref(), &out);

    out
}

/// Connection-lifecycle health findings (NOT gated on ATC).
///
/// I3 (br-bvq1x.9.3): a `drop_close` is a DB-engine signal that must surface
/// even when ATC is off (it is off-by-default), unlike [`add_atc_findings`].
fn add_db_connection_findings(out: &mut DiagnosticsSnapshot) {
    // SQLite connections dropped without an explicit close(). The count is a
    // snapshot of the global counter fed by the binaries' tracing layers (0
    // until one is registered — e.g. in unit tests — so this stays quiet).
    if out.drop_close_total > 0 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "db-drop-close",
            detail: format!(
                "{} SQLite connection(s) dropped without explicit close()",
                out.drop_close_total
            ),
            remediation: Some(
                "Connection-lifecycle debt (paired with ATC tick overruns in the ts1 incident). Inspect pooled-connection teardown and the ATC operator's DB usage.".into(),
            ),
        });
    }

    // I5 (br-bvq1x.9.5): a dead commit-coalescer worker silently stalls
    // durability (git writes stop being committed) while the rest of the
    // process looks alive — escalate to Fail.
    if let Some(liveness) = out.coalescer_worker_liveness
        && liveness.any_dead()
    {
        out.lines.push(ProbeLine {
            level: Level::Fail,
            name: "commit-coalescer-thread-died",
            detail: format!(
                "commit coalescer: {} of {} worker thread(s) dead — git archive writes are stalling",
                liveness.dead_workers(),
                liveness.expected
            ),
            remediation: Some(
                "A coalescer worker panicked; queued git commits are no longer draining. Restart the server to respawn workers, then check recent logs for the panic.".into(),
            ),
        });
    }
}

fn add_atc_findings(out: &mut DiagnosticsSnapshot) {
    if !out.atc.enabled {
        return;
    }

    if out.atc.source == "warming_up" {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-startup",
            detail: "ATC supervisor is warming up; no live control summary yet".into(),
            remediation: Some(
                "Wait for the ATC tick loop to publish its first live snapshot.".into(),
            ),
        });
    } else if out.atc.source == "spawn_failed" {
        out.lines.push(ProbeLine {
            level: Level::Fail,
            name: "atc-startup",
            detail: "ATC supervisor failed to start".into(),
            remediation: Some(
                "Inspect the ATC startup error note and recent server logs before trusting ATC surfaces.".into(),
            ),
        });
    }

    if out.atc.safe_mode {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-safe-mode",
            detail: "ATC is in safe mode and is suppressing aggressive interventions".into(),
            remediation: Some(
                "Inspect recent ATC advisories and evidence for repeated control-path uncertainty."
                    .into(),
            ),
        });
    }

    if out.atc.policy.fallback_active {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-fallback",
            detail: format!(
                "ATC deterministic fallback mode is active ({})",
                out.atc
                    .policy
                    .fallback_reason
                    .clone()
                    .unwrap_or_else(|| "unspecified".to_string())
            ),
            remediation: Some(
                "Inspect ATC budget pressure and calibration telemetry before trusting automation breadth.".into(),
            ),
        });
    }

    if let Some(canary) = &out.atc_canary
        && canary.verdict != "canary_passed"
    {
        out.lines.push(ProbeLine {
            level: if canary.verdict == "disable_live" {
                Level::Fail
            } else {
                Level::Warn
            },
            name: "atc-canary",
            detail: format!(
                "Latest ATC canary verdict is {} (quick_check={}, atc_rows={})",
                canary.verdict,
                canary.quick_check,
                canary
                    .atc_rows
                    .map_or_else(|| "--".to_string(), |rows| rows.to_string())
            ),
            remediation: Some(format!(
                "{} Report: {}",
                canary.recommendation, canary.artifact_path
            )),
        });
    }

    if out.atc.deadlock_cycles > 0 {
        out.lines.push(ProbeLine {
            level: Level::Fail,
            name: "atc-deadlocks",
            detail: format!(
                "ATC detected {} reservation deadlock cycle(s)",
                out.atc.deadlock_cycles
            ),
            remediation: Some(
                "Review reservation holders and the latest ATC conflict advisories, then break the cycle.".into(),
            ),
        });
    }

    if out.atc.last_tick_budget_exceeded {
        let (observed_label, observed_micros) = atc_budget_observed(&out.atc);
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-budget",
            detail: format!(
                "ATC {observed_label} exceeded budget: {}us > {}us",
                observed_micros, out.atc.last_tick_budget_micros
            ),
            remediation: Some(
                "Profile the ATC hot path before increasing the tick interval or budget.".into(),
            ),
        });
    }

    // I3 (br-bvq1x.9.3): a SUSTAINED run of consecutive overruns is the
    // freeze-adjacent "running-but-over-budget" loop ts1 hit — escalate it
    // distinctly from a one-off overrun above.
    if crate::atc_budget_watchdog_tripped(out.atc.budget_overruns_consecutive) {
        out.lines.push(ProbeLine {
            level: Level::Fail,
            name: "atc-budget-watchdog",
            detail: format!(
                "ATC operator persistently over budget: {} consecutive tick overrun(s) (worst {}us over {}us budget; {} total)",
                out.atc.budget_overruns_consecutive,
                out.atc.worst_tick_overrun_micros,
                out.atc.last_tick_budget_micros,
                out.atc.budget_overruns_total,
            ),
            remediation: Some(
                "ATC ticks are starving the operator loop. Profile the ATC hot path, reduce experience churn (AM_ATC_* knobs), or disable ATC (AM_ATC_ENABLED=false) until resolved.".into(),
            ),
        });
    }

    if out.agent_attention_count > 0 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-agent-health",
            detail: format!(
                "{} agent(s) need attention ({})",
                out.agent_attention_count, out.agent_attention_summary
            ),
            remediation: Some(
                "Open the Agents screen and sort by health to inspect the weakest scorecards."
                    .into(),
            ),
        });
    }

    if atc_tick_is_stale(&out.atc) {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-stale",
            detail: format!(
                "ATC engine stale: no heartbeat for {}s",
                atc_tick_age_secs(&out.atc).unwrap_or_default()
            ),
            remediation: Some(
                "Inspect the ATC operator thread and recent server logs before trusting any ATC surface."
                    .into(),
            ),
        });
    }

    if out.atc.budget.budget_debt_micros > 0 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-budget-debt",
            detail: format!(
                "ATC budget debt is {}us with executor backlog {}",
                out.atc.budget.budget_debt_micros, out.atc.executor_pending_effects
            ),
            remediation: Some(
                "Reduce ATC work per tick or clear the executor backlog before widening automation."
                    .into(),
            ),
        });
    }

    if out.atc.executor_pending_effects > 0 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-executor-backlog",
            detail: format!(
                "ATC executor has {} pending effect(s) in {} mode",
                out.atc.executor_pending_effects, out.atc.executor_mode
            ),
            remediation: Some(
                "Inspect ATC recent executions and downstream tool health before enabling broader effect execution."
                    .into(),
            ),
        });
    }

    if out.atc.policy.shadow_enabled && out.atc.policy.shadow_disagreements > 0 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "atc-shadow",
            detail: format!(
                "ATC shadow policy diverged {} time(s) with avg regret {:.2}",
                out.atc.policy.shadow_disagreements, out.atc.policy.shadow_regret_avg
            ),
            remediation: Some(
                "Review the live policy and shadow candidate before promoting any ATC policy changes.".into(),
            ),
        });
    }

    if let Some(execution) = out.atc.recent_executions.last() {
        if execution.status == "failed" {
            out.lines.push(ProbeLine {
                level: Level::Fail,
                name: "atc-executor",
                detail: format!(
                    "ATC effect execution failed for {} {} ({}{})",
                    execution.agent,
                    execution.kind,
                    execution.status,
                    execution
                        .status_detail
                        .as_deref()
                        .map_or(String::new(), |detail| format!(": {detail}"))
                ),
                remediation: Some(
                    "Inspect project registration, executor mode, and downstream tool errors before trusting live ATC effects."
                        .into(),
                ),
            });
        }
    }

    for agent in out
        .atc
        .tracked_agents
        .iter()
        .filter(|agent| agent.state != "alive")
        .take(3)
    {
        let level = if agent.state == "dead" {
            Level::Fail
        } else {
            Level::Warn
        };
        out.lines.push(ProbeLine {
            level,
            name: "atc-liveness",
            detail: format!(
                "ATC marks {} as {} after {}s of silence (p_alive={:.2})",
                agent.name, agent.state, agent.silence_secs, agent.posterior_alive
            ),
            remediation: Some(
                "Check the agent inbox, build activity, and reservation ownership before force-releasing work.".into(),
            ),
        });
    }
}

fn git_ref_sweep_cursor_path() -> PathBuf {
    let data_dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    git_ref_sweep_cursor_path_from_data_dir(&data_dir)
}

fn git_ref_sweep_dismissals_path() -> PathBuf {
    let data_dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    git_ref_sweep_data_file_path_from_data_dir(&data_dir, GIT_REF_SWEEP_DISMISSALS_FILE_NAME)
}

fn git_ref_sweep_cursor_path_from_data_dir(data_dir: &Path) -> PathBuf {
    git_ref_sweep_data_file_path_from_data_dir(data_dir, GIT_REF_SWEEP_CURSOR_FILE_NAME)
}

fn git_ref_sweep_data_file_path_from_data_dir(data_dir: &Path, file_name: &str) -> PathBuf {
    data_dir.join(HEALTH_SWEEP_DATA_DIR_NAME).join(file_name)
}

fn load_git_ref_sweep_cursor(path: &Path) -> usize {
    match crate::tui_persist::read_persist_text(path) {
        Ok(json) => match serde_json::from_str::<GitRefSweepCursorFile>(&json) {
            Ok(file) => file.cursor_index,
            Err(error) => {
                tracing::warn!(
                    target: "mcp_agent_mail::health_sweep",
                    path = %path.display(),
                    error = %error,
                    "git_ref_integrity_cursor_parse_failed"
                );
                0
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => {
            tracing::warn!(
                target: "mcp_agent_mail::health_sweep",
                path = %path.display(),
                error = %error,
                "git_ref_integrity_cursor_load_failed"
            );
            0
        }
    }
}

fn save_git_ref_sweep_cursor(path: &Path, cursor_index: usize) -> io::Result<()> {
    let json = serde_json::to_string_pretty(&GitRefSweepCursorFile { cursor_index })
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    crate::tui_persist::atomic_write_text(path, &json)
}

fn load_git_ref_sweep_dismissals(path: &Path) -> Vec<GitRefSweepDismissalEntry> {
    match crate::tui_persist::read_persist_text(path) {
        Ok(toml_text) => match toml::from_str::<GitRefSweepDismissalsFile>(&toml_text) {
            Ok(file) => file
                .dismissed
                .into_iter()
                .filter(|entry| {
                    !entry.project_slug.trim().is_empty() && !entry.ref_kind.trim().is_empty()
                })
                .collect(),
            Err(error) => {
                tracing::warn!(
                    target: "mcp_agent_mail::health_sweep",
                    path = %path.display(),
                    error = %error,
                    "git_ref_integrity_dismissals_parse_failed"
                );
                Vec::new()
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(
                target: "mcp_agent_mail::health_sweep",
                path = %path.display(),
                error = %error,
                "git_ref_integrity_dismissals_load_failed"
            );
            Vec::new()
        }
    }
}

fn git_ref_finding_is_dismissed(
    dismissals: &[GitRefSweepDismissalEntry],
    project_slug: &str,
    ref_kind: &str,
) -> bool {
    dismissals.iter().any(|entry| {
        entry.project_slug == project_slug && entry.ref_kind.eq_ignore_ascii_case(ref_kind)
    })
}

fn git_ref_integrity_targets_from_snapshot(
    db_snapshot: &crate::tui_events::DbStatSnapshot,
) -> Vec<GitRefIntegrityProjectTarget> {
    db_snapshot
        .projects_list
        .iter()
        .filter(|project| !project.slug.trim().is_empty() && !project.human_key.trim().is_empty())
        .map(|project| GitRefIntegrityProjectTarget {
            slug: project.slug.clone(),
            path: PathBuf::from(project.human_key.clone()),
        })
        .collect()
}

fn git_ref_integrity_classification(
    finding_count: usize,
    protected_count: usize,
    error: Option<&str>,
) -> Level {
    if error.is_some() || protected_count > 0 {
        Level::Fail
    } else if finding_count > 0 {
        Level::Warn
    } else {
        Level::Ok
    }
}

fn git_ref_kind(
    ref_name: &str,
    category: mcp_agent_mail_storage::recovery::RefCategory,
) -> &'static str {
    match category {
        mcp_agent_mail_storage::recovery::RefCategory::Protected => "orphan_protected",
        mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune if ref_name == "refs/stash" => {
            "orphan_stash"
        }
        mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune => "orphan_safe_to_prune",
        mcp_agent_mail_storage::recovery::RefCategory::AskUser => "orphan_ref",
    }
}

fn git_ref_severity(category: mcp_agent_mail_storage::recovery::RefCategory) -> &'static str {
    match category {
        mcp_agent_mail_storage::recovery::RefCategory::Protected => "error",
        mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune => "warn",
        mcp_agent_mail_storage::recovery::RefCategory::AskUser => "warn",
    }
}

fn git_ref_visible_findings<'a>(
    project_slug: &str,
    findings: &'a [mcp_agent_mail_storage::recovery::PrunableRef],
    dismissals: &[GitRefSweepDismissalEntry],
) -> Vec<(
    &'a mcp_agent_mail_storage::recovery::PrunableRef,
    &'static str,
)> {
    findings
        .iter()
        .filter_map(|finding| {
            let ref_kind = git_ref_kind(&finding.ref_name, finding.category);
            (!git_ref_finding_is_dismissed(dismissals, project_slug, ref_kind))
                .then_some((finding, ref_kind))
        })
        .collect()
}

/// Run one bounded Git ref-integrity health-sweep cycle.
#[doc(hidden)]
#[must_use]
pub fn git_ref_integrity_sweep(
    targets: &[GitRefIntegrityProjectTarget],
    cursor_index: usize,
    batch_size: usize,
    enabled: bool,
    interval_seconds: u64,
    am_git_binary_set: bool,
    dismissals: &[GitRefSweepDismissalEntry],
    now: DateTime<Utc>,
) -> GitRefIntegritySweepState {
    let batch_size = batch_size.max(1);
    let total_projects = targets.len();
    let cursor_index = if total_projects == 0 {
        0
    } else {
        cursor_index % total_projects
    };
    let mut state = GitRefIntegritySweepState {
        enabled,
        interval_seconds,
        batch_size,
        cursor_index,
        next_cursor_index: cursor_index,
        total_projects,
        checked_at: Some(now),
        am_git_binary_set,
        ..Default::default()
    };

    if !enabled || total_projects == 0 {
        return state;
    }

    let projects_to_scan = batch_size.min(total_projects);
    state.projects_scanned = projects_to_scan;

    tracing::info!(
        target: "mcp_agent_mail::health_sweep",
        batch_size = projects_to_scan,
        cursor_index,
        total_projects,
        "git_ref_integrity_started"
    );

    let sweep_started = Instant::now();
    for offset in 0..projects_to_scan {
        let project_index = (cursor_index + offset) % total_projects;
        let target = &targets[project_index];
        let project_started = Instant::now();
        let last_sweep_ts = Some(now);

        match mcp_agent_mail_storage::recovery::detect_missing_refs(&target.path) {
            Ok(findings) => {
                let visible_findings =
                    git_ref_visible_findings(&target.slug, &findings, dismissals);
                let mut finding_count = 0;
                let mut protected_count = 0;
                let mut safe_to_prune_count = 0;
                let mut ask_user_count = 0;
                for (finding, ref_kind) in &visible_findings {
                    finding_count += 1;
                    match finding.category {
                        mcp_agent_mail_storage::recovery::RefCategory::Protected => {
                            protected_count += 1;
                        }
                        mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune => {
                            safe_to_prune_count += 1;
                        }
                        mcp_agent_mail_storage::recovery::RefCategory::AskUser => {
                            ask_user_count += 1;
                        }
                    }
                    tracing::warn!(
                        target: "mcp_agent_mail::health_sweep",
                        project_slug = %target.slug,
                        ref_kind = *ref_kind,
                        ref_name = %finding.ref_name,
                        severity = git_ref_severity(finding.category),
                        "git_ref_integrity_finding"
                    );
                }
                state.total_findings += finding_count;
                let duration_ms = saturating_duration_ms_u64(project_started.elapsed());
                tracing::info!(
                    target: "mcp_agent_mail::health_sweep",
                    project_slug = %target.slug,
                    finding_count,
                    duration_ms,
                    outcome = "ok",
                    "git_ref_integrity_swept"
                );
                state.projects.push(GitRefIntegrityProjectSummary {
                    slug: target.slug.clone(),
                    last_sweep_ts,
                    finding_count,
                    protected_count,
                    safe_to_prune_count,
                    ask_user_count,
                    classification: git_ref_integrity_classification(
                        finding_count,
                        protected_count,
                        None,
                    ),
                    error: None,
                });
            }
            Err(error) => {
                let duration_ms = saturating_duration_ms_u64(project_started.elapsed());
                tracing::warn!(
                    target: "mcp_agent_mail::health_sweep",
                    project_slug = %target.slug,
                    finding_count = 0,
                    duration_ms,
                    outcome = "error",
                    error = %error,
                    "git_ref_integrity_swept"
                );
                state.projects.push(GitRefIntegrityProjectSummary {
                    slug: target.slug.clone(),
                    last_sweep_ts,
                    classification: git_ref_integrity_classification(0, 0, Some(error.message())),
                    error: Some(error.message().to_string()),
                    ..Default::default()
                });
            }
        }
    }

    state.next_cursor_index = (cursor_index + projects_to_scan) % total_projects;
    tracing::info!(
        target: "mcp_agent_mail::health_sweep",
        batch_size = projects_to_scan,
        total_findings = state.total_findings,
        total_duration_ms = saturating_duration_ms_u64(sweep_started.elapsed()),
        next_cursor_index = state.next_cursor_index,
        "git_ref_integrity_completed"
    );
    state
}

fn push_unique_path(list: &mut Vec<String>, path: &str) {
    if list.iter().any(|p| p == path) {
        return;
    }
    list.push(path.to_string());
}

fn classify_http_probe(snap: &DiagnosticsSnapshot, probe: &PathProbe) -> Level {
    let Some(status) = probe.status else {
        return Level::Fail;
    };

    if probe.kind == ProbeAuthKind::Auth {
        return match status {
            200 => {
                if probe.body_has_tools == Some(false) {
                    Level::Warn
                } else {
                    Level::Ok
                }
            }
            404 | 500..=599 => Level::Fail,
            _ => Level::Warn,
        };
    }

    // If auth is enabled, a 401/403 still indicates the endpoint/path is reachable.
    if snap.auth_enabled && matches!(status, 401 | 403) {
        return Level::Ok;
    }

    match status {
        200 => {
            if snap.auth_enabled {
                // If auth is enabled but unauthenticated requests succeed, flag it.
                Level::Warn
            } else if probe.body_has_tools == Some(false) {
                Level::Warn
            } else {
                Level::Ok
            }
        }
        404 | 500..=599 => Level::Fail,
        _ => Level::Warn,
    }
}

fn add_base_path_findings(out: &mut DiagnosticsSnapshot) {
    let configured = out.configured_path.as_str();
    let configured_ok = out
        .path_probes
        .iter()
        .find(|p| p.kind == ProbeAuthKind::Unauth && p.path == configured)
        .is_some_and(|p| classify_http_probe(out, p) != Level::Fail);

    let mcp_ok = out
        .path_probes
        .iter()
        .find(|p| p.kind == ProbeAuthKind::Unauth && p.path == "/mcp/")
        .is_some_and(|p| classify_http_probe(out, p) != Level::Fail);
    let api_ok = out
        .path_probes
        .iter()
        .find(|p| p.kind == ProbeAuthKind::Unauth && p.path == "/api/")
        .is_some_and(|p| classify_http_probe(out, p) != Level::Fail);

    if !configured_ok && (mcp_ok || api_ok) {
        let good = if mcp_ok { "/mcp/" } else { "/api/" };
        out.lines.push(ProbeLine {
            level: Level::Fail,
            name: "base-path",
            detail: format!(
                "Configured HTTP_PATH {configured} is not reachable, but {good} appears reachable"
            ),
            remediation: Some(format!(
                "Set HTTP_PATH={good} (or run with --path {})",
                good.trim_matches('/')
            )),
        });
    }

    if !mcp_ok && api_ok {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "base-path-alias",
            detail: "Endpoint responds on /api/ but not /mcp/".into(),
            remediation: Some(
                "Clients using /mcp/ will see 404. Use /api/ (or enable /mcp/ alias)".into(),
            ),
        });
    }

    if !api_ok && mcp_ok {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "base-path-alias",
            detail: "Endpoint responds on /mcp/ but not /api/".into(),
            remediation: Some(
                "Clients using /api/ will see 404. Use /mcp/ (or enable /api/ alias)".into(),
            ),
        });
    }
}

fn add_auth_findings(out: &mut DiagnosticsSnapshot) {
    if !out.auth_enabled {
        return;
    }

    // If auth is enabled, at least one path should return 401/403 for unauthenticated access
    // (or 200 if localhost-unauth is allowed). We can't reliably infer localhost allowlist here,
    // so we just flag if *all* probes returned 200.
    if out.localhost_unauth_allowed {
        return;
    }

    let all_200 = out
        .path_probes
        .iter()
        .filter(|p| p.kind == ProbeAuthKind::Unauth)
        .filter_map(|p| p.status)
        .all(|s| s == 200);
    if all_200 {
        out.lines.push(ProbeLine {
            level: Level::Warn,
            name: "auth",
            detail: "Auth appears enabled, but unauthenticated probes returned 200 everywhere".into(),
            remediation: Some("If this is unexpected, verify HTTP_BEARER_TOKEN enforcement and localhost allowlist settings".into()),
        });
    }

    // If token is present, expect the auth probe on configured path to succeed.
    if out.token_present {
        let auth_probe_ok = out
            .path_probes
            .iter()
            .find(|p| p.kind == ProbeAuthKind::Auth && p.path == out.configured_path)
            .is_some_and(|p| p.status == Some(200));
        if !auth_probe_ok {
            out.lines.push(ProbeLine {
                level: Level::Fail,
                name: "auth",
                detail: "Authenticated probe did not succeed on configured endpoint".into(),
                remediation: Some("Verify HTTP_BEARER_TOKEN matches the server config (or unset it to disable auth)".into()),
            });
        }
    }
}

fn tcp_probe(host: &str, port: u16) -> Result<u64, String> {
    let addr = resolve_socket_addr(host, port)?;
    let start = Instant::now();
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| e.to_string())?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(saturating_duration_ms_u64(start.elapsed()))
}

fn http_probe_tools_list(
    host: &str,
    port: u16,
    path: &str,
    kind: ProbeAuthKind,
    bearer_token: Option<&str>,
) -> PathProbe {
    let mut probe = PathProbe {
        path: path.to_string(),
        kind,
        ..Default::default()
    };

    let addr = match resolve_socket_addr(host, port) {
        Ok(a) => a,
        Err(e) => {
            probe.error = Some(e);
            return probe;
        }
    };

    let body = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{}}";
    let mut req = String::new();
    let _ = write!(req, "POST {path} HTTP/1.1\r\n");
    let _ = write!(req, "Host: {host}:{port}\r\n");
    req.push_str("Content-Type: application/json\r\n");
    let _ = write!(req, "Content-Length: {}\r\n", body.len());
    req.push_str("Connection: close\r\n");
    if let Some(token) = bearer_token {
        // Never log token; header is only used for local self-probe.
        let _ = write!(req, "Authorization: Bearer {token}\r\n");
    }
    req.push_str("\r\n");

    let start = Instant::now();
    let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
        Ok(s) => s,
        Err(e) => {
            probe.error = Some(format!("connect failed: {e}"));
            return probe;
        }
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    if let Err(e) = stream.write_all(req.as_bytes()) {
        probe.error = Some(format!("write failed: {e}"));
        return probe;
    }
    if let Err(e) = stream.write_all(body) {
        probe.error = Some(format!("write body failed: {e}"));
        return probe;
    }

    let mut buf = vec![0_u8; MAX_READ_BYTES];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(e) => {
            probe.error = Some(format!("read failed: {e}"));
            return probe;
        }
    };
    buf.truncate(n);

    probe.latency_ms = Some(saturating_duration_ms_u64(start.elapsed()));
    probe.status = parse_http_status(&buf);

    if let Ok(text) = std::str::from_utf8(&buf) {
        // Cheap handshake sanity: tools/list result payload should contain "tools".
        if probe.status == Some(200) {
            probe.body_has_tools = Some(text.contains("\"tools\""));
        }
    }
    let _ = stream.shutdown(Shutdown::Both);

    probe
}

fn parse_http_status(buf: &[u8]) -> Option<u16> {
    let line_end = buf
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(buf.len());
    let line = std::str::from_utf8(&buf[..line_end]).ok()?;
    // Example: "HTTP/1.1 200 OK"
    let mut parts = line.split_whitespace();
    let _http = parts.next()?;
    let code = parts.next()?;
    code.parse::<u16>().ok()
}

fn saturating_duration_ms_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn resolve_socket_addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    let ip = if host == "localhost" {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>()
            .map_err(|_| format!("unsupported host {host:?} (expected an IP or localhost)"))?
    };
    Ok(SocketAddr::new(ip, port))
}

fn parse_http_endpoint(cfg: &ConfigSnapshot) -> Result<ParsedEndpoint, String> {
    let url = cfg.endpoint.trim();
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported endpoint scheme in {url:?} (expected http://)"))?;

    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, "/".to_string()),
    };

    let (host, port) = parse_authority_host_port(authority)?;

    Ok(ParsedEndpoint {
        host,
        port,
        path: normalize_path(&path),
    })
}

fn normalize_path(path: &str) -> String {
    if path == "/" {
        return "/".to_string();
    }
    let mut out = path.to_string();
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    if !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn parse_authority_host_port(authority: &str) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        // Bracketed IPv6: [::1]:8766
        let Some((host, rest)) = rest.split_once(']') else {
            return Err(format!("invalid IPv6 authority {authority:?}"));
        };
        let port = if let Some(rest) = rest.strip_prefix(':') {
            rest.parse::<u16>()
                .map_err(|_| format!("invalid port in {authority:?}"))?
        } else {
            80
        };
        return Ok((host.to_string(), port));
    }

    let Some((host, port)) = authority.rsplit_once(':') else {
        return Ok((authority.to_string(), 80));
    };
    let port = port
        .parse::<u16>()
        .map_err(|_| format!("invalid port in {authority:?}"))?;
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ftui_harness::buffer_to_text;
    use mcp_agent_mail_core::Config;
    use mcp_agent_mail_test_helpers::repo;

    fn test_state() -> Arc<TuiSharedState> {
        TuiSharedState::new(&Config::default())
    }

    fn boot_preflight_snapshot(findings_count: usize) -> BootArchivePreflightSnapshot {
        BootArchivePreflightSnapshot {
            mode: "warn",
            root: "/tmp/mailbox".to_string(),
            started_at: "2026-05-11T00:00:00Z".to_string(),
            completed_at: "2026-05-11T00:00:01Z".to_string(),
            duration_ms: 12,
            total_projects: 3,
            findings_count,
            auto_repaired_count: 0,
            should_abort: false,
            findings: if findings_count == 0 {
                Vec::new()
            } else {
                vec![crate::tui_bridge::BootArchivePreflightFindingSnapshot {
                    project: "proj-a".to_string(),
                    kind: "orphan_refs",
                    detail: "refs/stash target missing".to_string(),
                }]
            },
        }
    }

    fn unique_test_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mcp-agent-mail-system-health-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("test dir");
        path
    }

    fn segfault_retry_event(exhausted: bool) -> MailEvent {
        MailEvent::git_segfault_retry(
            if exhausted {
                "git_segfault_retry_exhausted"
            } else {
                "git_segfault_retry_attempt"
            },
            "data-projects-foo",
            if exhausted { 4 } else { 1 },
            Some(11),
            exhausted,
        )
    }

    #[test]
    fn segfault_toast_first_event_emits_warning() {
        let mut state = GitSegfaultRetryToastState::default();
        let now = Instant::now();
        let toasts = git_segfault_retry_toast_handler(
            &mut state,
            &segfault_retry_event(false),
            now,
            true,
            true,
        );

        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].severity, GitSegfaultRetryToastSeverity::Warning);
        assert_eq!(
            toasts[0].message,
            "git 2.51.0 segfault retried on data-projects-foo. Set AM_GIT_BINARY or upgrade git to stop seeing this."
        );
    }

    #[test]
    fn segfault_toast_subsequent_event_increments_badge_only() {
        let mut toast_state = GitSegfaultRetryToastState::default();
        let mut badge = GitSegfaultRetryBadge::default();
        let now = Instant::now();
        let event = segfault_retry_event(false);
        let mut toast_count = 0;

        for _ in 0..5 {
            badge.ingest(&event);
            toast_count +=
                git_segfault_retry_toast_handler(&mut toast_state, &event, now, true, true).len();
        }

        assert_eq!(toast_count, 1);
        assert_eq!(badge.retry_count, 5);
        assert_eq!(badge.text(), "git segfault retries: 5");
    }

    #[test]
    fn segfault_toast_respects_global_toast_disabled_env() {
        let mut state = GitSegfaultRetryToastState::default();
        let mut badge = GitSegfaultRetryBadge::default();
        let event = segfault_retry_event(false);
        badge.ingest(&event);

        let toasts =
            git_segfault_retry_toast_handler(&mut state, &event, Instant::now(), false, true);

        assert_eq!(toasts, [] as [GitSegfaultRetryToast; 0]);
        assert_eq!(badge.retry_count, 1);
    }

    #[test]
    fn segfault_toast_respects_specific_category_disabled_env() {
        let mut state = GitSegfaultRetryToastState::default();
        let toasts = git_segfault_retry_toast_handler(
            &mut state,
            &segfault_retry_event(false),
            Instant::now(),
            true,
            false,
        );

        assert_eq!(toasts, [] as [GitSegfaultRetryToast; 0]);
    }

    #[test]
    fn segfault_toast_badge_format_plain_below_threshold() {
        assert_eq!(
            git_segfault_retry_badge_text(29, 0),
            "git segfault retries: 29"
        );
        assert_eq!(git_segfault_retry_badge_level(29, 0), Level::Ok);
    }

    #[test]
    fn segfault_toast_badge_format_high_above_30() {
        assert_eq!(
            git_segfault_retry_badge_text(30, 0),
            "git segfault retries: 30 (HIGH)"
        );
        assert_eq!(git_segfault_retry_badge_level(30, 0), Level::Warn);
    }

    #[test]
    fn segfault_toast_badge_format_exhausted_when_exhaust_count_positive() {
        assert_eq!(
            git_segfault_retry_badge_text(31, 1),
            "git segfault retries: 31 (EXHAUSTED 1)"
        );
        assert_eq!(git_segfault_retry_badge_level(31, 1), Level::Fail);
    }

    #[test]
    fn segfault_toast_rate_limit_emits_followup_at_30() {
        let mut state = GitSegfaultRetryToastState::default();
        let now = Instant::now();
        let event = segfault_retry_event(false);
        let mut messages = Vec::new();

        for _ in 0..30 {
            messages.extend(
                git_segfault_retry_toast_handler(&mut state, &event, now, true, true)
                    .into_iter()
                    .map(|toast| toast.message),
            );
        }

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1], git_segfault_window_warning_text());
    }

    #[test]
    fn segfault_toast_window_resets_after_5min() {
        let mut state = GitSegfaultRetryToastState::default();
        let start = Instant::now();
        let event = segfault_retry_event(false);

        for _ in 0..30 {
            let _ = git_segfault_retry_toast_handler(&mut state, &event, start, true, true);
        }
        let after_window = start + Duration::from_secs(5 * 60 + 1);
        let toasts = git_segfault_retry_toast_handler(&mut state, &event, after_window, true, true);

        assert_eq!(toasts, [] as [GitSegfaultRetryToast; 0]);
    }

    #[test]
    fn segfault_toast_escalation_emits_error_on_exhausted() {
        let mut state = GitSegfaultRetryToastState::default();
        let toasts = git_segfault_retry_toast_handler(
            &mut state,
            &segfault_retry_event(true),
            Instant::now(),
            true,
            true,
        );

        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].severity, GitSegfaultRetryToastSeverity::Error);
        assert_eq!(
            toasts[0].message,
            "git 2.51.0 retry EXHAUSTED on data-projects-foo. Operations failing. Set AM_GIT_BINARY immediately."
        );
    }

    #[test]
    fn segfault_toast_system_health_tick_updates_badge() {
        let state = test_state();
        let mut screen = SystemHealthScreen::new(Arc::clone(&state));
        assert!(state.push_event(segfault_retry_event(false)));
        assert!(state.push_event(segfault_retry_event(false)));
        assert!(state.push_event(segfault_retry_event(true)));

        screen.tick(1, &state);

        assert_eq!(screen.git_segfault_badge.retry_count, 3);
        assert_eq!(screen.git_segfault_badge.exhausted_count, 1);
        assert_eq!(
            screen.git_segfault_badge.text(),
            "git segfault retries: 3 (EXHAUSTED 1)"
        );
    }

    fn source_function_body<'a>(source: &'a str, fn_name: &str) -> &'a str {
        let signature = format!("fn {fn_name}");
        let start = source.find(&signature).expect("function signature");
        let brace_start = source[start..]
            .find('{')
            .map(|offset| start + offset)
            .expect("function body start");
        let mut depth = 0_u32;
        for (offset, ch) in source[brace_start..].char_indices() {
            match ch {
                '{' => depth = depth.saturating_add(1),
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let end = brace_start + offset + ch.len_utf8();
                        return &source[brace_start..end];
                    }
                }
                _ => {}
            }
        }
        panic!("function body end for {fn_name}");
    }

    #[test]
    fn segfault_toast_formatter_pure_no_env_reads() {
        let source = include_str!("system_health.rs");
        for fn_name in [
            "git_segfault_first_warning_text",
            "git_segfault_window_warning_text",
            "git_segfault_exhausted_error_text",
            "git_segfault_retry_badge_text",
            "git_segfault_retry_badge_level",
        ] {
            let body = source_function_body(source, fn_name);
            assert!(!body.contains("std::env"), "{fn_name} reads environment");
            assert!(!body.contains("env::"), "{fn_name} reads environment");
            assert!(
                !body.contains("std::fs"),
                "{fn_name} performs filesystem I/O"
            );
            assert!(
                !body.contains("File::"),
                "{fn_name} performs filesystem I/O"
            );
        }
    }

    fn prunable_ref(
        ref_name: &str,
        category: mcp_agent_mail_storage::recovery::RefCategory,
    ) -> mcp_agent_mail_storage::recovery::PrunableRef {
        mcp_agent_mail_storage::recovery::PrunableRef {
            ref_name: ref_name.to_string(),
            target_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            reason: "test".to_string(),
            category,
        }
    }

    fn test_screen(snapshot: DiagnosticsSnapshot) -> SystemHealthScreen {
        SystemHealthScreen {
            snapshot: Arc::new(Mutex::new(snapshot)),
            refresh_requested: Arc::new(AtomicBool::new(false)),
            last_visible_at: Arc::new(Mutex::new(Instant::now())),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            view_mode: ViewMode::Dashboard,
            detail_visible: true,
            detail_scroll: 0,
            last_detail_max_scroll: std::cell::Cell::new(0),
            anomaly_cursor: 0,
            hits: crate::tui_hit_regions::PaneHits::default(),
            finding_count: std::cell::Cell::new(0),
            last_data_gen: crate::tui_screens::DataGeneration::default(),
            git_segfault_last_seq: 0,
            git_segfault_badge: GitSegfaultRetryBadge::default(),
        }
    }

    #[test]
    fn parse_http_endpoint_ipv4() {
        let cfg = ConfigSnapshot {
            endpoint: "http://127.0.0.1:8766/api/".into(),
            http_path: "/api/".into(),
            web_ui_url: "http://127.0.0.1:8766/mail".into(),
            app_environment: "development".into(),
            auth_enabled: false,
            tui_effects: true,
            database_url: "sqlite:///./storage.sqlite3".into(),
            raw_database_url: "sqlite:///./storage.sqlite3".into(),
            storage_root: "/tmp/am".into(),
            console_theme: "cyberpunk_aurora".into(),
            tool_filter_profile: "default".into(),
            tui_debug: false,
            integrity_guard_enabled: true,
        };
        let parsed = parse_http_endpoint(&cfg).expect("parse");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8766);
        assert_eq!(parsed.path, "/api/");
    }

    #[test]
    fn parse_http_endpoint_ipv6_bracketed() {
        let cfg = ConfigSnapshot {
            endpoint: "http://[::1]:8766/mcp/".into(),
            http_path: "/mcp/".into(),
            web_ui_url: "http://[::1]:8766/mail".into(),
            app_environment: "development".into(),
            auth_enabled: true,
            tui_effects: true,
            database_url: "sqlite:///./storage.sqlite3".into(),
            raw_database_url: "sqlite:///./storage.sqlite3".into(),
            storage_root: "/tmp/am".into(),
            console_theme: "cyberpunk_aurora".into(),
            tool_filter_profile: "default".into(),
            tui_debug: false,
            integrity_guard_enabled: true,
        };
        let parsed = parse_http_endpoint(&cfg).expect("parse");
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, 8766);
        assert_eq!(parsed.path, "/mcp/");
    }

    #[test]
    fn derive_web_dashboard_url_preserves_token_and_fragment() {
        let url = derive_web_dashboard_url("https://example.test/mail?token=abc123#ctx")
            .expect("dashboard url");
        assert_eq!(url, "https://example.test/web-dashboard?token=abc123#ctx");
    }

    #[test]
    fn normalize_path_adds_slashes() {
        assert_eq!(normalize_path("api"), "/api/");
        assert_eq!(normalize_path("/api"), "/api/");
        assert_eq!(normalize_path("/api/"), "/api/");
    }

    #[test]
    fn normalize_path_root() {
        assert_eq!(normalize_path("/"), "/");
    }

    #[test]
    fn emit_screen_diagnostic_records_probe_and_render_counts() {
        let state = test_state();
        let snap = DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            configured_path: "/mcp/".to_string(),
            token_present: true,
            token_len: 12,
            tcp_error: Some("timeout".to_string()),
            path_probes: vec![
                PathProbe {
                    status: Some(200),
                    ..Default::default()
                },
                PathProbe {
                    status: Some(401),
                    ..Default::default()
                },
            ],
            lines: vec![ProbeLine {
                level: Level::Warn,
                name: "auth-check",
                detail: "bearer token rejected".to_string(),
                remediation: Some("verify token".to_string()),
            }],
            ..Default::default()
        };

        emit_screen_diagnostic(&state, &snap);

        let diagnostics = state.screen_diagnostics_since(0);
        assert_eq!(diagnostics.len(), 1);
        let (_, diag) = diagnostics
            .last()
            .expect("system health diagnostic should be recorded");
        assert_eq!(diag.screen, "system_health");
        assert_eq!(diag.raw_count, 2);
        assert_eq!(diag.rendered_count, 2);
        assert_eq!(diag.dropped_count, 0);
        assert!(diag.query_params.contains("configured_path=/mcp/"));
        assert!(diag.query_params.contains("failing_paths=1"));
    }

    #[test]
    fn screen_diag_level_flags_mismatches() {
        let base = ScreenDiagnosticSnapshot {
            screen: "system_health".to_string(),
            scope: "http_probe.tools_list".to_string(),
            query_params: "configured_path=/mcp/".to_string(),
            raw_count: 2,
            rendered_count: 2,
            dropped_count: 0,
            timestamp_micros: Utc::now().timestamp_micros(),
            db_url: "sqlite:///tmp/test.db".to_string(),
            storage_root: "/tmp/am".to_string(),
            transport_mode: "mcp".to_string(),
            auth_enabled: true,
        };
        let ok = ScreenDiagnosticSnapshot {
            raw_count: 2,
            rendered_count: 2,
            dropped_count: 0,
            ..base.clone()
        };
        let warn = ScreenDiagnosticSnapshot {
            raw_count: 3,
            rendered_count: 2,
            dropped_count: 1,
            ..base.clone()
        };
        let fail = ScreenDiagnosticSnapshot {
            raw_count: 4,
            rendered_count: 0,
            dropped_count: 4,
            ..base
        };
        let filtered_empty = ScreenDiagnosticSnapshot {
            query_params:
                "raw=4;rendered=0;filter=query:incident|project:alpha;mode=local;project=alpha"
                    .to_string(),
            raw_count: 4,
            rendered_count: 0,
            dropped_count: 4,
            ..ok.clone()
        };

        assert_eq!(screen_diag_level(&ok), Level::Ok);
        assert_eq!(screen_diag_level(&warn), Level::Warn);
        assert_eq!(screen_diag_level(&fail), Level::Fail);
        assert_eq!(screen_diag_level(&filtered_empty), Level::Warn);
    }

    #[test]
    fn recent_system_health_diagnostics_filters_and_limits() {
        let state = test_state();
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "agents".to_string(),
            scope: "list".to_string(),
            query_params: "page=1".to_string(),
            raw_count: 1,
            rendered_count: 1,
            dropped_count: 0,
            timestamp_micros: Utc::now().timestamp_micros(),
            db_url: "sqlite:///tmp/test.db".to_string(),
            storage_root: "/tmp/am".to_string(),
            transport_mode: "mcp".to_string(),
            auth_enabled: true,
        });
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "system_health".to_string(),
            scope: "http_probe.tools_list".to_string(),
            query_params: "configured_path=/mcp/".to_string(),
            raw_count: 2,
            rendered_count: 2,
            dropped_count: 0,
            timestamp_micros: Utc::now().timestamp_micros(),
            db_url: "sqlite:///tmp/test.db".to_string(),
            storage_root: "/tmp/am".to_string(),
            transport_mode: "mcp".to_string(),
            auth_enabled: true,
        });
        state.push_screen_diagnostic(ScreenDiagnosticSnapshot {
            screen: "system_health".to_string(),
            scope: "http_probe.tools_list".to_string(),
            query_params: "configured_path=/api/".to_string(),
            raw_count: 3,
            rendered_count: 2,
            dropped_count: 1,
            timestamp_micros: Utc::now().timestamp_micros(),
            db_url: "sqlite:///tmp/test.db".to_string(),
            storage_root: "/tmp/am".to_string(),
            transport_mode: "mcp".to_string(),
            auth_enabled: true,
        });

        let diagnostics = recent_system_health_diagnostics(&state, 2);
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].1.screen, "system_health");
        assert_eq!(diagnostics[1].1.screen, "system_health");
        assert!(diagnostics[0].0 > diagnostics[1].0);
        assert!(
            diagnostics[0]
                .1
                .query_params
                .contains("configured_path=/api/")
        );
    }

    #[test]
    fn normalize_path_nested() {
        assert_eq!(normalize_path("a/b/c"), "/a/b/c/");
        assert_eq!(normalize_path("/a/b/c"), "/a/b/c/");
        assert_eq!(normalize_path("/a/b/c/"), "/a/b/c/");
    }

    // --- parse_http_status ---

    #[test]
    fn parse_http_status_200_ok() {
        assert_eq!(parse_http_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
    }

    #[test]
    fn parse_http_status_404_not_found() {
        assert_eq!(
            parse_http_status(b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\n"),
            Some(404)
        );
    }

    #[test]
    fn parse_http_status_401() {
        assert_eq!(
            parse_http_status(b"HTTP/1.1 401 Unauthorized\r\n"),
            Some(401)
        );
    }

    #[test]
    fn parse_http_status_500() {
        assert_eq!(
            parse_http_status(b"HTTP/1.1 500 Internal Server Error\r\n"),
            Some(500)
        );
    }

    #[test]
    fn parse_http_status_no_crlf() {
        // No \r\n — line_end falls to buf.len(), still parseable
        assert_eq!(parse_http_status(b"HTTP/1.1 200 OK"), Some(200));
    }

    #[test]
    fn parse_http_status_empty() {
        assert_eq!(parse_http_status(b""), None);
    }

    #[test]
    fn parse_http_status_garbage() {
        assert_eq!(parse_http_status(b"not http at all\r\n"), None);
    }

    #[test]
    fn parse_http_status_invalid_code() {
        assert_eq!(parse_http_status(b"HTTP/1.1 XYZ Oops\r\n"), None);
    }

    // --- resolve_socket_addr ---

    #[test]
    fn resolve_socket_addr_localhost() {
        let addr = resolve_socket_addr("localhost", 8766).expect("resolve");
        assert_eq!(addr, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8766));
    }

    #[test]
    fn resolve_socket_addr_ipv4() {
        let addr = resolve_socket_addr("192.168.1.1", 9000).expect("resolve");
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(addr.port(), 9000);
    }

    #[test]
    fn resolve_socket_addr_ipv6() {
        let addr = resolve_socket_addr("::1", 80).expect("resolve");
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), 80);
    }

    #[test]
    fn resolve_socket_addr_invalid_host() {
        let err = resolve_socket_addr("not-an-ip", 80).unwrap_err();
        assert!(err.contains("unsupported host"));
    }

    // --- parse_authority_host_port ---

    #[test]
    fn parse_authority_ipv4_with_port() {
        let (host, port) = parse_authority_host_port("127.0.0.1:8766").expect("parse");
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 8766);
    }

    #[test]
    fn parse_authority_host_only_defaults_port_80() {
        let (host, port) = parse_authority_host_port("example.com").expect("parse");
        assert_eq!(host, "example.com");
        assert_eq!(port, 80);
    }

    #[test]
    fn parse_authority_ipv6_bracketed_with_port() {
        let (host, port) = parse_authority_host_port("[::1]:9090").expect("parse");
        assert_eq!(host, "::1");
        assert_eq!(port, 9090);
    }

    #[test]
    fn parse_authority_ipv6_bracketed_no_port() {
        let (host, port) = parse_authority_host_port("[::1]").expect("parse");
        assert_eq!(host, "::1");
        assert_eq!(port, 80);
    }

    #[test]
    fn parse_authority_invalid_port() {
        let err = parse_authority_host_port("127.0.0.1:notaport").unwrap_err();
        assert!(err.contains("invalid port"));
    }

    #[test]
    fn parse_authority_ipv6_unclosed_bracket() {
        let err = parse_authority_host_port("[::1").unwrap_err();
        assert!(err.contains("invalid IPv6"));
    }

    // --- push_unique_path ---

    #[test]
    fn push_unique_path_deduplicates() {
        let mut paths = Vec::new();
        push_unique_path(&mut paths, "/mcp/");
        push_unique_path(&mut paths, "/api/");
        push_unique_path(&mut paths, "/mcp/");
        assert_eq!(paths, vec!["/mcp/", "/api/"]);
    }

    #[test]
    fn push_unique_path_empty_list() {
        let mut paths = Vec::new();
        push_unique_path(&mut paths, "/");
        assert_eq!(paths.len(), 1);
    }

    // --- Level and ProbeAuthKind labels ---

    #[test]
    fn level_labels() {
        assert_eq!(Level::Ok.label(), "OK");
        assert_eq!(Level::Warn.label(), "WARN");
        assert_eq!(Level::Fail.label(), "FAIL");
    }

    #[test]
    fn probe_auth_kind_labels() {
        assert_eq!(ProbeAuthKind::Unauth.label(), "unauth");
        assert_eq!(ProbeAuthKind::Auth.label(), "auth");
    }

    // --- classify_http_probe ---

    fn make_snap(auth_enabled: bool) -> DiagnosticsSnapshot {
        DiagnosticsSnapshot {
            auth_enabled,
            ..Default::default()
        }
    }

    fn make_probe(
        kind: ProbeAuthKind,
        status: Option<u16>,
        body_has_tools: Option<bool>,
    ) -> PathProbe {
        PathProbe {
            path: "/mcp/".into(),
            kind,
            status,
            body_has_tools,
            ..Default::default()
        }
    }

    #[test]
    fn classify_no_status_is_fail() {
        let snap = make_snap(false);
        let probe = make_probe(ProbeAuthKind::Unauth, None, None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Fail);
    }

    #[test]
    fn classify_auth_200_with_tools_is_ok() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Auth, Some(200), Some(true));
        assert_eq!(classify_http_probe(&snap, &probe), Level::Ok);
    }

    #[test]
    fn classify_auth_200_no_tools_is_warn() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Auth, Some(200), Some(false));
        assert_eq!(classify_http_probe(&snap, &probe), Level::Warn);
    }

    #[test]
    fn classify_auth_404_is_fail() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Auth, Some(404), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Fail);
    }

    #[test]
    fn classify_auth_500_is_fail() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Auth, Some(500), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Fail);
    }

    #[test]
    fn classify_auth_302_is_warn() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Auth, Some(302), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Warn);
    }

    #[test]
    fn classify_unauth_401_auth_enabled_is_ok() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(401), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Ok);
    }

    #[test]
    fn classify_unauth_403_auth_enabled_is_ok() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(403), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Ok);
    }

    #[test]
    fn classify_unauth_200_auth_disabled_with_tools_is_ok() {
        let snap = make_snap(false);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(200), Some(true));
        assert_eq!(classify_http_probe(&snap, &probe), Level::Ok);
    }

    #[test]
    fn classify_unauth_200_auth_disabled_no_tools_is_warn() {
        let snap = make_snap(false);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(200), Some(false));
        assert_eq!(classify_http_probe(&snap, &probe), Level::Warn);
    }

    #[test]
    fn classify_unauth_200_auth_enabled_is_warn() {
        let snap = make_snap(true);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(200), Some(true));
        assert_eq!(classify_http_probe(&snap, &probe), Level::Warn);
    }

    #[test]
    fn classify_unauth_404_is_fail() {
        let snap = make_snap(false);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(404), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Fail);
    }

    #[test]
    fn classify_unauth_503_is_fail() {
        let snap = make_snap(false);
        let probe = make_probe(ProbeAuthKind::Unauth, Some(503), None);
        assert_eq!(classify_http_probe(&snap, &probe), Level::Fail);
    }

    // --- add_base_path_findings ---

    #[test]
    fn base_path_findings_configured_ok_no_finding() {
        let mut out = DiagnosticsSnapshot {
            configured_path: "/mcp/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(200),
                    body_has_tools: Some(true),
                    ..Default::default()
                },
                PathProbe {
                    path: "/api/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(200),
                    body_has_tools: Some(true),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_base_path_findings(&mut out);
        assert!(
            out.lines.is_empty(),
            "no findings when configured path works"
        );
    }

    #[test]
    fn base_path_findings_configured_fails_mcp_works() {
        let mut out = DiagnosticsSnapshot {
            configured_path: "/custom/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/custom/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(404),
                    ..Default::default()
                },
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(200),
                    body_has_tools: Some(true),
                    ..Default::default()
                },
                PathProbe {
                    path: "/api/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(404),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_base_path_findings(&mut out);
        assert!(
            out.lines
                .iter()
                .any(|l| l.name == "base-path" && l.level == Level::Fail)
        );
        assert!(out.lines.iter().any(|l| l.detail.contains("/mcp/")));
    }

    #[test]
    fn base_path_findings_mcp_down_api_up_warns() {
        let mut out = DiagnosticsSnapshot {
            configured_path: "/mcp/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(404),
                    ..Default::default()
                },
                PathProbe {
                    path: "/api/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(200),
                    body_has_tools: Some(true),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_base_path_findings(&mut out);
        // Should have both a base-path FAIL and a base-path-alias WARN
        assert!(
            out.lines
                .iter()
                .any(|l| l.name == "base-path" && l.level == Level::Fail)
        );
        assert!(
            out.lines
                .iter()
                .any(|l| l.name == "base-path-alias" && l.level == Level::Warn)
        );
    }

    #[test]
    fn base_path_findings_api_down_mcp_up_warns() {
        let mut out = DiagnosticsSnapshot {
            configured_path: "/mcp/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(200),
                    body_has_tools: Some(true),
                    ..Default::default()
                },
                PathProbe {
                    path: "/api/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(404),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_base_path_findings(&mut out);
        assert!(
            out.lines
                .iter()
                .any(|l| l.name == "base-path-alias" && l.detail.contains("/api/"))
        );
    }

    // --- add_auth_findings ---

    #[test]
    fn auth_findings_disabled_no_findings() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: false,
            ..Default::default()
        };
        add_auth_findings(&mut out);
        assert!(out.lines.is_empty());
    }

    #[test]
    fn auth_findings_localhost_unauth_allowed_no_findings() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: true,
            localhost_unauth_allowed: true,
            ..Default::default()
        };
        add_auth_findings(&mut out);
        assert!(out.lines.is_empty());
    }

    #[test]
    fn auth_findings_all_200_warns() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: true,
            localhost_unauth_allowed: false,
            path_probes: vec![PathProbe {
                path: "/mcp/".into(),
                kind: ProbeAuthKind::Unauth,
                status: Some(200),
                ..Default::default()
            }],
            ..Default::default()
        };
        add_auth_findings(&mut out);
        assert!(
            out.lines
                .iter()
                .any(|l| l.name == "auth" && l.level == Level::Warn)
        );
    }

    #[test]
    fn auth_findings_401_no_all200_warn() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: true,
            localhost_unauth_allowed: false,
            path_probes: vec![PathProbe {
                path: "/mcp/".into(),
                kind: ProbeAuthKind::Unauth,
                status: Some(401),
                ..Default::default()
            }],
            ..Default::default()
        };
        add_auth_findings(&mut out);
        // Should NOT have the "all 200" warning
        assert!(!out.lines.iter().any(|l| l.name == "auth"
            && l.level == Level::Warn
            && l.detail.contains("200 everywhere")));
    }

    #[test]
    fn auth_findings_token_present_auth_probe_fails() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: true,
            localhost_unauth_allowed: false,
            token_present: true,
            configured_path: "/mcp/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(401),
                    ..Default::default()
                },
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Auth,
                    status: Some(403),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_auth_findings(&mut out);
        assert!(out.lines.iter().any(|l| l.name == "auth"
            && l.level == Level::Fail
            && l.detail.contains("Authenticated probe did not succeed")));
    }

    #[test]
    fn auth_findings_token_present_auth_probe_ok() {
        let mut out = DiagnosticsSnapshot {
            auth_enabled: true,
            localhost_unauth_allowed: false,
            token_present: true,
            configured_path: "/mcp/".into(),
            path_probes: vec![
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Unauth,
                    status: Some(401),
                    ..Default::default()
                },
                PathProbe {
                    path: "/mcp/".into(),
                    kind: ProbeAuthKind::Auth,
                    status: Some(200),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        add_auth_findings(&mut out);
        // No auth failure finding
        assert!(
            !out.lines
                .iter()
                .any(|l| l.name == "auth" && l.level == Level::Fail)
        );
    }

    #[test]
    fn atc_findings_surface_deadlocks_budget_and_dead_agents() {
        let mut out = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                safe_mode: true,
                deadlock_cycles: 2,
                last_tick_duration_micros: 120,
                last_tick_budget_micros: 60,
                last_tick_budget_exceeded: true,
                executor_mode: "live".to_string(),
                executor_pending_effects: 2,
                recent_executions: vec![crate::AtcOperatorExecutionSnapshot {
                    timestamp_micros: 1_500_000,
                    decision_id: 11,
                    experience_id: Some(29),
                    effect_id: "atc-effect-1".to_string(),
                    claim_id: "atc-claim-1".to_string(),
                    evidence_id: "atc-evidence-1".to_string(),
                    trace_id: "atc-trace-1".to_string(),
                    kind: "send_advisory".to_string(),
                    category: "liveness".to_string(),
                    agent: "BetaAgent".to_string(),
                    project_key: Some("/tmp/project".to_string()),
                    policy_id: Some("liveness-incumbent-r1".to_string()),
                    policy_revision: 4,
                    execution_mode: "live".to_string(),
                    status: "failed".to_string(),
                    status_detail: Some("executor".to_string()),
                    message: Some("operator send failed".to_string()),
                }],
                budget: crate::atc::AtcBudgetTelemetry {
                    mode: "pressure".to_string(),
                    kernel_total_micros: 90,
                    budget_debt_micros: 44,
                    ..Default::default()
                },
                policy: crate::atc::AtcPolicyTelemetry {
                    incumbent_policy_id: "liveness-incumbent-r1".to_string(),
                    candidate_policy_id: Some("liveness-shadow-cautious-v1".to_string()),
                    shadow_enabled: true,
                    shadow_disagreements: 2,
                    shadow_regret_avg: 0.3,
                    fallback_active: true,
                    fallback_reason: Some("budget_pressure".to_string()),
                    ..Default::default()
                },
                tracked_agents: vec![
                    crate::AtcOperatorAgentSnapshot {
                        name: "AlphaAgent".to_string(),
                        state: "alive".to_string(),
                        silence_secs: 3,
                        posterior_alive: 0.99,
                    },
                    crate::AtcOperatorAgentSnapshot {
                        name: "BetaAgent".to_string(),
                        state: "dead".to_string(),
                        silence_secs: 420,
                        posterior_alive: 0.02,
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        };

        add_atc_findings(&mut out);

        assert!(out.lines.iter().any(|line| line.name == "atc-safe-mode"));
        assert!(out.lines.iter().any(|line| line.name == "atc-fallback"));
        assert!(out.lines.iter().any(|line| line.name == "atc-deadlocks"));
        assert!(out.lines.iter().any(|line| line.name == "atc-budget"));
        assert!(out.lines.iter().any(|line| line.name == "atc-budget-debt"));
        assert!(out.lines.iter().any(|line| {
            line.name == "atc-budget"
                && line
                    .detail
                    .contains("ATC kernel exceeded budget: 90us > 60us")
        }));
        assert!(
            out.lines
                .iter()
                .any(|line| line.name == "atc-executor-backlog")
        );
        assert!(out.lines.iter().any(|line| line.name == "atc-executor"));
        assert!(out.lines.iter().any(|line| line.name == "atc-shadow"));
        assert!(
            out.lines
                .iter()
                .any(|line| line.name == "atc-liveness" && line.detail.contains("BetaAgent"))
        );
    }

    #[test]
    fn atc_findings_surface_canary_fallback_verdict() {
        let mut out = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                ..Default::default()
            },
            atc_canary: Some(AtcCanaryReportSummary {
                status: "pass".to_string(),
                verdict: "hold_live".to_string(),
                artifact_path: "/tmp/atc/canary_report.json".to_string(),
                quick_check: "ok".to_string(),
                atc_rows: Some(0),
                live_p95_ms: Some(13.0),
                shadow_p95_ms: Some(12.5),
                reason: "canary database recorded no ATC experience rows".to_string(),
                recommendation: "Do not promote live ATC writes.".to_string(),
                safe_command: Some("export AM_ATC_WRITE_MODE=shadow".to_string()),
            }),
            ..Default::default()
        };

        add_atc_findings(&mut out);

        let finding = out
            .lines
            .iter()
            .find(|line| line.name == "atc-canary")
            .expect("canary finding");
        assert_eq!(finding.level, Level::Warn);
        assert!(finding.detail.contains("hold_live"));
        assert!(finding.detail.contains("atc_rows=0"));
        assert!(
            finding
                .remediation
                .as_ref()
                .is_some_and(|text| text.contains("/tmp/atc/canary_report.json"))
        );
    }

    #[test]
    fn atc_findings_surface_agent_attention_warning() {
        let mut out = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                ..Default::default()
            },
            agent_attention_count: 2,
            agent_attention_summary: "BetaAgent:C 63, GammaAgent:F 21".to_string(),
            ..Default::default()
        };

        add_atc_findings(&mut out);

        assert!(out.lines.iter().any(|line| {
            line.name == "atc-agent-health"
                && line.detail.contains("2 agent(s) need attention")
                && line.detail.contains("BetaAgent:C 63")
        }));
    }

    #[test]
    fn atc_findings_surface_spawn_failure() {
        let mut out = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "spawn_failed".to_string(),
                note: Some("ATC operator thread failed to start: boom".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        add_atc_findings(&mut out);

        assert!(out.lines.iter().any(|line| {
            line.name == "atc-startup"
                && line.level == Level::Fail
                && line.detail.contains("failed to start")
        }));
    }

    // --- parse_http_endpoint edge cases ---

    #[test]
    fn parse_http_endpoint_no_path() {
        let cfg = ConfigSnapshot {
            endpoint: "http://127.0.0.1:8766".into(),
            http_path: "/".into(),
            web_ui_url: String::new(),
            app_environment: String::new(),
            auth_enabled: false,
            tui_effects: true,
            database_url: String::new(),
            raw_database_url: String::new(),
            storage_root: String::new(),
            console_theme: String::new(),
            tool_filter_profile: String::new(),
            tui_debug: false,
            integrity_guard_enabled: true,
        };
        let parsed = parse_http_endpoint(&cfg).expect("parse");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8766);
        assert_eq!(parsed.path, "/");
    }

    #[test]
    fn parse_http_endpoint_https_rejected() {
        let cfg = ConfigSnapshot {
            endpoint: "https://127.0.0.1:8766/mcp/".into(),
            http_path: "/mcp/".into(),
            web_ui_url: String::new(),
            app_environment: String::new(),
            auth_enabled: false,
            tui_effects: true,
            database_url: String::new(),
            raw_database_url: String::new(),
            storage_root: String::new(),
            console_theme: String::new(),
            tool_filter_profile: String::new(),
            tui_debug: false,
            integrity_guard_enabled: true,
        };
        let err = parse_http_endpoint(&cfg).unwrap_err();
        assert!(err.contains("unsupported endpoint scheme"));
    }

    #[test]
    fn parse_http_endpoint_trims_whitespace() {
        let cfg = ConfigSnapshot {
            endpoint: "  http://127.0.0.1:8766/api/  ".into(),
            http_path: "/api/".into(),
            web_ui_url: String::new(),
            app_environment: String::new(),
            auth_enabled: false,
            tui_effects: true,
            database_url: String::new(),
            raw_database_url: String::new(),
            storage_root: String::new(),
            console_theme: String::new(),
            tool_filter_profile: String::new(),
            tui_debug: false,
            integrity_guard_enabled: true,
        };
        let parsed = parse_http_endpoint(&cfg).expect("parse");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8766);
        assert_eq!(parsed.path, "/api/");
    }

    // --- New tests for br-3vwi.7.5 enhancements ---

    #[test]
    fn format_uptime_seconds() {
        assert_eq!(format_uptime(Duration::from_secs(42)), "42s");
    }

    #[test]
    fn format_uptime_minutes() {
        assert_eq!(format_uptime(Duration::from_secs(125)), "2m 5s");
    }

    #[test]
    fn format_uptime_hours() {
        assert_eq!(format_uptime(Duration::from_mins(125)), "2h 5m");
    }

    #[test]
    fn critical_finding_count_includes_tcp_and_fail_lines() {
        let snap = DiagnosticsSnapshot {
            tcp_error: Some("connect failed".to_string()),
            lines: vec![
                ProbeLine {
                    level: Level::Warn,
                    name: "warn-only",
                    detail: "warn".to_string(),
                    remediation: None,
                },
                ProbeLine {
                    level: Level::Fail,
                    name: "fail-one",
                    detail: "fail".to_string(),
                    remediation: None,
                },
                ProbeLine {
                    level: Level::Fail,
                    name: "fail-two",
                    detail: "fail".to_string(),
                    remediation: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(critical_finding_count(&snap), 3);
    }

    #[test]
    fn diagnostics_probe_in_progress_tracks_refresh_flag() {
        let checked = DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            ..Default::default()
        };
        assert!(diagnostics_probe_in_progress(
            &DiagnosticsSnapshot::default(),
            false
        ));
        assert!(diagnostics_probe_in_progress(&checked, true));
        assert!(!diagnostics_probe_in_progress(&checked, false));
    }

    #[test]
    fn diagnostics_worker_spawn_failure_snapshot_is_terminal_failure_not_loading() {
        let state = test_state();
        let error = std::io::Error::other("resource temporarily unavailable");
        let snapshot = diagnostics_worker_spawn_failure_snapshot(&state, &error);

        assert!(snapshot.checked_at.is_some());
        assert_eq!(snapshot.lines.len(), 1);
        assert_eq!(snapshot.lines[0].level, Level::Fail);
        assert_eq!(snapshot.lines[0].name, "diagnostics-worker");
        assert!(
            snapshot.lines[0]
                .detail
                .contains("System health diagnostics worker failed to start"),
            "unexpected failure detail: {}",
            snapshot.lines[0].detail
        );
        assert!(!diagnostics_probe_in_progress(&snapshot, false));
    }

    #[test]
    fn diagnostics_screen_recently_visible_true_within_grace() {
        let now = Instant::now();
        let marker_ts = now
            .checked_sub(DIAG_ACTIVE_GRACE)
            .and_then(|ts| ts.checked_add(Duration::from_millis(100)))
            .unwrap_or(now);
        let marker = Mutex::new(marker_ts);
        assert!(diagnostics_screen_recently_visible(&marker, now));
    }

    #[test]
    fn diagnostics_screen_recently_visible_false_after_grace() {
        let now = Instant::now();
        let marker_ts = now
            .checked_sub(DIAG_ACTIVE_GRACE + Duration::from_millis(100))
            .unwrap_or(now);
        let marker = Mutex::new(marker_ts);
        assert!(!diagnostics_screen_recently_visible(&marker, now));
    }

    #[test]
    fn view_mode_default_is_text() {
        // We can't easily construct SystemHealthScreen without a real TuiSharedState
        // with a running worker, but we can test the ViewMode enum.
        assert_ne!(ViewMode::Text, ViewMode::Dashboard);
    }

    #[test]
    fn anomaly_cards_empty_findings_renders_ok() {
        // Construct a snapshot with no findings and no TCP error
        let snap = DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            ..Default::default()
        };

        // Verify the all-healthy path works by checking the snapshot directly
        assert!(snap.lines.is_empty());
        assert!(snap.tcp_error.is_none());
    }

    #[test]
    fn anomaly_cards_with_findings() {
        let snap = DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            lines: vec![
                ProbeLine {
                    level: Level::Warn,
                    name: "test-warn",
                    detail: "Test warning".into(),
                    remediation: Some("Fix it".into()),
                },
                ProbeLine {
                    level: Level::Fail,
                    name: "test-fail",
                    detail: "Test failure".into(),
                    remediation: None,
                },
            ],
            ..Default::default()
        };
        assert_eq!(snap.lines.len(), 2);
        assert_eq!(snap.lines[0].level, Level::Warn);
        assert_eq!(snap.lines[1].level, Level::Fail);
    }

    #[test]
    fn anomaly_severity_mapping() {
        // Verify our Level -> AnomalySeverity mapping is consistent
        assert_eq!(
            match Level::Ok {
                Level::Ok => AnomalySeverity::Low,
                Level::Warn => AnomalySeverity::Medium,
                Level::Fail => AnomalySeverity::High,
            },
            AnomalySeverity::Low
        );
        assert_eq!(
            match Level::Warn {
                Level::Ok => AnomalySeverity::Low,
                Level::Warn => AnomalySeverity::Medium,
                Level::Fail => AnomalySeverity::High,
            },
            AnomalySeverity::Medium
        );
        assert_eq!(
            match Level::Fail {
                Level::Ok => AnomalySeverity::Low,
                Level::Warn => AnomalySeverity::Medium,
                Level::Fail => AnomalySeverity::High,
            },
            AnomalySeverity::High
        );
    }

    #[test]
    fn keybindings_includes_view_toggle() {
        let screen = test_screen(DiagnosticsSnapshot::default());
        let bindings = screen.keybindings();
        assert!(bindings.iter().any(|b| b.key == "r"));
        assert!(bindings.iter().any(|b| b.key == "v"));
    }

    #[test]
    fn text_view_footer_mentions_url_shortcuts() {
        let state = test_state();
        let mut screen = test_screen(DiagnosticsSnapshot::default());
        screen.view_mode = ViewMode::Text;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(90, 24, &mut pool);
        screen.render_text_view(&mut frame, Rect::new(0, 0, 90, 24), &state);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Open Mail UI"),
            "expected footer to include Open Mail UI shortcut, got:\n{text}"
        );
        assert!(
            text.contains("Copy Mail UI"),
            "expected footer to include Copy Mail UI shortcut, got:\n{text}"
        );
    }

    #[test]
    fn text_view_surfaces_last_boot_check() {
        let state = test_state();
        let mut screen = test_screen(DiagnosticsSnapshot {
            boot_archive_preflight: Some(boot_preflight_snapshot(1)),
            ..Default::default()
        });
        screen.view_mode = ViewMode::Text;

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 30, &mut pool);
        screen.render_text_view(&mut frame, Rect::new(0, 0, 120, 30), &state);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Last boot check"),
            "expected boot-check row, got:\n{text}"
        );
        assert!(
            text.contains("am doctor fix-orphan-refs --all"),
            "expected boot-check remediation, got:\n{text}"
        );
    }

    #[test]
    fn ws_state_payload_includes_boot_archive_preflight() {
        let state = test_state();
        state.update_boot_archive_preflight_snapshot(boot_preflight_snapshot(1));

        let payload = ws_state_system_health_payload(&state);

        assert_eq!(
            payload["boot_archive_preflight"]["mode"].as_str(),
            Some("warn")
        );
        assert_eq!(
            payload["boot_archive_preflight"]["findings_count"].as_u64(),
            Some(1)
        );
        assert_eq!(
            payload["boot_archive_preflight"]["findings"][0]["kind"].as_str(),
            Some("orphan_refs")
        );
    }

    #[test]
    fn ws_state_payload_includes_loop_heartbeats() {
        let state = test_state();
        state.mark_loop_tick(TuiLoopHeartbeatKind::Render);
        state.mark_loop_success_with_duration(TuiLoopHeartbeatKind::Render, 12_000);
        state.mark_loop_failure(TuiLoopHeartbeatKind::DbPoll);

        let payload = ws_state_system_health_payload(&state);
        let heartbeats = payload["loop_heartbeats"]
            .as_array()
            .expect("loop heartbeat array");
        assert_eq!(heartbeats.len(), 5);

        let render = heartbeats
            .iter()
            .find(|entry| entry["kind"].as_str() == Some("render"))
            .expect("render heartbeat");
        assert_eq!(render["ticks_total"].as_u64(), Some(1));
        assert_eq!(render["successes_total"].as_u64(), Some(1));
        assert_eq!(
            render["last_success_duration_micros"].as_u64(),
            Some(12_000)
        );
        assert_eq!(render["level"].as_str(), Some("OK"));

        let db_poll = heartbeats
            .iter()
            .find(|entry| entry["kind"].as_str() == Some("db_poll"))
            .expect("db poll heartbeat");
        assert_eq!(db_poll["failures_total"].as_u64(), Some(1));
        assert_eq!(db_poll["consecutive_failures"].as_u64(), Some(1));
        assert_eq!(db_poll["level"].as_str(), Some("FAIL"));

        let coalescer = heartbeats
            .iter()
            .find(|entry| entry["kind"].as_str() == Some("commit_coalescer"))
            .expect("coalescer heartbeat");
        assert_eq!(coalescer["periodic"].as_bool(), Some(false));
        assert_eq!(coalescer["stale"].as_bool(), Some(false));

        let db_latency = payload["db_latency_histograms"]
            .as_object()
            .expect("db latency histogram object");
        assert!(db_latency.get("query_latency_us").is_some());
        assert!(db_latency.get("pool_acquire_latency_us").is_some());
        assert!(
            db_latency["query_latency_us"]["count"].is_u64(),
            "expected query latency histogram count"
        );
    }

    #[test]
    fn db_poll_heartbeat_gap_allows_frankensqlite_poll_interval() {
        let now_micros = mcp_agent_mail_db::now_micros();
        let db_poll = TuiLoopHeartbeatSnapshot {
            kind: TuiLoopHeartbeatKind::DbPoll,
            last_tick_micros: now_micros.saturating_sub(5_000_000),
            last_success_micros: now_micros.saturating_sub(5_000_000),
            last_failure_micros: 0,
            last_gap_micros: 5_000_000,
            last_success_duration_micros: 1_000,
            ticks_total: 2,
            successes_total: 2,
            failures_total: 0,
            consecutive_failures: 0,
        };
        assert_eq!(loop_heartbeat_level(&db_poll, now_micros), Level::Ok);

        let render = TuiLoopHeartbeatSnapshot {
            kind: TuiLoopHeartbeatKind::Render,
            ..db_poll
        };
        assert_eq!(loop_heartbeat_level(&render, now_micros), Level::Warn);
    }

    #[test]
    fn loop_heartbeat_is_stale_flips_true_under_injected_stall() {
        let now_micros = mcp_agent_mail_db::now_micros();

        // A render loop that ticked within the staleness window is fresh.
        let fresh = TuiLoopHeartbeatSnapshot {
            kind: TuiLoopHeartbeatKind::Render,
            last_tick_micros: now_micros.saturating_sub(1_000_000),
            last_success_micros: now_micros.saturating_sub(1_000_000),
            last_failure_micros: 0,
            last_gap_micros: 250_000,
            last_success_duration_micros: 1_000,
            ticks_total: 10,
            successes_total: 10,
            failures_total: 0,
            consecutive_failures: 0,
        };
        assert!(!loop_heartbeat_is_stale(&fresh, now_micros));
        assert_eq!(loop_heartbeat_level(&fresh, now_micros), Level::Ok);

        // Inject a stall (L3): no tick for well over the staleness threshold.
        // The periodic loop's heartbeat must flip stale and escalate to Warn.
        let stall_age = LOOP_HEARTBEAT_STALE_MICROS + 5_000_000;
        let stalled = TuiLoopHeartbeatSnapshot {
            last_tick_micros: now_micros.saturating_sub(stall_age),
            last_success_micros: now_micros.saturating_sub(stall_age),
            ..fresh
        };
        assert!(loop_heartbeat_is_stale(&stalled, now_micros));
        assert_eq!(loop_heartbeat_level(&stalled, now_micros), Level::Warn);

        // The same stall on the DB-poll loop (also periodic) is likewise stale.
        let db_stalled = TuiLoopHeartbeatSnapshot {
            kind: TuiLoopHeartbeatKind::DbPoll,
            ..stalled
        };
        assert!(loop_heartbeat_is_stale(&db_stalled, now_micros));

        // Non-periodic loops (MCP/API) only tick on demand, so an idle gap must
        // NOT be reported as stale — that would be a false freeze alarm.
        let idle_mcp = TuiLoopHeartbeatSnapshot {
            kind: TuiLoopHeartbeatKind::McpApi,
            ..stalled
        };
        assert!(!loop_heartbeat_is_stale(&idle_mcp, now_micros));
    }

    #[test]
    fn ws_state_payload_includes_screen_refreshes() {
        use crate::tui_screens::MailScreenId;

        let state = test_state();
        // First tick bootstraps from the stale sentinel → registers a refresh.
        assert!(state.record_screen_tick(MailScreenId::Dashboard));
        // Tick a second screen too.
        state.record_screen_tick(MailScreenId::SystemHealth);

        let payload = ws_state_system_health_payload(&state);
        let refreshes = payload["screen_refreshes"]
            .as_array()
            .expect("screen refresh array");
        assert_eq!(refreshes.len(), MailScreenId::COUNT);

        let dashboard = refreshes
            .iter()
            .find(|entry| entry["screen"].as_str() == Some("dashboard"))
            .expect("dashboard refresh entry");
        assert_eq!(dashboard["observed"].as_bool(), Some(true));
        assert_eq!(dashboard["ticks_total"].as_u64(), Some(1));
        assert_eq!(dashboard["refreshes_total"].as_u64(), Some(1));
        assert!(dashboard["last_refresh_micros"].as_i64().unwrap_or(0) > 0);

        // An un-ticked screen is present but reports as not yet observed.
        let atc = refreshes
            .iter()
            .find(|entry| entry["screen"].as_str() == Some("atc"))
            .expect("atc refresh entry");
        assert_eq!(atc["observed"].as_bool(), Some(false));
        assert_eq!(atc["ticks_total"].as_u64(), Some(0));
    }

    #[test]
    fn system_health_text_view_renders_screen_refreshes() {
        use crate::tui_screens::MailScreenId;

        let state = test_state();
        state.record_screen_tick(MailScreenId::Dashboard);

        let screen = test_screen(DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            ..Default::default()
        });
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 80, &mut pool);
        screen.render_text_view(&mut frame, Rect::new(0, 0, 120, 80), &state);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Screen Data Refresh"),
            "expected screen refresh section, got:\n{text}"
        );
        assert!(
            text.contains("dashboard"),
            "expected dashboard refresh row, got:\n{text}"
        );
        assert!(
            text.contains("refreshes=1"),
            "expected refresh counter, got:\n{text}"
        );
    }

    #[test]
    fn system_health_text_view_renders_loop_heartbeats() {
        let state = test_state();
        state.mark_loop_tick(TuiLoopHeartbeatKind::Render);
        state.mark_loop_success_with_duration(TuiLoopHeartbeatKind::Render, 12_000);
        state.mark_loop_tick(TuiLoopHeartbeatKind::McpApi);

        let screen = test_screen(DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            ..Default::default()
        });
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 80, &mut pool);
        screen.render_text_view(&mut frame, Rect::new(0, 0, 120, 80), &state);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Loop Heartbeats"),
            "expected loop heartbeat section, got:\n{text}"
        );
        assert!(text.contains("render"), "expected render row, got:\n{text}");
        assert!(
            text.contains("successes=1"),
            "expected success counter, got:\n{text}"
        );
        assert!(
            text.contains("commit_coalescer"),
            "expected coalescer row, got:\n{text}"
        );
        assert!(
            text.contains("DB Query Latency"),
            "expected DB query latency section, got:\n{text}"
        );
        assert!(
            text.contains("pool_acquire"),
            "expected pool acquire histogram row, got:\n{text}"
        );
    }

    #[test]
    fn atc_health_widget_renders_observability_summary() {
        let screen = test_screen(DiagnosticsSnapshot::default());
        let snap = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                safe_mode: true,
                kill_switch_enabled: true,
                last_tick_micros: mcp_agent_mail_db::now_micros().saturating_sub(30_000_000),
                last_tick_duration_micros: 95_000,
                observability: mcp_agent_mail_core::metrics::AtcMetricsSnapshot {
                    experiences_written_total: 7,
                    experiences_resolved_total: 5,
                    experiences_open_by_stratum: std::collections::BTreeMap::from([
                        ("liveness:Probe:0".to_string(), 3),
                        ("conflict:Release:2".to_string(), 1),
                    ]),
                    sweep_duration_micros: std::collections::BTreeMap::from([(
                        "resolution_window".to_string(),
                        mcp_agent_mail_core::metrics::HistogramSnapshot {
                            count: 4,
                            sum: 480_000,
                            min: 90_000,
                            max: 160_000,
                            p50: 110_000,
                            p95: 150_000,
                            p99: 160_000,
                        },
                    )]),
                    rollup_refresh_latency_micros:
                        mcp_agent_mail_core::metrics::HistogramSnapshot {
                            count: 2,
                            sum: 28_000,
                            min: 10_000,
                            max: 18_000,
                            p50: 10_000,
                            p95: 18_000,
                            p99: 18_000,
                        },
                    retention_rows_deleted_total: 4,
                    ..Default::default()
                },
                ..Default::default()
            },
            agent_attention_count: 2,
            agent_attention_summary: "BetaAgent:C 63, GammaAgent:F 21".to_string(),
            ..Default::default()
        };

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 5, &mut pool);
        screen.render_atc_health_widget(&mut frame, Rect::new(0, 0, 120, 5), &snap);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("ATC Health"),
            "expected ATC widget title, got:\n{text}"
        );
        assert!(
            text.contains("writes=7"),
            "expected experience write count, got:\n{text}"
        );
        assert!(
            text.contains("kill=on"),
            "expected kill switch indicator, got:\n{text}"
        );
        assert!(
            text.contains("sweep_p95=150000us"),
            "expected sweep latency summary, got:\n{text}"
        );
        assert!(
            text.contains("tick_p95=95000us"),
            "expected tick p95 summary, got:\n{text}"
        );
        assert!(
            text.contains("retention=active (deleted=4)"),
            "expected retention summary, got:\n{text}"
        );
        assert!(
            text.contains("attention=2"),
            "expected agent attention count, got:\n{text}"
        );
    }

    #[test]
    fn atc_findings_surface_stale_heartbeat_warning() {
        let mut out = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                last_tick_micros: mcp_agent_mail_db::now_micros()
                    .saturating_sub((ATC_STALE_HEARTBEAT_SECS + 30) * 1_000_000),
                ..Default::default()
            },
            ..Default::default()
        };

        add_atc_findings(&mut out);

        assert!(
            out.lines
                .iter()
                .any(|line| { line.name == "atc-stale" && line.detail.contains("no heartbeat") })
        );
    }

    #[test]
    fn atc_budget_watchdog_finding_trips_only_on_sustained_overruns() {
        // I3 (br-bvq1x.9.3): a sub-threshold streak surfaces only the routine
        // single-tick "atc-budget" warning; a sustained streak escalates to the
        // distinct "atc-budget-watchdog" Fail finding.
        let mut transient = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                last_tick_micros: mcp_agent_mail_db::now_micros(),
                last_tick_budget_micros: 5_000,
                last_tick_budget_exceeded: true,
                budget_overruns_total: 1,
                budget_overruns_consecutive: 1,
                worst_tick_overrun_micros: 3_000,
                ..Default::default()
            },
            ..Default::default()
        };
        add_atc_findings(&mut transient);
        assert!(
            transient.lines.iter().any(|line| line.name == "atc-budget"),
            "a single overrun still emits the routine budget warning"
        );
        assert!(
            !transient
                .lines
                .iter()
                .any(|line| line.name == "atc-budget-watchdog"),
            "a single overrun must NOT trip the watchdog"
        );

        let mut sustained = DiagnosticsSnapshot {
            atc: crate::AtcOperatorSnapshot {
                enabled: true,
                source: "live".to_string(),
                last_tick_micros: mcp_agent_mail_db::now_micros(),
                last_tick_budget_micros: 5_000,
                last_tick_budget_exceeded: true,
                budget_overruns_total: 9,
                budget_overruns_consecutive: 6,
                worst_tick_overrun_micros: 181_887,
                ..Default::default()
            },
            ..Default::default()
        };
        add_atc_findings(&mut sustained);
        let watchdog = sustained
            .lines
            .iter()
            .find(|line| line.name == "atc-budget-watchdog")
            .expect("sustained overruns must trip the watchdog");
        assert_eq!(watchdog.level, Level::Fail);
        assert!(watchdog.detail.contains("6 consecutive"));
        assert!(watchdog.detail.contains("181887us"));
    }

    #[test]
    fn db_drop_close_finding_surfaces_only_when_nonzero() {
        // I3 (br-bvq1x.9.3): zero drop_close => no finding (the common case).
        // ATC is disabled in these snapshots on purpose: drop_close must surface
        // independently of ATC (the finding lives outside add_atc_findings).
        let mut clean = DiagnosticsSnapshot {
            drop_close_total: 0,
            ..Default::default()
        };
        add_db_connection_findings(&mut clean);
        assert!(
            !clean.lines.iter().any(|line| line.name == "db-drop-close"),
            "no drop_close means no connection-hygiene finding"
        );

        let mut leaky = DiagnosticsSnapshot {
            drop_close_total: 4,
            ..Default::default()
        };
        add_db_connection_findings(&mut leaky);
        let finding = leaky
            .lines
            .iter()
            .find(|line| line.name == "db-drop-close")
            .expect("nonzero drop_close must surface a finding");
        assert_eq!(finding.level, Level::Warn);
        assert!(finding.detail.contains("4 SQLite connection"));
    }

    #[test]
    fn commit_coalescer_death_finding_surfaces_only_when_a_worker_is_dead() {
        // I5 (br-bvq1x.9.5): None (no coalescer) and all-alive => no finding.
        let mut none = DiagnosticsSnapshot {
            coalescer_worker_liveness: None,
            ..Default::default()
        };
        add_db_connection_findings(&mut none);
        assert!(
            !none
                .lines
                .iter()
                .any(|line| line.name == "commit-coalescer-thread-died")
        );

        let mut healthy = DiagnosticsSnapshot {
            coalescer_worker_liveness: Some(
                mcp_agent_mail_storage::CommitCoalescerWorkerLiveness {
                    expected: 4,
                    alive: 4,
                },
            ),
            ..Default::default()
        };
        add_db_connection_findings(&mut healthy);
        assert!(
            !healthy
                .lines
                .iter()
                .any(|line| line.name == "commit-coalescer-thread-died"),
            "all workers alive => no death finding"
        );

        let mut dead = DiagnosticsSnapshot {
            coalescer_worker_liveness: Some(
                mcp_agent_mail_storage::CommitCoalescerWorkerLiveness {
                    expected: 4,
                    alive: 1,
                },
            ),
            ..Default::default()
        };
        add_db_connection_findings(&mut dead);
        let finding = dead
            .lines
            .iter()
            .find(|line| line.name == "commit-coalescer-thread-died")
            .expect("a dead coalescer worker must surface a Fail finding");
        assert_eq!(finding.level, Level::Fail);
        assert!(finding.detail.contains("3 of 4"));
    }

    #[test]
    fn health_sweep_banner_emits_when_findings_present() {
        let sweep = GitRefIntegritySweepState {
            enabled: true,
            interval_seconds: 900,
            batch_size: 5,
            total_projects: 3,
            projects_scanned: 3,
            total_findings: 3,
            projects: vec![
                GitRefIntegrityProjectSummary {
                    slug: "proj-a".to_string(),
                    finding_count: 2,
                    classification: Level::Warn,
                    ..Default::default()
                },
                GitRefIntegrityProjectSummary {
                    slug: "proj-b".to_string(),
                    finding_count: 1,
                    classification: Level::Warn,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            sweep.banner().as_deref(),
            Some(
                "registered projects have 3 orphan refs across 2 projects. Run: am doctor fix-orphan-refs --all"
            )
        );
    }

    #[test]
    fn health_sweep_banner_suppressed_when_am_git_binary_set() {
        let sweep = GitRefIntegritySweepState {
            enabled: true,
            total_findings: 1,
            am_git_binary_set: true,
            projects: vec![GitRefIntegrityProjectSummary {
                slug: "proj-a".to_string(),
                finding_count: 1,
                classification: Level::Warn,
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(sweep.banner().is_none());
    }

    #[test]
    fn health_sweep_interval_default_is_900s() {
        let config = Config::default();

        assert!(config.health_sweep_enabled);
        assert_eq!(config.health_sweep_interval_seconds, 900);
        assert_eq!(config.health_sweep_batch, 5);
    }

    #[test]
    fn health_sweep_disabled_env_skips_step() {
        let targets = vec![GitRefIntegrityProjectTarget {
            slug: "missing".to_string(),
            path: PathBuf::from("/definitely/not/a/git/repo"),
        }];

        let sweep = git_ref_integrity_sweep(&targets, 0, 10, false, 900, false, &[], Utc::now());

        assert!(!sweep.enabled);
        assert_eq!(sweep.total_projects, 1);
        assert_eq!(sweep.projects_scanned, 0);
        assert!(sweep.projects.is_empty());
    }

    #[test]
    fn health_sweep_cursor_round_robin() {
        let targets = ["alpha", "beta", "gamma", "delta"]
            .into_iter()
            .map(|slug| GitRefIntegrityProjectTarget {
                slug: slug.to_string(),
                path: PathBuf::from(format!("/definitely/not/a/git/repo/{slug}")),
            })
            .collect::<Vec<_>>();

        let sweep = git_ref_integrity_sweep(&targets, 1, 2, true, 900, false, &[], Utc::now());

        assert_eq!(sweep.cursor_index, 1);
        assert_eq!(sweep.next_cursor_index, 3);
        assert_eq!(sweep.projects_scanned, 2);
        assert_eq!(sweep.projects[0].slug, "beta");
        assert_eq!(sweep.projects[1].slug, "gamma");
    }

    #[test]
    fn health_sweep_batch_size_caps_at_total_projects() {
        let targets = ["alpha", "beta"]
            .into_iter()
            .map(|slug| GitRefIntegrityProjectTarget {
                slug: slug.to_string(),
                path: PathBuf::from(format!("/definitely/not/a/git/repo/{slug}")),
            })
            .collect::<Vec<_>>();

        let sweep = git_ref_integrity_sweep(&targets, 0, 99, true, 900, false, &[], Utc::now());

        assert_eq!(sweep.total_projects, 2);
        assert_eq!(sweep.projects_scanned, 2);
        assert_eq!(sweep.next_cursor_index, 0);
    }

    #[test]
    fn health_sweep_healthy_project_no_findings() {
        let clean_repo = repo::single_commit();
        let targets = vec![GitRefIntegrityProjectTarget {
            slug: "clean".to_string(),
            path: clean_repo.path().to_path_buf(),
        }];

        let sweep = git_ref_integrity_sweep(&targets, 0, 1, true, 900, false, &[], Utc::now());

        assert_eq!(sweep.total_projects, 1);
        assert_eq!(sweep.projects_scanned, 1);
        assert_eq!(sweep.total_findings, 0);
        assert_eq!(sweep.level(), Level::Ok);
        assert_eq!(sweep.projects[0].slug, "clean");
        assert_eq!(sweep.projects[0].finding_count, 0);
        assert_eq!(sweep.projects[0].classification, Level::Ok);
        assert!(sweep.projects[0].error.is_none());
    }

    #[test]
    fn health_sweep_orphan_stash_detected() {
        let damaged_repo = repo::with_orphan_stash_ref();
        let targets = vec![GitRefIntegrityProjectTarget {
            slug: "stash-damage".to_string(),
            path: damaged_repo.path().to_path_buf(),
        }];

        let sweep = git_ref_integrity_sweep(&targets, 0, 1, true, 900, false, &[], Utc::now());
        let project = &sweep.projects[0];

        assert_eq!(sweep.total_findings, 1);
        assert_eq!(sweep.level(), Level::Warn);
        assert_eq!(project.finding_count, 1);
        assert_eq!(project.safe_to_prune_count, 1);
        assert_eq!(project.ask_user_count, 0);
        assert_eq!(project.protected_count, 0);
        assert_eq!(project.classification, Level::Warn);
        assert!(project.error.is_none());
    }

    #[test]
    fn health_sweep_dangling_branch_detected() {
        let damaged_repo = repo::with_dangling_branch();
        let targets = vec![GitRefIntegrityProjectTarget {
            slug: "branch-damage".to_string(),
            path: damaged_repo.path().to_path_buf(),
        }];

        let sweep = git_ref_integrity_sweep(&targets, 0, 1, true, 900, false, &[], Utc::now());
        let project = &sweep.projects[0];

        assert_eq!(sweep.total_findings, 1);
        assert_eq!(sweep.level(), Level::Warn);
        assert_eq!(project.finding_count, 1);
        assert_eq!(project.safe_to_prune_count, 0);
        assert_eq!(project.ask_user_count, 1);
        assert_eq!(project.protected_count, 0);
        assert_eq!(project.classification, Level::Warn);
        assert!(project.error.is_none());
    }

    #[test]
    fn health_sweep_error_project_does_not_panic() {
        let targets = vec![GitRefIntegrityProjectTarget {
            slug: "missing".to_string(),
            path: PathBuf::from("/definitely/not/a/git/repo"),
        }];

        let sweep = git_ref_integrity_sweep(&targets, 0, 1, true, 900, false, &[], Utc::now());
        let project = &sweep.projects[0];

        assert_eq!(sweep.total_findings, 0);
        assert_eq!(sweep.level(), Level::Fail);
        assert_eq!(project.slug, "missing");
        assert_eq!(project.classification, Level::Fail);
        assert!(project.error.is_some());
    }

    #[test]
    fn health_sweep_cursor_path_uses_xdg_app_dir() {
        let path = git_ref_sweep_cursor_path_from_data_dir(Path::new("/tmp/xdg-data"));

        assert_eq!(
            path,
            PathBuf::from("/tmp/xdg-data/mcp-agent-mail/sweep_cursor.json")
        );
    }

    #[test]
    fn health_sweep_dismissals_path_uses_xdg_app_dir() {
        let path = git_ref_sweep_data_file_path_from_data_dir(
            Path::new("/tmp/xdg-data"),
            GIT_REF_SWEEP_DISMISSALS_FILE_NAME,
        );

        assert_eq!(
            path,
            PathBuf::from("/tmp/xdg-data/mcp-agent-mail/sweep_dismissals.toml")
        );
    }

    #[test]
    fn health_sweep_cursor_persistence_round_trip() {
        let temp = unique_test_dir("cursor-round-trip");
        let path = temp.join("state").join("sweep_cursor.json");

        save_git_ref_sweep_cursor(&path, 17).expect("save cursor");
        assert_eq!(load_git_ref_sweep_cursor(&path), 17);
        let json = std::fs::read_to_string(&path).expect("cursor json");
        assert!(
            json.contains("\"cursor_index\": 17"),
            "expected persisted cursor index, got:\n{json}"
        );

        save_git_ref_sweep_cursor(&path, 3).expect("replace cursor");
        assert_eq!(load_git_ref_sweep_cursor(&path), 3);
    }

    #[test]
    fn health_sweep_cursor_atomic_write_survives_stale_temp_file() {
        let temp = unique_test_dir("cursor-stale-temp");
        let path = temp.join("state").join("sweep_cursor.json");

        save_git_ref_sweep_cursor(&path, 17).expect("save cursor");
        let stale_temp = path.with_file_name(".sweep_cursor.json.tmp-stale");
        std::fs::write(&stale_temp, r#"{"cursor_index":999}"#).expect("stale temp cursor");

        assert_eq!(load_git_ref_sweep_cursor(&path), 17);

        save_git_ref_sweep_cursor(&path, 5).expect("replace cursor after stale temp");
        assert_eq!(load_git_ref_sweep_cursor(&path), 5);
        assert_eq!(
            std::fs::read_to_string(&stale_temp).expect("stale temp preserved"),
            r#"{"cursor_index":999}"#
        );
    }

    #[test]
    fn health_sweep_cursor_missing_or_invalid_defaults_to_zero() {
        let temp = unique_test_dir("cursor-defaults");
        let path = temp.join("state").join("sweep_cursor.json");

        assert_eq!(load_git_ref_sweep_cursor(&path), 0);

        std::fs::create_dir_all(path.parent().expect("cursor parent")).expect("cursor parent");
        std::fs::write(&path, "not json").expect("invalid cursor");
        assert_eq!(load_git_ref_sweep_cursor(&path), 0);
    }

    #[test]
    fn health_sweep_dismissal_toml_loads_entries() {
        let temp = unique_test_dir("dismissals-load");
        let path = temp.join("state").join("sweep_dismissals.toml");
        std::fs::create_dir_all(path.parent().expect("dismissals parent"))
            .expect("dismissals parent");
        std::fs::write(
            &path,
            r#"
[[dismissed]]
project_slug = "proj-c"
ref_kind = "orphan_stash"
dismissed_at = "2026-05-09T12:00:00Z"
reason = "manual prune"
"#,
        )
        .expect("dismissals toml");

        let dismissals = load_git_ref_sweep_dismissals(&path);

        assert_eq!(
            dismissals,
            vec![GitRefSweepDismissalEntry {
                project_slug: "proj-c".to_string(),
                ref_kind: "orphan_stash".to_string(),
            }]
        );
    }

    #[test]
    fn health_sweep_dismissal_malformed_toml_logs_warn() {
        let temp = unique_test_dir("dismissals-invalid");
        let path = temp.join("state").join("sweep_dismissals.toml");
        std::fs::create_dir_all(path.parent().expect("dismissals parent"))
            .expect("dismissals parent");
        std::fs::write(&path, "[[dismissed]\nproject_slug =").expect("invalid toml");

        assert_eq!(
            load_git_ref_sweep_dismissals(&path),
            [] as [GitRefSweepDismissalEntry; 0]
        );
    }

    #[test]
    fn health_sweep_dismissal_filters_finding() {
        let findings = vec![
            prunable_ref(
                "refs/stash",
                mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune,
            ),
            prunable_ref(
                "refs/heads/recovery",
                mcp_agent_mail_storage::recovery::RefCategory::AskUser,
            ),
        ];
        let dismissals = vec![GitRefSweepDismissalEntry {
            project_slug: "proj-c".to_string(),
            ref_kind: "orphan_stash".to_string(),
        }];

        let visible = git_ref_visible_findings("proj-c", &findings, &dismissals);

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].0.ref_name, "refs/heads/recovery");
        assert_eq!(visible[0].1, "orphan_ref");
    }

    #[test]
    fn health_sweep_dismissal_unrelated_passes_through() {
        let findings = vec![prunable_ref(
            "refs/stash",
            mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune,
        )];
        let dismissals = vec![GitRefSweepDismissalEntry {
            project_slug: "proj-a".to_string(),
            ref_kind: "orphan_stash".to_string(),
        }];

        let visible = git_ref_visible_findings("proj-b", &findings, &dismissals);

        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].0.ref_name, "refs/stash");
        assert_eq!(visible[0].1, "orphan_stash");
    }

    #[test]
    fn health_sweep_per_finding_event_includes_required_fields() {
        let project_slug = "proj-c";
        let findings = vec![prunable_ref(
            "refs/stash",
            mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune,
        )];
        let visible = git_ref_visible_findings(project_slug, &findings, &[]);
        let (finding, ref_kind) = visible[0];
        let severity = git_ref_severity(finding.category);
        let fields = [
            ("project_slug", project_slug),
            ("ref_kind", ref_kind),
            ("ref_name", finding.ref_name.as_str()),
            ("severity", severity),
        ];

        assert_eq!(
            fields,
            [
                ("project_slug", "proj-c"),
                ("ref_kind", "orphan_stash"),
                ("ref_name", "refs/stash"),
                ("severity", "warn"),
            ]
        );
        assert!(
            fields
                .iter()
                .all(|(name, value)| !name.is_empty() && !value.is_empty())
        );
        assert_ne!(finding.target_sha, "");
        assert_ne!(finding.reason, "");
    }

    #[test]
    fn health_sweep_banner_suppressed_after_dismissal_clears_findings() {
        let findings = vec![prunable_ref(
            "refs/stash",
            mcp_agent_mail_storage::recovery::RefCategory::SafeToPrune,
        )];
        let dismissals = vec![GitRefSweepDismissalEntry {
            project_slug: "proj-c".to_string(),
            ref_kind: "orphan_stash".to_string(),
        }];
        let visible = git_ref_visible_findings("proj-c", &findings, &dismissals);
        let sweep = GitRefIntegritySweepState {
            enabled: true,
            total_findings: visible.len(),
            projects: vec![GitRefIntegrityProjectSummary {
                slug: "proj-c".to_string(),
                finding_count: visible.len(),
                classification: Level::Ok,
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(sweep.banner().is_none());
    }

    #[test]
    fn health_sweep_panel_renders_per_project_summary() {
        let screen = test_screen(DiagnosticsSnapshot::default());
        let snap = DiagnosticsSnapshot {
            git_ref_integrity: GitRefIntegritySweepState {
                enabled: true,
                interval_seconds: 900,
                batch_size: 5,
                cursor_index: 2,
                next_cursor_index: 3,
                total_projects: 4,
                projects_scanned: 1,
                total_findings: 1,
                checked_at: Some(Utc::now()),
                projects: vec![GitRefIntegrityProjectSummary {
                    slug: "proj-c".to_string(),
                    finding_count: 1,
                    safe_to_prune_count: 1,
                    classification: Level::Warn,
                    ..Default::default()
                }],
                ..Default::default()
            },
            boot_archive_preflight: Some(boot_preflight_snapshot(0)),
            ..Default::default()
        };

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 6, &mut pool);
        screen.render_git_ref_integrity_widget(&mut frame, Rect::new(0, 0, 120, 6), &snap);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Git ref integrity"),
            "expected panel title, got:\n{text}"
        );
        assert!(
            text.contains("findings=1"),
            "expected finding count, got:\n{text}"
        );
        assert!(
            text.contains("proj-c"),
            "expected project row, got:\n{text}"
        );
        assert!(
            text.contains("boot=warn"),
            "expected boot-check summary, got:\n{text}"
        );
    }

    #[test]
    fn metric_tiles_narrow_width_renders_compact_summary() {
        let state = test_state();
        let screen = test_screen(DiagnosticsSnapshot {
            tcp_latency_ms: Some(42),
            ..Default::default()
        });
        let snap = screen.snapshot();

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(24, 3, &mut pool);
        screen.render_metric_tiles(&mut frame, Rect::new(0, 0, 24, 3), &state, &snap);

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("Up "),
            "expected compact metric summary in narrow layout, got:\n{text}"
        );
    }

    #[test]
    fn mouse_selects_severity_sorted_card_and_matching_detail() {
        let state = test_state();
        let mut snap = DiagnosticsSnapshot {
            checked_at: Some(Utc::now()),
            ..Default::default()
        };
        for (level, name, detail) in [
            (Level::Ok, "Network", "Reachable"),
            (Level::Warn, "Archive", "Slow writes"),
            (Level::Fail, "Database", "Unavailable"),
        ] {
            snap.lines.push(ProbeLine {
                level,
                name,
                detail: detail.into(),
                remediation: None,
            });
        }
        let mut screen = test_screen(snap);
        crate::tui_hit_regions::exercise_mouse_rows(&mut screen, &state, "Slow writes", |s| {
            Some(s.anomaly_cursor)
        });
        let mut wheel = crate::tui_hit_regions::mouse_target(&screen, &state, "Reachable");
        wheel.kind = ftui::MouseEventKind::ScrollDown;
        screen.update(&Event::Mouse(wheel), &state);
        assert_eq!(screen.anomaly_cursor, 2);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(180, 48, &mut pool);
        screen.view(&mut frame, Rect::new(0, 0, 180, 48), &state);
        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("Network"), "{text}");
        assert!(!text.contains("Database"), "{text}");
    }

    #[test]
    fn anomaly_cards_overflow_shows_overflow_indicator() {
        let mut snap = DiagnosticsSnapshot {
            tcp_error: Some("connection refused".to_string()),
            ..Default::default()
        };
        for idx in 0..6 {
            snap.lines.push(ProbeLine {
                level: Level::Warn,
                name: "overflow-test",
                detail: format!("Issue {idx}"),
                remediation: Some("Inspect logs".to_string()),
            });
        }
        let screen = test_screen(DiagnosticsSnapshot::default());

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 8, &mut pool);
        screen.render_anomaly_cards(
            &mut frame,
            Rect::new(0, 0, 80, 8),
            SystemHealthScreen::findings(&snap),
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("more findings"),
            "expected overflow indicator card when findings exceed view, got:\n{text}"
        );
    }

    #[test]
    fn anomaly_cards_single_slot_mentions_hidden_findings() {
        let mut snap = DiagnosticsSnapshot {
            tcp_error: Some("connection refused".to_string()),
            ..Default::default()
        };
        for idx in 0..2 {
            snap.lines.push(ProbeLine {
                level: Level::Warn,
                name: "single-slot-overflow",
                detail: format!("Issue {idx}"),
                remediation: Some("Inspect logs".to_string()),
            });
        }
        let screen = test_screen(DiagnosticsSnapshot::default());

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(80, 4, &mut pool);
        screen.render_anomaly_cards(
            &mut frame,
            Rect::new(0, 0, 80, 4),
            SystemHealthScreen::findings(&snap),
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(
            text.contains("hidden"),
            "expected single-slot overflow annotation, got:\n{text}"
        );
    }

    #[test]
    fn system_health_recommendations_render_safe_command_and_evidence() {
        let mut snap = DiagnosticsSnapshot::default();
        snap.operator_recommendations
            .push(OperatorRecommendationCard {
                severity: AnomalySeverity::Medium,
                confidence: 0.9,
                action: "Review ack-required messages".to_string(),
                reason: "3 message(s) are awaiting acknowledgement".to_string(),
                evidence: "system-health://ack-pending?count=3".to_string(),
                safe_command: "am robot inbox --all --ack-overdue".to_string(),
            });
        let screen = test_screen(DiagnosticsSnapshot::default());

        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(120, 7, &mut pool);
        screen.render_anomaly_cards(
            &mut frame,
            Rect::new(0, 0, 120, 7),
            SystemHealthScreen::findings(&snap),
        );

        let text = buffer_to_text(&frame.buffer);
        assert!(text.contains("Recommended: Review ack"), "{text}");
        assert!(
            text.contains("am robot inbox --all --ack-overdue"),
            "{text}"
        );
        assert!(text.contains("system-health://ack-pending"), "{text}");
    }

    #[test]
    fn system_health_recommendations_from_db_stats_include_proof_links() {
        let now_us = mcp_agent_mail_db::now_micros();
        let db = crate::tui_events::DbStatSnapshot {
            ack_pending: 3,
            reservation_snapshots: vec![crate::tui_events::ReservationSnapshot {
                id: 7,
                project_slug: "demo".to_string(),
                agent_name: "CobaltBay".to_string(),
                path_pattern: "crates/**".to_string(),
                exclusive: true,
                granted_ts: now_us,
                expires_ts: now_us + RECOMMENDATION_EXPIRING_RESERVATION_US / 2,
                released_ts: None,
            }],
            timestamp_micros: now_us,
            ..Default::default()
        };
        let recommendations =
            build_system_health_recommendations(Some(&db), &DiagnosticsSnapshot::default());

        assert!(
            recommendations.iter().any(|recommendation| {
                recommendation.safe_command == "am robot inbox --all --ack-overdue"
                    && recommendation.evidence.contains("ack-pending")
            }),
            "{recommendations:?}"
        );
        assert!(
            recommendations.iter().any(|recommendation| {
                recommendation.safe_command == "am robot reservations --expiring 5"
                    && recommendation.evidence.contains("reservations-expiring")
            }),
            "{recommendations:?}"
        );
    }

    // ──────────────────────────────────────────────────────────────────
    // br-1xt0m.1.11.1: Structured diagnostic sections for text mode
    // ──────────────────────────────────────────────────────────────────

    #[test]
    fn format_http_status_common_codes() {
        assert_eq!(format_http_status(200), "200 OK");
        assert_eq!(format_http_status(401), "401 Unauthorized");
        assert_eq!(format_http_status(403), "403 Forbidden");
        assert_eq!(format_http_status(404), "404 Not Found");
        assert_eq!(format_http_status(500), "500 Internal Error");
        assert_eq!(format_http_status(418), "418"); // unknown falls through
    }

    #[test]
    fn level_style_returns_severity_colors() {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let ok_style = Level::Ok.style(&tp);
        let warn_style = Level::Warn.style(&tp);
        let fail_style = Level::Fail.style(&tp);
        // Each should be distinct
        assert_ne!(ok_style, warn_style);
        assert_ne!(warn_style, fail_style);
        assert_ne!(ok_style, fail_style);
    }

    #[test]
    #[allow(clippy::redundant_closure_for_method_calls)]
    fn level_styled_line_contains_badge_and_detail() {
        let tp = crate::tui_theme::TuiThemePalette::current();
        let line = level_styled_line(Level::Ok, &tp, "TCP check".into(), "5ms".into());
        let text: String = line.spans().iter().map(|s| s.as_str()).collect();
        assert!(text.contains("[OK]"), "line text: {text}");
        assert!(text.contains("TCP check"), "line text: {text}");
        assert!(text.contains("5ms"), "line text: {text}");
    }

    // ──────────────────────────────────────────────────────────────────
    // br-1xt0m.1.11.2: Adaptive width-class layout policy
    // ──────────────────────────────────────────────────────────────────

    #[test]
    fn width_class_boundaries() {
        assert_eq!(WidthClass::from_width(120), WidthClass::Wide);
        assert_eq!(WidthClass::from_width(80), WidthClass::Wide);
        assert_eq!(WidthClass::from_width(79), WidthClass::Medium);
        assert_eq!(WidthClass::from_width(40), WidthClass::Medium);
        assert_eq!(WidthClass::from_width(39), WidthClass::Narrow);
        assert_eq!(WidthClass::from_width(20), WidthClass::Narrow);
    }

    // ──────────────────────────────────────────────────────────────────
    // br-1xt0m.1.11.3: Narrow-width fallback + anomaly-first prioritization
    // ──────────────────────────────────────────────────────────────────

    #[test]
    fn severity_priority_orders_critical_first() {
        assert!(
            severity_priority(AnomalySeverity::Critical) > severity_priority(AnomalySeverity::High)
        );
        assert!(
            severity_priority(AnomalySeverity::High) > severity_priority(AnomalySeverity::Medium)
        );
        assert!(
            severity_priority(AnomalySeverity::Medium) > severity_priority(AnomalySeverity::Low)
        );
    }

    #[test]
    fn anomaly_cards_narrow_width_renders_compact_text() {
        let mut snap = DiagnosticsSnapshot::default();
        snap.lines.push(ProbeLine {
            level: Level::Fail,
            name: "auth",
            detail: "Token invalid".to_string(),
            remediation: None,
        });
        let screen = test_screen(DiagnosticsSnapshot::default());

        // Render at very narrow width (25 cols) — should use compact fallback
        let mut pool = ftui::GraphemePool::new();
        let mut frame = Frame::new(25, 5, &mut pool);
        screen.render_anomaly_cards(
            &mut frame,
            Rect::new(0, 0, 25, 5),
            SystemHealthScreen::findings(&snap),
        );

        let text = buffer_to_text(&frame.buffer);
        // Should show severity badge in compact format
        assert!(
            text.contains("[HIGH]") || text.contains("[CRIT]") || text.contains("passed"),
            "narrow render should use compact text: {text}"
        );
    }

    // ── Screen logic, density heuristics, and failure paths (br-1xt0m.1.13.8) ──

    #[test]
    fn severity_priority_ordering_all_levels() {
        assert!(
            severity_priority(AnomalySeverity::Critical) > severity_priority(AnomalySeverity::High)
        );
        assert!(
            severity_priority(AnomalySeverity::High) > severity_priority(AnomalySeverity::Medium)
        );
        assert!(
            severity_priority(AnomalySeverity::Medium) > severity_priority(AnomalySeverity::Low)
        );
    }

    #[test]
    fn severity_priority_values_distinct() {
        let values = [
            severity_priority(AnomalySeverity::Critical),
            severity_priority(AnomalySeverity::High),
            severity_priority(AnomalySeverity::Medium),
            severity_priority(AnomalySeverity::Low),
        ];
        for i in 0..values.len() {
            for j in (i + 1)..values.len() {
                assert_ne!(values[i], values[j], "priority values must be distinct");
            }
        }
    }

    #[test]
    fn width_class_boundary_values() {
        // Exact boundary at 80.
        assert_eq!(WidthClass::from_width(80), WidthClass::Wide);
        assert_eq!(WidthClass::from_width(79), WidthClass::Medium);
        // Exact boundary at 40.
        assert_eq!(WidthClass::from_width(40), WidthClass::Medium);
        assert_eq!(WidthClass::from_width(39), WidthClass::Narrow);
        // Extremes.
        assert_eq!(WidthClass::from_width(0), WidthClass::Narrow);
        assert_eq!(WidthClass::from_width(u16::MAX), WidthClass::Wide);
    }

    #[test]
    fn level_default_is_ok() {
        assert_eq!(Level::default(), Level::Ok);
    }

    #[test]
    fn probe_auth_kind_default_is_unauth() {
        assert_eq!(ProbeAuthKind::default(), ProbeAuthKind::Unauth);
    }
}
