//! Screen abstraction and registry for the `AgentMailTUI`.
//!
//! Each screen implements [`MailScreen`] and is identified by a
//! [`MailScreenId`].  The [`MAIL_SCREEN_REGISTRY`] provides static
//! metadata used by the chrome shell (tab bar, help overlay).

pub mod agents;
pub mod analytics;
pub mod archive_browser;
pub mod atc;
pub mod attachments;
pub mod contacts;
pub mod dashboard;
pub mod explorer;
pub mod inspector;
pub mod messages;
pub mod projects;
pub mod reservations;
pub mod search;
pub mod system_health;
pub mod threads;
pub mod timeline;
pub mod tool_metrics;

use asupersync::Cx;
use fastmcp::prelude::McpContext;
use fastmcp_core::{McpError, block_on};
use ftui::layout::{Constraint, Flex, Rect};
use ftui::widgets::block::Block;
use ftui::widgets::borders::Borders;
use ftui_runtime::program::Cmd;
use mcp_agent_mail_db::sqlmodel_core::Value;
use std::collections::HashSet;
use std::hash::Hash;
use std::time::{Duration, Instant};

use crate::tui_action_menu::ActionEntry;
use crate::tui_bridge::TuiSharedState;
pub use crate::tui_screen_registry::*;

// Re-export the Event type that screens use
pub use ftui::Event;

/// A search deadline independent of the shell's adaptive tick cadence.
///
/// User input needs a short, coalescing delay; recovery retries can wait for
/// seconds without keeping the whole console on its fast tick schedule.
#[derive(Debug, Default)]
struct SearchDebounce {
    deadline: Option<Instant>,
}

impl SearchDebounce {
    const INPUT_DELAY: Duration = Duration::from_millis(75);

    fn restart(&mut self) {
        self.defer_for(Self::INPUT_DELAY);
    }

    fn defer_for(&mut self, delay: Duration) {
        self.deadline = Some(Instant::now() + delay);
    }

    fn clear(&mut self) {
        self.deadline = None;
    }

    fn remaining_at(&self, now: Instant) -> Duration {
        self.deadline.map_or(Duration::ZERO, |deadline| {
            deadline.saturating_duration_since(now)
        })
    }

    fn is_ready(&self) -> bool {
        self.remaining_at(Instant::now()).is_zero()
    }

    fn prefers_fast_tick(&self) -> bool {
        self.remaining_at(Instant::now()) <= Self::INPUT_DELAY
    }
}

/// Keep scope lookups, search candidates and displayed rows on the same
/// observed mailbox. An archive fallback owns a private SQLite file whose
/// lifetime must cover both the synchronous reads and search service calls.
struct SearchMailbox {
    db: crate::ObservabilitySyncDb,
    source: crate::TerminalMailbox,
}

impl SearchMailbox {
    fn open(source: crate::TerminalMailbox, context: &str) -> Result<Option<Self>, String> {
        Ok(source.open(context)?.map(|db| Self { db, source }))
    }

    /// The id that `id` of `earlier` has here. Another database of the same
    /// mailbox may number its projects differently.
    fn project_id_from(&self, earlier: &Self, id: i64) -> Option<i64> {
        let read = |db: &crate::ObservabilitySyncDb, sql: &str, value: Value| {
            db.conn()
                .query_sync(sql, &[value])
                .ok()
                .and_then(|rows| rows.into_iter().next())
        };
        let slug = read(
            &earlier.db,
            "SELECT slug FROM projects WHERE id = ?",
            Value::BigInt(id),
        )?
        .get_as::<String>(0)
        .ok()?;
        read(
            &self.db,
            "SELECT id FROM projects WHERE slug = ?",
            Value::Text(slug),
        )?
        .get_as::<i64>(0)
        .ok()
    }

    /// Whether the poller's mailbox could not be opened in place of what a
    /// screen has open. On a quiet mailbox nothing else would ask for it again.
    fn is_behind(open: Option<&Self>, wanted: &crate::TerminalMailbox) -> bool {
        let shown = open.map_or(&crate::TerminalMailbox::Unreadable, |mailbox| {
            &mailbox.source
        });
        wanted.is_new_since(shown)
    }

    fn query_pool(&self) -> Result<mcp_agent_mail_db::DbPool, String> {
        observed_query_pool(
            &self.db.sqlite_path,
            self.source.location().map(|(_, root)| root.to_path_buf()),
            self.db.archive_primary_path.as_deref(),
        )
    }
}

/// The pool a text search reads an opened mailbox through. For a rebuilt copy,
/// `archive_primary_path` names the database it stands in for.
fn observed_query_pool(
    sqlite_path: &str,
    storage_root: Option<std::path::PathBuf>,
    archive_primary_path: Option<&str>,
) -> Result<mcp_agent_mail_db::DbPool, String> {
    let config = mcp_agent_mail_db::DbPoolConfig {
        database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(std::path::Path::new(
            sqlite_path,
        )),
        storage_root,
        min_connections: 0,
        max_connections: 4,
        run_migrations: false,
        ..Default::default()
    };
    archive_primary_path
        .map_or_else(
            || mcp_agent_mail_db::get_or_create_live_query_only_pool(&config),
            |primary| {
                // Never cache a temporary DB or let its private lexical
                // index replace the live index.
                mcp_agent_mail_db::create_query_only_pool(&config)
                    .map(|pool| pool.with_search_identity_path(primary))
            },
        )
        .map_err(|error| format!("failed to open search pool: {error}"))
}

/// Pause before a screen repeats a read that failed.
const FAILED_READ_PAUSE: Duration = Duration::from_secs(5);

/// What a background read answers, and how long it took.
type TimedAnswer<T> = (Result<T, String>, Duration);

/// A read that takes long on a large mailbox, kept off the thread that draws.
///
/// One read runs at a time. What it was asked for is kept beside it, so the
/// screen can tell an answer that came too late from the one it waits for.
struct BackgroundRead<R, T> {
    running: Option<(R, std::sync::mpsc::Receiver<TimedAnswer<T>>)>,
    rest_until: Option<Instant>,
}

impl<R, T> Default for BackgroundRead<R, T> {
    fn default() -> Self {
        Self {
            running: None,
            rest_until: None,
        }
    }
}

impl<R: Clone + Send + 'static, T: Send + 'static> BackgroundRead<R, T> {
    /// Rest after a read nobody asked for, as a multiple of its length.
    const REST_FACTOR: u32 = 4;

    /// Start `read` for `request`, unless an earlier one is still running.
    fn start(
        &mut self,
        name: &str,
        request: R,
        read: impl FnOnce(&R) -> Result<T, String> + Send + 'static,
    ) -> bool {
        if self.running.is_some() {
            return false;
        }
        let (answer, answers) = std::sync::mpsc::sync_channel(1);
        let asked = request.clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || {
                let started = Instant::now();
                let result = read(&asked);
                let _ = answer.send((result, started.elapsed()));
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, name, "could not start a background read");
        }
        // Without a thread, or after a panic in it, the channel is closed and
        // `finish` reports the failure.
        self.running = Some((request, answers));
        true
    }

    const fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Whether a repeated read has to wait, so that a slow one does not follow
    /// itself without a pause.
    fn is_resting(&self) -> bool {
        self.rest_until.is_some_and(|until| Instant::now() < until)
    }

    /// What was asked for and the answer, once it is there.
    fn finish(&mut self) -> Option<(R, Result<T, String>)> {
        let (_, answers) = self.running.as_ref()?;
        let (result, took) = match answers.try_recv() {
            Ok(answer) => answer,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => (
                Err("the background read stopped unexpectedly".to_string()),
                Duration::ZERO,
            ),
        };
        self.rest_until = Instant::now().checked_add(took.saturating_mul(Self::REST_FACTOR));
        let (request, _) = self.running.take()?;
        Some((request, result))
    }
}

/// A name cut at its beginning if it does not fit. The projects of one machine
/// mostly begin alike, as in `data-projects-…`, and differ at the end.
pub(super) fn end_of_name(name: &str, width: usize) -> String {
    use ftui::text::display_width;
    if display_width(name) <= width {
        return name.to_string();
    }
    let Some(room) = width.checked_sub(1) else {
        return String::new();
    };
    let start = name
        .char_indices()
        .map(|(start, _)| start)
        .find(|&start| display_width(&name[start..]) <= room)
        .unwrap_or(name.len());
    format!("…{}", &name[start..])
}

/// The borders of a pane: a line on top that carries its title, unless the
/// pane is too low to spare a row.
pub(crate) const fn title_line(area: Rect) -> Borders {
    if area.height > 3 {
        Borders::TOP
    } else {
        Borders::NONE
    }
}

/// What a pane with a [`title_line`] leaves for its content.
pub(crate) fn below_title_line(area: Rect) -> Rect {
    Block::default().borders(title_line(area)).inner(area)
}

/// Width of one column of a table with the usual gap of one cell.
pub(super) fn table_column_width(columns: &[Constraint], area: Rect, column: usize) -> usize {
    Flex::horizontal()
        .constraints(columns.to_vec())
        .gap(1)
        .split(area)
        .get(column)
        .map_or(0, |cell| usize::from(cell.width))
}

