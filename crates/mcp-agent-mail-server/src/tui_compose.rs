//! Human Overseer Message Compose Panel — floating overlay for composing
//! and sending messages from the TUI.
//!
//! Opened via `Ctrl+N` from any screen. The panel floats over the active
//! screen at 70% width / 80% height and provides a project selector plus
//! recipients, subject, body, importance, thread ID, and acknowledgement fields.
//!
//! ## Integration
//!
//! The [`MailAppModel`](crate::tui_app::MailAppModel) manages a
//! `Option<ComposeState>` and renders [`ComposePanel`] when present.
//! This module is deliberately self-contained so the overlay logic
//! can be developed and tested independently of `tui_app.rs`.

use ftui::layout::Rect;
use ftui::render::drawing::Draw;
use ftui::{Cell, Frame, KeyCode, KeyEvent, KeyEventKind, Modifiers, PackedRgba};

use crate::tui_bridge::TuiSharedState;

// ──────────────────────────────────────────────────────────────────────
// Constants
// ──────────────────────────────────────────────────────────────────────

/// Maximum subject length (matches server-side truncation).
const MAX_SUBJECT_LEN: usize = 200;

/// Maximum body length (reasonable upper bound for TUI compose).
const MAX_BODY_LEN: usize = 50_000;

/// Overseer agent name used as the sender identity.
pub const OVERSEER_AGENT_NAME: &str = "HumanOverseer";

// ── Palette ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct ComposePalette {
    bg: PackedRgba,
    border: PackedRgba,
    title_fg: PackedRgba,
    label_fg: PackedRgba,
    value_fg: PackedRgba,
    active_border: PackedRgba,
    placeholder_fg: PackedRgba,
    error_fg: PackedRgba,
    hint_fg: PackedRgba,
    selected_recipient_bg: PackedRgba,
    cursor_fg: PackedRgba,
}

fn compose_palette() -> ComposePalette {
    let tp = crate::tui_theme::TuiThemePalette::current();
    let active_luma = 299_u32
        .saturating_mul(u32::from(tp.panel_border_focused.r()))
        .saturating_add(587_u32.saturating_mul(u32::from(tp.panel_border_focused.g())))
        .saturating_add(114_u32.saturating_mul(u32::from(tp.panel_border_focused.b())));
    ComposePalette {
        bg: tp.bg_overlay,
        border: tp.panel_border,
        title_fg: tp.panel_title_fg,
        label_fg: tp.text_muted,
        value_fg: tp.text_primary,
        active_border: tp.panel_border_focused,
        placeholder_fg: tp.text_disabled,
        error_fg: tp.severity_error,
        hint_fg: tp.text_secondary,
        selected_recipient_bg: tp.list_hover_bg,
        cursor_fg: if active_luma >= 150_000 {
            tp.bg_deep
        } else {
            tp.text_primary
        },
    }
}

// ──────────────────────────────────────────────────────────────────────
// ComposeField — which field is active
// ──────────────────────────────────────────────────────────────────────

/// Identifies the active input field in the compose panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ComposeField {
    Project,
    Recipients,
    Subject,
    Body,
    Importance,
    ThreadId,
    AckRequired,
}

impl ComposeField {
    /// All fields in tab order.
    pub const ALL: &[Self] = &[
        Self::Project,
        Self::Recipients,
        Self::Subject,
        Self::Body,
        Self::Importance,
        Self::ThreadId,
        Self::AckRequired,
    ];

    /// Advance to the next field (wraps).
    #[must_use]
    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    /// Go to the previous field (wraps).
    #[must_use]
    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        let len = Self::ALL.len();
        Self::ALL[(idx + len - 1) % len]
    }

    /// Human-readable label for this field.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Recipients => "To",
            Self::Subject => "Subject",
            Self::Body => "Body",
            Self::Importance => "Importance",
            Self::ThreadId => "Thread ID",
            Self::AckRequired => "Acknowledgement",
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Importance
// ──────────────────────────────────────────────────────────────────────

/// Message importance level, matching MCP tool schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Importance {
    Low,
    Normal,
    High,
    Urgent,
}

impl Importance {
    /// All variants in cycle order.
    pub const ALL: &[Self] = &[Self::Low, Self::Normal, Self::High, Self::Urgent];

    /// Advance to next importance level (wraps).
    #[must_use]
    pub fn cycle_next(self) -> Self {
        let idx = Self::ALL.iter().position(|&i| i == self).unwrap_or(1);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    /// String representation for the MCP tool parameter.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }

    /// Display label with icon.
    #[must_use]
    pub const fn display(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Normal => "Normal",
            Self::High => "High",
            Self::Urgent => "URGENT",
        }
    }

    /// Color for rendering.
    #[must_use]
    pub const fn color(self, tp: &crate::tui_theme::TuiThemePalette) -> PackedRgba {
        match self {
            Self::Low => tp.text_secondary,
            Self::Normal => tp.text_primary,
            Self::High => tp.severity_warn,
            Self::Urgent => tp.severity_error,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// RecipientEntry — a selectable agent in the recipient list
// ──────────────────────────────────────────────────────────────────────

/// A recipient entry in the compose panel's agent list.
#[derive(Debug, Clone)]
pub struct RecipientEntry {
    /// Agent name.
    pub name: String,
    /// Whether this agent is selected as a recipient.
    pub selected: bool,
    /// Recipient kind: To, Cc, or Bcc.
    pub kind: RecipientKind,
    /// Whether the latest authoritative roster still permits this recipient.
    /// Selected unavailable entries remain visible until explicitly removed.
    pub available: bool,
}

/// Recipient addressing kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientKind {
    To,
    Cc,
    Bcc,
}

impl RecipientKind {
    /// Cycle to the next kind.
    #[must_use]
    pub const fn cycle(self) -> Self {
        match self {
            Self::To => Self::Cc,
            Self::Cc => Self::Bcc,
            Self::Bcc => Self::To,
        }
    }

    /// Short label for display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::To => "To",
            Self::Cc => "Cc",
            Self::Bcc => "Bcc",
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// ComposeState — full form state
// ──────────────────────────────────────────────────────────────────────

/// Exact project identity captured from the live mailbox for a compose draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeProject {
    /// Database identity captured with the project catalog.
    pub id: i64,
    /// Canonical project slug shown in the selector.
    pub slug: String,
    /// Canonical workspace path passed to messaging tools.
    pub human_key: String,
}

/// State for the message compose overlay.
// These flags describe independent concerns: draft edits, background work,
// explicit project choice, and the outgoing acknowledgement option.
#[allow(clippy::struct_excessive_bools)]
pub struct ComposeState {
    /// Currently active field.
    pub active_field: ComposeField,
    available_projects: Vec<ComposeProject>,
    selected_project_index: Option<usize>,
    project_choice_required: bool,
    /// Available agents for the recipient list.
    pub recipients: Vec<RecipientEntry>,
    /// Cursor position in the recipients list (for navigation).
    pub recipient_cursor: usize,
    /// Filter text for recipients (typing to narrow the list).
    pub recipient_filter: String,
    /// Subject line.
    pub subject: String,
    /// Subject cursor position in Unicode scalars, at a grapheme boundary.
    pub subject_cursor: usize,
    /// Body text (multi-line).
    pub body: String,
    /// Body cursor line.
    pub body_cursor_line: usize,
    /// Body cursor column in Unicode scalars, at a grapheme boundary.
    pub body_cursor_col: usize,
    /// Body scroll offset (first visible line).
    pub body_scroll: usize,
    /// Importance level.
    pub importance: Importance,
    /// Optional thread ID for replying.
    pub thread_id: String,
    /// Thread ID cursor position in Unicode scalars, at a grapheme boundary.
    pub thread_id_cursor: usize,
    /// Request an explicit acknowledgement from each recipient.
    pub ack_required: bool,
    /// Validation error, if any.
    pub error: Option<String>,
    /// Whether the panel has unsaved changes.
    pub dirty: bool,
    /// Whether a send is in flight.
    pub sending: bool,
    /// Whether the live project list or selected project's roster is loading.
    pub loading: bool,
}

impl ComposeState {
    /// Create a new empty compose state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_field: ComposeField::Project,
            available_projects: Vec::new(),
            selected_project_index: None,
            project_choice_required: false,
            recipients: Vec::new(),
            recipient_cursor: 0,
            recipient_filter: String::new(),
            subject: String::new(),
            subject_cursor: 0,
            body: String::new(),
            body_cursor_line: 0,
            body_cursor_col: 0,
            body_scroll: 0,
            importance: Importance::Normal,
            thread_id: String::new(),
            thread_id_cursor: 0,
            ack_required: false,
            error: None,
            dirty: false,
            sending: false,
            loading: false,
        }
    }

    /// Create a compose state pre-filled for replying to an agent.
    #[must_use]
    pub fn reply_to(agent_name: &str) -> Self {
        let mut state = Self::new();
        state.recipients.push(RecipientEntry {
            name: agent_name.to_string(),
            selected: true,
            kind: RecipientKind::To,
            available: false,
        });
        state.active_field = ComposeField::Subject;
        state
    }

    /// Replace the authoritative project list, preserving an exact selection.
    /// A new draft selects automatically only when one project is available.
    pub fn set_available_projects(&mut self, projects: Vec<ComposeProject>) {
        if self.sending {
            return;
        }
        let previous = self.selected_project().cloned();
        self.available_projects = projects;
        self.selected_project_index = previous
            .as_ref()
            .and_then(|selected| self.available_projects.iter().position(|p| p == selected))
            .or_else(|| {
                (previous.is_none()
                    && !self.project_choice_required
                    && self.available_projects.len() == 1)
                    .then_some(0)
            });
        if self.selected_project() != previous.as_ref() {
            self.clear_project_recipients(previous.is_some());
            if previous.is_some() && self.selected_project().is_none() {
                self.project_choice_required = true;
                self.error = Some(
                    "The selected project is no longer available; choose a project and recipients again"
                        .to_string(),
                );
            }
        }
    }

    /// The project whose roster and message thread this draft addresses.
    #[must_use]
    pub fn selected_project(&self) -> Option<&ComposeProject> {
        self.selected_project_index
            .and_then(|index| self.available_projects.get(index))
    }

    /// Select an exact identity already present in the authoritative list.
    /// Returns whether the selection changed and a new roster must be loaded.
    pub fn set_selected_project(&mut self, project: &ComposeProject) -> bool {
        if self.sending || self.selected_project() == Some(project) {
            return false;
        }
        let Some(index) = self.available_projects.iter().position(|p| p == project) else {
            return false;
        };
        let had_project = self.selected_project().is_some();
        self.selected_project_index = Some(index);
        self.project_choice_required = false;
        self.clear_project_recipients(had_project);
        self.dirty = true;
        true
    }

    fn clear_project_recipients(&mut self, clear_thread: bool) {
        self.recipients.clear();
        self.recipient_filter.clear();
        self.recipient_cursor = 0;
        self.error = None;
        self.loading = false;
        if clear_thread {
            self.thread_id.clear();
            self.thread_id_cursor = 0;
        }
    }

    /// Populate the selected project's authoritative agent list.
    /// Missing selected recipients stay in the draft as unavailable, so a
    /// failed send followed by a refresh cannot silently shrink its audience.
    pub fn set_available_agents(&mut self, agents: Vec<String>) {
        if self.sending || self.selected_project().is_none() {
            return;
        }
        let previous = std::mem::take(&mut self.recipients);
        let kinds: std::collections::HashMap<String, RecipientKind> = previous
            .iter()
            .filter(|r| r.selected)
            .map(|r| (r.name.to_ascii_lowercase(), r.kind))
            .collect();
        let mut seen = std::collections::HashSet::new();
        self.recipients = agents
            .into_iter()
            .filter(|name| !name.trim().is_empty() && seen.insert(name.to_ascii_lowercase()))
            .map(|name| {
                let selected_kind = kinds.get(&name.to_ascii_lowercase()).copied();
                RecipientEntry {
                    name,
                    selected: selected_kind.is_some(),
                    kind: selected_kind.unwrap_or(RecipientKind::To),
                    available: true,
                }
            })
            .collect();
        for mut recipient in previous {
            if recipient.selected && seen.insert(recipient.name.to_ascii_lowercase()) {
                recipient.available = false;
                self.recipients.push(recipient);
            }
        }
        self.recipient_cursor = self
            .recipient_cursor
            .min(self.filtered_recipients().len().saturating_sub(1));
        self.loading = false;
    }

    /// Return the filtered list of recipient indices.
    #[must_use]
    pub fn filtered_recipients(&self) -> Vec<usize> {
        if self.recipient_filter.is_empty() {
            return (0..self.recipients.len()).collect();
        }
        let filter_lower = self.recipient_filter.to_ascii_lowercase();
        self.recipients
            .iter()
            .enumerate()
            .filter(|(_, r)| crate::tui_screens::contains_ci(&r.name, &filter_lower))
            .map(|(i, _)| i)
            .collect()
    }

    /// Toggle selection of the recipient at the current cursor position.
    pub fn toggle_recipient(&mut self) {
        if self.sending || self.loading {
            return;
        }
        let filtered = self.filtered_recipients();
        if let Some(&idx) = filtered.get(self.recipient_cursor)
            && (self.recipients[idx].available || self.recipients[idx].selected)
        {
            self.recipients[idx].selected = !self.recipients[idx].selected;
            self.dirty = true;
        }
    }

    /// Cycle the recipient kind (To/Cc/Bcc) at the current cursor position.
    pub fn cycle_recipient_kind(&mut self) {
        if self.sending || self.loading {
            return;
        }
        let filtered = self.filtered_recipients();
        if let Some(&idx) = filtered.get(self.recipient_cursor)
            && self.recipients[idx].selected
        {
            self.recipients[idx].kind = self.recipients[idx].kind.cycle();
            self.dirty = true;
        }
    }