/// Names by key, without the rows that have none. Joined to other rows, the
/// engine would read the whole table.
pub(crate) fn names_by_key(
    conn: &mcp_agent_mail_db::DbConn,
    table: &'static str,
    column: &'static str,
    ids: impl Iterator<Item = i64>,
) -> Result<std::collections::HashMap<i64, String>, String> {
    /// Keys looked up in one statement.
    const BATCH: usize = 256;
    let ids: Vec<_> = ids
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut names = std::collections::HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH) {
        let binds = vec!["?"; chunk.len()].join(", ");
        let params: Vec<_> = chunk.iter().copied().map(Value::BigInt).collect();
        let rows = conn
            .query_sync(
                &format!("SELECT id, {column} FROM {table} WHERE id IN ({binds})"),
                &params,
            )
            .map_err(|error| format!("{table} lookup by key: {error}"))?;
        names.extend(rows.iter().filter_map(|row| {
            let name = row.get_named::<String>(column).ok()?.trim().to_string();
            (!name.is_empty()).then_some((row.get_named("id").ok()?, name))
        }));
    }
    Ok(names)
}

/// Whether the poller is still looking for the mailbox, so that a screen
/// without one has nothing to report yet.
fn mailbox_is_being_examined(state: &TuiSharedState) -> bool {
    !state.terminal_mailbox().is_unwatched()
        && state.db_warmup_state() == crate::tui_bridge::DbWarmupState::Pending
}

/// Zero-allocation case-insensitive string comparison for sort comparators.
/// Folds ASCII bytes to lowercase on the fly — no heap allocation per call.
#[inline]
#[must_use]
pub fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|b| b.to_ascii_lowercase())
        .cmp(b.bytes().map(|b| b.to_ascii_lowercase()))
}

/// Zero-allocation case-insensitive substring check for ASCII search queries.
/// Falls back to allocating `to_lowercase` if the query contains Unicode.
#[inline]
#[must_use]
pub fn contains_ci(text: &str, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    if query_lower.is_ascii() {
        let q_bytes = query_lower.as_bytes();
        let q_first_lower = q_bytes[0].to_ascii_lowercase();
        let q_first_upper = q_bytes[0].to_ascii_uppercase();

        let t_bytes = text.as_bytes();
        if t_bytes.len() < q_bytes.len() {
            return false;
        }

        let max_idx = t_bytes.len() - q_bytes.len();
        for i in 0..=max_idx {
            let b = t_bytes[i];
            if b == q_first_lower || b == q_first_upper {
                if t_bytes[i..i + q_bytes.len()].eq_ignore_ascii_case(q_bytes) {
                    return true;
                }
            }
        }
        false
    } else {
        text.to_lowercase().contains(&query_lower.to_lowercase())
    }
}

// ──────────────────────────────────────────────────────────────────────
// Operator actions — action-menu writes run as in-process tool calls
// ──────────────────────────────────────────────────────────────────────

/// A tool context for the operator console acting on an agent's behalf.
///
/// Borrows the runtime-backed ambient `Cx` installed by `Runtime::block_on`,
/// as the compose and reservation-create forms do, and marks the call as the
/// operator's so the agent is not recorded as active
/// (`tool_util::operator_context`). Create this context inside an
/// [`operator_task`] so tool admission and database waits stay off the UI loop.
pub(crate) fn operator_tool_context() -> McpContext {
    let cx = block_on(async {
        Cx::current().expect("Runtime::block_on installs an ambient Cx for the polled future")
    });
    mcp_agent_mail_tools::tool_util::operator_context(cx)
}

/// Why a tool refused an operator's action. For a busy mailbox the message
/// says only that; which part was busy stands in the error's details.
pub(crate) fn operator_reason(error: &McpError) -> String {
    let detail = error
        .data
        .as_ref()
        .filter(|_| error.message.starts_with("Resource is temporarily busy."))
        .and_then(|data| data["error"]["data"]["error_detail"].as_str());
    detail.map_or_else(
        || error.to_string(),
        |detail| format!("Busy, try again: {detail}"),
    )
}

/// An operator task's human-readable outcome and screen-specific result data.
#[derive(Debug, Clone)]
pub struct OperatorTaskResult {
    pub summary: String,
    pub data: serde_json::Value,
}

/// Admission for one submitted form. A dropped, unstarted command releases
/// the form; a started command stays pending until its completion is handled.
#[derive(Debug, Clone)]
pub(crate) struct PendingOperatorTask {
    request_id: u64,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PendingOperatorTask {
    pub(crate) fn new(request_id: u64) -> (Self, OperatorTaskStartGuard) {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let guard = OperatorTaskStartGuard {
            queued: Some(std::sync::Arc::clone(&active)),
        };
        (Self { request_id, active }, guard)
    }

    pub(crate) const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Move this guard into the task closure before enqueueing it, then call
/// `started` as its first instruction. This distinguishes a discarded task
/// from a write whose result is still on its way to the UI.
pub(crate) struct OperatorTaskStartGuard {
    queued: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl OperatorTaskStartGuard {
    pub(crate) fn started(&mut self) {
        drop(self.queued.take());
    }
}

impl Drop for OperatorTaskStartGuard {
    fn drop(&mut self) {
        if let Some(active) = self.queued.take() {
            active.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Run blocking operator work on the TUI runtime's task executor. The task
/// owns its target identity; completion is delivered to the originating
/// screen even when the operator has navigated elsewhere in the meantime.
pub(crate) fn operator_task(
    screen: MailScreenId,
    operation: &str,
    run: impl FnOnce() -> Result<OperatorTaskResult, String> + Send + 'static,
) -> Cmd<MailScreenMsg> {
    let operation = operation.to_string();
    Cmd::task_named(format!("operator:{operation}"), move || {
        // The runtime cannot construct an application completion message for
        // a panicking closure. Settle pending UI state even in that case;
        // writes may already have succeeded, so never promise a safe retry.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| {
            Err("Operator task stopped unexpectedly; refresh and check mailbox state before retrying".to_string())
        });
        MailScreenMsg::OperatorCompleted {
            screen,
            operation,
            result,
        }
    })
}

/// Hand the outcome of an action-menu write to the app, which shows it as a
/// toast and clears the operation's in-flight marker.
pub(crate) fn operator_result(
    operation: &str,
    result: Result<String, String>,
) -> Cmd<MailScreenMsg> {
    let (status, text) = match result {
        Ok(summary) => ("ok", summary),
        Err(error) => ("error", error),
    };
    Cmd::msg(MailScreenMsg::ActionExecute(
        format!("operator_result:{status}:{operation}"),
        text,
    ))
}

#[cfg(test)]
#[derive(Debug)]
struct OperatorTestArchiveDrain {
    wbq: mcp_agent_mail_storage::WbqFlushOutcome,
    drained: bool,
    stopped: bool,
    lag: mcp_agent_mail_storage::ArchiveLagSnapshot,
}

#[cfg(test)]
impl OperatorTestArchiveDrain {
    fn quiescent(&self) -> bool {
        matches!(
            self.wbq,
            mcp_agent_mail_storage::WbqFlushOutcome::Drained
                | mcp_agent_mail_storage::WbqFlushOutcome::PersistenceFailed
                | mcp_agent_mail_storage::WbqFlushOutcome::NoQueue
        ) && self.drained
            && self.stopped
    }
}

#[cfg(test)]
fn drain_operator_test_archive_writes() -> OperatorTestArchiveDrain {
    let wbq = mcp_agent_mail_storage::wbq_flush_status();
    let drained =
        mcp_agent_mail_storage::archive_backlog_flush_blocking(std::time::Duration::from_secs(10));
    let stopped =
        mcp_agent_mail_storage::archive_backlog_shutdown(std::time::Duration::from_secs(10));
    mcp_agent_mail_storage::flush_async_commits();
    OperatorTestArchiveDrain {
        wbq,
        drained,
        stopped,
        lag: mcp_agent_mail_storage::archive_lag_snapshot(),
    }
}

/// Run `f` against a fresh file-backed mailbox in a tempdir, with the tool
/// layer's `DATABASE_URL` and `STORAGE_ROOT` pointing at it. `f` receives the
/// absolute key of a project directory inside that tempdir. Archive workers
/// settle before its environment and directory are released, even on unwind.
#[cfg(test)]
pub(crate) fn with_operator_test_mailbox<T>(f: impl FnOnce(&str) -> T) -> T {
    let temp = tempfile::tempdir().expect("operator test tempdir");
    let storage_root = temp.path().join("storage-root");
    let project_root = temp.path().join("project-root");
    std::fs::create_dir_all(&storage_root).expect("operator test storage root");
    std::fs::create_dir_all(&project_root).expect("operator test project root");
    let database_url = format!("sqlite://{}", temp.path().join("storage.sqlite3").display());
    let storage_root = storage_root.to_string_lossy().to_string();
    let project_key = project_root.to_string_lossy().to_string();
    let (result, before, after, degraded) =
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root.as_str()),
                // The project root is a `.tmpXXXXXX` tempdir inside this isolated
                // mailbox, which the ephemeral-root guard otherwise refuses.
                ("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1"),
            ],
            || {
                mcp_agent_mail_storage::wbq_start();
                let before = drain_operator_test_archive_writes();
                mcp_agent_mail_storage::clear_durability_degraded();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert!(
                        before.quiescent(),
                        "operator fixture could not settle the previous archive generation: {before:?}"
                    );
                    mcp_agent_mail_storage::archive_backlog_recover(
                        &mcp_agent_mail_core::Config::get(),
                    );
                    f(&project_key)
                }));
                // Keep the test's mailbox authority and filesystem alive until
                // publishers have stopped and their final Git work is flushed.
                let after = drain_operator_test_archive_writes();
                let degraded = mcp_agent_mail_storage::durability_degraded();
                mcp_agent_mail_storage::clear_durability_degraded();
                (result, before, after, degraded)
            },
        );
    let cleanup_succeeded = after.quiescent()
        && !degraded
        && after.lag.dropped_total == before.lag.dropped_total
        && after.lag.dead_lettered_total == before.lag.dead_lettered_total;
    if cleanup_succeeded {
        drop(temp);
    } else {
        let retained = temp.keep();
        eprintln!(
            "operator fixture retained mailbox {} because archive cleanup failed or was incomplete: {after:?}",
            retained.display()
        );
    }
    match result {
        Ok(value) => {
            assert!(!degraded, "operator test degraded archive write durability");
            assert!(
                after.quiescent(),
                "operator test left archive work pending or running: {after:?}"
            );
            assert_eq!(
                (after.lag.dropped_total, after.lag.dead_lettered_total),
                (before.lag.dropped_total, before.lag.dead_lettered_total),
                "operator test lost archive retry work (dropped, dead-lettered): {after:?}"
            );
            value
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Create the project at `project_key` and register `agents` with an open
/// contact policy, through the tools. Returns the project's slug.
#[cfg(test)]
pub(crate) fn seed_operator_test_project(project_key: &str, agents: &[&str]) -> String {
    let ctx = operator_tool_context();
    let project: serde_json::Value = serde_json::from_str(
        &block_on(mcp_agent_mail_tools::ensure_project(
            &ctx,
            project_key.to_string(),
            None,
        ))
        .expect("ensure_project"),
    )
    .expect("ensure_project JSON");
    for name in agents {
        block_on(mcp_agent_mail_tools::register_agent(
            &ctx,
            project_key.to_string(),
            "codex-cli".to_string(),
            "gpt-5".to_string(),
            Some((*name).to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
        .expect("register_agent");
        block_on(mcp_agent_mail_tools::set_contact_policy(
            &ctx,
            project_key.to_string(),
            (*name).to_string(),
            "open".to_string(),
        ))
        .expect("set_contact_policy");
    }
    project["slug"].as_str().expect("project slug").to_string()
}

/// Run `f` on a connection to the mailbox the tools are using.
#[cfg(test)]
pub(crate) fn with_operator_test_conn<T>(f: impl FnOnce(&mcp_agent_mail_db::DbConn) -> T) -> T {
    block_on(async {
        let cx = Cx::current().expect("Runtime::block_on installs an ambient Cx");
        let pool = mcp_agent_mail_tools::tool_util::get_db_pool().expect("DB pool");
        let conn = pool.acquire(&cx).await.into_result().expect("DB checkout");
        f(&conn)
    })
}

/// The `(status, operation, text)` of an [`operator_result`] command.
#[cfg(test)]
pub(crate) fn expect_operator_result(cmd: Cmd<MailScreenMsg>) -> (String, String, String) {
    let Cmd::Msg(MailScreenMsg::ActionExecute(op, text)) = cmd else {
        panic!("expected an operator_result message");
    };
    let rest = op
        .strip_prefix("operator_result:")
        .unwrap_or_else(|| panic!("expected operator_result, got {op}"));
    let (status, operation) = rest.split_once(':').expect("status:operation");
    (status.to_string(), operation.to_string(), text)
}

/// Execute a deferred operator command and deliver its result to its screen.
/// Tests can inspect the mailbox and interact with the screen before calling
/// this helper to prove the action handler did not run blocking work inline.
#[cfg(test)]
pub(crate) fn complete_operator_task(
    screen: &mut dyn MailScreen,
    cmd: Cmd<MailScreenMsg>,
) -> (String, String, String) {
    let Cmd::Task(_, run) = cmd else {
        return expect_operator_result(cmd);
    };
    let MailScreenMsg::OperatorCompleted {
        operation, result, ..
    } = run()
    else {
        panic!("expected an operator task completion");
    };
    screen.handle_operator_result(&operation, &result);
    match result {
        Ok(result) => ("ok".to_string(), operation, result.summary),
        Err(error) => ("error".to_string(), operation, error),
    }
}

// ──────────────────────────────────────────────────────────────────────
// HelpEntry — keybinding documentation
// ──────────────────────────────────────────────────────────────────────

/// A keybinding entry for the help overlay.
#[derive(Debug, Clone)]
pub struct HelpEntry {
    pub key: &'static str,
    pub action: &'static str,
}

// ──────────────────────────────────────────────────────────────────────
// SelectionState — reusable multi-selection helper
// ──────────────────────────────────────────────────────────────────────

/// Reusable selection state for list/table based screens.
#[derive(Debug, Clone)]
pub struct SelectionState<T>
where
    T: Eq + Hash + Clone,
{
    selected: HashSet<T>,
    visual_mode: bool,
}

impl<T> Default for SelectionState<T>
where
    T: Eq + Hash + Clone,
{
    fn default() -> Self {
        Self {
            selected: HashSet::new(),
            visual_mode: false,
        }
    }
}

impl<T> SelectionState<T>
where
    T: Eq + Hash + Clone,
{
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.visual_mode = false;
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.selected.len()
    }

    #[must_use]
    pub fn contains(&self, value: &T) -> bool {
        self.selected.contains(value)
    }

    pub fn select(&mut self, value: T) {
        self.selected.insert(value);
    }

    pub fn deselect(&mut self, value: &T) {
        self.selected.remove(value);
    }

    /// Toggle selection membership for `value`. Returns true if selected after toggle.
    pub fn toggle(&mut self, value: T) -> bool {
        if self.selected.contains(&value) {
            self.selected.remove(&value);
            false
        } else {
            self.selected.insert(value);
            true
        }
    }

    pub fn select_all<I>(&mut self, values: I)
    where
        I: IntoIterator<Item = T>,
    {
        self.selected.extend(values);
    }

    pub fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&T) -> bool,
    {
        self.selected.retain(|value| keep(value));
    }

    #[must_use]
    pub fn selected_items(&self) -> Vec<T> {
        self.selected.iter().cloned().collect()
    }

    #[must_use]
    pub const fn visual_mode(&self) -> bool {
        self.visual_mode
    }

    pub const fn set_visual_mode(&mut self, enabled: bool) {
        self.visual_mode = enabled;
    }

    pub const fn toggle_visual_mode(&mut self) -> bool {
        self.visual_mode = !self.visual_mode;
        self.visual_mode
    }
}

// ──────────────────────────────────────────────────────────────────────
// MailScreen trait — screen abstraction
// ──────────────────────────────────────────────────────────────────────

/// The screen abstraction for `AgentMailTUI`.
///
/// Each screen implements this trait and plugs into [`crate::tui_app::MailAppModel`].
/// The trait closely mirrors the ftui-demo-showcase `Screen` trait,
/// diverging only where `AgentMailTUI` semantics require (passing
/// `TuiSharedState` to `view` and `update`).
pub trait MailScreen {
    /// Handle a terminal event, returning a command.
    fn update(&mut self, event: &Event, state: &TuiSharedState) -> Cmd<MailScreenMsg>;

    /// Render the screen into the given area.
    fn view(&self, frame: &mut ftui::Frame<'_>, area: Rect, state: &TuiSharedState);

    /// Called on each periodic tick with the global tick count.
    fn tick(&mut self, _tick_count: u64, _state: &TuiSharedState) {}

    /// Return `true` when this screen has active transient state that benefits
    /// from the fast tick cadence.
    fn prefers_fast_tick(&self, _state: &TuiSharedState) -> bool {
        false
    }

    /// Return screen-specific keybindings for the help overlay.
    fn keybindings(&self) -> Vec<HelpEntry> {
        vec![]
    }

    /// Return a brief context-sensitive tip for the help overlay.
    ///
    /// Displayed at the top of the screen-specific section to orient the
    /// user about what the current screen does and how to use it.
    /// Returning `None` (the default) omits the description line.
    fn context_help_tip(&self) -> Option<&'static str> {
        None
    }

    /// Handle an incoming deep-link navigation request.
    ///
    /// Screens that support deep-linking should override this to jump
    /// to the relevant content.  Returns `true` only if the screen now shows
    /// it: after `false` the app ticks the screen and asks once more, so a
    /// screen that knows the entry only by its id can ask for it to be read.
    fn receive_deep_link(&mut self, _target: &DeepLinkTarget) -> bool {
        false
    }

    /// Whether this screen is currently consuming text input (search bar,
    /// filter field).  When true, single-character global shortcuts are
    /// suppressed.
    fn consumes_text_input(&self) -> bool {
        false
    }

    /// Whether this screen binds `key` itself, outranking the shell's global
    /// shortcut for it (for example `/` opening the screen's own filter
    /// instead of the global search). Ctrl+C is never delivered this way: it
    /// always reaches quit confirmation.
    fn claims_key(&self, _key: &ftui::KeyEvent) -> bool {
        false
    }

    /// Return the currently focused/selected event, if any.
    ///
    /// Used by the command palette to inject context-aware quick actions
    /// based on the focused entity (agent, thread, tool, etc.).
    fn focused_event(&self) -> Option<&crate::tui_events::MailEvent> {
        None
    }

    /// Return contextual actions for the currently selected item.
    ///
    /// Called when the user presses `.` (period) to open the action menu.
    /// Returns `(actions, anchor_row, context_id)` or `None` if no selection.
    fn contextual_actions(&self) -> Option<(Vec<ActionEntry>, u16, String)> {
        None
    }

    /// Return the currently focused item's text content for clipboard copy.
    ///
    /// Called when the user presses `y` (yank) to copy the focused item.
    /// Each screen should return a meaningful string representation of the
    /// currently selected/focused entity, or `None` if nothing is selected.
    fn copyable_content(&self) -> Option<String> {
        None
    }

    /// Handle an action dispatched from the action menu or macro engine.
    ///
    /// The default implementation returns `Cmd::None`.
    fn handle_action(&mut self, _operation: &str, _context: &str) -> Cmd<MailScreenMsg> {
        Cmd::None
    }

    /// Apply a completed operator task to this screen, including while it is
    /// inactive. The app handles the toast and in-flight marker separately.
    fn handle_operator_result(
        &mut self,
        _operation: &str,
        _result: &Result<OperatorTaskResult, String>,
    ) {
    }

    /// Title shown in the help overlay header.
    fn title(&self) -> &'static str;

    /// Short label for tab bar display (max ~12 chars).
    fn tab_label(&self) -> &'static str {
        self.title()
    }

    /// Reset the layout to factory defaults. Returns `true` if supported.
    fn reset_layout(&mut self) -> bool {
        false
    }

    /// Export the current layout as JSON to the standard export path.
    /// Returns the path on success.
    fn export_layout(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Import a layout from the standard export path. Returns `true` on success.
    fn import_layout(&mut self) -> bool {
        false
    }
}

// ──────────────────────────────────────────────────────────────────────
// Dirty-state / invalidation contract
// ──────────────────────────────────────────────────────────────────────

/// Snapshot of all data-channel generation counters.
///
/// Screens store this after each tick and later compare against a fresh
/// snapshot via [`dirty_since`] to determine which channels have new data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DataGeneration {
    /// Event ring buffer `total_pushed` counter.
    pub event_total_pushed: u64,
    /// Console log sequence counter.
    pub console_log_seq: u64,
    /// DB stats mutation generation.
    pub db_stats_gen: u64,
    /// HTTP request recording generation.
    pub request_gen: u64,
}

impl DataGeneration {
    /// Sentinel value that is guaranteed to differ from any real generation
    /// snapshot (which starts at zero and only increments). Use this as the
    /// initial `last_data_gen` so the first tick always evaluates as dirty.
    #[must_use]
    pub const fn stale() -> Self {
        Self {
            event_total_pushed: u64::MAX,
            console_log_seq: u64::MAX,
            db_stats_gen: u64::MAX,
            request_gen: u64::MAX,
        }
    }
}

/// Bit-flags indicating which data channels have changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct DirtyFlags {
    /// New events were pushed to the event ring buffer.
    pub events: bool,
    /// New entries were added to the console log.
    pub console_log: bool,
    /// DB stats were updated.
    pub db_stats: bool,
    /// New HTTP requests were recorded.
    pub requests: bool,
}

impl DirtyFlags {
    /// Returns `true` if any flag is set.
    #[must_use]
    pub const fn any(self) -> bool {
        self.events || self.console_log || self.db_stats || self.requests
    }

    /// Returns flags with everything dirty (for backward compatibility).
    #[must_use]
    pub const fn all() -> Self {
        Self {
            events: true,
            console_log: true,
            db_stats: true,
            requests: true,
        }
    }
}

/// Compare two generation snapshots and return which channels changed.
#[must_use]
pub const fn dirty_since(prev: &DataGeneration, current: &DataGeneration) -> DirtyFlags {
    DirtyFlags {
        events: current.event_total_pushed != prev.event_total_pushed,
        console_log: current.console_log_seq != prev.console_log_seq,
        db_stats: current.db_stats_gen != prev.db_stats_gen,
        requests: current.request_gen != prev.request_gen,
    }
}

pub(super) const POLLER_DB_WAITING_BANNER: &str = " Reading the mailbox...";
pub(super) const POLLER_DB_UNAVAILABLE_BANNER: &str =
    " Database context unavailable. Check DB URL/project scope and refresh.";
const POLLER_DB_GRACE_TICKS: u64 = 30;

#[must_use]
pub(super) fn poller_db_context_banner(
    state: &TuiSharedState,
    applied_db_stats_gen: u64,
    tick_count: u64,
) -> Option<&'static str> {
    // Until the first look is through, "0 agents" would be wrong. A look that
    // fails right at the start may only have come before the server was ready.
    let nothing_read = applied_db_stats_gen == 0;
    if state.db_context_available() {
        return nothing_read.then_some(POLLER_DB_WAITING_BANNER);
    }
    let unreadable = !nothing_read
        || tick_count >= POLLER_DB_GRACE_TICKS
            && (state.db_context_lost()
                || state.db_warmup_state() == crate::tui_bridge::DbWarmupState::Failed);
    Some(if unreadable {
        POLLER_DB_UNAVAILABLE_BANNER
    } else {
        POLLER_DB_WAITING_BANNER
    })
}