    /// Select all visible recipients.
    pub fn select_all_recipients(&mut self) {
        if self.sending || self.loading {
            return;
        }
        let filtered = self.filtered_recipients();
        for &idx in &filtered {
            if self.recipients[idx].available {
                self.recipients[idx].selected = true;
            }
        }
        self.dirty = true;
    }

    /// Deselect all recipients.
    pub fn clear_all_recipients(&mut self) {
        if self.sending || self.loading {
            return;
        }
        for r in &mut self.recipients {
            r.selected = false;
        }
        self.dirty = true;
    }

    /// Count of selected "To" recipients.
    #[must_use]
    pub fn to_recipients(&self) -> Vec<&str> {
        self.recipients
            .iter()
            .filter(|r| r.selected && r.kind == RecipientKind::To)
            .map(|r| r.name.as_str())
            .collect()
    }

    /// Count of selected "Cc" recipients.
    #[must_use]
    pub fn cc_recipients(&self) -> Vec<&str> {
        self.recipients
            .iter()
            .filter(|r| r.selected && r.kind == RecipientKind::Cc)
            .map(|r| r.name.as_str())
            .collect()
    }

    /// Count of selected "Bcc" recipients.
    #[must_use]
    pub fn bcc_recipients(&self) -> Vec<&str> {
        self.recipients
            .iter()
            .filter(|r| r.selected && r.kind == RecipientKind::Bcc)
            .map(|r| r.name.as_str())
            .collect()
    }

    /// Validate the form before sending. Returns `Ok(())` if valid.
    pub fn validate(&mut self) -> Result<(), String> {
        self.error = None;

        if self.sending || self.loading {
            let msg = if self.sending {
                "A send is already in progress"
            } else {
                "Wait for the live project and recipient list to finish loading"
            }
            .to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        if self.selected_project().is_none() {
            let msg = "Choose a project before sending".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        if let Some(recipient) = self.recipients.iter().find(|r| r.selected && !r.available) {
            let msg = format!(
                "Recipient {} is unavailable in this project; deselect it before sending",
                recipient.name
            );
            self.error = Some(msg.clone());
            return Err(msg);
        }

        let has_any_recipient = self.recipients.iter().any(|r| r.selected);
        if !has_any_recipient {
            let msg = "At least one recipient is required".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }

        if self.subject.trim().is_empty() {
            let msg = "Subject is required".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }

        if char_count(&self.subject) > MAX_SUBJECT_LEN {
            let msg = format!(
                "Subject too long ({}/{})",
                char_count(&self.subject),
                MAX_SUBJECT_LEN
            );
            self.error = Some(msg.clone());
            return Err(msg);
        }

        if self.body.trim().is_empty() {
            let msg = "Body is required".to_string();
            self.error = Some(msg.clone());
            return Err(msg);
        }

        if self.body.len() > MAX_BODY_LEN {
            let msg = format!("Body too long ({}/{})", self.body.len(), MAX_BODY_LEN);
            self.error = Some(msg.clone());
            return Err(msg);
        }

        Ok(())
    }

    /// Whether the form has been modified from its initial state.
    #[must_use]
    pub fn has_unsaved_changes(&self) -> bool {
        self.dirty
            || !self.subject.is_empty()
            || !self.body.is_empty()
            || !self.thread_id.is_empty()
            || self.ack_required
            || self.recipients.iter().any(|r| r.selected)
    }

    /// Body lines for rendering.
    #[must_use]
    pub fn body_lines(&self) -> Vec<&str> {
        if self.body.is_empty() {
            return vec![""];
        }
        self.body.split('\n').collect()
    }

    fn body_has_capacity_for(&self, additional_bytes: usize) -> bool {
        self.body.len().saturating_add(additional_bytes) <= MAX_BODY_LEN
    }

    fn effective_body_scroll(&self, body_rows: usize, line_count: usize) -> usize {
        if body_rows == 0 || line_count <= body_rows {
            return 0;
        }

        let max_scroll = line_count.saturating_sub(body_rows);
        let cursor_line = self.body_cursor_line.min(line_count.saturating_sub(1));
        let min_scroll_for_cursor = cursor_line.saturating_sub(body_rows.saturating_sub(1));
        self.body_scroll
            .clamp(min_scroll_for_cursor, cursor_line)
            .min(max_scroll)
    }

    fn clamp_body_cursor(&mut self) {
        let line_count = self.body.split('\n').count();
        let last_line = line_count.saturating_sub(1);
        self.body_cursor_line = self.body_cursor_line.min(last_line);
        let line = self
            .body
            .split('\n')
            .nth(self.body_cursor_line)
            .unwrap_or("");
        clamp_text_cursor(line, &mut self.body_cursor_col);
    }

    /// Handle a key event. Returns a [`ComposeAction`] describing what happened.
    pub fn handle_key(&mut self, key: &KeyEvent) -> ComposeAction {
        if key.kind != KeyEventKind::Press {
            return ComposeAction::Consumed;
        }
        if self.sending {
            return if key.code == KeyCode::Escape {
                ComposeAction::Close
            } else {
                ComposeAction::Consumed
            };
        }

        // Global keybindings (work in any field)
        match (key.code, key.modifiers) {
            (KeyCode::Char('r'), m) if m.contains(Modifiers::CTRL) => {
                return ComposeAction::Reload;
            }
            // Ctrl+Enter: send
            (KeyCode::Enter, m) if m.contains(Modifiers::CTRL) => {
                return ComposeAction::Send;
            }
            // Escape: close
            (KeyCode::Escape, _) => {
                return if self.has_unsaved_changes() {
                    ComposeAction::ConfirmClose
                } else {
                    ComposeAction::Close
                };
            }
            // Tab: next field
            (KeyCode::Tab, m) if !m.contains(Modifiers::SHIFT) => {
                self.active_field = self.active_field.next();
                return ComposeAction::Consumed;
            }
            // Shift+Tab: prev field
            (KeyCode::BackTab | KeyCode::Tab, _) => {
                self.active_field = self.active_field.prev();
                return ComposeAction::Consumed;
            }
            _ => {}
        }

        // Field-specific handling
        match self.active_field {
            ComposeField::Project => self.handle_project_key(key),
            ComposeField::Recipients => self.handle_recipients_key(key),
            ComposeField::Subject => self.handle_text_input_key(key, TextTarget::Subject),
            ComposeField::Body => self.handle_body_key(key),
            ComposeField::Importance => self.handle_importance_key(key),
            ComposeField::ThreadId => self.handle_text_input_key(key, TextTarget::ThreadId),
            ComposeField::AckRequired => self.handle_ack_required_key(key),
        }
    }

    fn handle_project_key(&mut self, key: &KeyEvent) -> ComposeAction {
        let backwards = match key.code {
            KeyCode::Left | KeyCode::Up => true,
            KeyCode::Right | KeyCode::Down | KeyCode::Enter | KeyCode::Char(' ') => false,
            _ => return ComposeAction::Ignored,
        };
        let count = self.available_projects.len();
        if count == 0 {
            return ComposeAction::Consumed;
        }
        let index = match self.selected_project_index {
            Some(index) if backwards => (index + count - 1) % count,
            Some(index) => (index + 1) % count,
            None if backwards => count - 1,
            None => 0,
        };
        let project = self.available_projects[index].clone();
        if self.set_selected_project(&project) {
            ComposeAction::ProjectChanged
        } else {
            ComposeAction::Consumed
        }
    }

    fn handle_recipients_key(&mut self, key: &KeyEvent) -> ComposeAction {
        let filtered = self.filtered_recipients();
        let filtered_len = filtered.len();

        match key.code {
            KeyCode::Up => {
                if filtered_len > 0 && self.recipient_cursor > 0 {
                    self.recipient_cursor -= 1;
                }
            }
            KeyCode::Down => {
                if filtered_len > 0 && self.recipient_cursor + 1 < filtered_len {
                    self.recipient_cursor += 1;
                }
            }
            KeyCode::Char(' ') => {
                self.toggle_recipient();
            }
            KeyCode::Char('t') if key.modifiers.contains(Modifiers::CTRL) => {
                self.cycle_recipient_kind();
            }
            KeyCode::Char('a') if key.modifiers.contains(Modifiers::CTRL) => {
                self.select_all_recipients();
            }
            KeyCode::Char('d') if key.modifiers.contains(Modifiers::CTRL) => {
                self.clear_all_recipients();
            }
            KeyCode::Backspace => {
                let cursor = previous_grapheme_cursor(
                    &self.recipient_filter,
                    char_count(&self.recipient_filter),
                );
                let byte_idx = byte_index_from_char_index(&self.recipient_filter, cursor);
                self.recipient_filter.truncate(byte_idx);
                self.recipient_cursor = 0;
            }
            KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CTRL) => {
                self.recipient_filter.push(c);
                self.recipient_cursor = 0;
            }
            _ => return ComposeAction::Ignored,
        }
        ComposeAction::Consumed
    }

    fn handle_text_input_key(&mut self, key: &KeyEvent, target: TextTarget) -> ComposeAction {
        let (text, cursor) = match target {
            TextTarget::Subject => (&mut self.subject, &mut self.subject_cursor),
            TextTarget::ThreadId => (&mut self.thread_id, &mut self.thread_id_cursor),
        };
        clamp_text_cursor(text, cursor);

        match key.code {
            KeyCode::Left => {
                *cursor = previous_grapheme_cursor(text, *cursor);
            }
            KeyCode::Right => {
                *cursor = next_grapheme_cursor(text, *cursor);
            }
            KeyCode::Home => {
                *cursor = 0;
            }
            KeyCode::End => {
                *cursor = char_count(text);
            }
            KeyCode::Backspace => {
                if *cursor > 0 {
                    let previous = previous_grapheme_cursor(text, *cursor);
                    let start = byte_index_from_char_index(text, previous);
                    let end = byte_index_from_char_index(text, *cursor);
                    text.replace_range(start..end, "");
                    *cursor = previous;
                    self.dirty = true;
                }
            }
            KeyCode::Delete => {
                if *cursor < char_count(text) {
                    let start = byte_index_from_char_index(text, *cursor);
                    let end = byte_index_from_char_index(text, next_grapheme_cursor(text, *cursor));
                    text.replace_range(start..end, "");
                    self.dirty = true;
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CTRL) => {
                let max = match target {
                    TextTarget::Subject => MAX_SUBJECT_LEN,
                    TextTarget::ThreadId => 200,
                };
                if char_count(text) < max {
                    let byte_idx = byte_index_from_char_index(text, *cursor);
                    text.insert(byte_idx, c);
                    // An inserted mark or ZWJ can merge with either neighbor.
                    // Move past the resulting cluster, not into its interior.
                    *cursor = next_grapheme_cursor(text, *cursor);
                    self.dirty = true;
                }
            }
            _ => return ComposeAction::Ignored,
        }
        clamp_text_cursor(text, cursor);
        ComposeAction::Consumed
    }

    fn current_body_line(&self) -> &str {
        self.body
            .split('\n')
            .nth(self.body_cursor_line)
            .unwrap_or("")
    }

    fn delete_body_forward(&mut self) {
        let offset = self.body_offset();
        if offset >= self.body.len() {
            return;
        }
        let line = self
            .body
            .split('\n')
            .nth(self.body_cursor_line)
            .unwrap_or("");
        let next = next_grapheme_cursor(line, self.body_cursor_col);
        let end = if next > self.body_cursor_col {
            offset - byte_index_from_char_index(line, self.body_cursor_col)
                + byte_index_from_char_index(line, next)
        } else {
            // At a line's end, Delete joins the following line.
            offset + 1
        };
        self.body.replace_range(offset..end, "");
        self.dirty = true;
    }

    fn handle_body_key(&mut self, key: &KeyEvent) -> ComposeAction {
        self.clamp_body_cursor();
        match key.code {
            KeyCode::Enter => {
                if self.body_has_capacity_for(1) {
                    let offset = self.body_offset();
                    self.body.insert(offset, '\n');
                    self.body_cursor_line += 1;
                    self.body_cursor_col = 0;
                    self.dirty = true;
                }
            }
            KeyCode::Backspace => {
                let offset = self.body_offset();
                if offset > 0 {
                    if self.body_cursor_col > 0 {
                        let line = self.current_body_line();
                        let previous = previous_grapheme_cursor(line, self.body_cursor_col);
                        let line_start =
                            offset - byte_index_from_char_index(line, self.body_cursor_col);
                        let start = line_start + byte_index_from_char_index(line, previous);
                        self.body.replace_range(start..offset, "");
                        self.body_cursor_col = previous;
                    } else if self.body_cursor_line > 0 {
                        let prev_line_len = self
                            .body
                            .split('\n')
                            .nth(self.body_cursor_line - 1)
                            .map_or(0, char_count);
                        self.body.remove(offset - 1);
                        self.body_cursor_line -= 1;
                        self.body_cursor_col = prev_line_len;
                    }
                    self.dirty = true;
                }
            }
            KeyCode::Delete => {
                self.delete_body_forward();
            }
            KeyCode::Left => {
                if self.body_cursor_col > 0 {
                    let line = self.current_body_line();
                    self.body_cursor_col = previous_grapheme_cursor(line, self.body_cursor_col);
                } else if self.body_cursor_line > 0 {
                    self.body_cursor_line -= 1;
                    self.body_cursor_col = self
                        .body
                        .split('\n')
                        .nth(self.body_cursor_line)
                        .map_or(0, char_count);
                }
            }
            KeyCode::Right => {
                let lines = self.body_lines();
                let line = lines[self.body_cursor_line];
                if self.body_cursor_col < char_count(line) {
                    self.body_cursor_col = next_grapheme_cursor(line, self.body_cursor_col);
                } else if self.body_cursor_line + 1 < lines.len() {
                    self.body_cursor_line += 1;
                    self.body_cursor_col = 0;
                }
            }
            KeyCode::Up | KeyCode::Down => {
                let lines = self.body_lines();
                let next_line = if key.code == KeyCode::Up {
                    self.body_cursor_line.saturating_sub(1)
                } else {
                    (self.body_cursor_line + 1).min(lines.len() - 1)
                };
                if next_line != self.body_cursor_line {
                    let display_col = display_width_up_to_char_index(
                        lines[self.body_cursor_line],
                        self.body_cursor_col,
                    );
                    let next_col = char_index_at_display_column(lines[next_line], display_col);
                    self.body_cursor_line = next_line;
                    self.body_cursor_col = next_col;
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(Modifiers::CTRL) => {
                if self.body_has_capacity_for(c.len_utf8()) {
                    let offset = self.body_offset();
                    self.body.insert(offset, c);
                    let line = self.current_body_line();
                    self.body_cursor_col = next_grapheme_cursor(line, self.body_cursor_col);
                    self.dirty = true;
                }
            }
            _ => return ComposeAction::Ignored,
        }
        // Deleting a separator can also merge the surrounding graphemes.
        self.clamp_body_cursor();
        ComposeAction::Consumed
    }

    fn handle_importance_key(&mut self, key: &KeyEvent) -> ComposeAction {
        match key.code {
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Right => {
                self.importance = self.importance.cycle_next();
                self.dirty = true;
                ComposeAction::Consumed
            }
            _ => ComposeAction::Ignored,
        }
    }

    fn handle_ack_required_key(&mut self, key: &KeyEvent) -> ComposeAction {
        match key.code {
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Left | KeyCode::Right => {
                self.ack_required = !self.ack_required;
                self.dirty = true;
                ComposeAction::Consumed
            }
            _ => ComposeAction::Ignored,
        }
    }

    /// Compute the byte offset into `self.body` for the current cursor position.
    fn body_offset(&self) -> usize {
        let mut offset = 0;
        for (i, line) in self.body.split('\n').enumerate() {
            if i == self.body_cursor_line {
                // Convert char col to byte col for this line
                let byte_col = byte_index_from_char_index(line, self.body_cursor_col);
                return offset + byte_col;
            }
            offset += line.len() + 1; // +1 for the '\n'
        }
        self.body.len()
    }
}

impl Default for ComposeState {
    fn default() -> Self {
        Self::new()
    }
}

// ──────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────

/// Internal marker for which single-line text field is being edited.
#[derive(Clone, Copy)]
enum TextTarget {
    Subject,
    ThreadId,
}

fn char_count(s: &str) -> usize {
    s.chars().count()
}

fn display_width(s: &str) -> usize {
    ftui::text::display_width(s)
}

fn display_width_up_to_char_index(s: &str, char_idx: usize) -> usize {
    let mut cursor = char_idx;
    clamp_text_cursor(s, &mut cursor);
    display_width(&s[..byte_index_from_char_index(s, cursor)])
}

fn truncate_to_display_width(s: &str, max_width: usize) -> String {
    ftui::text::truncate_to_width(s, max_width)
}

/// Scalar offsets bounding the grapheme at the cursor. Keeping scalar offsets
/// preserves the compose state and length limits while editing whole glyphs.
fn grapheme_cursor_bounds(text: &str, cursor: usize) -> (usize, usize) {
    let mut start = 0;
    for grapheme in ftui::text::graphemes(text) {
        let end = start + char_count(grapheme);
        if cursor < end {
            return (start, end);
        }
        start = end;
    }
    (start, start)
}

fn previous_grapheme_cursor(text: &str, cursor: usize) -> usize {
    grapheme_cursor_bounds(text, cursor.saturating_sub(1)).0
}

fn next_grapheme_cursor(text: &str, cursor: usize) -> usize {
    grapheme_cursor_bounds(text, cursor).1
}

fn clamp_text_cursor(text: &str, cursor: &mut usize) {
    *cursor = grapheme_cursor_bounds(text, *cursor).0;
}

fn char_index_at_display_column(text: &str, column: usize) -> usize {
    let mut width = 0;
    let mut char_idx = 0;
    for grapheme in ftui::text::graphemes(text) {
        let next_width = width + display_width(grapheme);
        if next_width > column {
            break;
        }
        width = next_width;
        char_idx += char_count(grapheme);
    }
    char_idx
}

fn byte_index_from_char_index(s: &str, char_idx: usize) -> usize {
    s.chars().take(char_idx).map(char::len_utf8).sum()
}

// ──────────────────────────────────────────────────────────────────────
// ComposeAction — result of key handling
// ──────────────────────────────────────────────────────────────────────

/// Action produced by [`ComposeState::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeAction {
    /// The key was handled; no further propagation.
    Consumed,
    /// The key was not relevant to the compose panel.
    Ignored,
    /// A new project was selected; load its authoritative roster asynchronously.
    ProjectChanged,
    /// Retry the live project and recipient observation (Ctrl+R).
    Reload,
    /// User wants to send the message (Ctrl+Enter).
    Send,
    /// User wants to close without sending (Esc, no unsaved changes).
    Close,
    /// User wants to close but has unsaved changes — show confirmation.
    ConfirmClose,
}

// ──────────────────────────────────────────────────────────────────────
// ComposeEnvelope — validated send payload
// ──────────────────────────────────────────────────────────────────────

/// Validated message payload ready for dispatch via `send_message`.
///
/// Built from a validated [`ComposeState`] via [`ComposeState::build_envelope`].
/// The caller (typically `tui_app`) passes this to the async send path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeEnvelope {
    /// Exact selected project identity; never inferred from recent events.
    pub project: ComposeProject,
    /// Sender agent name (always [`OVERSEER_AGENT_NAME`]).
    pub sender_name: String,
    /// Primary recipients (To).
    pub to: Vec<String>,
    /// Carbon-copy recipients.
    pub cc: Vec<String>,
    /// Blind carbon-copy recipients.
    pub bcc: Vec<String>,
    /// Message subject line.
    pub subject: String,
    /// Markdown body.
    pub body_md: String,
    /// Importance level (`"low"`, `"normal"`, `"high"`, `"urgent"`).
    pub importance: String,
    /// Optional thread ID for threading.
    pub thread_id: Option<String>,
    /// Whether recipients must explicitly acknowledge this message.
    pub ack_required: bool,
}

impl ComposeState {
    /// Validate the form and build a [`ComposeEnvelope`] ready for dispatch.
    ///
    /// Returns `Err(message)` if validation fails. On success the envelope
    /// captures all fields needed by `send_message` in the tools layer.
    pub fn build_envelope(&mut self) -> Result<ComposeEnvelope, String> {
        self.validate()?;
        let project = self
            .selected_project()
            .cloned()
            .ok_or_else(|| "Choose a project before sending".to_string())?;

        let to: Vec<String> = self
            .to_recipients()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let cc: Vec<String> = self
            .cc_recipients()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let bcc: Vec<String> = self
            .bcc_recipients()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();

        let thread_id = if self.thread_id.trim().is_empty() {
            None
        } else {
            Some(self.thread_id.trim().to_owned())
        };

        Ok(ComposeEnvelope {
            project,
            sender_name: OVERSEER_AGENT_NAME.to_owned(),
            to,
            cc,
            bcc,
            subject: self.subject.clone(),
            body_md: self.body.clone(),
            importance: self.importance.as_str().to_owned(),
            thread_id,
            ack_required: self.ack_required,
        })
    }
}

// ──────────────────────────────────────────────────────────────────────
// ComposePanel — rendering
// ──────────────────────────────────────────────────────────────────────

/// Renders the compose panel overlay.
pub struct ComposePanel<'a> {
    state: &'a ComposeState,
}

impl<'a> ComposePanel<'a> {
    /// Create a new compose panel widget.
    #[must_use]
    pub const fn new(state: &'a ComposeState) -> Self {
        Self { state }
    }