/// Messages produced by individual screens, wrapped by `MailMsg`.
#[derive(Debug, Clone)]
pub enum MailScreenMsg {
    /// No action needed.
    Noop,
    /// Request navigation to another screen.
    Navigate(MailScreenId),
    /// Navigate to a screen with context (deep-link).
    DeepLink(DeepLinkTarget),
    /// Execute an action-menu operation on the active screen.
    /// Contains `(operation, context_id)`.
    ActionExecute(String, String),
    /// Move one message using both identities observed by the originating view.
    RethreadMessage(mcp_agent_mail_db::sync::MessageThreadMove),
    /// A background action completed for its originating screen.
    OperatorCompleted {
        screen: MailScreenId,
        operation: String,
        result: Result<OperatorTaskResult, String>,
    },
}

/// A name and the project it belongs to, as palette ids, action operations
/// and contact links carry it: `BlueLake@harbour`. Agent names and thread ids
/// never contain an `@`.
#[must_use]
pub(crate) fn scoped_name(name: &str, project: &str) -> String {
    if project.is_empty() {
        name.to_string()
    } else {
        format!("{name}@{project}")
    }
}

/// The name and the project of a [`scoped_name`]; no project is an empty one.
#[must_use]
pub(crate) fn split_scoped_name(scoped: &str) -> (&str, &str) {
    scoped.split_once('@').unwrap_or((scoped, ""))
}

/// A name and its project in at most `width` columns. The end of a project's
/// name tells more than its start, which often is the same for all of them.
pub(crate) fn name_with_project(name: &str, project: &str, width: usize) -> String {
    let room = width.saturating_sub(name.chars().count() + 3);
    let length = project.chars().count();
    if project.is_empty() || room < 4 {
        return name.to_string();
    }
    if length <= room {
        return format!("{name} [{project}]");
    }
    let end: String = project.chars().skip(length + 1 - room).collect();
    format!("{name} […{end}]")
}

/// Context for deep-link navigation between screens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkTarget {
    /// Jump to a specific timestamp in the Timeline screen.
    TimelineAtTime(i64),
    /// Jump to a specific message in the Messages screen.
    MessageById(i64),
    /// Open compose form in Messages screen with pre-filled recipient.
    ComposeToAgent(String),
    /// Open quick-reply form in Messages screen for a message id.
    ReplyToMessage(i64),
    /// Jump to a specific thread in the Thread Explorer.
    ThreadById(String),
    /// Jump to an agent in the Agent Roster screen.
    AgentByName(String),
    /// Jump to a tool in the Tool Metrics screen.
    ToolByName(String),
    /// Jump to a project in the Dashboard screen.
    ProjectBySlug(String),
    /// Jump to a specific file reservation in the Reservations screen.
    ReservationByAgent(String),
    /// Jump to a contact link between two agents, each as a plain name or as
    /// `name@project`.
    ContactByPair(String, String),
    /// Jump to the Explorer filtered for a specific agent.
    ExplorerForAgent(String),
    /// Open Search Cockpit with query bar focused (and optional pre-filled query).
    SearchFocused(String),
    /// One of the targets above in the project with this slug. Agent names and
    /// thread ids are only unique inside a project.
    InProject(String, Box<Self>),
}

impl DeepLinkTarget {
    /// The same target in one project; an empty slug leaves it as it is.
    #[must_use]
    pub fn in_project(self, project: &str) -> Self {
        if project.is_empty() {
            self
        } else {
            Self::InProject(project.to_string(), Box::new(self))
        }
    }

    /// A link to a name that may carry its project, see [`scoped_name`].
    #[must_use]
    pub(crate) fn scoped(link: impl FnOnce(String) -> Self, name: &str) -> Self {
        let (name, project) = split_scoped_name(name);
        link(name.to_string()).in_project(project)
    }

    /// The same link with its project named by slug. A tool call names its
    /// project as the agent did, which can be the folder.
    #[must_use]
    pub(crate) fn by_slug(self) -> Self {
        match self {
            Self::InProject(project, target) => {
                Self::InProject(crate::normalize_project_value(project), target)
            }
            Self::ProjectBySlug(project) => {
                Self::ProjectBySlug(crate::normalize_project_value(project))
            }
            target => target,
        }
    }

    /// What is linked to, and the project it is in if the link names one.
    #[must_use]
    pub fn scope(&self) -> (&Self, Option<&str>) {
        match self {
            Self::InProject(project, target) => (target.scope().0, Some(project)),
            target => (target, None),
        }
    }

    /// Returns the screen ID that this deep-link targets.
    #[must_use]
    pub const fn target_screen(&self) -> MailScreenId {
        match self {
            Self::TimelineAtTime(_) => MailScreenId::Timeline,
            Self::MessageById(_) | Self::ComposeToAgent(_) | Self::ReplyToMessage(_) => {
                MailScreenId::Messages
            }
            Self::ThreadById(_) => MailScreenId::Threads,
            Self::AgentByName(_) => MailScreenId::Agents,
            Self::ToolByName(_) => MailScreenId::ToolMetrics,
            Self::ProjectBySlug(_) => MailScreenId::Projects,
            Self::ReservationByAgent(_) => MailScreenId::Reservations,
            Self::ContactByPair(_, _) => MailScreenId::Contacts,
            Self::ExplorerForAgent(_) => MailScreenId::Explorer,
            Self::SearchFocused(_) => MailScreenId::Search,
            Self::InProject(_, target) => target.target_screen(),
        }
    }

    /// What the link points at, for messages to the operator.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::TimelineAtTime(_) => "An event at that time".to_string(),
            Self::MessageById(id) | Self::ReplyToMessage(id) => format!("Message #{id}"),
            Self::ThreadById(thread) => format!("Thread {thread}"),
            Self::ComposeToAgent(agent)
            | Self::AgentByName(agent)
            | Self::ReservationByAgent(agent)
            | Self::ExplorerForAgent(agent) => format!("Agent {agent}"),
            Self::ToolByName(tool) => format!("Tool {tool}"),
            Self::ProjectBySlug(project) => format!("Project {project}"),
            Self::ContactByPair(from, to) => format!("Contact {from} -> {to}"),
            Self::SearchFocused(query) => format!("Search {query}"),
            Self::InProject(project, target) => format!("{} in {project}", target.label()),
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Minimal screen for trait default tests
// ──────────────────────────────────────────────────────────────────────

/// Placeholder screen rendering a centered label.
#[cfg(test)]
struct PlaceholderScreen {
    id: MailScreenId,
}

#[cfg(test)]
impl PlaceholderScreen {
    #[must_use]
    pub const fn new(id: MailScreenId) -> Self {
        Self { id }
    }
}

#[cfg(test)]
impl MailScreen for PlaceholderScreen {
    fn update(&mut self, _event: &Event, _state: &TuiSharedState) -> Cmd<MailScreenMsg> {
        Cmd::None
    }

    fn view(&self, frame: &mut ftui::Frame<'_>, area: Rect, _state: &TuiSharedState) {
        use ftui::widgets::Widget;
        use ftui::widgets::paragraph::Paragraph;
        let meta = screen_meta(self.id);
        let text = format!("{} (coming soon)", meta.title);
        let p = Paragraph::new(text);
        p.render(area, frame);
    }

    fn title(&self) -> &'static str {
        screen_meta(self.id).title
    }

    fn tab_label(&self) -> &'static str {
        screen_meta(self.id).short_label
    }
}

/// A small mailbox and a terminal whose poller has found it.
#[cfg(test)]
pub(crate) struct WatchedMailbox {
    dir: tempfile::TempDir,
    config: mcp_agent_mail_core::Config,
    pub(crate) state: std::sync::Arc<TuiSharedState>,
}