    /// Calculate the overlay area (70% width, 80% height, centered).
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn overlay_area(terminal: Rect) -> Rect {
        let width = ((u32::from(terminal.width) * 70) / 100) as u16;
        let height = ((u32::from(terminal.height) * 80) / 100) as u16;
        let width = width.max(40).min(terminal.width);
        let height = height.max(15).min(terminal.height);
        let x = terminal.x + (terminal.width.saturating_sub(width)) / 2;
        let y = terminal.y + (terminal.height.saturating_sub(height)) / 2;
        Rect::new(x, y, width, height)
    }

    /// Render the compose panel into the frame.
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    pub fn render(&self, terminal_area: Rect, frame: &mut Frame<'_>, _state: &TuiSharedState) {
        let area = Self::overlay_area(terminal_area);
        let cp = compose_palette();
        let tp = crate::tui_theme::TuiThemePalette::current();

        if area.width == 0 || area.height == 0 {
            return;
        }

        // Fill background
        for row in area.y..area.bottom() {
            for col in area.x..area.right() {
                let mut cell = Cell::from_char(' ');
                cell.bg = cp.bg;
                frame.buffer.set_fast(col, row, cell);
            }
        }

        // Draw border
        self.draw_border(area, &cp, frame);
        if area.width < 4 || area.height < 4 {
            return;
        }

        // Title bar
        let title = " Compose Message ";
        self.draw_text(
            area.x + 2,
            area.y,
            title,
            cp.title_fg,
            cp.bg,
            area.right().saturating_sub(1),
            frame,
        );

        // Small terminals show the current field instead of hiding fields
        // below the body. Project identity remains visible while tabbing.
        if area.height < 28 || area.width < 40 {
            self.render_compact(area, &cp, frame);
            return;
        }

        // Inner content area
        let inner = Rect::new(
            area.x + 2,
            area.y + 1,
            area.width.saturating_sub(4),
            area.height.saturating_sub(2),
        );

        let mut y = inner.y;
        let max_y = inner.bottom();
        let inner_w = inner.width as usize;

        // ── Project field ──────────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::Project;
            let label = self.project_label();
            self.draw_text(
                inner.x,
                y,
                &label,
                if is_active {
                    cp.active_border
                } else {
                    cp.value_fg
                },
                cp.bg,
                inner.right(),
                frame,
            );
            y += 1;
            let detail = self
                .state
                .selected_project()
                .map_or("Left/Right or Space: choose a project", |project| {
                    project.human_key.as_str()
                });
            self.draw_text(inner.x, y, detail, cp.hint_fg, cp.bg, inner.right(), frame);
            y += 1;
        }

        // ── Recipients field ───────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::Recipients;
            let label_color = if is_active {
                cp.active_border
            } else {
                cp.label_fg
            };

            // Label + selected count
            let selected_count = self.state.recipients.iter().filter(|r| r.selected).count();
            let label = format!("To ({selected_count} selected):");
            self.draw_text(inner.x, y, &label, label_color, cp.bg, inner.right(), frame);
            y += 1;

            // Filter bar (when active)
            if is_active && y < max_y {
                let filter_display = if self.state.recipient_filter.is_empty() {
                    "type to filter..."
                } else {
                    &self.state.recipient_filter
                };
                let filter_color = if self.state.recipient_filter.is_empty() {
                    cp.placeholder_fg
                } else {
                    cp.value_fg
                };
                self.draw_text(
                    inner.x,
                    y,
                    filter_display,
                    filter_color,
                    cp.bg,
                    inner.right(),
                    frame,
                );
                y += 1;
            }

            // Recipient list (show up to 4 rows)
            let filtered = self.state.filtered_recipients();
            let max_rows = if is_active { 4 } else { 2 };
            let start = if is_active {
                self.state.recipient_cursor.saturating_sub(max_rows - 1)
            } else {
                0
            };
            if filtered.is_empty() && y < max_y {
                let hint = self.empty_roster_hint();
                self.draw_text(inner.x, y, hint, cp.hint_fg, cp.bg, inner.right(), frame);
                y += 1;
            }
            for (vi, &ri) in filtered.iter().enumerate().skip(start).take(max_rows) {
                if y >= max_y {
                    break;
                }
                let r = &self.state.recipients[ri];
                let checkbox = if r.selected { "[x]" } else { "[ ]" };
                let kind_label = if r.selected {
                    format!(" ({})", r.kind.label())
                } else {
                    String::new()
                };
                let unavailable = if r.available { "" } else { " [unavailable]" };
                let line = format!(" {checkbox} {}{kind_label}{unavailable}", r.name);

                let (fg, bg) = if is_active && vi == self.state.recipient_cursor {
                    (cp.value_fg, cp.selected_recipient_bg)
                } else if !r.available {
                    (cp.error_fg, cp.bg)
                } else if r.selected {
                    (cp.value_fg, cp.bg)
                } else {
                    (cp.placeholder_fg, cp.bg)
                };

                self.draw_text(inner.x, y, &line, fg, bg, inner.right(), frame);
                y += 1;
            }

            if filtered.len() > max_rows && y < max_y {
                let more = format!(
                    "  {}-{} of {} (Up/Down)",
                    start + 1,
                    (start + max_rows).min(filtered.len()),
                    filtered.len()
                );
                self.draw_text(inner.x, y, &more, cp.hint_fg, cp.bg, inner.right(), frame);
                y += 1;
            }

            y += 1; // spacing
        }

        // ── Subject field ──────────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::Subject;
            let label_color = if is_active {
                cp.active_border
            } else {
                cp.label_fg
            };
            let counter = format!(
                "Subject ({}/{}):",
                char_count(&self.state.subject),
                MAX_SUBJECT_LEN
            );
            self.draw_text(
                inner.x,
                y,
                &counter,
                label_color,
                cp.bg,
                inner.right(),
                frame,
            );
            y += 1;

            if y < max_y {
                let display = if self.state.subject.is_empty() && !is_active {
                    "Enter subject..."
                } else if self.state.subject.is_empty() {
                    ""
                } else {
                    &self.state.subject
                };
                let fg = if self.state.subject.is_empty() && !is_active {
                    cp.placeholder_fg
                } else {
                    cp.value_fg
                };
                let border_fg = if is_active {
                    cp.active_border
                } else {
                    cp.border
                };

                // Draw bordered input
                self.draw_bordered_line(inner.x, y, inner_w, display, fg, border_fg, cp.bg, frame);

                // Draw cursor
                if is_active {
                    let cursor_x = inner.x
                        + 1
                        + display_width_up_to_char_index(
                            &self.state.subject,
                            self.state.subject_cursor,
                        ) as u16;
                    if cursor_x < inner.right() - 1 {
                        self.set_cursor_cell(cursor_x, y, &cp, frame);
                    }
                }
                y += 1;
            }
            y += 1; // spacing
        }

        // ── Body field ─────────────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::Body;
            let label_color = if is_active {
                cp.active_border
            } else {
                cp.label_fg
            };
            let body_label = format!("Body ({} bytes):", self.state.body.len());
            self.draw_text(
                inner.x,
                y,
                &body_label,
                label_color,
                cp.bg,
                inner.right(),
                frame,
            );
            y += 1;

            // Reserve both body borders, importance, thread, ACK and status.
            let body_rows = (max_y.saturating_sub(y).saturating_sub(7)) as usize;
            let body_rows = body_rows.max(1);
            let lines = self.state.body_lines();
            let body_scroll = self.state.effective_body_scroll(body_rows, lines.len());

            let border_fg = if is_active {
                cp.active_border
            } else {
                cp.border
            };

            // Draw body border
            if y < max_y {
                self.draw_horizontal_border(inner.x, y, inner_w, border_fg, cp.bg, frame);
                y += 1;
            }

            for vi in 0..body_rows {
                if y >= max_y {
                    break;
                }
                let line_idx = body_scroll + vi;
                let line_text = lines.get(line_idx).unwrap_or(&"");
                let truncated = truncate_to_display_width(line_text, inner_w.saturating_sub(2));
                self.draw_text(
                    inner.x + 1,
                    y,
                    &truncated,
                    cp.value_fg,
                    cp.bg,
                    inner.right() - 1,
                    frame,
                );

                // Cursor in body
                if is_active && line_idx == self.state.body_cursor_line {
                    let cursor_x = inner.x
                        + 1
                        + display_width_up_to_char_index(line_text, self.state.body_cursor_col)
                            as u16;
                    if cursor_x < inner.right() - 1 {
                        self.set_cursor_cell(cursor_x, y, &cp, frame);
                    }
                }

                y += 1;
            }

            if y < max_y {
                self.draw_horizontal_border(inner.x, y, inner_w, border_fg, cp.bg, frame);
                y += 1;
            }

            // Placeholder
            if self.state.body.is_empty() && !is_active && body_rows > 0 {
                let placeholder_y = y.saturating_sub(body_rows as u16);
                self.draw_text(
                    inner.x + 1,
                    placeholder_y,
                    "Enter message body...",
                    cp.placeholder_fg,
                    cp.bg,
                    inner.right() - 1,
                    frame,
                );
            }
        }

        // ── Importance field ───────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::Importance;
            let label_color = if is_active {
                cp.active_border
            } else {
                cp.label_fg
            };
            self.draw_text(
                inner.x,
                y,
                "Importance: ",
                label_color,
                cp.bg,
                inner.right(),
                frame,
            );
            let imp_x = inner.x + 12;
            let imp_display = self.state.importance.display();
            let imp_color = self.state.importance.color(&tp);
            self.draw_text(
                imp_x,
                y,
                imp_display,
                imp_color,
                cp.bg,
                inner.right(),
                frame,
            );
            if is_active {
                let hint = "  (Space/Enter to cycle)";
                let hint_x = imp_x + imp_display.len() as u16;
                self.draw_text(hint_x, y, hint, cp.hint_fg, cp.bg, inner.right(), frame);
            }
            y += 1;
        }

        // ── Thread ID field ────────────────────────────────────
        if y < max_y {
            let is_active = self.state.active_field == ComposeField::ThreadId;
            let label_color = if is_active {
                cp.active_border
            } else {
                cp.label_fg
            };
            self.draw_text(
                inner.x,
                y,
                "Thread ID (optional): ",
                label_color,
                cp.bg,
                inner.right(),
                frame,
            );
            y += 1;

            if y < max_y {
                let display = if self.state.thread_id.is_empty() && !is_active {
                    "Leave empty for new thread"
                } else if self.state.thread_id.is_empty() {
                    ""
                } else {
                    &self.state.thread_id
                };
                let fg = if self.state.thread_id.is_empty() && !is_active {
                    cp.placeholder_fg
                } else {
                    cp.value_fg
                };
                let border_fg = if is_active {
                    cp.active_border
                } else {
                    cp.border
                };

                self.draw_bordered_line(inner.x, y, inner_w, display, fg, border_fg, cp.bg, frame);

                if is_active {
                    let cursor_x = inner.x
                        + 1
                        + display_width_up_to_char_index(
                            &self.state.thread_id,
                            self.state.thread_id_cursor,
                        ) as u16;
                    if cursor_x < inner.right() - 1 {
                        self.set_cursor_cell(cursor_x, y, &cp, frame);
                    }
                }
                y += 1;
            }
        }

        // ── Acknowledgement field ───────────────────────────────
        if y < max_y {
            let active = self.state.active_field == ComposeField::AckRequired;
            let value = if self.state.ack_required {
                "Acknowledgement: required"
            } else {
                "Acknowledgement: optional"
            };
            self.draw_text(
                inner.x,
                y,
                value,
                if active {
                    cp.active_border
                } else {
                    cp.value_fg
                },
                cp.bg,
                inner.right(),
                frame,
            );
            y += 1;
        }

        // ── Error / hints ──────────────────────────────────────
        if y < max_y {
            if let Some(err) = &self.state.error {
                self.draw_text(inner.x, y, err, cp.error_fg, cp.bg, inner.right(), frame);
            } else if self.state.sending {
                self.draw_text(
                    inner.x,
                    y,
                    "Sending... Esc closes the panel; delivery continues.",
                    cp.hint_fg,
                    cp.bg,
                    inner.right(),
                    frame,
                );
            } else if self.state.loading {
                self.draw_text(
                    inner.x,
                    y,
                    "Loading live project/recipient list...",
                    cp.hint_fg,
                    cp.bg,
                    inner.right(),
                    frame,
                );
            } else {
                let hint = self.field_hint();
                self.draw_text(inner.x, y, hint, cp.hint_fg, cp.bg, inner.right(), frame);
            }
        }
    }

    fn project_label(&self) -> String {
        self.state.selected_project().map_or_else(
            || "Project: choose with Left/Right or Space".to_string(),
            |project| format!("Project: {}", project.slug),
        )
    }

    fn empty_roster_hint(&self) -> &'static str {
        if self.state.loading {
            "Loading recipients..."
        } else if self.state.selected_project().is_none() {
            "Choose a project to load recipients"
        } else if self.state.recipient_filter.is_empty() {
            "No active recipients in this project"
        } else {
            "No recipients match this filter"
        }
    }

    fn field_hint(&self) -> &'static str {
        match self.state.active_field {
            ComposeField::Project => "Left/Right: project | Ctrl+R: reload | Tab: next",
            ComposeField::Recipients => "Space: select | Ctrl+T: To/Cc/Bcc | Ctrl+R: reload",
            ComposeField::Importance => "Space/Enter: importance | Tab: next | Ctrl+Enter: send",
            ComposeField::AckRequired => "Space/Enter: toggle ACK | Tab: next | Ctrl+Enter: send",
            _ => "Tab: next field | Ctrl+Enter: send | Esc: cancel",
        }
    }

    /// Keep the focused editor and its project visible when the complete form
    /// cannot fit. Every field remains reachable through the same tab order.
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    fn render_compact(&self, area: Rect, cp: &ComposePalette, frame: &mut Frame<'_>) {
        let left = area.x + 1;
        let right = area.right() - 1;
        let top = area.y + 1;
        let bottom = area.bottom() - 1;
        let width = usize::from(right.saturating_sub(left));
        self.draw_text(
            left,
            top,
            &self.project_label(),
            cp.value_fg,
            cp.bg,
            right,
            frame,
        );
        if bottom.saturating_sub(top) < 4 {
            if top + 1 < bottom {
                self.draw_text(
                    left,
                    top + 1,
                    self.state.active_field.label(),
                    cp.active_border,
                    cp.bg,
                    right,
                    frame,
                );
            }
            return;
        }
        self.draw_text(
            left,
            top + 1,
            self.state.active_field.label(),
            cp.active_border,
            cp.bg,
            right,
            frame,
        );
        let mut y = top + 2;
        let content_bottom = bottom - 2;
        match self.state.active_field {
            ComposeField::Project => {
                if let Some(project) = self.state.selected_project() {
                    self.draw_text(
                        left,
                        y,
                        &project.human_key,
                        cp.value_fg,
                        cp.bg,
                        right,
                        frame,
                    );
                    y += 1;
                }
                if y < content_bottom {
                    let hint = format!(
                        "{} projects; Left/Right to choose",
                        self.state.available_projects.len()
                    );
                    self.draw_text(left, y, &hint, cp.hint_fg, cp.bg, right, frame);
                }
            }
            ComposeField::Recipients => {
                let filter = format!("Filter: {}", self.state.recipient_filter);
                self.draw_text(left, y, &filter, cp.hint_fg, cp.bg, right, frame);
                y += 1;
                let filtered = self.state.filtered_recipients();
                let rows = usize::from(content_bottom.saturating_sub(y));
                if filtered.is_empty() && y < content_bottom {
                    self.draw_text(
                        left,
                        y,
                        self.empty_roster_hint(),
                        cp.hint_fg,
                        cp.bg,
                        right,
                        frame,
                    );
                }
                let start = self
                    .state
                    .recipient_cursor
                    .saturating_sub(rows.saturating_sub(1));
                for (visible, &index) in filtered.iter().enumerate().skip(start).take(rows) {
                    let recipient = &self.state.recipients[index];
                    let line = format!(
                        "[{}] {} ({}){}",
                        if recipient.selected { "x" } else { " " },
                        recipient.name,
                        recipient.kind.label(),
                        if recipient.available {
                            ""
                        } else {
                            " [unavailable]"
                        },
                    );
                    self.draw_text(
                        left,
                        y,
                        &line,
                        if recipient.available {
                            cp.value_fg
                        } else {
                            cp.error_fg
                        },
                        if visible == self.state.recipient_cursor {
                            cp.selected_recipient_bg
                        } else {
                            cp.bg
                        },
                        right,
                        frame,
                    );
                    y += 1;
                }
            }
            ComposeField::Subject | ComposeField::ThreadId => {
                let (value, cursor) = if self.state.active_field == ComposeField::Subject {
                    (&self.state.subject, self.state.subject_cursor)
                } else {
                    (&self.state.thread_id, self.state.thread_id_cursor)
                };
                self.draw_text(left, y, value, cp.value_fg, cp.bg, right, frame);
                let cursor_x =
                    left.saturating_add(display_width_up_to_char_index(value, cursor) as u16);
                if cursor_x < right {
                    self.set_cursor_cell(cursor_x, y, cp, frame);
                }
            }
            ComposeField::Body => {
                let rows = usize::from(content_bottom.saturating_sub(y));
                let lines = self.state.body_lines();
                let scroll = self.state.effective_body_scroll(rows, lines.len());
                for (line_index, line) in lines.iter().enumerate().skip(scroll).take(rows) {
                    self.draw_text(
                        left,
                        y,
                        &truncate_to_display_width(line, width),
                        cp.value_fg,
                        cp.bg,
                        right,
                        frame,
                    );
                    if line_index == self.state.body_cursor_line {
                        let cursor_x = left.saturating_add(display_width_up_to_char_index(
                            line,
                            self.state.body_cursor_col,
                        ) as u16);
                        if cursor_x < right {
                            self.set_cursor_cell(cursor_x, y, cp, frame);
                        }
                    }
                    y += 1;
                }
            }
            ComposeField::Importance => self.draw_text(
                left,
                y,
                self.state.importance.display(),
                cp.value_fg,
                cp.bg,
                right,
                frame,
            ),
            ComposeField::AckRequired => self.draw_text(
                left,
                y,
                if self.state.ack_required {
                    "Required"
                } else {
                    "Optional"
                },
                cp.value_fg,
                cp.bg,
                right,
                frame,
            ),
        }
        let status = self.state.error.as_deref().unwrap_or_else(|| {
            if self.state.sending {
                "Sending; Esc closes, delivery continues"
            } else if self.state.loading {
                "Loading live project/recipient list..."
            } else {
                self.field_hint()
            }
        });
        self.draw_text(
            left,
            bottom - 2,
            status,
            if self.state.error.is_some() {
                cp.error_fg
            } else {
                cp.hint_fg
            },
            cp.bg,
            right,
            frame,
        );
        self.draw_text(
            left,
            bottom - 1,
            "Tab: next | Ctrl+Enter: send | Esc: close",
            cp.hint_fg,
            cp.bg,
            right,
            frame,
        );
    }

    // ── Drawing helpers ────────────────────────────────────────

    fn draw_border(&self, area: Rect, cp: &ComposePalette, frame: &mut Frame<'_>) {
        let right = area.right().saturating_sub(1);
        let bottom = area.bottom().saturating_sub(1);

        for col in area.x..=right {
            self.set_border_cell(col, area.y, cp, frame);
            self.set_border_cell(col, bottom, cp, frame);
        }
        for row in area.y..=bottom {
            self.set_border_cell(area.x, row, cp, frame);
            self.set_border_cell(right, row, cp, frame);
        }
    }

    #[allow(clippy::unused_self)]
    fn set_border_cell(&self, x: u16, y: u16, cp: &ComposePalette, frame: &mut Frame<'_>) {
        let mut cell = Cell::from_char(' ');
        cell.fg = cp.border;
        cell.bg = cp.border;
        frame.buffer.set_fast(x, y, cell);
    }

    #[allow(clippy::unused_self)]
    fn set_cursor_cell(&self, x: u16, y: u16, cp: &ComposePalette, frame: &mut Frame<'_>) {
        let mut cell = frame
            .buffer
            .get(x, y)
            .copied()
            .unwrap_or_else(|| Cell::from_char(' '));
        cell.bg = cp.active_border;
        cell.fg = cp.cursor_fg;
        frame.buffer.set_fast(x, y, cell);
    }

    #[allow(clippy::too_many_arguments, clippy::unused_self)]
    fn draw_text(
        &self,
        x: u16,
        y: u16,
        text: &str,
        fg: PackedRgba,
        bg: PackedRgba,
        max_x: u16,
        frame: &mut Frame<'_>,
    ) {
        let mut cell = Cell::from_char(' ');
        cell.fg = fg;
        cell.bg = bg;
        // Frame owns the grapheme pool and emits proper wide-cell tails.
        // Writing spaces over those tails would erase the glyph's lead cell.
        let max_x = max_x.min(frame.width());
        frame.print_text_clipped(x, y, text, cell, max_x);
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::unused_self,
        clippy::cast_possible_truncation
    )]
    fn draw_bordered_line(
        &self,
        x: u16,
        y: u16,
        width: usize,
        text: &str,
        fg: PackedRgba,
        border_fg: PackedRgba,
        bg: PackedRgba,
        frame: &mut Frame<'_>,
    ) {
        let right = x + width as u16;

        // Left border
        let mut cell = Cell::from_char('[');
        cell.fg = border_fg;
        cell.bg = bg;
        frame.buffer.set_fast(x, y, cell);

        // Content
        let content_width = width.saturating_sub(2);
        let visible_text = truncate_to_display_width(text, content_width);
        self.draw_text(
            x + 1,
            y,
            &visible_text,
            fg,
            bg,
            right.saturating_sub(1),
            frame,
        );
        let mut col = x + 1 + display_width(&visible_text) as u16;
        // Pad remaining
        while col < right.saturating_sub(1) {
            let mut c = Cell::from_char(' ');
            c.bg = bg;
            frame.buffer.set_fast(col, y, c);
            col += 1;
        }

        // Right border
        let mut cell = Cell::from_char(']');
        cell.fg = border_fg;
        cell.bg = bg;
        frame.buffer.set_fast(right.saturating_sub(1), y, cell);
    }

    #[allow(clippy::unused_self, clippy::cast_possible_truncation)]
    fn draw_horizontal_border(
        &self,
        x: u16,
        y: u16,
        width: usize,
        fg: PackedRgba,
        bg: PackedRgba,
        frame: &mut Frame<'_>,
    ) {
        for col in x..x + width as u16 {
            let mut cell = Cell::from_char('-');
            cell.fg = fg;
            cell.bg = bg;
            frame.buffer.set_fast(col, y, cell);
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code)
    }

    fn make_key_ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code).with_modifiers(Modifiers::CTRL)
    }

    fn state_with_agents(names: &[&str]) -> ComposeState {
        let mut s = ComposeState::new();
        s.set_available_projects(vec![project(1)]);
        s.set_available_agents(names.iter().map(std::string::ToString::to_string).collect());
        s
    }

    fn project(id: i64) -> ComposeProject {
        ComposeProject {
            id,
            slug: format!("project-{id}"),
            human_key: format!("/workspace/project-{id}"),
        }
    }

    fn unicode_compose_state(field: ComposeField, text: &str, cursor: usize) -> ComposeState {
        let mut state = ComposeState::new();
        state.active_field = field;
        match field {
            ComposeField::Subject => {
                state.subject = text.to_string();
                state.subject_cursor = cursor;
            }
            ComposeField::ThreadId => {
                state.thread_id = text.to_string();
                state.thread_id_cursor = cursor;
            }
            ComposeField::Body => {
                state.body = text.to_string();
                state.body_cursor_col = cursor;
            }
            _ => panic!("text field required"),
        }
        state
    }

    fn unicode_compose_text_and_cursor(state: &ComposeState) -> (&str, usize) {
        match state.active_field {
            ComposeField::Subject => (&state.subject, state.subject_cursor),
            ComposeField::ThreadId => (&state.thread_id, state.thread_id_cursor),
            ComposeField::Body => (&state.body, state.body_cursor_col),
            _ => panic!("text field required"),
        }
    }

    #[test]
    fn unicode_compose_moves_and_deletes_whole_graphemes() {
        for field in [
            ComposeField::Subject,
            ComposeField::ThreadId,
            ComposeField::Body,
        ] {
            for cluster in ["e\u{0301}", "👩\u{200d}💻", "🇺🇸", "👍🏽", "界"] {
                let text = format!("A{cluster}B");
                let after_cluster = 1 + cluster.chars().count();
                let mut state = unicode_compose_state(field, &text, 1);
                state.handle_key(&make_key(KeyCode::Right));
                assert_eq!(
                    unicode_compose_text_and_cursor(&state),
                    (text.as_str(), after_cluster)
                );
                state.handle_key(&make_key(KeyCode::Left));
                assert_eq!(unicode_compose_text_and_cursor(&state), (text.as_str(), 1));
                assert_eq!(
                    state.handle_key(&make_key(KeyCode::Delete)),
                    ComposeAction::Consumed
                );
                assert_eq!(unicode_compose_text_and_cursor(&state), ("AB", 1));
                assert!(state.dirty);

                let mut state = unicode_compose_state(field, &text, after_cluster);
                state.handle_key(&make_key(KeyCode::Backspace));
                assert_eq!(unicode_compose_text_and_cursor(&state), ("AB", 1));
                assert!(state.dirty);
            }
        }
    }

    #[test]
    fn unicode_compose_insertions_and_stale_cursors_stay_on_boundaries() {
        for field in [
            ComposeField::Subject,
            ComposeField::ThreadId,
            ComposeField::Body,
        ] {
            let mut state = unicode_compose_state(field, "e!", 1);
            state.handle_key(&make_key(KeyCode::Char('\u{0301}')));
            assert_eq!(unicode_compose_text_and_cursor(&state), ("e\u{0301}!", 2));
            state.handle_key(&make_key(KeyCode::Left));
            assert_eq!(unicode_compose_text_and_cursor(&state).1, 0);
            state.handle_key(&make_key(KeyCode::Right));
            state.handle_key(&make_key(KeyCode::Backspace));
            assert_eq!(unicode_compose_text_and_cursor(&state), ("!", 0));

            let mut state = unicode_compose_state(field, "👩💻!", 1);
            state.handle_key(&make_key(KeyCode::Char('\u{200d}')));
            assert_eq!(
                unicode_compose_text_and_cursor(&state),
                ("👩\u{200d}💻!", 3)
            );
            state.handle_key(&make_key(KeyCode::Backspace));
            assert_eq!(unicode_compose_text_and_cursor(&state), ("!", 0));

            // A stale externally supplied scalar offset can point inside a
            // cluster; normalize it before deleting, leaving no orphan mark.
            let mut state = unicode_compose_state(field, "Ae\u{0301}B", 2);
            state.handle_key(&make_key(KeyCode::Delete));
            assert_eq!(unicode_compose_text_and_cursor(&state), ("AB", 1));
        }
    }

    #[test]
    fn unicode_compose_body_delete_joins_lines_and_backspace_preserves_clusters() {
        let mut state = unicode_compose_state(ComposeField::Body, "e\u{0301}\n👩\u{200d}💻Z", 2);
        state.handle_key(&make_key(KeyCode::Delete));
        assert_eq!(state.body, "e\u{0301}👩\u{200d}💻Z");
        assert_eq!((state.body_cursor_line, state.body_cursor_col), (0, 2));
        state.handle_key(&make_key(KeyCode::Delete));
        assert_eq!(state.body, "e\u{0301}Z");
        state.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(state.body, "Z");
        assert_eq!(state.body_cursor_col, 0);

        let mut state = unicode_compose_state(ComposeField::Body, "e\u{0301}\n界", 0);
        state.body_cursor_line = 1;
        state.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(state.body, "e\u{0301}界");
        assert_eq!((state.body_cursor_line, state.body_cursor_col), (0, 2));
        state.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(state.body, "界");
        assert_eq!(state.body_cursor_col, 0);
    }

    #[test]
    fn unicode_compose_vertical_navigation_uses_display_columns() {
        let mut state = unicode_compose_state(ComposeField::Body, "A界e\u{0301}Z\nabcdef", 4);
        state.handle_key(&make_key(KeyCode::Down));
        assert_eq!((state.body_cursor_line, state.body_cursor_col), (1, 4));
        state.handle_key(&make_key(KeyCode::Up));
        assert_eq!((state.body_cursor_line, state.body_cursor_col), (0, 4));

        state.body_cursor_line = 1;
        state.body_cursor_col = 2;
        state.handle_key(&make_key(KeyCode::Up));
        // Column two falls inside the CJK glyph: stop before it, not in its
        // continuation cell or in the following combining sequence.
        assert_eq!((state.body_cursor_line, state.body_cursor_col), (0, 1));
    }

    #[test]
    fn unicode_compose_recipient_backspace_and_subject_limit_remain_correct() {
        let mut state = ComposeState::new();
        state.active_field = ComposeField::Recipients;
        state.recipient_filter = "Ae\u{0301}".to_string();
        state.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(state.recipient_filter, "A");

        let subject = format!("{}e", "a".repeat(MAX_SUBJECT_LEN - 1));
        let mut state = unicode_compose_state(ComposeField::Subject, &subject, MAX_SUBJECT_LEN);
        state.handle_key(&make_key(KeyCode::Char('\u{0301}')));
        assert_eq!(state.subject, subject);
        assert_eq!(state.subject_cursor, MAX_SUBJECT_LEN);
        assert!(
            !state.dirty,
            "grapheme editing must retain the scalar length limit"
        );
    }

    #[test]
    fn compose_cursor_and_clipping_match_emoji_and_cjk_cell_widths() {
        for cluster in ["⚠️", "❤️", "👨‍👩‍👧‍👦", "界"] {
            let width = ftui::text::display_width(cluster);
            let text = format!("{cluster}!");
            let end = cluster.chars().count();
            assert_eq!(display_width_up_to_char_index(&text, end), width);
            assert_eq!(char_index_at_display_column(&text, width), end);
            assert_eq!(truncate_to_display_width(&text, width), cluster);
            assert_eq!(truncate_to_display_width(&text, width - 1), "");
        }
        // A stale scalar cursor inside the variation sequence belongs at its
        // start. The old per-character sum incorrectly advanced a column.
        let old_column = ftui::core::text_width::char_width('⚠').max(1);
        assert_ne!(old_column, 0);
        assert_eq!(display_width_up_to_char_index("⚠️", 1), 0);
    }

    #[test]
    fn unicode_compose_measurement_and_clipping_preserve_clusters() {
        let text = "Ae\u{0301}👩\u{200d}💻界Z";
        assert_eq!(display_width(text), 7);
        assert_eq!(display_width_up_to_char_index(text, 2), 1);
        assert_eq!(display_width_up_to_char_index(text, 3), 2);
        assert_eq!(display_width_up_to_char_index(text, 6), 4);
        assert_eq!(truncate_to_display_width(text, 2), "Ae\u{0301}");
        assert_eq!(truncate_to_display_width(text, 3), "Ae\u{0301}");
        assert_eq!(truncate_to_display_width(text, 4), "Ae\u{0301}👩\u{200d}💻");
        assert_eq!(truncate_to_display_width(text, 5), "Ae\u{0301}👩\u{200d}💻");
        assert_eq!(
            truncate_to_display_width(text, 6),
            "Ae\u{0301}👩\u{200d}💻界"
        );
    }

    #[test]
    fn unicode_compose_rendering_keeps_graphemes_and_wide_cell_tails() {
        let state = ComposeState::new();
        let panel = ComposePanel::new(&state);
        let cp = compose_palette();
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(8, 2, &mut pool);
        let text = "Ae\u{0301}👩\u{200d}💻界Z";
        panel.draw_text(0, 0, text, cp.value_fg, cp.bg, 8, &mut frame);
        for (column, cluster) in [(1, "e\u{0301}"), (2, "👩\u{200d}💻"), (4, "界")] {
            let id = frame
                .buffer
                .get(column, 0)
                .unwrap()
                .content
                .grapheme_id()
                .unwrap();
            assert_eq!(frame.pool.get(id), Some(cluster));
        }
        assert!(frame.buffer.get(3, 0).unwrap().is_continuation());
        assert!(frame.buffer.get(5, 0).unwrap().is_continuation());
        assert_eq!(frame.buffer.get(6, 0).unwrap().content.as_char(), Some('Z'));

        panel.set_cursor_cell(2, 0, &cp, &mut frame);
        assert!(frame.buffer.get(3, 0).unwrap().is_continuation());

        panel.draw_text(0, 1, text, cp.value_fg, cp.bg, 3, &mut frame);
        let accent = frame
            .buffer
            .get(1, 1)
            .unwrap()
            .content
            .grapheme_id()
            .unwrap();
        assert_eq!(frame.pool.get(accent), Some("e\u{0301}"));
        assert!(frame.buffer.get(2, 1).unwrap().content.is_empty());
    }

    #[test]
    fn display_width_up_to_char_index_counts_wide_chars() {
        let text = "A界B";
        assert_eq!(display_width_up_to_char_index(text, 0), 0);
        assert_eq!(display_width_up_to_char_index(text, 1), 1);
        assert_eq!(display_width_up_to_char_index(text, 2), 3);
        assert_eq!(display_width_up_to_char_index(text, 3), 4);
    }

    #[test]
    fn truncate_to_display_width_respects_wide_chars() {
        let text = "A界B";
        assert_eq!(truncate_to_display_width(text, 0), "");
        assert_eq!(truncate_to_display_width(text, 1), "A");
        assert_eq!(truncate_to_display_width(text, 2), "A");
        assert_eq!(truncate_to_display_width(text, 3), "A界");
        assert_eq!(truncate_to_display_width(text, 4), "A界B");
    }

    #[test]
    fn effective_body_scroll_keeps_cursor_visible_near_end() {
        let mut s = ComposeState::new();
        s.body = "0\n1\n2\n3\n4".into();
        s.body_cursor_line = 4;
        assert_eq!(s.effective_body_scroll(3, s.body_lines().len()), 2);
    }

    #[test]
    fn effective_body_scroll_clamps_stale_scroll_above_cursor() {
        let mut s = ComposeState::new();
        s.body = "0\n1\n2\n3\n4".into();
        s.body_scroll = 4;
        s.body_cursor_line = 1;
        assert_eq!(s.effective_body_scroll(3, s.body_lines().len()), 1);
    }

    // ── ComposeField ───────────────────────────────────────────

    #[test]
    fn field_next_cycles_through_all() {
        let mut f = ComposeField::Recipients;
        let mut visited = vec![f];
        for _ in 0..ComposeField::ALL.len() {
            f = f.next();
            visited.push(f);
        }
        assert_eq!(visited.first(), visited.last());
        assert_eq!(visited.len(), ComposeField::ALL.len() + 1);
    }

    #[test]
    fn field_prev_cycles_through_all() {
        let mut f = ComposeField::Recipients;
        let mut visited = vec![f];
        for _ in 0..ComposeField::ALL.len() {
            f = f.prev();
            visited.push(f);
        }
        assert_eq!(visited.first(), visited.last());
    }

    #[test]
    fn field_next_prev_roundtrip() {
        for &f in ComposeField::ALL {
            assert_eq!(f.next().prev(), f);
            assert_eq!(f.prev().next(), f);
        }
    }

    #[test]
    fn field_labels_non_empty() {
        for &f in ComposeField::ALL {
            assert_ne!(f.label(), "");
        }
    }

    // ── Importance ─────────────────────────────────────────────

    #[test]
    fn importance_cycle_wraps() {
        let mut imp = Importance::Low;
        for _ in 0..Importance::ALL.len() {
            imp = imp.cycle_next();
        }
        assert_eq!(imp, Importance::Low);
    }

    #[test]
    fn importance_as_str_values() {
        assert_eq!(Importance::Low.as_str(), "low");
        assert_eq!(Importance::Normal.as_str(), "normal");
        assert_eq!(Importance::High.as_str(), "high");
        assert_eq!(Importance::Urgent.as_str(), "urgent");
    }

    #[test]
    fn importance_display_values() {
        assert_eq!(Importance::Urgent.display(), "URGENT");
        assert_eq!(Importance::Normal.display(), "Normal");
    }

    // ── RecipientKind ──────────────────────────────────────────

    #[test]
    fn recipient_kind_cycles() {
        assert_eq!(RecipientKind::To.cycle(), RecipientKind::Cc);
        assert_eq!(RecipientKind::Cc.cycle(), RecipientKind::Bcc);
        assert_eq!(RecipientKind::Bcc.cycle(), RecipientKind::To);
    }

    // ── ComposeState basics ────────────────────────────────────

    #[test]
    fn new_state_is_clean() {
        let s = ComposeState::new();
        assert_eq!(s.active_field, ComposeField::Project);
        assert!(s.selected_project().is_none());
        assert!(!s.dirty);
        assert!(!s.sending);
        assert!(!s.loading);
        assert!(!s.ack_required);
        assert_eq!(s.subject, "");
        assert_eq!(s.body, "");
        assert_eq!(s.importance, Importance::Normal);
        assert!(!s.has_unsaved_changes());
    }

    #[test]
    fn reply_to_preselects_agent() {
        let s = ComposeState::reply_to("GoldHawk");
        assert_eq!(s.recipients.len(), 1);
        assert!(s.recipients[0].selected);
        assert_eq!(s.recipients[0].name, "GoldHawk");
        assert_eq!(s.active_field, ComposeField::Subject);
    }

    #[test]
    fn set_available_agents_preserves_selections() {
        let mut s = state_with_agents(&["Red", "Blue", "Green"]);
        s.recipients[1].selected = true; // Select Blue
        s.recipients[1].kind = RecipientKind::Cc;

        // Re-set with different order
        s.set_available_agents(vec![
            "Green".into(),
            "Blue".into(),
            "Red".into(),
            "Gold".into(),
        ]);
        assert_eq!(s.recipients.len(), 4);
        let blue = s.recipients.iter().find(|r| r.name == "Blue").unwrap();
        assert!(blue.selected);
        assert_eq!(blue.kind, RecipientKind::Cc);
        let gold = s.recipients.iter().find(|r| r.name == "Gold").unwrap();
        assert!(!gold.selected);
    }

    #[test]
    fn projects_require_a_choice_unless_exactly_one_is_available() {
        let mut s = ComposeState::new();
        s.set_available_projects(vec![project(1), project(2)]);
        assert!(s.selected_project().is_none());
        assert_eq!(
            s.handle_key(&make_key(KeyCode::Right)),
            ComposeAction::ProjectChanged
        );
        assert_eq!(s.selected_project(), Some(&project(1)));
        assert_eq!(
            s.handle_key(&make_key(KeyCode::Left)),
            ComposeAction::ProjectChanged
        );
        assert_eq!(s.selected_project(), Some(&project(2)));

        let mut single = ComposeState::new();
        single.set_available_projects(vec![project(1)]);
        assert_eq!(single.selected_project(), Some(&project(1)));
        assert_eq!(
            single.handle_key(&make_key(KeyCode::Enter)),
            ComposeAction::Consumed
        );
    }

    #[test]
    fn project_switch_discards_old_scope_but_keeps_the_message_draft() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox"]);
        s.set_available_projects(vec![project(1), project(2)]);
        s.recipients[0].selected = true;
        s.recipients[0].kind = RecipientKind::Bcc;
        s.recipient_filter = "Gold".into();
        s.recipient_cursor = 1;
        s.subject = "Keep this subject".into();
        s.body = "Keep this body".into();
        s.importance = Importance::Urgent;
        s.ack_required = true;
        s.thread_id = "project-one-thread".into();
        s.thread_id_cursor = s.thread_id.len();

        assert!(s.set_selected_project(&project(2)));
        assert!(s.recipients.is_empty());
        assert_eq!(s.recipient_filter, "");
        assert_eq!(s.recipient_cursor, 0);
        assert_eq!(s.thread_id, "");
        assert_eq!(s.thread_id_cursor, 0);
        assert_eq!(s.subject, "Keep this subject");
        assert_eq!(s.body, "Keep this body");
        assert_eq!(s.importance, Importance::Urgent);
        assert!(s.ack_required);

        s.set_available_agents(vec!["GoldHawk".into()]);
        assert!(!s.recipients[0].selected);
        assert_eq!(s.recipients[0].kind, RecipientKind::To);
        assert!(s.build_envelope().unwrap_err().contains("recipient"));
    }

    #[test]
    fn project_refresh_preserves_only_the_exact_selected_identity() {
        let mut s = state_with_agents(&["GoldHawk"]);
        s.recipients[0].selected = true;
        s.recipients[0].kind = RecipientKind::Cc;
        s.thread_id = "keep-thread".into();
        s.set_available_projects(vec![project(2), project(1)]);
        assert_eq!(s.selected_project(), Some(&project(1)));
        assert!(s.recipients[0].selected);
        assert_eq!(s.recipients[0].kind, RecipientKind::Cc);
        assert_eq!(s.thread_id, "keep-thread");

        let mut wrong_identity = project(1);
        wrong_identity.human_key = "/workspace/different-project".into();
        assert!(!s.set_selected_project(&wrong_identity));
        assert_eq!(s.selected_project(), Some(&project(1)));
    }

    #[test]
    fn vanished_project_never_auto_selects_a_remaining_project_on_retry() {
        let mut s = state_with_agents(&["GoldHawk"]);
        s.recipients[0].selected = true;
        s.subject = "Retain this draft".into();
        s.body = "Retain this body".into();
        for _ in 0..2 {
            s.set_available_projects(vec![project(2)]);
            assert!(s.selected_project().is_none());
            assert!(s.build_envelope().is_err());
        }
        assert_eq!(s.subject, "Retain this draft");
        assert!(s.recipients.is_empty());
        assert_eq!(
            s.handle_key(&make_key(KeyCode::Right)),
            ComposeAction::ProjectChanged
        );
        assert_eq!(s.selected_project(), Some(&project(2)));
    }

    #[test]
    fn roster_refresh_retains_unavailable_selected_targets_and_addressing() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox", "RedLake"]);
        for (recipient, kind) in
            s.recipients
                .iter_mut()
                .zip([RecipientKind::To, RecipientKind::Cc, RecipientKind::Bcc])
        {
            recipient.selected = true;
            recipient.kind = kind;
        }
        s.subject = "All intended recipients".into();
        s.body = "Do not silently drop missing recipients".into();

        s.set_available_agents(vec!["GoldHawk".into()]);
        assert_eq!(s.to_recipients(), vec!["GoldHawk"]);
        assert_eq!(s.cc_recipients(), vec!["SilverFox"]);
        assert_eq!(s.bcc_recipients(), vec!["RedLake"]);
        assert!(s.build_envelope().unwrap_err().contains("unavailable"));
        assert!(!s.recipients[1].available);

        s.recipient_cursor = 1;
        s.toggle_recipient();
        assert!(!s.recipients[1].selected);
        s.toggle_recipient();
        assert!(!s.recipients[1].selected);
        s.select_all_recipients();
        assert!(!s.recipients[1].selected);

        s.set_available_agents(vec!["GoldHawk".into(), "RedLake".into()]);
        let envelope = s.build_envelope().unwrap();
        assert_eq!(envelope.to, vec!["GoldHawk"]);
        assert_eq!(envelope.cc, Vec::<String>::new());
        assert_eq!(envelope.bcc, vec!["RedLake"]);
    }

    #[test]
    fn authoritative_roster_deduplicates_case_insensitive_names() {
        let mut s = state_with_agents(&["GoldHawk", "goldhawk", "", "SilverFox"]);
        assert_eq!(s.recipients.len(), 2);
        s.recipients[0].selected = true;
        s.recipients[0].kind = RecipientKind::Bcc;
        s.set_available_agents(vec!["GOLDHAWK".into(), "goldhawk".into()]);
        assert_eq!(s.recipients.len(), 1);
        assert_eq!(s.bcc_recipients(), vec!["GOLDHAWK"]);
    }

    #[test]
    fn validation_rejects_unscoped_or_loading_drafts() {
        let mut s = ComposeState::reply_to("GoldHawk");
        s.subject = "Scoped draft".into();
        s.body = "Body".into();
        assert!(s.build_envelope().unwrap_err().contains("project"));
        s.set_available_agents(vec!["SilverFox".into()]);
        assert_eq!(s.recipients[0].name, "GoldHawk");

        s.set_available_projects(vec![project(1)]);
        s.set_available_agents(vec!["GoldHawk".into()]);
        s.recipients[0].selected = true;
        s.loading = true;
        assert!(s.build_envelope().unwrap_err().contains("loading"));
        s.toggle_recipient();
        assert!(s.recipients[0].selected);
        s.loading = false;
        assert!(s.build_envelope().is_ok());
    }

    #[test]
    fn pending_send_blocks_every_edit_and_duplicate_submission() {
        let mut s = state_with_agents(&["GoldHawk"]);
        s.set_available_projects(vec![project(1), project(2)]);
        s.recipients[0].selected = true;
        s.subject = "Frozen subject".into();
        s.body = "Frozen body".into();
        let original = s.build_envelope().unwrap();
        s.sending = true;

        for &field in ComposeField::ALL {
            s.active_field = field;
            for key in [
                make_key(KeyCode::Char('x')),
                make_key(KeyCode::Char(' ')),
                make_key(KeyCode::Backspace),
                make_key(KeyCode::Right),
                make_key_ctrl(KeyCode::Enter),
                make_key_ctrl(KeyCode::Char('r')),
            ] {
                assert_eq!(s.handle_key(&key), ComposeAction::Consumed);
            }
        }
        assert!(!s.set_selected_project(&project(2)));
        s.set_available_projects(vec![project(2)]);
        s.set_available_agents(vec!["SilverFox".into()]);
        s.clear_all_recipients();
        s.cycle_recipient_kind();
        assert!(s.build_envelope().unwrap_err().contains("in progress"));
        assert_eq!(
            s.handle_key(&make_key(KeyCode::Escape)),
            ComposeAction::Close
        );

        s.sending = false;
        assert_eq!(s.build_envelope().unwrap(), original);
    }

    #[test]
    fn acknowledgement_toggle_and_roster_reload_are_explicit_actions() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::AckRequired;
        assert_eq!(
            s.handle_key(&make_key(KeyCode::Char(' '))),
            ComposeAction::Consumed
        );
        assert!(s.ack_required);
        assert!(s.has_unsaved_changes());
        s.handle_key(&make_key(KeyCode::Enter));
        assert!(!s.ack_required);

        s.loading = true;
        assert_eq!(
            s.handle_key(&make_key_ctrl(KeyCode::Char('r'))),
            ComposeAction::Reload
        );
    }

    // ── Recipient filtering ────────────────────────────────────

    #[test]
    fn filter_narrows_recipient_list() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox", "GreenLake"]);
        s.recipient_filter = "g".into();
        let filtered = s.filtered_recipients();
        assert_eq!(filtered.len(), 2); // GoldHawk, GreenLake
    }

    #[test]
    fn filter_is_case_insensitive() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox"]);
        s.recipient_filter = "GOLD".into();
        let filtered = s.filtered_recipients();
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn empty_filter_shows_all() {
        let s = state_with_agents(&["A", "B", "C"]);
        assert_eq!(s.filtered_recipients().len(), 3);
    }

    // ── Toggle/select/clear ────────────────────────────────────

    #[test]
    fn toggle_recipient_selects_and_deselects() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox"]);
        s.recipient_cursor = 0;
        s.toggle_recipient();
        assert!(s.recipients[0].selected);
        assert!(s.dirty);

        s.toggle_recipient();
        assert!(!s.recipients[0].selected);
    }

    #[test]
    fn select_all_and_clear_all() {
        let mut s = state_with_agents(&["A", "B", "C"]);
        s.select_all_recipients();
        assert!(s.recipients.iter().all(|r| r.selected));

        s.clear_all_recipients();
        assert!(s.recipients.iter().all(|r| !r.selected));
    }

    // ── Recipient extraction ───────────────────────────────────

    #[test]
    fn to_cc_bcc_extraction() {
        let mut s = state_with_agents(&["A", "B", "C", "D"]);
        s.recipients[0].selected = true;
        s.recipients[0].kind = RecipientKind::To;
        s.recipients[1].selected = true;
        s.recipients[1].kind = RecipientKind::Cc;
        s.recipients[2].selected = true;
        s.recipients[2].kind = RecipientKind::Bcc;
        // D not selected

        assert_eq!(s.to_recipients(), vec!["A"]);
        assert_eq!(s.cc_recipients(), vec!["B"]);
        assert_eq!(s.bcc_recipients(), vec!["C"]);
    }

    // ── Validation ─────────────────────────────────────────────

    #[test]
    fn validate_requires_recipient() {
        let mut s = state_with_agents(&[]);
        s.subject = "Hello".into();
        s.body = "World".into();
        assert!(s.validate().is_err());
        assert!(s.error.as_ref().unwrap().contains("recipient"));
    }

    #[test]
    fn validate_requires_subject() {
        let mut s = state_with_agents(&["A"]);
        s.recipients[0].selected = true;
        s.body = "World".into();
        assert!(s.validate().is_err());
        assert!(s.error.as_ref().unwrap().contains("Subject"));
    }

    #[test]
    fn validate_requires_body() {
        let mut s = state_with_agents(&["A"]);
        s.recipients[0].selected = true;
        s.subject = "Hello".into();
        assert!(s.validate().is_err());
        assert!(s.error.as_ref().unwrap().contains("Body"));
    }

    #[test]
    fn validate_subject_length() {
        let mut s = state_with_agents(&["A"]);
        s.recipients[0].selected = true;
        s.subject = "x".repeat(MAX_SUBJECT_LEN + 1);
        s.body = "body".into();
        assert!(s.validate().is_err());
        assert!(s.error.as_ref().unwrap().contains("too long"));
    }

    #[test]
    fn validate_success() {
        let mut s = state_with_agents(&["A"]);
        s.recipients[0].selected = true;
        s.subject = "Hello".into();
        s.body = "World".into();
        assert!(s.validate().is_ok());
        assert!(s.error.is_none());
    }

    // ── Key handling: global ───────────────────────────────────

    #[test]
    fn ctrl_enter_produces_send() {
        let mut s = ComposeState::new();
        let action = s.handle_key(&make_key_ctrl(KeyCode::Enter));
        assert_eq!(action, ComposeAction::Send);
    }

    #[test]
    fn esc_on_clean_state_produces_close() {
        let mut s = ComposeState::new();
        let action = s.handle_key(&make_key(KeyCode::Escape));
        assert_eq!(action, ComposeAction::Close);
    }

    #[test]
    fn esc_on_dirty_state_produces_confirm_close() {
        let mut s = ComposeState::new();
        s.subject = "something".into();
        let action = s.handle_key(&make_key(KeyCode::Escape));
        assert_eq!(action, ComposeAction::ConfirmClose);
    }

    #[test]
    fn tab_advances_field() {
        let mut s = ComposeState::new();
        assert_eq!(s.active_field, ComposeField::Project);
        s.handle_key(&make_key(KeyCode::Tab));
        assert_eq!(s.active_field, ComposeField::Recipients);
        s.handle_key(&make_key(KeyCode::Tab));
        assert_eq!(s.active_field, ComposeField::Subject);
        s.handle_key(&make_key(KeyCode::Tab));
        assert_eq!(s.active_field, ComposeField::Body);
    }

    #[test]
    fn backtab_goes_to_previous_field() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.handle_key(&make_key(KeyCode::BackTab));
        assert_eq!(s.active_field, ComposeField::Subject);
    }

    // ── Key handling: subject ──────────────────────────────────

    #[test]
    fn subject_typing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.handle_key(&make_key(KeyCode::Char('H')));
        s.handle_key(&make_key(KeyCode::Char('i')));
        assert_eq!(s.subject, "Hi");
        assert_eq!(s.subject_cursor, 2);
        assert!(s.dirty);
    }

    #[test]
    fn subject_backspace() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "Hello".into();
        s.subject_cursor = 5;
        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.subject, "Hell");
        assert_eq!(s.subject_cursor, 4);
    }

    #[test]
    fn subject_cursor_navigation() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "Hello".into();
        s.subject_cursor = 3;

        s.handle_key(&make_key(KeyCode::Home));
        assert_eq!(s.subject_cursor, 0);

        s.handle_key(&make_key(KeyCode::End));
        assert_eq!(s.subject_cursor, 5);

        s.handle_key(&make_key(KeyCode::Left));
        assert_eq!(s.subject_cursor, 4);

        s.handle_key(&make_key(KeyCode::Right));
        assert_eq!(s.subject_cursor, 5);
    }

    #[test]
    fn subject_respects_max_length() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "x".repeat(MAX_SUBJECT_LEN);
        s.subject_cursor = MAX_SUBJECT_LEN;
        s.handle_key(&make_key(KeyCode::Char('a')));
        assert_eq!(s.subject.len(), MAX_SUBJECT_LEN);
    }

    // ── Key handling: body ─────────────────────────────────────

    #[test]
    fn body_typing_and_newline() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.handle_key(&make_key(KeyCode::Char('a')));
        s.handle_key(&make_key(KeyCode::Char('b')));
        s.handle_key(&make_key(KeyCode::Enter));
        s.handle_key(&make_key(KeyCode::Char('c')));
        assert_eq!(s.body, "ab\nc");
        assert_eq!(s.body_cursor_line, 1);
        assert_eq!(s.body_cursor_col, 1);
    }

    #[test]
    fn body_cursor_up_down() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "line1\nline2\nline3".into();
        s.body_cursor_line = 1;
        s.body_cursor_col = 3;

        s.handle_key(&make_key(KeyCode::Up));
        assert_eq!(s.body_cursor_line, 0);
        assert_eq!(s.body_cursor_col, 3);

        s.handle_key(&make_key(KeyCode::Down));
        assert_eq!(s.body_cursor_line, 1);
    }

    #[test]
    fn body_cursor_clamps_to_shorter_line() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "long line\nhi".into();
        s.body_cursor_line = 0;
        s.body_cursor_col = 8; // past end of "hi"

        s.handle_key(&make_key(KeyCode::Down));
        assert_eq!(s.body_cursor_line, 1);
        assert_eq!(s.body_cursor_col, 2); // clamped to len of "hi"
    }

    // ── Key handling: importance ────────────────────────────────

    #[test]
    fn importance_cycles_on_space() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Importance;
        assert_eq!(s.importance, Importance::Normal);

        s.handle_key(&make_key(KeyCode::Char(' ')));
        assert_eq!(s.importance, Importance::High);

        s.handle_key(&make_key(KeyCode::Char(' ')));
        assert_eq!(s.importance, Importance::Urgent);
    }

    // ── Key handling: recipients ────────────────────────────────

    #[test]
    fn recipient_navigation_and_toggle() {
        let mut s = state_with_agents(&["A", "B", "C"]);
        s.active_field = ComposeField::Recipients;

        s.handle_key(&make_key(KeyCode::Down));
        assert_eq!(s.recipient_cursor, 1);

        s.handle_key(&make_key(KeyCode::Char(' ')));
        assert!(s.recipients[1].selected);

        s.handle_key(&make_key(KeyCode::Up));
        assert_eq!(s.recipient_cursor, 0);
    }

    #[test]
    fn recipient_filter_typing() {
        let mut s = state_with_agents(&["GoldHawk", "SilverFox"]);
        s.active_field = ComposeField::Recipients;
        s.handle_key(&make_key(KeyCode::Char('g')));
        assert_eq!(s.recipient_filter, "g");
        assert_eq!(s.filtered_recipients().len(), 1);

        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.recipient_filter, "");
        assert_eq!(s.filtered_recipients().len(), 2);
    }

    #[test]
    fn recipient_ctrl_t_cycles_kind() {
        let mut s = state_with_agents(&["A"]);
        s.active_field = ComposeField::Recipients;
        s.recipients[0].selected = true;
        s.handle_key(&make_key_ctrl(KeyCode::Char('t')));
        assert_eq!(s.recipients[0].kind, RecipientKind::Cc);
    }

    // ── Body offset calculation ────────────────────────────────

    #[test]
    fn body_offset_basic() {
        let mut s = ComposeState::new();
        s.body = "abc\ndef".into();
        s.body_cursor_line = 0;
        s.body_cursor_col = 2;
        assert_eq!(s.body_offset(), 2);

        s.body_cursor_line = 1;
        s.body_cursor_col = 1;
        assert_eq!(s.body_offset(), 5); // "abc\n" = 4, then 'd' at 4, 'e' cursor at 5
    }

    // ── Rendering ──────────────────────────────────────────────

    #[test]
    fn overlay_area_centered() {
        let terminal = Rect::new(0, 0, 100, 50);
        let area = ComposePanel::overlay_area(terminal);
        assert_eq!(area.width, 70);
        assert_eq!(area.height, 40);
        assert_eq!(area.x, 15);
        assert_eq!(area.y, 5);
    }

    #[test]
    fn overlay_area_minimum_size() {
        let terminal = Rect::new(0, 0, 30, 10);
        let area = ComposePanel::overlay_area(terminal);
        assert!(area.width >= 21);
        assert!(area.height >= 8);
    }

    #[test]
    fn render_does_not_panic() {
        let state = ComposeState::new();
        let panel = ComposePanel::new(&state);
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 24, &mut pool);
        let terminal = Rect::new(0, 0, 80, 24);
        panel.render(terminal, &mut frame, &shared);
    }

    #[test]
    fn render_with_content_does_not_panic() {
        let mut state = state_with_agents(&["GoldHawk", "SilverFox", "RedLake"]);
        state.recipients[0].selected = true;
        state.subject = "Test subject".into();
        state.body = "Line 1\nLine 2\nLine 3".into();
        state.importance = Importance::High;
        state.thread_id = "br-123".into();

        let panel = ComposePanel::new(&state);
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(120, 40, &mut pool);
        let terminal = Rect::new(0, 0, 120, 40);
        panel.render(terminal, &mut frame, &shared);
    }

    #[test]
    fn render_at_minimum_terminal_does_not_panic() {
        let state = ComposeState::new();
        let panel = ComposePanel::new(&state);
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(40, 15, &mut pool);
        let terminal = Rect::new(0, 0, 40, 15);
        panel.render(terminal, &mut frame, &shared);
    }

    #[test]
    fn compact_panel_keeps_each_focused_field_and_project_visible() {
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut state = state_with_agents(&[
            "GoldHawk",
            "SilverFox",
            "RedLake",
            "BluePeak",
            "GreenField",
            "LastTarget",
        ]);
        state.subject = "Focused subject".into();
        state.body = "Focused body".into();
        state.thread_id = "focused-thread".into();
        state.ack_required = true;

        for &field in ComposeField::ALL {
            state.active_field = field;
            state.recipient_cursor = 5;
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(80, 24, &mut pool);
            ComposePanel::new(&state).render(Rect::new(0, 0, 80, 24), &mut frame, &shared);
            let mut visible = String::new();
            for y in 0..24 {
                for x in 0..80 {
                    visible.push(
                        frame
                            .buffer
                            .get(x, y)
                            .and_then(|cell| cell.content.as_char())
                            .unwrap_or(' '),
                    );
                }
                visible.push('\n');
            }
            assert!(
                visible.contains("Project: project-1"),
                "{field:?}: {visible}"
            );
            assert!(visible.contains(field.label()), "{field:?}: {visible}");
            let expected = match field {
                ComposeField::Project => "/workspace/project-1",
                ComposeField::Recipients => "LastTarget",
                ComposeField::Subject => "Focused subject",
                ComposeField::Body => "Focused body",
                ComposeField::Importance => "Normal",
                ComposeField::ThreadId => "focused-thread",
                ComposeField::AckRequired => "Required",
            };
            assert!(visible.contains(expected), "{field:?}: {visible}");
        }
    }

    #[test]
    fn panel_handles_tiny_terminals_and_preserves_nonzero_origin() {
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let state = ComposeState::new();
        let panel = ComposePanel::new(&state);
        for (width, height) in [(1, 1), (2, 3), (4, 4), (12, 6), (20, 8)] {
            let mut pool = ftui::GraphemePool::new();
            let mut frame = ftui::Frame::new(width, height, &mut pool);
            panel.render(Rect::new(0, 0, width, height), &mut frame, &shared);
        }

        let terminal = Rect::new(10, 5, 40, 20);
        let area = ComposePanel::overlay_area(terminal);
        assert!(area.x >= terminal.x);
        assert!(area.y >= terminal.y);
        assert!(area.right() <= terminal.right());
        assert!(area.bottom() <= terminal.bottom());
    }

    // ── has_unsaved_changes ────────────────────────────────────

    #[test]
    fn unsaved_changes_detected() {
        let mut s = ComposeState::new();
        assert!(!s.has_unsaved_changes());

        s.subject = "x".into();
        assert!(s.has_unsaved_changes());

        s.subject.clear();
        s.body = "y".into();
        assert!(s.has_unsaved_changes());
    }

    // ── ComposeEnvelope tests ─────────────────────────────────────────

    #[test]
    fn envelope_from_valid_state() {
        let mut s = state_with_agents(&["RedLake", "BluePeak"]);
        s.recipients[0].selected = true;
        s.subject = "Test subject".into();
        s.body = "Hello world".into();
        s.importance = Importance::High;
        s.thread_id = "br-123".into();
        s.ack_required = true;

        let env = s.build_envelope().unwrap();
        assert_eq!(env.project, project(1));
        assert!(env.ack_required);
        assert_eq!(env.sender_name, OVERSEER_AGENT_NAME);
        assert_eq!(env.to, vec!["RedLake"]);
        assert_eq!(env.cc, [] as [String; 0]);
        assert_eq!(env.bcc, [] as [String; 0]);
        assert_eq!(env.subject, "Test subject");
        assert_eq!(env.body_md, "Hello world");
        assert_eq!(env.importance, "high");
        assert_eq!(env.thread_id, Some("br-123".to_owned()));
    }

    #[test]
    fn envelope_fails_without_recipient() {
        let mut s = state_with_agents(&["RedLake"]);
        s.subject = "Test".into();
        s.body = "Body".into();
        assert!(s.build_envelope().is_err());
    }

    #[test]
    fn envelope_cc_and_bcc_routing() {
        let mut s = state_with_agents(&["RedLake", "BluePeak", "GoldFox"]);
        s.recipients[0].selected = true;
        s.recipients[0].kind = RecipientKind::To;
        s.recipients[1].selected = true;
        s.recipients[1].kind = RecipientKind::Cc;
        s.recipients[2].selected = true;
        s.recipients[2].kind = RecipientKind::Bcc;
        s.subject = "Routed".into();
        s.body = "Body".into();

        let env = s.build_envelope().unwrap();
        assert_eq!(env.to, vec!["RedLake"]);
        assert_eq!(env.cc, vec!["BluePeak"]);
        assert_eq!(env.bcc, vec!["GoldFox"]);
    }

    #[test]
    fn envelope_empty_thread_id_becomes_none() {
        let mut s = state_with_agents(&["RedLake"]);
        s.recipients[0].selected = true;
        s.subject = "Test".into();
        s.body = "Body".into();
        s.thread_id = "   ".into();

        let env = s.build_envelope().unwrap();
        assert!(env.thread_id.is_none());
    }

    #[test]
    fn envelope_importance_defaults_to_normal() {
        let mut s = state_with_agents(&["RedLake"]);
        s.recipients[0].selected = true;
        s.subject = "Test".into();
        s.body = "Body".into();

        let env = s.build_envelope().unwrap();
        assert_eq!(env.importance, "normal");
    }

    // ── Edge-case: body backspace joins lines ─────────────────

    #[test]
    fn body_backspace_at_line_start_joins_lines() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "hello\nworld".into();
        s.body_cursor_line = 1;
        s.body_cursor_col = 0;

        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.body, "helloworld");
        assert_eq!(s.body_cursor_line, 0);
        // Cursor lands at the join point (end of previous line before join).
        assert_eq!(s.body_cursor_col, 5);
    }

    #[test]
    fn body_backspace_at_start_does_nothing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "hello".into();
        s.body_cursor_line = 0;
        s.body_cursor_col = 0;

        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.body, "hello");
    }

    // ── Edge-case: body cursor wrapping at line ends ──────────

    #[test]
    fn body_left_at_line_start_wraps_to_prev_line_end() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "abc\nde".into();
        s.body_cursor_line = 1;
        s.body_cursor_col = 0;

        s.handle_key(&make_key(KeyCode::Left));
        assert_eq!(s.body_cursor_line, 0);
        assert_eq!(s.body_cursor_col, 3); // end of "abc"
    }

    #[test]
    fn body_right_at_line_end_wraps_to_next_line() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "abc\nde".into();
        s.body_cursor_line = 0;
        s.body_cursor_col = 3;

        s.handle_key(&make_key(KeyCode::Right));
        assert_eq!(s.body_cursor_line, 1);
        assert_eq!(s.body_cursor_col, 0);
    }

    #[test]
    fn body_right_at_last_line_end_stays() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "abc".into();
        s.body_cursor_line = 0;
        s.body_cursor_col = 3;

        s.handle_key(&make_key(KeyCode::Right));
        // No next line, stay put
        assert_eq!(s.body_cursor_line, 0);
        assert_eq!(s.body_cursor_col, 3);
    }

    // ── Edge-case: subject delete key ─────────────────────────

    #[test]
    fn subject_delete_removes_char_at_cursor() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "Hello".into();
        s.subject_cursor = 2;
        s.handle_key(&make_key(KeyCode::Delete));
        assert_eq!(s.subject, "Helo");
        assert_eq!(s.subject_cursor, 2);
    }

    #[test]
    fn subject_delete_at_end_does_nothing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "Hi".into();
        s.subject_cursor = 2;
        s.handle_key(&make_key(KeyCode::Delete));
        assert_eq!(s.subject, "Hi");
    }

    #[test]
    fn subject_backspace_clamps_stale_cursor_before_mutation() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Subject;
        s.subject = "Hi".into();
        s.subject_cursor = 10;
        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.subject, "H");
        assert_eq!(s.subject_cursor, 1);
    }

    // ── Edge-case: thread ID field ────────────────────────────

    #[test]
    fn thread_id_typing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::ThreadId;
        s.handle_key(&make_key(KeyCode::Char('b')));
        s.handle_key(&make_key(KeyCode::Char('r')));
        s.handle_key(&make_key(KeyCode::Char('-')));
        s.handle_key(&make_key(KeyCode::Char('1')));
        assert_eq!(s.thread_id, "br-1");
        assert_eq!(s.thread_id_cursor, 4);
    }

    #[test]
    fn thread_id_cursor_navigation() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::ThreadId;
        s.thread_id = "br-123".into();
        s.thread_id_cursor = 3;

        s.handle_key(&make_key(KeyCode::Home));
        assert_eq!(s.thread_id_cursor, 0);

        s.handle_key(&make_key(KeyCode::End));
        assert_eq!(s.thread_id_cursor, 6);
    }

    // ── Edge-case: importance from Enter/Right ────────────────

    #[test]
    fn importance_cycles_on_enter() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Importance;
        assert_eq!(s.importance, Importance::Normal);

        s.handle_key(&make_key(KeyCode::Enter));
        assert_eq!(s.importance, Importance::High);
    }

    #[test]
    fn importance_cycles_on_right() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Importance;
        s.handle_key(&make_key(KeyCode::Right));
        assert_eq!(s.importance, Importance::High);
    }

    // ── Edge-case: body at max length ─────────────────────────

    #[test]
    fn body_rejects_input_at_max_length() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "x".repeat(MAX_BODY_LEN);
        s.body_cursor_col = MAX_BODY_LEN;
        s.handle_key(&make_key(KeyCode::Char('a')));
        assert_eq!(s.body.len(), MAX_BODY_LEN);
    }

    #[test]
    fn body_rejects_newline_at_max_length() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "x".repeat(MAX_BODY_LEN);
        s.body_cursor_col = MAX_BODY_LEN;
        s.handle_key(&make_key(KeyCode::Enter));
        assert_eq!(s.body.len(), MAX_BODY_LEN);
    }

    #[test]
    fn body_rejects_multibyte_input_that_would_exceed_max_length() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "x".repeat(MAX_BODY_LEN - 1);
        s.body_cursor_col = MAX_BODY_LEN - 1;
        s.handle_key(&make_key(KeyCode::Char('界')));
        assert_eq!(s.body.len(), MAX_BODY_LEN - 1);
        assert_eq!(s.body_cursor_col, MAX_BODY_LEN - 1);
    }

    #[test]
    fn body_backspace_clamps_stale_cursor_before_mutation() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.body = "ab\nc".into();
        s.body_cursor_line = 1;
        s.body_cursor_col = 5;
        s.handle_key(&make_key(KeyCode::Backspace));
        assert_eq!(s.body, "ab\n");
        assert_eq!(s.body_cursor_line, 1);
        assert_eq!(s.body_cursor_col, 0);
    }

    // ── Edge-case: overlay area extremes ──────────────────────

    #[test]
    fn overlay_area_large_terminal() {
        let terminal = Rect::new(0, 0, 300, 100);
        let area = ComposePanel::overlay_area(terminal);
        assert_eq!(area.width, 210);
        assert_eq!(area.height, 80);
        // Centered
        assert_eq!(area.x, 45);
        assert_eq!(area.y, 10);
    }

    #[test]
    fn overlay_area_very_small_terminal() {
        let terminal = Rect::new(0, 0, 20, 5);
        let area = ComposePanel::overlay_area(terminal);
        // Min dimensions should be clamped to terminal size
        assert!(area.width <= terminal.width);
        assert!(area.height <= terminal.height);
    }

    // ── Edge-case: recipient cursor bounds ────────────────────

    #[test]
    fn recipient_cursor_stays_at_zero_on_up() {
        let mut s = state_with_agents(&["A", "B"]);
        s.active_field = ComposeField::Recipients;
        s.recipient_cursor = 0;
        s.handle_key(&make_key(KeyCode::Up));
        assert_eq!(s.recipient_cursor, 0);
    }

    #[test]
    fn recipient_cursor_stays_at_end_on_down() {
        let mut s = state_with_agents(&["A", "B"]);
        s.active_field = ComposeField::Recipients;
        s.recipient_cursor = 1;
        s.handle_key(&make_key(KeyCode::Down));
        assert_eq!(s.recipient_cursor, 1);
    }

    // ── Edge-case: multiple recipients same kind ──────────────

    #[test]
    fn envelope_multiple_to_recipients() {
        let mut s = state_with_agents(&["RedLake", "BluePeak", "GoldFox"]);
        s.recipients[0].selected = true;
        s.recipients[1].selected = true;
        s.recipients[2].selected = true;
        // All default to To
        s.subject = "Group msg".into();
        s.body = "Hello all".into();

        let env = s.build_envelope().unwrap();
        assert_eq!(env.to, vec!["RedLake", "BluePeak", "GoldFox"]);
        assert_eq!(env.cc, [] as [String; 0]);
        assert_eq!(env.bcc, [] as [String; 0]);
    }

    // ── Edge-case: ctrl+a select all, ctrl+d clear all via keys ──

    #[test]
    fn ctrl_a_selects_all_recipients() {
        let mut s = state_with_agents(&["A", "B", "C"]);
        s.active_field = ComposeField::Recipients;
        s.handle_key(&make_key_ctrl(KeyCode::Char('a')));
        assert!(s.recipients.iter().all(|r| r.selected));
    }

    #[test]
    fn ctrl_d_clears_all_recipients() {
        let mut s = state_with_agents(&["A", "B"]);
        s.active_field = ComposeField::Recipients;
        s.recipients[0].selected = true;
        s.recipients[1].selected = true;
        s.handle_key(&make_key_ctrl(KeyCode::Char('d')));
        assert!(s.recipients.iter().all(|r| !r.selected));
    }

    // ── Edge-case: default impl ───────────────────────────────

    #[test]
    fn compose_state_default_matches_new() {
        let d = ComposeState::default();
        let n = ComposeState::new();
        assert_eq!(d.active_field, n.active_field);
        assert_eq!(d.subject, n.subject);
        assert_eq!(d.body, n.body);
        assert_eq!(d.importance, n.importance);
    }

    // ── Edge-case: body_offset past all lines ─────────────────

    #[test]
    fn body_offset_past_end_returns_body_len() {
        let mut s = ComposeState::new();
        s.body = "ab\ncd".into();
        s.body_cursor_line = 5; // way past end
        s.body_cursor_col = 0;
        assert_eq!(s.body_offset(), s.body.len());
    }

    // ── Edge-case: empty body operations ──────────────────────

    #[test]
    fn body_up_on_empty_body_does_nothing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.handle_key(&make_key(KeyCode::Up));
        assert_eq!(s.body_cursor_line, 0);
        assert_eq!(s.body_cursor_col, 0);
    }

    #[test]
    fn body_down_on_empty_body_does_nothing() {
        let mut s = ComposeState::new();
        s.active_field = ComposeField::Body;
        s.handle_key(&make_key(KeyCode::Down));
        assert_eq!(s.body_cursor_line, 0);
    }

    // ── Edge-case: render with error state ────────────────────

    #[test]
    fn render_with_error_does_not_panic() {
        let mut state = ComposeState::new();
        state.error = Some("Something went wrong".into());
        let panel = ComposePanel::new(&state);
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 24, &mut pool);
        let terminal = Rect::new(0, 0, 80, 24);
        panel.render(terminal, &mut frame, &shared);
    }

    // ── Edge-case: render with sending state ──────────────────

    #[test]
    fn render_while_sending_does_not_panic() {
        let mut state = state_with_agents(&["RedLake"]);
        state.recipients[0].selected = true;
        state.subject = "Test".into();
        state.body = "Body".into();
        state.sending = true;
        let panel = ComposePanel::new(&state);
        let config = mcp_agent_mail_core::Config::default();
        let shared = crate::tui_bridge::TuiSharedState::new(&config);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 24, &mut pool);
        let terminal = Rect::new(0, 0, 80, 24);
        panel.render(terminal, &mut frame, &shared);
    }
}