#[cfg(test)]
impl WatchedMailbox {
    /// Three agents in two projects, a thread of two messages with one still
    /// unread, an overdue acknowledgement, an attachment and a lease.
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().expect("mailbox folder");
        let storage_root = dir.path().join("archive");
        std::fs::create_dir_all(&storage_root).expect("archive folder");
        let path = dir.path().join("mail.sqlite3");
        let config = mcp_agent_mail_core::Config {
            database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(&path),
            storage_root,
            ..mcp_agent_mail_core::Config::default()
        };
        let mailbox = Self {
            state: TuiSharedState::new(&config),
            config,
            dir,
        };
        let conn = mailbox.connect();
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql())
            .expect("mailbox schema");
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES \
             (1, 'harbour', '/harbour', 1), (2, 'station', '/station', 2); \
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) \
             VALUES (1, 1, 'GoldFox', 'p', 'model-a', 1, 10), \
             (2, 1, 'BlueLake', 'p', 'model-b', 1, 20), \
             (3, 2, 'RedStone', 'p', 'model-c', 1, 30); \
             INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, \
             importance, ack_required, created_ts, attachments) VALUES \
             (1, 1, 1, 'plan', 'first plan', 'body one', 'normal', 0, 1700000000000000, '[]'), \
             (2, 1, 2, 'plan', 'second plan', 'body two', 'normal', 0, 1700000060000000, \
              '[{\"type\":\"file\",\"media_type\":\"image/webp\",\"bytes\":7,\"path\":\"a.webp\"}]'), \
             (3, 2, 3, 'alarm', 'please confirm', 'body three', 'urgent', 1, 1700000120000000, '[]'); \
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) VALUES \
             (1, 2, 'to', 5, NULL), (2, 1, 'to', NULL, NULL), (2, 2, 'cc', 5, NULL), \
             (3, 3, 'to', NULL, NULL); \
             INSERT INTO file_reservations \
             (id, project_id, agent_id, path_pattern, created_ts, expires_ts) \
             VALUES (1, 1, 2, 'src/*.rs', 1, 9000000000000000);",
        )
        .expect("mailbox rows");
        mcp_agent_mail_db::close_db_conn(conn, "watched mailbox test");
        mailbox.publish();
        mailbox
    }

    pub(crate) fn database_path(&self) -> String {
        self.dir
            .path()
            .join("mail.sqlite3")
            .to_string_lossy()
            .into_owned()
    }

    pub(crate) fn connect(&self) -> mcp_agent_mail_db::DbConn {
        mcp_agent_mail_db::DbConn::open_file(self.database_path()).expect("open the mailbox")
    }

    /// Hand the screens the mailbox as if the poller had just opened it anew.
    pub(crate) fn publish(&self) {
        let path = self.database_path();
        let found = crate::ObservedMailbox::new(
            &self.config.database_url,
            &self.config.storage_root,
            &path,
            &path,
            None,
        );
        self.state
            .publish_observed_mailbox(Some(crate::TerminalMailbox::Observed(std::sync::Arc::new(
                found,
            ))));
    }

    /// Put a folder in the place of the database, so that opening it fails.
    pub(crate) fn take_away(&self) {
        std::fs::rename(self.database_path(), self.dir.path().join("away.sqlite3"))
            .expect("take the database away");
        std::fs::create_dir(self.database_path()).expect("a folder in its place");
    }

    pub(crate) fn bring_back(&self) {
        std::fs::remove_dir(self.database_path()).expect("remove the empty folder");
        std::fs::rename(self.dir.path().join("away.sqlite3"), self.database_path())
            .expect("bring the database back");
    }

    /// Hand the screens a copy rebuilt from the archive in its place.
    pub(crate) fn publish_copy(
        &self,
        copy: &std::path::Path,
        folder: std::sync::Arc<crate::SnapshotDirGuard>,
    ) {
        let found = crate::ObservedMailbox::new(
            &self.config.database_url,
            &self.config.storage_root,
            &copy.to_string_lossy(),
            &self.database_path(),
            Some(folder),
        );
        self.state
            .publish_observed_mailbox(Some(crate::TerminalMailbox::Observed(std::sync::Arc::new(
                found,
            ))));
    }

    /// A terminal without a poller on the same mailbox: its screens read on
    /// the spot what the others have to wait for.
    pub(crate) fn unwatched(&self) -> std::sync::Arc<TuiSharedState> {
        TuiSharedState::new(&self.config)
    }

    pub(crate) fn tick_until<S: MailScreen>(
        &self,
        screen: &mut S,
        what: &str,
        done: impl Fn(&S) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut tick = 0;
        while !done(screen) {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            std::thread::sleep(Duration::from_millis(5));
            tick += 1;
            screen.tick(tick, &self.state);
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_agent_mail_core::Config;
    use std::collections::HashSet;

    #[test]
    fn a_busy_mailbox_says_what_was_busy() {
        use mcp_agent_mail_db::DbError;
        use mcp_agent_mail_tools::tool_util::db_error_to_mcp_error;

        let busy = "database pool initialization is already in progress; retry the operation";
        assert_eq!(
            operator_reason(&db_error_to_mcp_error(DbError::ResourceBusy(busy.into()))),
            format!("Busy, try again: {busy}")
        );
        let missing = db_error_to_mcp_error(DbError::not_found("Agent", "BlueLake"));
        assert_eq!(operator_reason(&missing), missing.to_string());
    }

    fn answer_of<R, T>(read: &mut BackgroundRead<R, T>) -> (R, Result<T, String>)
    where
        R: Clone + Send + 'static,
        T: Send + 'static,
    {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(answer) = read.finish() {
                return answer;
            }
            assert!(Instant::now() < deadline, "no answer from the read");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_background_read_runs_once_at_a_time_and_rests_as_long_as_it_took() {
        let mut read = BackgroundRead::<u8, u8>::default();
        assert!(read.finish().is_none());
        assert!(!read.is_resting());
        let (go, wait) = std::sync::mpsc::channel();
        assert!(read.start("test-read", 1, move |asked| {
            wait.recv().map_err(|error| error.to_string())?;
            std::thread::sleep(Duration::from_millis(500));
            Ok(asked + 10)
        }));
        assert!(!read.start("test-read", 2, |asked| Ok(*asked)));
        assert!(read.is_running());
        assert!(read.finish().is_none());
        go.send(()).expect("let the read go on");
        assert_eq!(answer_of(&mut read), (1, Ok(11)));
        assert!(!read.is_running());
        assert!(read.is_resting(), "half a second of reading, two of rest");
        assert!(read.finish().is_none(), "an answer is handed out once");
        // Only repeated reads wait; one that is asked for starts at once.
        assert!(read.start("test-read", 3, |_| Err("no".to_string())));
        assert_eq!(answer_of(&mut read), (3, Err("no".to_string())));
    }

    #[test]
    fn a_background_read_that_dies_is_reported_as_failed() {
        let mut read = BackgroundRead::<u8, u8>::default();
        assert!(read.start("test-read", 1, |_| panic!("planted")));
        let (asked, answer) = answer_of(&mut read);
        assert_eq!(asked, 1);
        assert!(answer.unwrap_err().contains("stopped unexpectedly"));
        assert!(!read.is_running());
    }

    #[test]
    fn search_debounce_uses_elapsed_time_instead_of_tick_count() {
        let start = Instant::now();
        let mut debounce = SearchDebounce {
            deadline: Some(start + SearchDebounce::INPUT_DELAY),
        };
        for _ in 0..100 {
            assert_eq!(
                debounce.remaining_at(start + Duration::from_millis(74)),
                Duration::from_millis(1),
            );
        }
        assert_eq!(
            debounce.remaining_at(start + Duration::from_millis(75)),
            Duration::ZERO,
        );
        assert_eq!(
            debounce.remaining_at(start + Duration::from_secs(1)),
            Duration::ZERO,
        );
        debounce.clear();
        assert_eq!(debounce.remaining_at(start), Duration::ZERO);
    }

    #[test]
    fn search_debounce_does_not_fast_tick_through_recovery_backoff() {
        let mut debounce = SearchDebounce::default();
        debounce.defer_for(Duration::from_secs(5));
        assert!(!debounce.is_ready());
        assert!(!debounce.prefers_fast_tick());

        debounce.restart();
        assert!(debounce.prefers_fast_tick());
        debounce.clear();
        assert!(debounce.is_ready());
    }

    #[test]
    fn operator_task_defers_work_and_preserves_origin() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let ran = Arc::new(AtomicBool::new(false));
        let worker_ran = Arc::clone(&ran);
        let cmd = operator_task(MailScreenId::Messages, "acknowledge", move || {
            worker_ran.store(true, Ordering::Release);
            Ok(OperatorTaskResult {
                summary: "receipt recorded".to_string(),
                data: serde_json::json!({ "message_id": 42 }),
            })
        });
        assert!(
            !ran.load(Ordering::Acquire),
            "dispatch must return before work starts"
        );
        let Cmd::Task(_, run) = cmd else {
            panic!("operator work must use the runtime task executor");
        };
        let MailScreenMsg::OperatorCompleted {
            screen,
            operation,
            result,
        } = run()
        else {
            panic!("operator completion");
        };
        assert!(ran.load(Ordering::Acquire));
        assert_eq!(screen, MailScreenId::Messages);
        assert_eq!(operation, "acknowledge");
        assert_eq!(result.unwrap().data["message_id"], 42);
    }

    #[test]
    fn operator_task_panic_returns_a_failure_completion() {
        let cmd = operator_task(MailScreenId::Reservations, "release", || {
            panic!("failure after a possible partial write")
        });
        let Cmd::Task(_, run) = cmd else {
            panic!("operator task");
        };
        let MailScreenMsg::OperatorCompleted {
            screen,
            operation,
            result,
        } = run()
        else {
            panic!("a panic must still settle the action");
        };
        assert_eq!(screen, MailScreenId::Reservations);
        assert_eq!(operation, "release");
        assert!(
            result
                .unwrap_err()
                .contains("check mailbox state before retrying")
        );
    }

    #[test]
    fn a_dropped_operator_command_releases_form_admission() {
        let (pending, mut guard) = PendingOperatorTask::new(7);
        let cmd = operator_task(MailScreenId::Messages, "compose:7", move || {
            guard.started();
            Ok(OperatorTaskResult {
                summary: "sent".to_string(),
                data: serde_json::Value::Null,
            })
        });
        assert_eq!(pending.request_id(), 7);
        assert!(pending.is_active());
        drop(cmd);
        assert!(
            !pending.is_active(),
            "a rejected command must allow form retry"
        );
    }

    #[test]
    fn a_started_operator_command_stays_pending_until_completion_is_delivered() {
        let (pending, mut guard) = PendingOperatorTask::new(8);
        let cmd = operator_task(MailScreenId::Messages, "compose:8", move || {
            guard.started();
            Err("send failed".to_string())
        });
        let Cmd::Task(_, run) = cmd else {
            panic!("operator task");
        };
        let completion = run();
        assert!(matches!(
            completion,
            MailScreenMsg::OperatorCompleted { result: Err(_), .. }
        ));
        assert!(
            pending.is_active(),
            "do not admit another submit ahead of the queued result"
        );
    }

    #[test]
    fn selection_state_toggle_and_clear() {
        let mut state = SelectionState::new();
        assert!(state.is_empty());
        assert!(state.toggle("msg-1"));
        assert!(state.contains(&"msg-1"));
        assert!(!state.toggle("msg-1"));
        assert!(!state.contains(&"msg-1"));
        state.select("msg-2");
        state.select("msg-3");
        assert_eq!(state.len(), 2);
        state.clear();
        assert!(state.is_empty());
        assert!(!state.visual_mode());
    }

    #[test]
    fn selection_state_select_all_and_retain() {
        let mut state = SelectionState::new();
        state.select_all(vec![1_i64, 2, 3, 4]);
        assert_eq!(state.len(), 4);
        state.retain(|id| *id % 2 == 0);
        let selected: HashSet<i64> = state.selected_items().into_iter().collect();
        assert_eq!(selected, HashSet::from([2, 4]));
    }

    #[test]
    fn selection_state_visual_mode_toggle() {
        let mut state = SelectionState::<i64>::new();
        assert!(!state.visual_mode());
        assert!(state.toggle_visual_mode());
        assert!(state.visual_mode());
        state.set_visual_mode(false);
        assert!(!state.visual_mode());
    }

    #[test]
    fn all_screen_ids_in_registry() {
        for &id in ALL_SCREEN_IDS {
            let meta = screen_meta(id);
            assert_eq!(meta.id, id);
            assert_ne!(meta.title, "");
            assert_ne!(meta.short_label, "");
            assert_ne!(meta.help_markdown, "");
        }
    }

    #[test]
    fn screen_help_markdown_follows_tui_help_contract() {
        for meta in MAIL_SCREEN_REGISTRY {
            assert!(
                meta.help_markdown
                    .contains("Bindings on this screen are rendered live below from the registry"),
                "screen {:?} help should describe live binding rendering",
                meta.id
            );
            assert!(
                meta.help_markdown.contains("Robot CLI equivalent:"),
                "screen {:?} help should point to a real robot command",
                meta.id
            );
            assert!(
                meta.help_markdown.contains("Related screens:"),
                "screen {:?} help should include cross-links",
                meta.id
            );
        }
    }

    #[test]
    fn screen_count_matches() {
        assert_eq!(ALL_SCREEN_IDS.len(), MAIL_SCREEN_REGISTRY.len());
        assert_eq!(ALL_SCREEN_IDS.len(), 16);
    }

    #[test]
    fn next_prev_wraps() {
        let first = ALL_SCREEN_IDS[0];
        let last = *ALL_SCREEN_IDS.last().unwrap();

        assert_eq!(last.next(), first);
        assert_eq!(first.prev(), last);
    }

    #[test]
    fn next_prev_round_trip() {
        for &id in ALL_SCREEN_IDS {
            assert_eq!(id.next().prev(), id);
            assert_eq!(id.prev().next(), id);
        }
    }

    #[test]
    fn from_number_valid() {
        assert_eq!(MailScreenId::from_number(1), Some(MailScreenId::Dashboard));
        assert_eq!(MailScreenId::from_number(5), Some(MailScreenId::Search));
        assert_eq!(
            MailScreenId::from_number(8),
            Some(MailScreenId::SystemHealth)
        );
        assert_eq!(MailScreenId::from_number(9), Some(MailScreenId::Timeline));
        // 0 maps to screen 10
        assert_eq!(MailScreenId::from_number(0), Some(MailScreenId::Projects));
        assert_eq!(MailScreenId::from_number(11), Some(MailScreenId::Contacts));
    }

    #[test]
    fn from_number_invalid() {
        assert_eq!(MailScreenId::from_number(17), None);
        assert_eq!(MailScreenId::from_number(100), None);
    }

    #[test]
    fn jump_key_labels_cover_current_registry() {
        assert_eq!(
            jump_key_label_for_display_index(1),
            Some("1"),
            "screen 1 should use key 1"
        );
        assert_eq!(
            jump_key_label_for_display_index(10),
            Some("0"),
            "screen 10 should use key 0"
        );
        assert_eq!(
            jump_key_label_for_display_index(11),
            Some("!"),
            "screen 11 should use key !"
        );
        assert_eq!(
            jump_key_label_for_display_index(14),
            Some("$"),
            "screen 14 should use key $"
        );
    }

    #[test]
    fn screen_from_jump_key_supports_shifted_symbols() {
        assert_eq!(screen_from_jump_key('1'), Some(MailScreenId::Dashboard));
        assert_eq!(screen_from_jump_key('0'), Some(MailScreenId::Projects));
        assert_eq!(screen_from_jump_key('!'), Some(MailScreenId::Contacts));
        assert_eq!(screen_from_jump_key('@'), Some(MailScreenId::Explorer));
        assert_eq!(screen_from_jump_key('#'), Some(MailScreenId::Analytics));
        assert_eq!(screen_from_jump_key('$'), Some(MailScreenId::Attachments));
        assert_eq!(
            screen_from_jump_key('%'),
            Some(MailScreenId::ArchiveBrowser)
        );
        assert_eq!(screen_from_jump_key('^'), Some(MailScreenId::Atc));
        assert_eq!(screen_from_jump_key(')'), None);
    }

    #[test]
    fn jump_key_legend_reflects_screen_count() {
        let legend = jump_key_legend();
        assert_eq!(legend, "1-9,0,!,@,#,$,%,^");
    }

    #[test]
    fn index_is_consistent() {
        for (i, &id) in ALL_SCREEN_IDS.iter().enumerate() {
            assert_eq!(id.index(), i);
        }
    }

    #[test]
    fn categories_are_assigned() {
        assert_eq!(
            screen_meta(MailScreenId::Dashboard).category,
            ScreenCategory::Overview
        );
        assert_eq!(
            screen_meta(MailScreenId::Messages).category,
            ScreenCategory::Communication
        );
        assert_eq!(
            screen_meta(MailScreenId::Agents).category,
            ScreenCategory::Operations
        );
        assert_eq!(
            screen_meta(MailScreenId::SystemHealth).category,
            ScreenCategory::System
        );
    }

    #[test]
    fn every_category_has_at_least_one_screen() {
        for &cat in ScreenCategory::ALL {
            let count = MAIL_SCREEN_REGISTRY
                .iter()
                .filter(|m| m.category == cat)
                .count();
            assert!(count > 0, "category {cat:?} has no screens in the registry");
        }
    }

    #[test]
    fn category_labels_are_nonempty() {
        for &cat in ScreenCategory::ALL {
            assert_ne!(cat.label(), "");
            assert_ne!(cat.short_label(), "");
            assert!(cat.short_label().len() <= 4);
        }
    }

    // ── Screen ID edge cases ────────────────────────────────────

    #[test]
    fn next_cycles_full_loop() {
        let mut id = MailScreenId::Dashboard;
        let mut visited = vec![id];
        for _ in 0..ALL_SCREEN_IDS.len() {
            id = id.next();
            visited.push(id);
        }
        // Should wrap back to start
        assert_eq!(visited[0], visited[ALL_SCREEN_IDS.len()]);
    }

    #[test]
    fn prev_cycles_full_loop() {
        let mut id = MailScreenId::Dashboard;
        let mut visited = vec![id];
        for _ in 0..ALL_SCREEN_IDS.len() {
            id = id.prev();
            visited.push(id);
        }
        assert_eq!(visited[0], visited[ALL_SCREEN_IDS.len()]);
    }

    #[test]
    fn from_number_covers_all_screens() {
        for i in 1..=ALL_SCREEN_IDS.len() {
            let id = MailScreenId::from_number(i).expect("valid index");
            assert_eq!(id, ALL_SCREEN_IDS[i - 1]);
            assert_eq!(
                jump_key_label_for_screen(id),
                jump_key_label_for_display_index(i)
            );
        }
    }

    #[test]
    fn registry_descriptions_are_nonempty() {
        for meta in MAIL_SCREEN_REGISTRY {
            assert!(
                !meta.description.is_empty(),
                "{:?} has empty description",
                meta.id
            );
        }
    }

    #[test]
    fn screen_ids_returns_all_screen_ids() {
        assert_eq!(screen_ids().len(), ALL_SCREEN_IDS.len());
        assert_eq!(screen_ids(), ALL_SCREEN_IDS);
    }

    #[test]
    fn placeholder_screen_title_matches_meta() {
        for &id in &[
            MailScreenId::Agents,
            MailScreenId::Reservations,
            MailScreenId::ToolMetrics,
        ] {
            let screen = PlaceholderScreen::new(id);
            let meta = screen_meta(id);
            assert_eq!(screen.title(), meta.title);
            assert_eq!(screen.tab_label(), meta.short_label);
        }
    }

    #[test]
    fn placeholder_screen_update_is_noop() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = PlaceholderScreen::new(MailScreenId::Agents);
        let event = Event::Key(ftui::KeyEvent::new(ftui::KeyCode::Char('q')));
        let cmd = screen.update(&event, &state);
        assert!(matches!(cmd, Cmd::None));
    }

    #[test]
    fn placeholder_screen_renders_without_panic() {
        let config = mcp_agent_mail_core::Config::default();
        let state = crate::tui_bridge::TuiSharedState::new(&config);
        let screen = PlaceholderScreen::new(MailScreenId::Agents);
        let mut pool = ftui::GraphemePool::new();
        let mut frame = ftui::Frame::new(80, 24, &mut pool);
        screen.view(&mut frame, ftui::layout::Rect::new(0, 0, 80, 24), &state);
    }

    #[test]
    fn a_long_project_keeps_the_end_of_its_name() {
        assert_eq!(name_with_project("Blue", "station", 20), "Blue [station]");
        assert_eq!(
            name_with_project("Blue", "data-station", 14),
            "Blue [\u{2026}tation]"
        );
        assert_eq!(name_with_project("BlueLake", "station", 14), "BlueLake");
        assert_eq!(name_with_project("BlueLake", "", 40), "BlueLake");
    }

    #[test]
    fn a_link_carries_the_project_of_its_name() {
        let link = DeepLinkTarget::scoped(DeepLinkTarget::AgentByName, "BlueLake@harbour");
        assert_eq!(link.target_screen(), MailScreenId::Agents);
        assert_eq!(link.label(), "Agent BlueLake in harbour");
        assert_eq!(
            link.scope(),
            (
                &DeepLinkTarget::AgentByName("BlueLake".to_string()),
                Some("harbour")
            )
        );
        let plain = DeepLinkTarget::scoped(DeepLinkTarget::ThreadById, "br-7");
        assert_eq!(plain, DeepLinkTarget::ThreadById("br-7".to_string()));
        assert_eq!(plain.clone().in_project(""), plain);
        assert_eq!(scoped_name("BlueLake", "harbour"), "BlueLake@harbour");
        assert_eq!(scoped_name("BlueLake", ""), "BlueLake");

        // A tool call may name its project by folder.
        let dir = tempfile::tempdir().expect("project folder");
        let folder = dir.path().to_string_lossy().into_owned();
        let slug = mcp_agent_mail_core::resolve_project_identity(&folder).slug;
        assert_ne!(slug, folder);
        assert_eq!(
            plain.clone().in_project(&folder).by_slug(),
            plain.in_project(&slug)
        );
        assert_eq!(
            DeepLinkTarget::ProjectBySlug(folder).by_slug(),
            DeepLinkTarget::ProjectBySlug(slug)
        );
    }

    #[test]
    fn deep_link_target_variants_exist() {
        // Ensure all variants can be constructed
        let _ = DeepLinkTarget::TimelineAtTime(0);
        let _ = DeepLinkTarget::MessageById(0);
        let _ = DeepLinkTarget::ComposeToAgent(String::new());
        let _ = DeepLinkTarget::ThreadById(String::new());
        let _ = DeepLinkTarget::AgentByName(String::new());
        let _ = DeepLinkTarget::ToolByName(String::new());
        let _ = DeepLinkTarget::ProjectBySlug(String::new());
        let _ = DeepLinkTarget::ReservationByAgent(String::new());
        let _ = DeepLinkTarget::ContactByPair(String::new(), String::new());
        let _ = DeepLinkTarget::ExplorerForAgent(String::new());
        let _ = DeepLinkTarget::SearchFocused(String::new());
    }

    #[test]
    fn default_keybindings_and_deep_link_trait_defaults() {
        let config = mcp_agent_mail_core::Config::default();
        let _state = crate::tui_bridge::TuiSharedState::new(&config);
        let mut screen = PlaceholderScreen::new(MailScreenId::Agents);
        assert!(screen.keybindings().is_empty());
        assert!(!screen.receive_deep_link(&DeepLinkTarget::MessageById(1)));
        assert!(!screen.consumes_text_input());
    }

    // ── Shell Navigation & Discoverability Contracts (br-1xt0m.1.13.6) ──

    #[test]
    fn jump_key_legend_reflects_15_screens() {
        let legend = jump_key_legend();
        assert!(legend.contains("1-9"), "legend should have digits");
        assert!(legend.contains('0'), "legend should have 0 for screen 10");
        // With 15 screens, expect shifted symbols for 11-15
        for sym in ['!', '@', '#', '$', '%'] {
            assert!(
                legend.contains(sym),
                "legend should contain '{sym}' for 14 screens, got: {legend}"
            );
        }
    }

    #[test]
    fn jump_key_coverage_all_screens() {
        // Every screen must be reachable by a jump key.
        for (i, &id) in ALL_SCREEN_IDS.iter().enumerate() {
            let key = jump_key_label_for_screen(id);
            assert!(key.is_some(), "screen {i} ({id:?}) has no jump key");
        }
    }

    #[test]
    fn short_labels_fit_in_tab_width() {
        for meta in MAIL_SCREEN_REGISTRY {
            assert!(
                meta.short_label.len() <= 12,
                "{:?} short_label '{}' exceeds 12 chars",
                meta.id,
                meta.short_label,
            );
        }
    }

    #[test]
    fn screen_descriptions_nonempty_and_actionable() {
        for meta in MAIL_SCREEN_REGISTRY {
            assert!(
                !meta.description.is_empty(),
                "{:?} has empty description",
                meta.id
            );
            // Description should be a full sentence (starts uppercase, ends with period)
            let first = meta.description.chars().next().unwrap();
            assert!(
                first.is_uppercase(),
                "{:?} description should start uppercase: '{}'",
                meta.id,
                meta.description,
            );
        }
    }

    #[test]
    fn every_category_represented() {
        let cats: std::collections::HashSet<_> =
            MAIL_SCREEN_REGISTRY.iter().map(|m| m.category).collect();
        for &cat in ScreenCategory::ALL {
            assert!(
                cats.contains(&cat),
                "ScreenCategory::{cat:?} has no assigned screens"
            );
        }
    }

    #[test]
    fn screen_ids_unique_in_registry() {
        let mut seen = std::collections::HashSet::new();
        for meta in MAIL_SCREEN_REGISTRY {
            assert!(
                seen.insert(meta.id),
                "duplicate screen id {:?} in MAIL_SCREEN_REGISTRY",
                meta.id,
            );
        }
    }

    #[test]
    fn jump_key_labels_unique() {
        let mut seen = std::collections::HashSet::new();
        for &id in ALL_SCREEN_IDS {
            if let Some(key) = jump_key_label_for_screen(id) {
                assert!(seen.insert(key), "duplicate jump key '{key}' for {id:?}");
            }
        }
    }

    #[test]
    fn screen_from_jump_key_roundtrips() {
        // For every screen with a jump key, screen_from_jump_key should return it.
        for &id in ALL_SCREEN_IDS {
            if let Some(key_str) = jump_key_label_for_screen(id) {
                let ch = key_str.chars().next().unwrap();
                let found = screen_from_jump_key(ch);
                assert_eq!(
                    found,
                    Some(id),
                    "screen_from_jump_key('{ch}') should return {id:?}"
                );
            }
        }
    }

    // ── Dirty-state / invalidation contract tests ────────────────

    #[test]
    fn dirty_since_identical_generations_produces_no_flags() {
        let data_gen = DataGeneration {
            event_total_pushed: 42,
            console_log_seq: 10,
            db_stats_gen: 3,
            request_gen: 99,
        };
        let flags = dirty_since(&data_gen, &data_gen);
        assert!(
            !flags.any(),
            "identical generations must produce zero dirty flags"
        );
        assert!(!flags.events);
        assert!(!flags.console_log);
        assert!(!flags.db_stats);
        assert!(!flags.requests);
    }

    #[test]
    fn dirty_since_detects_event_change() {
        let prev = DataGeneration::default();
        let current = DataGeneration {
            event_total_pushed: 1,
            ..prev
        };
        let flags = dirty_since(&prev, &current);
        assert!(flags.events, "events flag must be set");
        assert!(!flags.console_log);
        assert!(!flags.db_stats);
        assert!(!flags.requests);
    }

    #[test]
    fn dirty_since_detects_console_log_change() {
        let prev = DataGeneration::default();
        let current = DataGeneration {
            console_log_seq: 5,
            ..prev
        };
        let flags = dirty_since(&prev, &current);
        assert!(!flags.events);
        assert!(flags.console_log);
        assert!(!flags.db_stats);
        assert!(!flags.requests);
    }

    #[test]
    fn dirty_since_detects_db_stats_change() {
        let prev = DataGeneration::default();
        let current = DataGeneration {
            db_stats_gen: 1,
            ..prev
        };
        let flags = dirty_since(&prev, &current);
        assert!(!flags.events);
        assert!(!flags.console_log);
        assert!(flags.db_stats);
        assert!(!flags.requests);
    }

    #[test]
    fn dirty_since_detects_request_change() {
        let prev = DataGeneration::default();
        let current = DataGeneration {
            request_gen: 7,
            ..prev
        };
        let flags = dirty_since(&prev, &current);
        assert!(!flags.events);
        assert!(!flags.console_log);
        assert!(!flags.db_stats);
        assert!(flags.requests);
    }

    #[test]
    fn dirty_since_detects_multiple_changes() {
        let prev = DataGeneration {
            event_total_pushed: 10,
            console_log_seq: 5,
            db_stats_gen: 2,
            request_gen: 100,
        };
        let current = DataGeneration {
            event_total_pushed: 15,
            console_log_seq: 5, // unchanged
            db_stats_gen: 3,
            request_gen: 100, // unchanged
        };
        let flags = dirty_since(&prev, &current);
        assert!(flags.events);
        assert!(!flags.console_log);
        assert!(flags.db_stats);
        assert!(!flags.requests);
        assert!(flags.any());
    }

    #[test]
    fn dirty_flags_all_sets_every_flag() {
        let flags = DirtyFlags::all();
        assert!(flags.events);
        assert!(flags.console_log);
        assert!(flags.db_stats);
        assert!(flags.requests);
        assert!(flags.any());
    }

    #[test]
    fn dirty_flags_default_is_clean() {
        let flags = DirtyFlags::default();
        assert!(!flags.any());
    }

    #[test]
    fn data_generation_default_is_zero() {
        let data_gen = DataGeneration::default();
        assert_eq!(data_gen.event_total_pushed, 0);
        assert_eq!(data_gen.console_log_seq, 0);
        assert_eq!(data_gen.db_stats_gen, 0);
        assert_eq!(data_gen.request_gen, 0);
    }

    #[test]
    fn a_long_project_name_keeps_the_end_that_tells_it_apart() {
        assert_eq!(end_of_name("alpha", 8), "alpha");
        assert_eq!(end_of_name("data-projects-beads-rust", 10), "…eads-rust");
        assert_eq!(end_of_name("data-projects-frankentui", 10), "…rankentui");
        assert_eq!(end_of_name("proj—超長slug", 7), "…長slug");
        assert_eq!(end_of_name("alpha", 1), "…");
        assert_eq!(end_of_name("alpha", 0), "");
    }

    #[test]
    fn poller_db_context_banner_waits_while_warmup_is_pending() {
        let state = TuiSharedState::new(&Config::default());
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_WAITING_BANNER)
        );
    }

    #[test]
    fn poller_db_context_banner_says_from_the_start_that_nothing_is_read_yet() {
        let state = TuiSharedState::new(&Config::default());
        assert_eq!(
            poller_db_context_banner(&state, 0, 0),
            Some(POLLER_DB_WAITING_BANNER)
        );
        // The first look came before the server was ready.
        state.mark_db_warmup_failed();
        state.mark_db_context_unavailable();
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS - 1),
            Some(POLLER_DB_WAITING_BANNER)
        );
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_UNAVAILABLE_BANNER)
        );
    }

    #[test]
    fn poller_db_context_banner_escalates_after_warmup_failure() {
        let state = TuiSharedState::new(&Config::default());
        state.mark_db_warmup_failed();
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_UNAVAILABLE_BANNER)
        );
    }

    #[test]
    fn poller_db_context_banner_waits_until_first_available_snapshot_is_applied() {
        let state = TuiSharedState::new(&Config::default());
        state.mark_db_context_available();
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_WAITING_BANNER)
        );
    }

    #[test]
    fn poller_db_context_banner_escalates_only_once_the_first_look_failed() {
        let state = TuiSharedState::new(&Config::default());
        state.mark_db_ready();
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_WAITING_BANNER)
        );
        state.mark_db_context_unavailable();
        assert_eq!(
            poller_db_context_banner(&state, 0, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_UNAVAILABLE_BANNER)
        );
    }

    #[test]
    fn poller_db_context_banner_escalates_when_applied_data_loses_context() {
        let state = TuiSharedState::new(&Config::default());
        state.mark_db_context_available();
        state.mark_db_context_unavailable();
        assert_eq!(
            poller_db_context_banner(&state, 1, POLLER_DB_GRACE_TICKS),
            Some(POLLER_DB_UNAVAILABLE_BANNER)
        );
    }

    // ── SelectionState comprehensive tests (br-2bbt.10) ────────────

    #[test]
    fn selection_state_toggle_returns_correct_membership() {
        let mut state = SelectionState::new();
        assert!(state.toggle(42)); // select → true
        assert!(!state.toggle(42)); // deselect → false
        assert!(state.toggle(42)); // re-select → true
    }

    #[test]
    fn selection_state_select_and_deselect() {
        let mut state = SelectionState::new();
        state.select(1);
        state.select(2);
        assert_eq!(state.len(), 2);
        state.deselect(&1);
        assert_eq!(state.len(), 1);
        assert!(!state.contains(&1));
        assert!(state.contains(&2));
    }

    #[test]
    fn selection_state_selected_items_returns_all() {
        let mut state = SelectionState::new();
        state.select(3);
        state.select(1);
        state.select(2);
        let mut items = state.selected_items();
        items.sort_unstable();
        assert_eq!(items, vec![1, 2, 3]);
    }

    #[test]
    fn selection_state_clear_resets_visual_mode() {
        let mut state = SelectionState::new();
        state.select(1);
        state.toggle_visual_mode();
        assert!(state.visual_mode());
        state.clear();
        assert!(state.is_empty());
        assert!(!state.visual_mode());
    }

    #[test]
    fn selection_state_retain_filters_items() {
        let mut state = SelectionState::new();
        state.select_all(vec![1, 2, 3, 4, 5]);
        state.retain(|v| *v % 2 == 0);
        assert_eq!(state.len(), 2);
        assert!(state.contains(&2));
        assert!(state.contains(&4));
        assert!(!state.contains(&1));
    }

    #[test]
    fn selection_state_duplicate_select_is_idempotent() {
        let mut state = SelectionState::new();
        state.select(7);
        state.select(7);
        state.select(7);
        assert_eq!(state.len(), 1);
    }

    #[test]
    fn selection_state_deselect_nonexistent_is_no_op() {
        let mut state = SelectionState::<i64>::new();
        state.deselect(&99);
        assert!(state.is_empty());
    }

    #[test]
    fn selection_state_set_visual_mode() {
        let mut state = SelectionState::<i64>::new();
        state.set_visual_mode(true);
        assert!(state.visual_mode());
        state.set_visual_mode(false);
        assert!(!state.visual_mode());
    }

    #[test]
    fn selection_state_with_string_keys() {
        let mut state = SelectionState::new();
        state.select("agent:GreenCastle:src/*.rs".to_string());
        state.select("agent:BlueLake:lib/*.rs".to_string());
        assert_eq!(state.len(), 2);
        assert!(state.contains(&"agent:GreenCastle:src/*.rs".to_string()));
        state.toggle("agent:GreenCastle:src/*.rs".to_string());
        assert_eq!(state.len(), 1);
    }
}
