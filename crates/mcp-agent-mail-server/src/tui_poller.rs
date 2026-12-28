//! Periodic DB poller that feeds [`TuiSharedState`] with fresh statistics.
//!
//! The poller runs on a dedicated background thread using sync `SQLite`
//! connections (not the async pool).  It wakes every `interval`, queries
//! aggregate counts + agent list, computes deltas against the previous
//! snapshot, refreshes shared stats every cycle, and emits health pulses
//! on data changes plus periodic heartbeat intervals.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mcp_agent_mail_core::{AgentHealthInputs, compute_agent_health};
use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::guard_db_conn;
use mcp_agent_mail_db::is_sqlite_recovery_error_message;
use mcp_agent_mail_db::mail_explorer::ExplorerQuery;
use mcp_agent_mail_db::pool::{
    DbPoolConfig, SyncQuery, open_atc_sidecar_conn, read_agent_decision_counts,
    read_agent_decisions_for_subjects, try_open_atc_sidecar_conn,
};
use mcp_agent_mail_db::sqlmodel_core::{Error as SqlError, Row, Value};
use mcp_agent_mail_db::timestamps::now_micros;

use crate::tui_bridge::{DbWarmupState, TuiLoopHeartbeatKind, TuiSharedState};
use crate::tui_events::{
    AgentSummary, ContactSummary, DbStatSnapshot, MailEvent, ProjectSummary, ReservationSnapshot,
};

/// Default polling interval (2 seconds).
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Prevent accidental zero/near-zero env values from creating a busy-loop.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Manual/test overrides are allowed to go below `MIN_POLL_INTERVAL`, but never to zero.
const MIN_OVERRIDE_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Retry snapshot-gap recovery occasionally, not every poll cycle forever.
const RESERVATION_SNAPSHOT_GAP_REFRESH_INTERVAL: Duration = Duration::from_mins(1);
/// After readiness warmup fails, let the poller retry opening `SQLite` only
/// occasionally so degraded startup does not turn into repeated DB hammering.
const DB_WARMUP_FAILURE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Pause between full retries or independent ATC reads on a quiet mailbox.
const PROJECTION_RETRY_INTERVAL_MICROS: i64 = 30_000_000;

/// Maximum agents to fetch per poll cycle.  Raised from 50 to 500 to avoid
/// silently truncating the agent list in large deployments (B4 truthfulness).
const MAX_AGENTS: usize = 500;
const AGENT_HEALTH_WINDOW_MICROS: i64 = 30 * 24 * 60 * 60 * 1_000_000;
const ACK_ON_TIME_THRESHOLD_MICROS: i64 = 30 * 60 * 1_000_000;
/// Bound shared delivery joins independently of mailbox history and fleet size.
const SHARED_ACK_MESSAGE_PAGE: usize = 128;
const SHARED_ACK_VIEWER_PAGE: usize = 32;

/// Maximum projects to fetch per poll cycle.  Raised from 100 to 500 to avoid
/// silently truncating the project list in large deployments (B5 truthfulness).
const MAX_PROJECTS: usize = 500;

/// Maximum contact links to fetch per poll cycle.
const MAX_CONTACTS: usize = 200;

/// Maximum reservation rows to fetch per poll cycle.
const MAX_RESERVATIONS: usize = 1000;
/// Messages counted in one step; a stop request is honoured between steps.
const MESSAGE_COUNT_PAGE: usize = 20_000;
/// Shortest pause between two counts of the whole history.
const MESSAGE_RECOUNT_INTERVAL: Duration = Duration::from_mins(1);
/// Shortest pause before a copy rebuilt from the archive is rebuilt again.
const REBUILT_COPY_INTERVAL: Duration = Duration::from_mins(1);
/// Shortest pause between two looks at whether the archive holds more than the
/// open database.
const ARCHIVE_LOOK_INTERVAL: Duration = Duration::from_secs(15);
/// Maximum silent interval before a heartbeat `HealthPulse` is emitted.
const HEALTH_PULSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Re-evaluate legacy reservation scan mode periodically (per DB path).
#[allow(clippy::duration_suboptimal_units)]
const RESERVATION_SCAN_MODE_CACHE_TTL: Duration = Duration::from_secs(300);
static RESERVATION_SCAN_MODE_CACHE: OnceLock<Mutex<HashMap<String, ReservationScanCacheEntry>>> =
    OnceLock::new();

/// Batched aggregate counters used to populate [`DbStatSnapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DbSnapshotCounts {
    projects: u64,
    agents: u64,
    messages: u64,
    file_reservations: u64,
    contact_links: u64,
    ack_pending: u64,
}

#[derive(Debug, Clone)]
struct AgentListRow {
    id: i64,
    project: String,
    name: String,
    program: String,
    model: String,
    last_active_ts: i64,
}

#[derive(Debug, Clone, Default)]
struct AgentAckStats {
    on_time_count: u64,
    late_count: u64,
    pending_count: u64,
    p50_latency_micros: Option<u64>,
}

#[derive(Debug, Clone, Default)]
struct AgentReservationStats {
    clean: u64,
    late_release: u64,
    expired: u64,
    active: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AgentContactStats {
    respected_count: u64,
    violation_count: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct AgentHealthSourceAvailability {
    ack: bool,
    reservations: bool,
    contacts: bool,
}

#[derive(Debug, Default)]
struct ReservationSnapshotBundle {
    active_count: u64,
    active_counts_by_project: HashMap<i64, u64>,
    snapshots: Vec<ReservationSnapshot>,
}

#[derive(Debug, Clone)]
struct SnapshotHeapEntry {
    sort_key: (i64, i64),
    snapshot: ReservationSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationScanMode {
    /// Legacy mode: decode/filter all rows in Rust to preserve TEXT timestamp
    /// compatibility from very old schemas.
    FullLegacy,
    /// Fast path: rely on SQL predicates for active reservations.
    ActiveFast,
}

#[derive(Debug, Clone, Copy)]
struct ReservationScanCacheEntry {
    mode: ReservationScanMode,
    checked_at: Instant,
}

impl PartialEq for SnapshotHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.sort_key == other.sort_key
    }
}

impl Eq for SnapshotHeapEntry {}

impl PartialOrd for SnapshotHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for SnapshotHeapEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.sort_key.cmp(&other.sort_key)
    }
}

/// Groups DB queries used by the TUI poller so related reads can be fetched
/// with fewer round-trips.
struct DbStatQueryBatcher<'a> {
    conn: &'a DbConn,
    sqlite_path: Option<&'a str>,
    primary_sqlite_path: Option<&'a str>,
}

impl<'a> DbStatQueryBatcher<'a> {
    #[allow(dead_code)]
    const fn new(conn: &'a DbConn) -> Self {
        Self {
            conn,
            sqlite_path: None,
            primary_sqlite_path: None,
        }
    }

    const fn new_with_paths(
        conn: &'a DbConn,
        sqlite_path: &'a str,
        primary_sqlite_path: &'a str,
    ) -> Self {
        Self {
            conn,
            sqlite_path: Some(sqlite_path),
            primary_sqlite_path: Some(primary_sqlite_path),
        }
    }

    fn handle_query_error(&self, error: &SqlError) {
        let message = error.to_string();
        if !is_sqlite_recovery_error_message(&message) {
            return;
        }
        if let Some(path) = self.sqlite_path {
            tracing::warn!(
                path = %path,
                error = %message,
                "tui poller observed recoverable sqlite error; skipping automatic recovery from observability path"
            );
        }
    }

    fn fetch_snapshot(&self, previous: Option<&DbStatSnapshot>) -> DbStatSnapshot {
        let now = now_micros();
        let reservation_bundle =
            fetch_reservation_snapshot_bundle(self.conn, now, self.sqlite_path, previous);
        let counts =
            self.fetch_counts_with_reservation_count(reservation_bundle.active_count, previous);
        // The total includes historical identities. A successful live roster
        // query can legitimately return fewer rows, including none.
        let roster = fetch_agents_list(self.conn, self.primary_sqlite_path);
        let retry_roster = roster.is_none();
        let mut snapshot = DbStatSnapshot {
            projects: counts.projects,
            agents: counts.agents,
            messages: counts.messages,
            file_reservations: counts.file_reservations,
            contact_links: counts.contact_links,
            ack_pending: counts.ack_pending,
            agents_list: roster.unwrap_or_else(|| {
                previous
                    .filter(|_| counts.agents > 0)
                    .map_or_else(Vec::new, |snapshot| snapshot.agents_list.clone())
            }),
            projects_list: fetch_projects_list_with_reservation_counts(
                self.conn,
                Some(&reservation_bundle.active_counts_by_project),
            ),
            contacts_list: fetch_contacts_list(self.conn),
            reservation_snapshots: reservation_bundle.snapshots,
            timestamp_micros: now,
        };
        restore_missing_detail_lists_from_previous(previous, &mut snapshot, self.sqlite_path);
        refill_missing_detail_lists_from_sqlite(
            &mut snapshot,
            self.sqlite_path,
            self.primary_sqlite_path,
            retry_roster,
            &reservation_bundle.active_counts_by_project,
        );
        restore_missing_project_rollup_counts_from_previous(
            previous,
            &mut snapshot,
            self.sqlite_path,
        );
        restore_missing_contact_rows_from_previous(previous, &mut snapshot, self.sqlite_path);
        snapshot
    }

    #[cfg(test)]
    fn fetch_counts(&self) -> DbSnapshotCounts {
        let now = now_micros();
        let reservation_count = self.count_active_reservations(now);
        self.fetch_counts_with_reservation_count(reservation_count, None)
    }

    fn fetch_counts_with_reservation_count(
        &self,
        reservation_count: u64,
        previous: Option<&DbStatSnapshot>,
    ) -> DbSnapshotCounts {
        let core_counts_sql = "SELECT \
             (SELECT COUNT(*) FROM projects) AS projects_count, \
             (SELECT COUNT(*) FROM agents) AS agents_count, \
             (SELECT COUNT(*) FROM messages) AS messages_count, \
             (SELECT COUNT(*) FROM agent_links) AS contacts_count";
        let batched_rows = match self.conn.query_sync(core_counts_sql, &[]) {
            Ok(rows) => Some(rows),
            Err(err) => {
                self.handle_query_error(&err);
                None
            }
        };

        let batched = batched_rows
            .and_then(|rows| rows.into_iter().next())
            .map(|row| {
                let read_count = |key: &str| {
                    row.get_named::<i64>(key)
                        .ok()
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0)
                };
                DbSnapshotCounts {
                    projects: read_count("projects_count"),
                    agents: read_count("agents_count"),
                    messages: read_count("messages_count"),
                    file_reservations: reservation_count,
                    contact_links: read_count("contacts_count"),
                    ack_pending: 0,
                }
            });

        if let Some(mut counts) = batched {
            counts.ack_pending = self
                .fetch_ack_pending_count()
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.ack_pending));
            return counts;
        }

        self.fetch_counts_fallback_with_reservation_count(reservation_count, previous)
    }

    fn fetch_counts_fallback_with_reservation_count(
        &self,
        reservation_count: u64,
        previous: Option<&DbStatSnapshot>,
    ) -> DbSnapshotCounts {
        DbSnapshotCounts {
            projects: self
                .run_count_query("SELECT COUNT(*) AS c FROM projects", &[])
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.projects)),
            agents: self
                .run_count_query("SELECT COUNT(*) AS c FROM agents", &[])
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.agents)),
            messages: self
                .run_count_query("SELECT COUNT(*) AS c FROM messages", &[])
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.messages)),
            file_reservations: reservation_count,
            contact_links: self
                .run_count_query("SELECT COUNT(*) AS c FROM agent_links", &[])
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.contact_links)),
            ack_pending: self
                .fetch_ack_pending_count()
                .unwrap_or_else(|| previous_count(previous, |snapshot| snapshot.ack_pending)),
        }
    }

    fn fetch_ack_pending_count(&self) -> Option<u64> {
        // This counter has always counted recipient obligations, not distinct
        // messages. A shared delivery contributes one obligation per eligible
        // unacknowledged viewer; its direct recipients retain precedence.
        with_poller_read_snapshot(self.conn, || {
            let shared = ExplorerQuery::shared_mailbox_schema_available(self.conn)
                .map_err(|error| error.to_string())?;
            let direct = self
                .run_count_query(
                    "SELECT COALESCE(SUM(ack_pending_count), 0) AS c FROM inbox_stats",
                    &[],
                )
                .or_else(|| {
                    self.run_count_query(
                        "SELECT COUNT(*) AS c FROM message_recipients \
                         WHERE ack_ts IS NULL \
                           AND message_id IN (SELECT id FROM messages WHERE ack_required = 1)",
                        &[],
                    )
                })
                .ok_or_else(|| "direct acknowledgement count is unavailable".to_string())?;
            let shared = if shared {
                shared_ack_pending_count(self.conn)?
            } else {
                0
            };
            direct
                .checked_add(shared)
                .ok_or_else(|| "acknowledgement count overflow".to_string())
        })
        .map_err(|error| {
            tracing::warn!(%error, "tui poller acknowledgement count unavailable");
        })
        .ok()
    }

    fn run_count_query(&self, sql: &str, params: &[Value]) -> Option<u64> {
        match self.conn.query_sync(sql, params) {
            Ok(rows) => rows
                .into_iter()
                .next()
                .and_then(|row| row.get_named::<i64>("c").ok())
                .and_then(|v| u64::try_from(v).ok()),
            Err(err) => {
                self.handle_query_error(&err);
                None
            }
        }
    }

    #[cfg(test)]
    fn count_active_reservations(&self, now: i64) -> u64 {
        // Keep count semantics in lock-step with `is_active_reservation_row`.
        // Legacy databases may store active sentinels in `released_ts` as text
        // (`"0"`, `"0.0"`, `"null"`, etc.), which SQL-only `IS NULL` checks miss.
        // The Rust row scanner is authoritative and already used for snapshots.
        self.count_active_reservations_fallback_scan(now)
    }

    #[cfg(test)]
    fn count_active_reservations_fallback_scan(&self, now: i64) -> u64 {
        let rows = match self.conn.query_sync(
            "SELECT expires_ts AS raw_expires_ts, released_ts AS raw_released_ts FROM file_reservations",
            &[],
        ) {
            Ok(rows) => rows,
            Err(err) => {
                self.handle_query_error(&err);
                return 0;
            }
        };
        #[cfg(test)]
        if let Some(first) = rows.first() {
            debug_row_shape("count_active_reservations_fallback_scan", first);
        }
        u64::try_from(
            rows.into_iter()
                .filter(|row| {
                    is_active_reservation_row(row, now, "raw_expires_ts", "raw_released_ts")
                })
                .count(),
        )
        .unwrap_or(u64::MAX)
    }
}

// ──────────────────────────────────────────────────────────────────────
// DbPoller
// ──────────────────────────────────────────────────────────────────────

/// Periodically queries the `SQLite` database and pushes [`DbStatSnapshot`]
/// into [`TuiSharedState`].  Emits `MailEvent::HealthPulse` on each
/// change so the event stream stays up to date.
pub struct DbPoller {
    state: Arc<TuiSharedState>,
    database_url: String,
    interval: Duration,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
}

struct PollerConnectionState {
    conn: DbConn,
    sqlite_path: String,
    primary_sqlite_path: String,
    _snapshot_dir: Option<Arc<crate::SnapshotDirGuard>>,
    last_data_version: Option<i64>,
    last_reservation_snapshot_gap_refresh_micros: i64,
    /// Completion time of the last full projection, including detail fallback.
    /// Bounds unknown-version polling and repeated unchanged detail gaps.
    last_full_snapshot_micros: i64,
    last_decision_refresh_micros: i64,
}

/// The mailbox the poller has open and what it keeps about it between polls.
struct MailboxWatch {
    connection: PollerConnectionState,
    mailbox: Arc<crate::ObservedMailbox>,
    examined: Instant,
    examination_took: Duration,
    archive_look: ArchiveLook,
    message_counts: RunningMessageCounts,
}

impl MailboxWatch {
    /// Whether the mailbox has to be examined again. Mail that arrives never
    /// reaches a rebuilt copy, but rebuilding takes minutes on a large
    /// mailbox, so the pause grows with its cost.
    fn is_outdated(&mut self) -> bool {
        if self.mailbox.is_rebuilt_copy() {
            self.examined.elapsed()
                >= REBUILT_COPY_INTERVAL.max(self.examination_took.saturating_mul(20))
        } else if self.mailbox.file_was_replaced() {
            // A file that cannot be opened is not examined without a pause.
            self.examined.elapsed() >= self.examination_took
        } else {
            self.archive_look.found_more(&self.mailbox)
        }
    }
}

/// Looks now and then whether the archive holds more than a live file, as
/// after a pull or a restore the server had no part in.
///
/// Every archived message is read once mail has arrived since the last look,
/// so each look runs beside the poller and costs at most a fiftieth of the time.
struct ArchiveLook {
    running: Option<Receiver<(bool, Duration)>>,
    last: Instant,
    took: Duration,
}

impl ArchiveLook {
    fn found_more(&mut self, mailbox: &Arc<crate::ObservedMailbox>) -> bool {
        if let Some(answers) = &self.running {
            let (more, took) = match answers.try_recv() {
                Ok(answer) => answer,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => (false, self.last.elapsed()),
            };
            *self = Self {
                running: None,
                last: Instant::now(),
                took,
            };
            return more;
        }
        if self.last.elapsed() >= ARCHIVE_LOOK_INTERVAL.max(self.took.saturating_mul(50)) {
            let mailbox = Arc::clone(mailbox);
            let (answer, answers) = sync_channel(1);
            let spawned = thread::Builder::new()
                .name("tui-archive-look".into())
                .stack_size(mcp_agent_mail_core::worker_stack_size())
                .spawn(move || {
                    let started = Instant::now();
                    let more = mailbox.archive_holds_more();
                    let _ = answer.send((more, started.elapsed()));
                });
            if let Err(error) = spawned {
                tracing::debug!(%error, "tui poller could not look at the archive");
            }
            self.last = Instant::now();
            self.running = Some(answers);
        }
        false
    }
}

/// How many messages each agent sent or received.
///
/// Every poll reads only the messages it had not seen. One statement over both
/// tables takes most of a minute on a mailbox of 200,000 messages.
#[derive(Default)]
struct RunningMessageCounts {
    by_agent: HashMap<i64, u64>,
    /// Messages counted so far, and the highest id among them.
    counted: u64,
    last_id: Option<i64>,
    complete: bool,
    /// When the whole history was last counted again, and how long that took.
    recounted: Option<(Instant, Duration)>,
}

impl RunningMessageCounts {
    /// Bring the counts up to date. `total` is the number of messages the
    /// poller read since the previous call.
    fn refresh(
        &mut self,
        conn: &DbConn,
        total: u64,
        mut keep_going: impl FnMut() -> bool,
    ) -> Result<(), String> {
        let before = self.counted;
        self.count_new_messages(conn, &mut keep_going)?;
        // Messages are appended, so the total lies between both counts. It
        // does not when rows were removed, or restored below the highest id.
        let recount_due = self.recounted.is_none_or(|(at, took)| {
            at.elapsed() >= MESSAGE_RECOUNT_INTERVAL.max(took.saturating_mul(50))
        });
        if self.complete && !(before..=self.counted).contains(&total) && recount_due {
            let started = Instant::now();
            *self = Self::default();
            let result = self.count_new_messages(conn, &mut keep_going);
            self.recounted = Some((Instant::now(), started.elapsed()));
            result?;
        }
        Ok(())
    }

    fn count_new_messages(
        &mut self,
        conn: &DbConn,
        keep_going: &mut impl FnMut() -> bool,
    ) -> Result<(), String> {
        self.complete = false;
        while keep_going() {
            // The bounds are written out: the engine seeks a row-id range only
            // for integer literals.
            let newer = self
                .last_id
                .map_or_else(String::new, |id| format!("WHERE id > {id} "));
            let page = query_id_pairs(
                conn,
                &format!(
                    "SELECT id, sender_id FROM messages {newer}ORDER BY id \
                     LIMIT {MESSAGE_COUNT_PAGE}"
                ),
            )?;
            let Some(&(last_id, _)) = page.last() else {
                self.complete = true;
                break;
            };
            let newer = self
                .last_id
                .map_or_else(String::new, |id| format!("message_id > {id} AND "));
            let receipts = query_id_pairs(
                conn,
                &format!(
                    "SELECT message_id, agent_id FROM message_recipients \
                     WHERE {newer}message_id <= {last_id}"
                ),
            )?;
            for (_, sender) in &page {
                *self.by_agent.entry(*sender).or_insert(0) += 1;
            }
            for (message, recipient) in receipts {
                // A message to oneself is one message.
                let sender = page
                    .binary_search_by_key(&message, |(id, _)| *id)
                    .ok()
                    .map(|position| page[position].1);
                if sender != Some(recipient) {
                    *self.by_agent.entry(recipient).or_insert(0) += 1;
                }
            }
            self.last_id = Some(last_id);
            self.counted = self
                .counted
                .saturating_add(u64::try_from(page.len()).unwrap_or(u64::MAX));
            if page.len() < MESSAGE_COUNT_PAGE {
                self.complete = true;
                break;
            }
        }
        Ok(())
    }

    /// The counts of the listed agents, under the names the list shows.
    fn of_listed_agents(
        &self,
        conn: &DbConn,
        listed: &[AgentSummary],
    ) -> Result<Vec<AgentMessageCount>, String> {
        let listed: HashSet<(&str, &str)> = listed
            .iter()
            .map(|agent| (agent.project.as_str(), agent.name.as_str()))
            .collect();
        let slugs: HashMap<i64, String> = conn
            .query_sync("SELECT id, slug FROM projects", &[])
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|row| {
                let slug = row.get_as::<String>(1).ok()?.trim().to_string();
                (!slug.is_empty()).then_some((row.get_as::<i64>(0).ok()?, slug))
            })
            .collect();
        let agents = conn
            .query_sync("SELECT id, project_id, name FROM agents", &[])
            .map_err(|error| error.to_string())?;
        Ok(agents
            .into_iter()
            .filter_map(|row| {
                let id = row.get_as::<i64>(0).ok()?;
                let project_id = row.get_as::<i64>(1).unwrap_or(0);
                let project = slugs
                    .get(&project_id)
                    .cloned()
                    .unwrap_or_else(|| format!("[unknown-project-{project_id}]"));
                let name = row
                    .get_as::<String>(2)
                    .ok()
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| format!("[unknown-agent-{id}]"));
                listed
                    .contains(&(project.as_str(), name.as_str()))
                    .then(|| AgentMessageCount {
                        messages: self.by_agent.get(&id).copied().unwrap_or(0),
                        project,
                        name,
                    })
            })
            .collect())
    }
}

/// How many messages one listed agent sent or received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentMessageCount {
    pub(crate) project: String,
    pub(crate) name: String,
    pub(crate) messages: u64,
}

/// Rows of two ids. A row that cannot be read as such fails the whole read, so
/// a count is never silently too low.
fn query_id_pairs(conn: &DbConn, sql: &str) -> Result<Vec<(i64, i64)>, String> {
    conn.query_sync(sql, &[])
        .map_err(|error| error.to_string())?
        .iter()
        .map(|row| {
            row.get_as::<i64>(0)
                .and_then(|first| Ok((first, row.get_as::<i64>(1)?)))
                .map_err(|error| error.to_string())
        })
        .collect()
}

/// Handle returned by [`DbPoller::start`].
pub struct DbPollerHandle {
    join: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
}

impl DbPoller {
    /// Create a new poller.  Call [`Self::start`] to spawn the background
    /// thread.
    #[must_use]
    pub fn new(state: Arc<TuiSharedState>, database_url: String) -> Self {
        Self {
            state,
            database_url,
            interval: poll_interval_from_env(),
            stop: Arc::new(AtomicBool::new(false)),
            wake: Arc::new((Mutex::new(()), Condvar::new())),
        }
    }

    /// Override the polling interval (for tests).
    #[must_use]
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval.max(MIN_OVERRIDE_POLL_INTERVAL);
        self
    }

    /// Spawn the background polling thread.
    #[must_use]
    pub fn start(self) -> DbPollerHandle {
        let stop = Arc::clone(&self.stop);
        let wake = Arc::clone(&self.wake);
        let state = Arc::clone(&self.state);
        // From here on the poller examines the mailbox. A screen drawn before
        // it is done waits for its answer instead of examining it as well.
        self.state
            .publish_observed_mailbox(Some(crate::TerminalMailbox::Unreadable));
        let join = thread::Builder::new()
            .name("tui-db-poller".into())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || {
                self.run();
            });
        let join = match join {
            Ok(join) => Some(join),
            Err(error) => {
                state.publish_observed_mailbox(None);
                handle_poller_spawn_failure(&state, &error);
                None
            }
        };
        DbPollerHandle { join, stop, wake }
    }

    /// Open the mailbox if none is open, and look again when what is open can
    /// no longer be current. The screens open what is found here.
    fn renew_watch(
        &self,
        watch: &mut Option<MailboxWatch>,
        published: &mut Option<Arc<crate::ObservedMailbox>>,
    ) {
        if watch.as_mut().is_some_and(|open| !open.is_outdated()) {
            return;
        }
        let config = self.state.config_snapshot();
        let storage_root = std::path::Path::new(&config.storage_root);
        let started = Instant::now();
        let Some(connection) = open_poller_connection_state(&self.database_url, storage_root)
        else {
            if let Some(open) = watch.as_mut() {
                // An older view of the mailbox is better than none.
                open.examined = Instant::now();
                open.examination_took = started.elapsed();
            } else {
                *published = None;
                self.state
                    .publish_observed_mailbox(Some(crate::TerminalMailbox::Unreadable));
            }
            return;
        };
        let found = crate::ObservedMailbox::new(
            &self.database_url,
            storage_root,
            &connection.sqlite_path,
            &connection.primary_sqlite_path,
            connection._snapshot_dir.clone(),
        );
        // Screens reopen the mailbox when they are handed another one. The
        // same live file is no reason to.
        let mailbox = published
            .take()
            .filter(|known| known.is_same_live_file(&found))
            .unwrap_or_else(|| Arc::new(found));
        *published = Some(Arc::clone(&mailbox));
        self.state
            .publish_observed_mailbox(Some(crate::TerminalMailbox::Observed(Arc::clone(&mailbox))));
        let examination_took = started.elapsed();
        *watch = Some(MailboxWatch {
            connection,
            mailbox,
            examined: Instant::now(),
            examination_took,
            archive_look: ArchiveLook {
                running: None,
                last: Instant::now(),
                took: examination_took,
            },
            message_counts: RunningMessageCounts::default(),
        });
    }

    /// Count the messages that arrived since the previous poll and tell the
    /// Agents screen. A failure leaves the last counts standing.
    fn refresh_message_counts(&self, watch: &mut MailboxWatch, snapshot: &DbStatSnapshot) {
        let conn = &watch.connection.conn;
        let result = watch
            .message_counts
            .refresh(conn, snapshot.messages, || {
                self.state.mark_loop_tick(TuiLoopHeartbeatKind::DbPoll);
                !self.stop.load(Ordering::Relaxed)
            })
            .and_then(|()| {
                if watch.message_counts.complete {
                    watch
                        .message_counts
                        .of_listed_agents(conn, &snapshot.agents_list)
                        .map(Some)
                } else {
                    Ok(None)
                }
            });
        match result {
            Ok(Some(counts)) => self.state.publish_agent_message_counts(counts),
            Ok(None) => {}
            Err(error) => {
                watch.message_counts.complete = false;
                tracing::debug!(%error, "tui poller could not count the messages per agent");
            }
        }
    }

    /// Main polling loop.
    #[allow(clippy::too_many_lines)]
    fn run(self) {
        let mut prev = DbStatSnapshot::default();
        let now = Instant::now();
        let mut last_health_emit = now
            .checked_sub(HEALTH_PULSE_HEARTBEAT_INTERVAL)
            .unwrap_or(now);
        let mut panic_recovery_active = false;
        let mut watch: Option<MailboxWatch> = None;
        let mut published: Option<Arc<crate::ObservedMailbox>> = None;
        let mut last_warmup_failure_retry = now
            .checked_sub(DB_WARMUP_FAILURE_RETRY_INTERVAL)
            .unwrap_or(now);

        while !self.stop.load(Ordering::Relaxed) {
            let poll_started = Instant::now();
            self.state.mark_loop_tick(TuiLoopHeartbeatKind::DbPoll);
            let mut allow_poll = true;
            let mut warmup_wait_consumed_interval = false;
            let mut poll_fetch_started = None;
            if watch.is_none() && prev.timestamp_micros == 0 {
                match self.state.wait_for_db_warmup(self.interval) {
                    DbWarmupState::Ready => {}
                    DbWarmupState::Pending => {
                        allow_poll = false;
                        warmup_wait_consumed_interval = true;
                    }
                    DbWarmupState::Failed => {
                        let now = Instant::now();
                        if warmup_failure_retry_due(
                            last_warmup_failure_retry,
                            now,
                            DB_WARMUP_FAILURE_RETRY_INTERVAL,
                        ) {
                            last_warmup_failure_retry = now;
                        } else {
                            allow_poll = false;
                        }
                    }
                }
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            // Fetch fresh snapshot
            let snapshot_update = if allow_poll {
                poll_fetch_started = Some(Instant::now());
                if let Ok(snapshot) = catch_optional_panic(std::panic::AssertUnwindSafe(|| {
                    self.renew_watch(&mut watch, &mut published);
                    watch.as_mut().and_then(|open| {
                        fetch_db_stats_with_connection(&mut open.connection, &prev)
                    })
                })) {
                    if panic_recovery_active {
                        tracing::info!(
                            "tui-db-poller recovered after a panic; resuming normal polling"
                        );
                        panic_recovery_active = false;
                    }
                    snapshot
                } else {
                    watch = None;
                    self.state.mark_db_context_unavailable();
                    if !panic_recovery_active {
                        tracing::warn!(
                            "tui-db-poller recovered from a panic while polling DB; keeping UI alive"
                        );
                        panic_recovery_active = true;
                    }
                    None
                }
            } else {
                None
            };
            if let Some(update) = snapshot_update {
                self.state.mark_loop_success(
                    TuiLoopHeartbeatKind::DbPoll,
                    poll_fetch_started.unwrap_or(poll_started),
                );
                self.state.mark_db_context_available();
                self.state.mark_db_ready();
                let new_snapshot = matches!(update, DbPollSnapshotUpdate::Snapshot(_));
                match update {
                    DbPollSnapshotUpdate::Snapshot(snapshot) => {
                        let changed = snapshot_delta(&prev, &snapshot).any_changed();
                        self.state.update_db_stats(snapshot.clone());
                        if changed || last_health_emit.elapsed() >= HEALTH_PULSE_HEARTBEAT_INTERVAL
                        {
                            let _ = self
                                .state
                                .push_event(MailEvent::health_pulse(snapshot.clone()));
                            last_health_emit = Instant::now();
                        }
                        prev = snapshot;
                    }
                    DbPollSnapshotUpdate::TimestampOnly(now_micros) => {
                        self.state.refresh_db_stats_timestamp(now_micros);
                        prev.timestamp_micros = now_micros;
                        if last_health_emit.elapsed() >= HEALTH_PULSE_HEARTBEAT_INTERVAL {
                            let _ = self.state.push_event(MailEvent::health_pulse(prev.clone()));
                            last_health_emit = Instant::now();
                        }
                    }
                }
                // The roster is on screen by now, so the first count of a long
                // history holds nothing up.
                let counted = catch_optional_panic(std::panic::AssertUnwindSafe(|| {
                    let open = watch.as_mut()?;
                    (new_snapshot || !open.message_counts.complete)
                        .then(|| self.refresh_message_counts(open, &prev))
                }));
                if counted.is_err() {
                    watch = None;
                }
                last_warmup_failure_retry = Instant::now()
                    .checked_sub(DB_WARMUP_FAILURE_RETRY_INTERVAL)
                    .unwrap_or_else(Instant::now);
            } else if allow_poll {
                self.state.mark_loop_failure(TuiLoopHeartbeatKind::DbPoll);
                self.state.mark_db_context_unavailable();
                watch = None;
            }

            if self.stop.load(Ordering::Relaxed) {
                break;
            }

            if warmup_wait_consumed_interval {
                continue;
            }

            // When the DB engine lacks PRAGMA data_version (e.g. FrankenSQLite),
            // the poller cannot cheaply detect changes and must run full
            // snapshots periodically.  Extend the sleep interval between polls
            // to avoid burning CPU on expensive no-op queries.
            let effective_interval = if watch
                .as_ref()
                .is_some_and(|open| open.connection.last_data_version.is_none())
            {
                self.interval.max(Duration::from_secs(5))
            } else {
                self.interval
            };

            // Block until the next interval or an explicit stop wakeup.
            //
            // Lost-wakeup safety (finding F8): the stop side stores the flag
            // and then notifies while holding this mutex, and the predicate
            // below re-checks the flag under the same mutex — so a stop that
            // lands between our last flag check and the condvar park is
            // observed immediately instead of costing a full poll interval.
            let (lock, cvar) = &*self.wake;
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = cvar.wait_timeout_while(guard, effective_interval, |_: &mut ()| {
                !self.stop.load(Ordering::Relaxed)
            });
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
        }
    }
}

/// Budget for joining the poller thread at shutdown. The poller may be inside
/// an unbounded synchronous SQLite query (finding F4c); after this budget the
/// thread is detached instead of wedging shutdown, mirroring `wbq_shutdown`'s
/// `safe_to_join` fallback in mcp-agent-mail-storage.
const DB_POLLER_JOIN_BUDGET: Duration = Duration::from_secs(5);
/// Poll cadence for the bounded join: `std::thread::JoinHandle` has no
/// `join_timeout`, so we poll `is_finished()` against a deadline.
const DB_POLLER_JOIN_POLL: Duration = Duration::from_millis(20);

/// Join `handle` if it finishes within `budget`; otherwise drop (detach) it.
///
/// Returns `true` when the thread was joined, `false` when it was detached.
fn join_with_deadline(handle: JoinHandle<()>, budget: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            drop(handle);
            return false;
        }
        thread::sleep(poll);
    }
    let _ = handle.join();
    true
}

impl DbPollerHandle {
    fn store_stop_and_wake(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // Notify while holding the mutex (finding F8): the poller's
        // `wait_timeout_while` predicate re-checks the stop flag under this
        // mutex, so notifying under it guarantees a poller thread between its
        // flag check and the condvar park cannot miss the wakeup.
        let _guard = self
            .wake
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.wake.1.notify_all();
    }

    /// Signal the poller to stop and wait (bounded) for the thread to exit.
    pub fn stop(&mut self) {
        self.store_stop_and_wake();
        self.join();
    }

    /// Signal stop without waiting.
    pub fn signal_stop(&self) {
        self.store_stop_and_wake();
    }

    /// Wait (bounded) for the thread to exit (call after `signal_stop`).
    ///
    /// The wait is bounded by [`DB_POLLER_JOIN_BUDGET`]: the poller thread can
    /// be stuck inside an unbounded synchronous SQLite query, and an untimed
    /// join here would wedge the whole graceful-shutdown sequence (finding
    /// F4c). On timeout the thread is detached with a warning; it exits on
    /// its own the next time it observes the stop flag.
    pub fn join(&mut self) {
        if let Some(join) = self.join.take()
            && !join_with_deadline(join, DB_POLLER_JOIN_BUDGET, DB_POLLER_JOIN_POLL)
        {
            tracing::warn!(
                budget_secs = DB_POLLER_JOIN_BUDGET.as_secs(),
                "tui-db-poller did not exit within the join budget (likely wedged in a \
                 synchronous SQLite query); detaching the thread so shutdown can proceed"
            );
        }
    }
}

impl Drop for DbPollerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod join_deadline_tests {
    use super::join_with_deadline;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn joins_a_prompt_thread_within_budget() {
        let handle = std::thread::spawn(|| {});
        assert!(join_with_deadline(
            handle,
            Duration::from_secs(5),
            Duration::from_millis(1),
        ));
    }

    #[test]
    fn detaches_a_wedged_thread_after_the_budget() {
        let release = Arc::new(AtomicBool::new(false));
        let thread_release = Arc::clone(&release);
        let handle = std::thread::spawn(move || {
            while !thread_release.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let started = Instant::now();
        assert!(!join_with_deadline(
            handle,
            Duration::from_millis(50),
            Duration::from_millis(5),
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        release.store(true, Ordering::Relaxed);
    }
}

fn tui_poller_spawn_failure_message(error: &std::io::Error) -> String {
    format!("TUI startup: DB poller failed to start ({error})")
}

fn handle_poller_spawn_failure(state: &Arc<TuiSharedState>, error: &std::io::Error) {
    tracing::warn!(
        error = %error,
        "failed to spawn tui db poller; continuing without live DB polling"
    );
    state.mark_db_warmup_failed();
    state.push_console_log(tui_poller_spawn_failure_message(error));
}

// ──────────────────────────────────────────────────────────────────────
// DB query helpers
// ──────────────────────────────────────────────────────────────────────

/// Run a closure that returns `Option<T>`, converting unwind panics into `Err`.
///
/// The TUI poller uses this to keep the UI responsive when underlying storage
/// layers panic unexpectedly (for example, during transient driver failures).
fn catch_optional_panic<T, F>(fetcher: F) -> std::thread::Result<Option<T>>
where
    F: FnOnce() -> Option<T> + std::panic::UnwindSafe,
{
    std::panic::catch_unwind(fetcher)
}

/// Fetch a complete [`DbStatSnapshot`] from the database.
///
/// Opens a fresh sync connection, runs aggregate queries, and returns
/// the snapshot.  On any error, returns `None` so callers can keep the
/// previous snapshot instead of clearing existing data.
#[cfg(test)]
fn fetch_db_stats(database_url: &str) -> Option<DbStatSnapshot> {
    let (conn, sqlite_path) = open_sync_connection_with_path(database_url)?;
    Some(DbStatQueryBatcher::new_with_paths(&conn, &sqlite_path, &sqlite_path).fetch_snapshot(None))
}

/// Hand a screen under test what one poll of this database publishes.
#[cfg(test)]
pub(crate) fn publish_one_poll(state: &TuiSharedState, database_url: &str) {
    let snapshot = fetch_db_stats(database_url).expect("poll the test database");
    let (conn, _) = open_sync_connection_with_path(database_url).expect("open the test database");
    let mut counts = RunningMessageCounts::default();
    counts
        .refresh(&conn, snapshot.messages, || true)
        .expect("count the messages");
    let counts = counts
        .of_listed_agents(&conn, &snapshot.agents_list)
        .expect("name the counted agents");
    state.update_db_stats(snapshot);
    state.publish_agent_message_counts(counts);
}

fn open_poller_connection_state(
    database_url: &str,
    storage_root: &std::path::Path,
) -> Option<PollerConnectionState> {
    let observed = match crate::open_observability_sync_db_connection(
        database_url,
        storage_root,
        "tui db poller",
    ) {
        Ok(db) => db?,
        Err(error) => {
            tracing::warn!(
                error = %error,
                database_url,
                storage_root = %storage_root.display(),
                "tui db poller observability snapshot unavailable"
            );
            return None;
        }
    };
    let primary_sqlite_path = observed.primary_sqlite_path().to_owned();
    let (conn, sqlite_path, snapshot_dir) = observed.into_parts();
    Some(PollerConnectionState {
        conn,
        sqlite_path,
        primary_sqlite_path,
        _snapshot_dir: snapshot_dir,
        last_data_version: None,
        last_reservation_snapshot_gap_refresh_micros: 0,
        last_full_snapshot_micros: 0,
        last_decision_refresh_micros: 0,
    })
}

enum DbPollSnapshotUpdate {
    Snapshot(DbStatSnapshot),
    TimestampOnly(i64),
}

fn fetch_db_stats_with_connection(
    state: &mut PollerConnectionState,
    previous: &DbStatSnapshot,
) -> Option<DbPollSnapshotUpdate> {
    fetch_db_stats_with_clock(state, previous, now_micros)
}

/// An unresolved detail gap is not evidence of a new database revision. For
/// example, the aggregate agent count includes retired identities whereas the
/// visible agent list deliberately excludes them. Retry the full projection at
/// the fallback cadence, not on every poll forever (GH#354). A backward clock
/// jump permits one refresh; its completion establishes the new clock anchor.
const fn projection_refresh_due(now: i64, last_completed: i64) -> bool {
    last_completed <= 0
        || now < last_completed
        || now.saturating_sub(last_completed) >= PROJECTION_RETRY_INTERVAL_MICROS
}

fn fetch_db_stats_with_clock(
    state: &mut PollerConnectionState,
    previous: &DbStatSnapshot,
    mut clock: impl FnMut() -> i64,
) -> Option<DbPollSnapshotUpdate> {
    let now = clock();
    let data_version = query_data_version(&state.conn, Some(&state.sqlite_path));
    let must_refresh_for_expiry = reservation_expiry_requires_time_refresh(previous, now);
    let must_refresh_for_snapshot_gap = reservation_snapshot_gap_requires_refresh(
        previous,
        now,
        state.last_reservation_snapshot_gap_refresh_micros,
    );
    let full_retry_due = projection_refresh_due(now, state.last_full_snapshot_micros);
    let must_refresh_for_detail_gap = snapshot_has_missing_detail_lists(previous) && full_retry_due;
    // A changed or newly available version still refreshes immediately. Only
    // repeated attempts against unchanged/unknown revisions use the retry gate.
    let version_unchanged = match (data_version, state.last_data_version) {
        (Some(current), Some(prev)) => current == prev,
        _ => false,
    };
    let batcher = DbStatQueryBatcher::new_with_paths(
        &state.conn,
        &state.sqlite_path,
        &state.primary_sqlite_path,
    );
    if version_unchanged && previous.timestamp_micros > 0 {
        let update = if must_refresh_for_detail_gap {
            let snapshot = batcher.fetch_snapshot(Some(previous));
            state.last_full_snapshot_micros = clock();
            state.last_decision_refresh_micros = state.last_full_snapshot_micros;
            Some(snapshot)
        } else {
            let mut update = (must_refresh_for_expiry || must_refresh_for_snapshot_gap)
                .then(|| refresh_reservation_time_sensitive_snapshot(state, previous, now));
            if !previous.agents_list.is_empty()
                && projection_refresh_due(now, state.last_decision_refresh_micros)
            {
                refresh_quiet_agent_decisions(state, previous, now, &mut update);
                state.last_decision_refresh_micros = clock();
            }
            update
        };
        state.last_data_version = data_version;
        update_reservation_snapshot_gap_refresh_state(
            state,
            must_refresh_for_snapshot_gap,
            update.as_ref().unwrap_or(previous),
            now,
        );
        return Some(update.map_or(
            DbPollSnapshotUpdate::TimestampOnly(now),
            DbPollSnapshotUpdate::Snapshot,
        ));
    }
    // Unknown versions use the same completion-based budget. A detail gap
    // cannot override it, but reservation expiry and gap recovery retain their
    // independent time-sensitive refresh behavior.
    if data_version.is_none()
        && previous.timestamp_micros > 0
        && !must_refresh_for_detail_gap
        && !must_refresh_for_expiry
        && !must_refresh_for_snapshot_gap
        && !full_retry_due
    {
        return Some(DbPollSnapshotUpdate::TimestampOnly(now));
    }
    let snapshot = batcher.fetch_snapshot(Some(previous));
    // Include query and fallback-connection work in the attempt. Slow work
    // must not consume its own pause and immediately schedule another scan.
    state.last_full_snapshot_micros = clock();
    state.last_decision_refresh_micros = state.last_full_snapshot_micros;
    if snapshot_is_empty(&snapshot)
        && required_mail_schema_state(&state.conn) != RequiredMailSchemaState::Present
    {
        return None;
    }
    state.last_data_version = data_version;
    update_reservation_snapshot_gap_refresh_state(
        state,
        must_refresh_for_snapshot_gap,
        &snapshot,
        now,
    );
    Some(DbPollSnapshotUpdate::Snapshot(snapshot))
}

const fn snapshot_is_empty(snapshot: &DbStatSnapshot) -> bool {
    snapshot.projects == 0
        && snapshot.agents == 0
        && snapshot.messages == 0
        && snapshot.file_reservations == 0
        && snapshot.contact_links == 0
        && snapshot.ack_pending == 0
        && snapshot.agents_list.is_empty()
        && snapshot.projects_list.is_empty()
        && snapshot.contacts_list.is_empty()
        && snapshot.reservation_snapshots.is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequiredMailSchemaState {
    Present,
    Missing,
    Unknown,
}

fn required_mail_schema_state(conn: &DbConn) -> RequiredMailSchemaState {
    // Empty snapshots are only trustworthy when the concrete columns used by
    // the poller queries exist, not merely when table names happen to exist.
    for (table, columns) in [
        ("projects", &["id", "slug", "human_key", "created_at"][..]),
        (
            "agents",
            &["id", "project_id", "name", "program", "last_active_ts"][..],
        ),
        ("messages", &["id", "project_id"][..]),
        (
            "file_reservations",
            &[
                "id",
                "agent_id",
                "project_id",
                "path_pattern",
                "exclusive",
                "created_ts",
                "expires_ts",
                "released_ts",
            ][..],
        ),
        (
            "agent_links",
            &[
                "id",
                "a_agent_id",
                "b_agent_id",
                "a_project_id",
                "b_project_id",
                "status",
                "reason",
                "updated_ts",
                "expires_ts",
            ][..],
        ),
        ("message_recipients", &["id", "message_id", "ack_ts"][..]),
    ] {
        match table_has_required_columns(conn, table, columns) {
            Some(true) => {}
            Some(false) => return RequiredMailSchemaState::Missing,
            None => return RequiredMailSchemaState::Unknown,
        }
    }
    RequiredMailSchemaState::Present
}

fn table_has_required_columns(
    conn: &DbConn,
    table: &str,
    required_columns: &[&str],
) -> Option<bool> {
    let available_columns = table_column_names(conn, table)?;
    Some(
        required_columns
            .iter()
            .all(|column_name| available_columns.contains(*column_name)),
    )
}

fn table_column_names(conn: &DbConn, table: &str) -> Option<std::collections::HashSet<String>> {
    let rows = conn
        .query_sync(&format!("PRAGMA table_info({table})"), &[])
        .ok()?;
    if rows.is_empty() {
        return Some(std::collections::HashSet::new());
    }
    Some(
        rows.into_iter()
            .filter_map(|row| pragma_table_info_column_name(&row))
            .collect(),
    )
}

fn pragma_table_info_column_name(row: &Row) -> Option<String> {
    row.get_named::<String>("name")
        .ok()
        .or_else(|| row.get_as::<String>(1).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn refresh_reservation_time_sensitive_snapshot(
    state: &PollerConnectionState,
    previous: &DbStatSnapshot,
    now_micros: i64,
) -> DbStatSnapshot {
    let Some(bundle) =
        try_fetch_reservation_snapshot_bundle(&state.conn, now_micros, Some(&state.sqlite_path))
    else {
        let mut snapshot = previous.clone();
        snapshot.timestamp_micros = now_micros;
        return snapshot;
    };
    apply_reservation_bundle_to_snapshot(previous, bundle, now_micros)
}

/// The primary DB version does not advance when ATC writes to its sidecar or
/// when a decision ages out. Read just the visible subjects and update a
/// snapshot only if an operator-visible count changed.
fn refresh_quiet_agent_decisions(
    state: &PollerConnectionState,
    previous: &DbStatSnapshot,
    now: i64,
    update: &mut Option<DbStatSnapshot>,
) {
    let Ok(sidecar) = try_open_atc_sidecar_conn(&state.primary_sqlite_path) else {
        return;
    };
    let rows = if let Some(sidecar) = sidecar {
        let subjects = previous
            .agents_list
            .iter()
            .filter(|agent| agent.health.is_some())
            .map(|agent| agent.name.as_str());
        let Some(rows) = read_agent_decisions_for_subjects(
            &state.conn,
            &sidecar,
            subjects,
            now.saturating_sub(AGENT_HEALTH_WINDOW_MICROS),
        ) else {
            return;
        };
        rows
    } else {
        Vec::new()
    };
    let counts: HashMap<_, _> = rows
        .iter()
        .map(|row| ((row.project_slug.as_str(), row.subject.as_str()), row.count))
        .collect();
    for (index, agent) in previous.agents_list.iter().enumerate() {
        let Some(health) = &agent.health else {
            continue;
        };
        let count = counts
            .get(&(agent.project.as_str(), agent.name.as_str()))
            .copied()
            .unwrap_or(0);
        if count != health.decision_count {
            let snapshot = update.get_or_insert_with(|| previous.clone());
            if let Some(health) = &mut snapshot.agents_list[index].health {
                health.decision_count = count;
            }
            snapshot.timestamp_micros = now;
        }
    }
}

fn apply_reservation_bundle_to_snapshot(
    previous: &DbStatSnapshot,
    bundle: ReservationSnapshotBundle,
    now_micros: i64,
) -> DbStatSnapshot {
    let mut snapshot = previous.clone();
    snapshot.file_reservations = bundle.active_count;
    for project in &mut snapshot.projects_list {
        project.reservation_count = bundle
            .active_counts_by_project
            .get(&project.id)
            .copied()
            .unwrap_or(0);
    }
    snapshot.reservation_snapshots = bundle.snapshots;
    restore_missing_reservation_snapshots_from_previous(previous, &mut snapshot);
    snapshot.timestamp_micros = now_micros;
    snapshot
}

fn restore_missing_reservation_snapshots_from_previous(
    previous: &DbStatSnapshot,
    snapshot: &mut DbStatSnapshot,
) {
    if snapshot.file_reservations == 0 || snapshot.file_reservations > MAX_RESERVATIONS as u64 {
        return;
    }
    let expected_rows = usize::try_from(snapshot.file_reservations).unwrap_or(MAX_RESERVATIONS);
    if snapshot.reservation_snapshots.len() >= expected_rows
        || previous.file_reservations != snapshot.file_reservations
        || previous.reservation_snapshots.len() != expected_rows
    {
        return;
    }

    let current_rows = snapshot.reservation_snapshots.len();
    snapshot.reservation_snapshots = previous.reservation_snapshots.clone();
    tracing::warn!(
        current_rows,
        expected_rows,
        "tui poller reservation snapshot rows came back partially truncated while the uncapped active count stayed stable; preserving previous reservation detail rows"
    );
}

const fn update_reservation_snapshot_gap_refresh_state(
    state: &mut PollerConnectionState,
    must_refresh_for_snapshot_gap: bool,
    snapshot: &DbStatSnapshot,
    now_micros: i64,
) {
    if must_refresh_for_snapshot_gap {
        state.last_reservation_snapshot_gap_refresh_micros = now_micros;
    } else if snapshot.file_reservations == 0 || !snapshot.reservation_snapshots.is_empty() {
        state.last_reservation_snapshot_gap_refresh_micros = 0;
    }
}

fn warmup_failure_retry_due(last_attempt: Instant, now: Instant, retry_interval: Duration) -> bool {
    now.duration_since(last_attempt) >= retry_interval
}

fn reservation_expiry_requires_time_refresh(previous: &DbStatSnapshot, now_micros: i64) -> bool {
    if previous.file_reservations == 0 {
        return false;
    }
    previous
        .reservation_snapshots
        .iter()
        .filter(|snapshot| !snapshot.is_released())
        .any(|snapshot| snapshot.expires_ts > 0 && snapshot.expires_ts <= now_micros)
}

fn reservation_snapshot_gap_requires_refresh(
    previous: &DbStatSnapshot,
    now_micros: i64,
    last_refresh_micros: i64,
) -> bool {
    if previous.file_reservations == 0 || !previous.reservation_snapshots.is_empty() {
        return false;
    }
    if last_refresh_micros <= 0 {
        return true;
    }
    now_micros.saturating_sub(last_refresh_micros)
        >= i64::try_from(RESERVATION_SNAPSHOT_GAP_REFRESH_INTERVAL.as_micros()).unwrap_or(i64::MAX)
}

/// Open a sync live-write `SQLite` connection from a database URL.
///
/// The compose dispatcher holds the process write-activity lease before it
/// calls this function and through transaction completion. Keep this path
/// separate from the best-effort observability opener: that reader may run a
/// guarded fresh-schema bootstrap, which would otherwise nest a second writer
/// acquisition after recovery has started draining the outer compose lease.
#[must_use]
pub fn open_sync_write_connection_pub(database_url: &str) -> Option<DbConn> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return None;
    }
    let cfg = DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    };
    let path = crate::resolve_server_sync_sqlite_path(&cfg.sqlite_path().ok()?);
    if path == ":memory:" {
        return None;
    }
    crate::open_sync_db_connection_with_busy_timeout(
        &path,
        crate::BEST_EFFORT_SYNC_DB_BUSY_TIMEOUT_MS,
        "TUI compose dispatch",
    )
    .ok()
}

/// Open a sync `SQLite` connection from a database URL.
#[cfg(test)]
fn open_sync_connection(database_url: &str) -> Option<DbConn> {
    open_sync_connection_with_path(database_url).map(|(conn, _)| conn)
}

#[cfg(test)]
fn open_sync_connection_with_path(database_url: &str) -> Option<(DbConn, String)> {
    // `:memory:` URLs would create a brand-new private DB per poll cycle,
    // which diverges from the server pool and yields misleading empty
    // snapshots. Skip polling in that mode instead of reporting false zeros.
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(database_url) {
        return None;
    }
    let cfg = DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    };
    let path = crate::resolve_server_sync_sqlite_path(&cfg.sqlite_path().ok()?);
    match path.as_str() {
        ":memory:" => None,
        _ => crate::open_best_effort_sync_db_connection(&path)
            .ok()
            .map(|conn| (conn, path)),
    }
}

fn query_data_version(conn: &DbConn, sqlite_path: Option<&str>) -> Option<i64> {
    match conn.query_sync("PRAGMA data_version", &[]) {
        Ok(rows) => rows.first().and_then(|row| {
            row.get_named::<i64>("data_version")
                .ok()
                .or_else(|| row.get_as::<i64>(0).ok())
        }),
        Err(err) => {
            let message = err.to_string();
            if is_sqlite_recovery_error_message(&message)
                && let Some(path) = sqlite_path
            {
                tracing::warn!(
                    path = %path,
                    error = %message,
                    "tui poller data-version probe hit recoverable sqlite error; skipping automatic recovery from observability path"
                );
            }
            None
        }
    }
}

const fn snapshot_has_missing_detail_lists(snapshot: &DbStatSnapshot) -> bool {
    (snapshot.agents > 0 && snapshot.agents_list.is_empty())
        || (snapshot.projects > 0 && snapshot.projects_list.is_empty())
        || (snapshot.contact_links > 0 && snapshot.contacts_list.is_empty())
}

fn restore_missing_detail_lists_from_previous(
    previous: Option<&DbStatSnapshot>,
    snapshot: &mut DbStatSnapshot,
    sqlite_path: Option<&str>,
) {
    let Some(previous) = previous else {
        return;
    };

    restore_missing_agent_fields_from_previous(
        &mut snapshot.agents_list,
        &previous.agents_list,
        sqlite_path,
    );
    maybe_reuse_previous_detail_list(
        "projects",
        snapshot.projects,
        MAX_PROJECTS,
        &mut snapshot.projects_list,
        &previous.projects_list,
        sqlite_path,
    );
    maybe_reuse_previous_detail_list(
        "contacts",
        snapshot.contact_links,
        MAX_CONTACTS,
        &mut snapshot.contacts_list,
        &previous.contacts_list,
        sqlite_path,
    );
}

/// Patch per-row holes in `current_agents` by looking up the matching agent
/// in `previous_agents` by name. This handles the case where the batched
/// fetch lands intact (same row count, same identities) but an individual
/// column came back NULL/empty because of a concurrent writer race or a
/// planner-specific truncation path. Without this, the TUI would regress
/// "RedStone/claude" to "RedStone/" the instant the poller sampled mid-write.
fn restore_missing_agent_fields_from_previous(
    current_agents: &mut [AgentSummary],
    previous_agents: &[AgentSummary],
    sqlite_path: Option<&str>,
) {
    if current_agents.is_empty() || previous_agents.is_empty() {
        return;
    }

    if current_agents.len() == previous_agents.len()
        && current_agents.iter().any(agent_summary_missing_core_fields)
        && current_agents
            .iter()
            .zip(previous_agents)
            .all(|(current, previous)| {
                current.name == previous.name
                    && current.project == previous.project
                    && unique_previous_agent_summary(previous_agents, current).is_some()
            })
    {
        current_agents.clone_from_slice(previous_agents);
        tracing::warn!(
            path = sqlite_path.unwrap_or("<unknown>"),
            rows = current_agents.len(),
            "tui poller restored previous agent list after partial current batch"
        );
        return;
    }

    let mut patched = 0_usize;
    for agent in current_agents.iter_mut() {
        if agent.name.is_empty() {
            continue;
        }
        if !agent_summary_missing_core_fields(agent) {
            continue;
        }
        let Some(prev) = unique_previous_agent_summary(previous_agents, agent) else {
            continue;
        };
        if agent.program.is_empty() && !prev.program.is_empty() {
            agent.program.clone_from(&prev.program);
            patched = patched.saturating_add(1);
        }
        if agent.last_active_ts == 0 && prev.last_active_ts != 0 {
            agent.last_active_ts = prev.last_active_ts;
            patched = patched.saturating_add(1);
        }
    }
    if patched > 0 {
        tracing::warn!(
            path = sqlite_path.unwrap_or("<unknown>"),
            patched_fields = patched,
            "tui poller backfilled empty agent fields from previous snapshot"
        );
    }
}

fn agent_summary_missing_core_fields(agent: &AgentSummary) -> bool {
    agent.program.is_empty() || agent.last_active_ts == 0
}

fn unique_previous_agent_summary<'a>(
    previous_agents: &'a [AgentSummary],
    current_agent: &AgentSummary,
) -> Option<&'a AgentSummary> {
    let mut matching = previous_agents.iter().filter(|prev| {
        prev.name == current_agent.name
            && (current_agent.project.is_empty() || prev.project == current_agent.project)
    });
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

fn unique_previous_project_summary<F>(
    previous_rows: &[ProjectSummary],
    mut predicate: F,
) -> Option<&ProjectSummary>
where
    F: FnMut(&ProjectSummary) -> bool,
{
    let mut matching = previous_rows.iter().filter(|row| predicate(row));
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

fn restore_missing_project_rollup_counts_from_previous(
    previous: Option<&DbStatSnapshot>,
    snapshot: &mut DbStatSnapshot,
    sqlite_path: Option<&str>,
) {
    let Some(previous) = previous else {
        return;
    };
    if snapshot.projects_list.is_empty() || previous.projects_list.is_empty() {
        return;
    }

    let restore_agent_counts = snapshot.agents > 0
        && snapshot
            .projects_list
            .iter()
            .all(|project| project.agent_count == 0);
    let restore_message_counts = snapshot.messages > 0
        && snapshot
            .projects_list
            .iter()
            .all(|project| project.message_count == 0);
    let restore_reservation_counts = snapshot.file_reservations > 0
        && snapshot
            .projects_list
            .iter()
            .all(|project| project.reservation_count == 0);
    if !(restore_agent_counts || restore_message_counts || restore_reservation_counts) {
        return;
    }

    let mut restored_agent_rows = 0_usize;
    let mut restored_message_rows = 0_usize;
    let mut restored_reservation_rows = 0_usize;
    for row in &mut snapshot.projects_list {
        let previous_row = unique_previous_project_summary(&previous.projects_list, |candidate| {
            candidate.slug == row.slug && candidate.human_key == row.human_key
        })
        .or_else(|| {
            unique_previous_project_summary(&previous.projects_list, |candidate| {
                candidate.slug == row.slug
            })
        });
        let Some(previous_row) = previous_row else {
            continue;
        };
        if row.created_at == 0 {
            row.created_at = previous_row.created_at;
        }
        if restore_agent_counts && row.agent_count == 0 {
            row.agent_count = previous_row.agent_count;
            restored_agent_rows += 1;
        }
        if restore_message_counts && row.message_count == 0 {
            row.message_count = previous_row.message_count;
            restored_message_rows += 1;
        }
        if restore_reservation_counts && row.reservation_count == 0 {
            row.reservation_count = previous_row.reservation_count;
            restored_reservation_rows += 1;
        }
    }

    if restored_agent_rows > 0 || restored_message_rows > 0 || restored_reservation_rows > 0 {
        tracing::warn!(
            path = sqlite_path.unwrap_or("<unknown>"),
            restored_agent_rows,
            restored_message_rows,
            restored_reservation_rows,
            "tui poller project rollup counts came back false-zero while summary totals remained nonzero; preserving previous per-project counts"
        );
    }
}

fn restore_missing_contact_rows_from_previous(
    previous: Option<&DbStatSnapshot>,
    snapshot: &mut DbStatSnapshot,
    sqlite_path: Option<&str>,
) {
    let Some(previous) = previous else {
        return;
    };
    if snapshot.contacts_list.is_empty() || previous.contacts_list.is_empty() {
        return;
    }

    // Row-level repair: even if the snapshot row count matches, individual
    // contacts may come back with `[unknown-project-N]` placeholders when a
    // concurrent project delete/rename races the join-backfill.  Use the
    // previous snapshot to restore the real slug on a per-(from_agent,
    // to_agent, from_project_slug) basis.  This is before the whole-list
    // truncation path so preservation happens even when list sizes match.
    restore_missing_contact_project_slugs_from_previous(
        &mut snapshot.contacts_list,
        &previous.contacts_list,
        sqlite_path,
    );

    if snapshot.contact_links == 0 || snapshot.contact_links > MAX_CONTACTS as u64 {
        return;
    }

    let expected_rows = usize::try_from(snapshot.contact_links).unwrap_or(MAX_CONTACTS);
    if snapshot.contacts_list.len() >= expected_rows
        || previous.contacts_list.len() != expected_rows
    {
        return;
    }

    let current_rows = snapshot.contacts_list.len();
    snapshot.contacts_list = previous.contacts_list.clone();
    tracing::warn!(
        path = sqlite_path.unwrap_or("<unknown>"),
        current_rows,
        expected_rows,
        "tui poller contacts list came back partially truncated while summary count stayed within the uncapped window; preserving previous contact rows"
    );
}

/// Swap `[unknown-project-N]` placeholder slugs back to the real slug from
/// the previous snapshot. Matches contacts by the stable identity fields
/// (`from_agent`, `to_agent`, `from_project_slug`) so we only patch rows
/// that clearly correspond to the same link — a genuinely different
/// project shows up as a different `from_project_slug` and is left alone.
fn restore_missing_contact_project_slugs_from_previous(
    current_contacts: &mut [ContactSummary],
    previous_contacts: &[ContactSummary],
    sqlite_path: Option<&str>,
) {
    let mut patched = 0_usize;
    for contact in current_contacts.iter_mut() {
        let to_placeholder = contact.to_project_slug.starts_with("[unknown-project-");
        let from_placeholder = contact.from_project_slug.starts_with("[unknown-project-");
        if !to_placeholder && !from_placeholder {
            continue;
        }
        // Match on identity fields that shouldn't change across polls:
        // from_agent + to_agent, plus the non-placeholder project slug
        // when available (to avoid collapsing a pair that genuinely lives
        // across two projects).
        let Some(prev) = unique_previous_contact_summary(previous_contacts, contact) else {
            continue;
        };
        if to_placeholder && !prev.to_project_slug.starts_with("[unknown-project-") {
            contact.to_project_slug.clone_from(&prev.to_project_slug);
            patched = patched.saturating_add(1);
        }
        if from_placeholder && !prev.from_project_slug.starts_with("[unknown-project-") {
            contact
                .from_project_slug
                .clone_from(&prev.from_project_slug);
            patched = patched.saturating_add(1);
        }
    }
    if patched > 0 {
        tracing::warn!(
            path = sqlite_path.unwrap_or("<unknown>"),
            patched_slugs = patched,
            "tui poller repaired `[unknown-project-*]` placeholder slugs in contacts list from previous snapshot"
        );
    }
}

fn unique_previous_contact_summary<'a>(
    previous_contacts: &'a [ContactSummary],
    current_contact: &ContactSummary,
) -> Option<&'a ContactSummary> {
    let from_placeholder = current_contact
        .from_project_slug
        .starts_with("[unknown-project-");
    let to_placeholder = current_contact
        .to_project_slug
        .starts_with("[unknown-project-");

    let mut matching = previous_contacts.iter().filter(|prev| {
        prev.from_agent == current_contact.from_agent
            && prev.to_agent == current_contact.to_agent
            && prev.status == current_contact.status
            && prev.reason == current_contact.reason
            && prev.updated_ts == current_contact.updated_ts
            && prev.expires_ts == current_contact.expires_ts
            && (from_placeholder || prev.from_project_slug == current_contact.from_project_slug)
            && (to_placeholder || prev.to_project_slug == current_contact.to_project_slug)
    });
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

fn refill_missing_detail_lists_from_sqlite(
    snapshot: &mut DbStatSnapshot,
    sqlite_path: Option<&str>,
    primary_sqlite_path: Option<&str>,
    retry_roster: bool,
    reservation_counts: &HashMap<i64, u64>,
) {
    let refill_agents = retry_roster && snapshot.agents > 0 && snapshot.agents_list.is_empty();
    if !refill_agents
        && (snapshot.projects == 0 || !snapshot.projects_list.is_empty())
        && (snapshot.contact_links == 0 || !snapshot.contacts_list.is_empty())
    {
        return;
    }
    let Some(sqlite_path) = sqlite_path else {
        return;
    };
    let Ok(conn) = crate::open_best_effort_sync_db_connection(sqlite_path) else {
        return;
    };
    // Wrap in DbConnGuard so the best-effort live connection closes at scope
    // exit.
    let conn = guard_db_conn(conn, "tui_poller::refill_missing_detail_lists");

    if refill_agents {
        snapshot.agents_list = fetch_agents_list(&conn, primary_sqlite_path).unwrap_or_default();
    }
    if snapshot.projects > 0 && snapshot.projects_list.is_empty() {
        snapshot.projects_list =
            fetch_projects_list_with_reservation_counts(&conn, Some(reservation_counts));
    }
    if snapshot.contact_links > 0 && snapshot.contacts_list.is_empty() {
        snapshot.contacts_list = fetch_contacts_list(&conn);
    }
}

fn maybe_reuse_previous_detail_list<T: Clone>(
    label: &str,
    total_count: u64,
    max_rows: usize,
    current_rows: &mut Vec<T>,
    previous_rows: &[T],
    sqlite_path: Option<&str>,
) {
    if total_count == 0 || previous_rows.is_empty() {
        return;
    }
    if current_rows.is_empty() {
        tracing::warn!(
            path = sqlite_path.unwrap_or("<unknown>"),
            list = label,
            total_count,
            preserved_rows = previous_rows.len(),
            "tui poller detail list came back empty while summary count remained nonzero; preserving previous rows"
        );
        *current_rows = previous_rows.to_vec();
        return;
    }

    if total_count > max_rows as u64 {
        return;
    }
    let expected_rows = usize::try_from(total_count).unwrap_or(max_rows);
    if current_rows.len() >= expected_rows || previous_rows.len() != expected_rows {
        return;
    }
    let current_row_count = current_rows.len();
    tracing::warn!(
        path = sqlite_path.unwrap_or("<unknown>"),
        list = label,
        total_count,
        current_row_count,
        preserved_rows = previous_rows.len(),
        "tui poller detail list came back partially truncated while the uncapped summary count stayed stable; preserving previous rows"
    );
    *current_rows = previous_rows.to_vec();
}

pub(crate) fn timestamp_sort_expr(column: &str) -> String {
    format!(
        "CASE \
           WHEN typeof({column}) IN ('integer', 'real') THEN CAST({column} AS INTEGER) \
           WHEN typeof({column}) = 'text' THEN CASE \
             WHEN instr(trim({column}), ' ') > 0 \
               OR instr(trim({column}), ':') > 0 \
               OR (length(trim({column})) >= 10 \
                   AND substr(trim({column}), 5, 1) = '-' \
                   AND substr(trim({column}), 8, 1) = '-') \
             THEN COALESCE( \
               CAST(strftime('%s', trim({column})) AS INTEGER) * 1000000 + \
               CASE \
                 WHEN instr(trim({column}), '.') > 0 THEN CAST( \
                   substr(trim({column}) || '000000', instr(trim({column}), '.') + 1, 6) \
                   AS INTEGER \
                 ) \
                 ELSE 0 \
               END, \
               0 \
             ) \
             ELSE CAST(CAST(trim({column}) AS REAL) AS INTEGER) \
           END \
           ELSE 0 \
         END"
    )
}

/// Fetch the agent list ordered by most recently active.
fn fetch_agents_list(
    conn: &DbConn,
    primary_sqlite_path: Option<&str>,
) -> Option<Vec<AgentSummary>> {
    let base_rows = fetch_agent_list_rows(conn)?;
    let health_inputs = fetch_agent_health_inputs(conn, &base_rows, primary_sqlite_path);
    let agents = base_rows
        .into_iter()
        .map(|row| {
            let health = health_inputs.get(&row.id).map(compute_agent_health);
            AgentSummary {
                project: row.project,
                name: row.name,
                program: row.program,
                model: row.model,
                last_active_ts: row.last_active_ts,
                health,
            }
        })
        .collect();
    Some(agents)
}

fn fetch_agent_list_rows(conn: &DbConn) -> Option<Vec<AgentListRow>> {
    let available_columns = table_column_names(conn, "agents")?;
    if !available_columns.contains("id") {
        return None;
    }
    let has_project_id = available_columns.contains("project_id");
    let has_projects_slug = table_has_required_columns(conn, "projects", &["id", "slug"])?;
    let has_name = available_columns.contains("name");
    let has_program = available_columns.contains("program");
    let has_model = available_columns.contains("model");
    let has_last_active = available_columns.contains("last_active_ts");
    let has_retired_at = available_columns.contains("retired_at");
    let has_deregistration_ledger =
        table_has_required_columns(conn, "agent_deregistrations", &["agent_id"])?;

    let raw_project_id_select = if has_project_id {
        "a.project_id AS raw_project_id"
    } else {
        "0 AS raw_project_id"
    };
    let project_slug_select = if has_project_id && has_projects_slug {
        "COALESCE(p.slug, '') AS project_slug"
    } else {
        "'' AS project_slug"
    };
    let name_select = if has_name { "a.name" } else { "NULL AS name" };
    let program_select = if has_program {
        "a.program"
    } else {
        "'' AS program"
    };
    let model_select = if has_model {
        "COALESCE(a.model, '') AS model"
    } else {
        "'' AS model"
    };
    let last_active_select = if has_last_active {
        "a.last_active_ts"
    } else {
        "0 AS last_active_ts"
    };
    let project_join = if has_project_id && has_projects_slug {
        "LEFT JOIN projects p ON p.id = a.project_id"
    } else {
        ""
    };
    let roster_order = if has_last_active {
        format!(
            "{} DESC, a.id DESC",
            timestamp_sort_expr("a.last_active_ts")
        )
    } else {
        "a.id DESC".to_string()
    };
    let mut lifecycle_predicates = Vec::with_capacity(2);
    if has_retired_at {
        lifecycle_predicates.push("a.retired_at IS NULL");
    }
    if has_deregistration_ledger {
        lifecycle_predicates
            .push("NOT EXISTS (SELECT 1 FROM agent_deregistrations d WHERE d.agent_id = a.id)");
    }
    let lifecycle_where = if lifecycle_predicates.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", lifecycle_predicates.join(" AND "))
    };
    let rows = conn
        .query_sync(
            &format!(
                "SELECT \
                    a.id AS raw_agent_id, \
                    {raw_project_id_select}, \
                    {project_slug_select}, \
                    {name_select}, \
                    {program_select}, \
                    {model_select}, \
                    {last_active_select} \
                 FROM agents a \
                 {project_join} \
                 {lifecycle_where} \
                 ORDER BY {roster_order} \
                 LIMIT {MAX_AGENTS}"
            ),
            &[],
        )
        .ok()?;
    rows.into_iter()
        .map(|row| {
            let agent_id = parse_raw_i64(&row, "raw_agent_id")?;
            let project_id = parse_raw_i64(&row, "raw_project_id").unwrap_or(0);
            let project = row
                .get_named::<String>("project_slug")
                .ok()
                .or_else(|| row.get_as::<String>(2).ok())
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| {
                    if has_project_id {
                        format!("[unknown-project-{project_id}]")
                    } else {
                        String::new()
                    }
                });
            let name = row
                .get_named::<String>("name")
                .ok()
                .or_else(|| row.get_as::<String>(3).ok())
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("[unknown-agent-{agent_id}]"));
            let program = row
                .get_named::<String>("program")
                .ok()
                .or_else(|| row.get_as::<String>(4).ok())
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_default();
            let model = row
                .get_named::<String>("model")
                .ok()
                .or_else(|| row.get_as::<String>(5).ok())
                .unwrap_or_default();
            Some(AgentListRow {
                id: agent_id,
                project,
                name,
                program,
                model,
                last_active_ts: parse_raw_ts(&row, "last_active_ts"),
            })
        })
        .collect()
}

fn fetch_agent_health_inputs(
    conn: &DbConn,
    agents: &[AgentListRow],
    primary_sqlite_path: Option<&str>,
) -> HashMap<i64, AgentHealthInputs> {
    if agents.is_empty() {
        return HashMap::new();
    }

    let now = now_micros();
    let window_start = now.saturating_sub(AGENT_HEALTH_WINDOW_MICROS);
    let ids = agents
        .iter()
        .map(|agent| agent.id.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let source_availability = agent_health_source_availability(conn);
    let ack_stats = if source_availability.ack {
        fetch_agent_ack_stats(conn, &ids, window_start)
    } else {
        HashMap::new()
    };
    let reservation_stats = if source_availability.reservations {
        fetch_agent_reservation_stats(conn, &ids, window_start, now)
    } else {
        HashMap::new()
    };
    let contact_stats = if source_availability.contacts {
        fetch_agent_contact_stats(conn, &ids, window_start, now)
    } else {
        HashMap::new()
    };
    let decision_counts = primary_sqlite_path
        .and_then(open_atc_sidecar_conn)
        .map_or_else(HashMap::new, |sidecar| {
            let identities: Vec<_> = agents
                .iter()
                .map(|agent| (agent.id, agent.name.as_str()))
                .collect();
            read_agent_decision_counts(conn, &sidecar, &identities, window_start)
        });

    agents
        .iter()
        .map(|agent| {
            let ack = ack_stats.get(&agent.id).cloned().unwrap_or_default();
            let reservation = reservation_stats
                .get(&agent.id)
                .cloned()
                .unwrap_or_default();
            let contact = contact_stats.get(&agent.id).cloned().unwrap_or_default();
            let contact_observed = contact.respected_count + contact.violation_count > 0;
            let age = (agent.last_active_ts > 0).then_some(nonnegative_i64_to_u64(
                now.saturating_sub(agent.last_active_ts),
            ));
            (
                agent.id,
                AgentHealthInputs {
                    ack_on_time_count: ack.on_time_count,
                    ack_late_count: ack.late_count,
                    ack_pending_count: ack.pending_count,
                    ack_p50_latency_micros: ack.p50_latency_micros,
                    reservation_clean_count: reservation.clean,
                    reservation_late_release_count: reservation.late_release,
                    reservation_expired_count: reservation.expired,
                    reservation_active_count: reservation.active,
                    contact_policy_respected_count: contact_observed
                        .then_some(contact.respected_count),
                    contact_policy_violation_count: contact_observed
                        .then_some(contact.violation_count),
                    last_active_age_micros: age,
                    decision_count: decision_counts.get(&agent.id).copied().unwrap_or(0),
                },
            )
        })
        .collect()
}

fn agent_health_source_availability(conn: &DbConn) -> AgentHealthSourceAvailability {
    let ack = table_has_required_columns(conn, "messages", &["id", "ack_required", "created_ts"])
        .unwrap_or(false)
        && table_has_required_columns(
            conn,
            "message_recipients",
            &["message_id", "agent_id", "ack_ts"],
        )
        .unwrap_or(false);

    let reservations = table_has_required_columns(
        conn,
        "file_reservations",
        &["agent_id", "created_ts", "expires_ts", "released_ts"],
    )
    .unwrap_or(false);

    let contacts = table_has_required_columns(conn, "messages", &["id", "created_ts", "sender_id"])
        .unwrap_or(false)
        && table_has_required_columns(conn, "message_recipients", &["message_id", "agent_id"])
            .unwrap_or(false)
        && table_has_required_columns(
            conn,
            "agent_links",
            &["a_agent_id", "b_agent_id", "status", "expires_ts"],
        )
        .unwrap_or(false)
        && table_has_required_columns(conn, "agents", &["id", "contact_policy"]).unwrap_or(false);

    AgentHealthSourceAvailability {
        ack,
        reservations,
        contacts,
    }
}

struct PollerReadSnapshot<'a, C: SyncQuery> {
    conn: &'a C,
    active: bool,
}

impl<C: SyncQuery> Drop for PollerReadSnapshot<'_, C> {
    fn drop(&mut self) {
        if self.active
            && let Err(error) = self
                .conn
                .execute_raw("RELEASE SAVEPOINT am_tui_health_stats")
        {
            tracing::warn!(%error, "tui poller read snapshot cleanup failed");
        }
    }
}

fn with_poller_read_snapshot<C: SyncQuery, T>(
    conn: &C,
    read: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    conn.execute_raw("SAVEPOINT am_tui_health_stats")
        .map_err(|error| error.to_string())?;
    let mut snapshot = PollerReadSnapshot { conn, active: true };
    let result = read();
    conn.execute_raw("RELEASE SAVEPOINT am_tui_health_stats")
        .map_err(|error| error.to_string())?;
    snapshot.active = false;
    result
}

/// Page stored deliveries before expanding their eligible audience. Selection
/// comes from typed caller values; neither global counters nor health scores
/// impose a result limit on the mailbox. The caller owns one read snapshot.
fn visit_shared_ack_message_pages(
    conn: &impl SyncQuery,
    selection: &str,
    selection_params: &[Value],
    mut visit: impl FnMut(&[i64]) -> Result<(), String>,
) -> Result<(), String> {
    let mut after = None;
    loop {
        let mut params = selection_params.to_vec();
        let continuation = after.map_or("", |id| {
            params.push(Value::BigInt(id));
            " AND d.message_id > ?"
        });
        let rows = conn
            .query_sync(
                &format!(
                    "SELECT d.message_id FROM project_mailbox_deliveries d \
                     JOIN messages m ON m.id = d.message_id AND m.project_id = d.project_id \
                     WHERE {selection}{continuation} \
                     ORDER BY d.message_id LIMIT {SHARED_ACK_MESSAGE_PAGE}"
                ),
                &params,
            )
            .map_err(|error| error.to_string())?;
        if rows.len() > SHARED_ACK_MESSAGE_PAGE {
            return Err("shared acknowledgement page exceeded its bound".to_string());
        }
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .get_named::<i64>("message_id")
                .map_err(|error| error.to_string())?;
            if after.is_some_and(|previous| id <= previous) {
                return Err("shared acknowledgement cursor did not advance".to_string());
            }
            after = Some(id);
            ids.push(id);
        }
        if ids.is_empty() {
            return Ok(());
        }
        visit(&ids)?;
        if ids.len() < SHARED_ACK_MESSAGE_PAGE {
            return Ok(());
        }
    }
}

fn shared_ack_pending_count(conn: &impl SyncQuery) -> Result<u64, String> {
    let visible = ExplorerQuery::shared_delivery_visibility_sql();
    let mut total = 0_u64;
    visit_shared_ack_message_pages(conn, "m.ack_required = 1", &[], |ids| {
        let placeholders = vec!["?"; ids.len()].join(",");
        let params: Vec<_> = ids.iter().copied().map(Value::BigInt).collect();
        let rows = conn
            .query_sync(
                &format!(
                    "SELECT COUNT(*) AS c FROM project_mailbox_deliveries d \
                     JOIN messages m ON m.id = d.message_id \
                     JOIN agents viewer ON viewer.project_id = d.project_id \
                     LEFT JOIN project_mailbox_receipts pr \
                            ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
                     WHERE d.message_id IN ({placeholders}) AND m.ack_required = 1 \
                       AND pr.ack_ts IS NULL AND {visible}"
                ),
                &params,
            )
            .map_err(|error| error.to_string())?;
        let [row] = rows.as_slice() else {
            return Err("shared acknowledgement count returned no aggregate".to_string());
        };
        let count = row
            .get_named::<i64>("c")
            .map_err(|error| error.to_string())?;
        let count = u64::try_from(count)
            .map_err(|_| "shared acknowledgement count is negative".to_string())?;
        total = total
            .checked_add(count)
            .ok_or_else(|| "shared acknowledgement count overflow".to_string())?;
        Ok(())
    })?;
    Ok(total)
}

/// Count missing shared receipts in SQL instead of allocating one Rust row
/// for every virtual recipient. A non-null latency bucket represents real
/// acknowledgements and carries its exact sample multiplicity for the p50.
fn append_shared_ack_stats(
    conn: &impl SyncQuery,
    agent_ids_sql: &str,
    window_start: i64,
    stats: &mut HashMap<i64, AgentAckStats>,
    latencies: &mut HashMap<i64, Vec<u64>>,
) -> Result<(), String> {
    let mut viewers = agent_ids_sql
        .split(',')
        .map(|value| {
            value
                .trim()
                .parse::<i64>()
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    viewers.sort_unstable();
    viewers.dedup();
    let project_rows = conn
        .query_sync(
            &format!(
                "SELECT DISTINCT project_id FROM agents \
                 WHERE id IN ({agent_ids_sql}) LIMIT {}",
                viewers.len() + 1
            ),
            &[],
        )
        .map_err(|error| error.to_string())?;
    if project_rows.len() > viewers.len() {
        return Err("shared acknowledgement project scope exceeded its bound".to_string());
    }
    let projects = project_rows
        .iter()
        .map(|row| {
            row.get_named::<i64>("project_id")
                .map(|id| id.to_string())
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if projects.is_empty() {
        return Ok(());
    }
    let created_expr = timestamp_sort_expr("m.created_ts");
    let ack_expr = timestamp_sort_expr("pr.ack_ts");
    let delta = format!(
        "CASE WHEN {ack_expr} > {created_expr} THEN ({ack_expr} - {created_expr}) ELSE 0 END"
    );
    let latency = format!("CASE WHEN {ack_expr} > 0 THEN {delta} ELSE NULL END");
    let visible = ExplorerQuery::shared_delivery_visibility_sql();
    let selection = format!(
        "m.ack_required != 0 AND {created_expr} >= ? \
         AND d.project_id IN ({})",
        projects.join(",")
    );
    visit_shared_ack_message_pages(conn, &selection, &[Value::BigInt(window_start)], |ids| {
        let messages = vec!["?"; ids.len()].join(",");
        for viewers in viewers.chunks(SHARED_ACK_VIEWER_PAGE) {
            let agents = vec!["?"; viewers.len()].join(",");
            let mut params: Vec<_> = ids.iter().copied().map(Value::BigInt).collect();
            params.extend(viewers.iter().copied().map(Value::BigInt));
            let max_rows = ids.len() * viewers.len();
            let rows = conn
                    .query_sync(
                        &format!(
                            "SELECT viewer.id AS agent_id, {latency} AS ack_latency_micros, \
                             SUM(CASE WHEN {ack_expr} > 0 AND {delta} <= {ACK_ON_TIME_THRESHOLD_MICROS} \
                                      THEN 1 ELSE 0 END) AS ack_on_time, \
                             SUM(CASE WHEN {ack_expr} > 0 AND {delta} > {ACK_ON_TIME_THRESHOLD_MICROS} \
                                      THEN 1 ELSE 0 END) AS ack_late, \
                             SUM(CASE WHEN {ack_expr} <= 0 THEN 1 ELSE 0 END) AS ack_pending \
                             FROM project_mailbox_deliveries d \
                             JOIN messages m ON m.id = d.message_id \
                             JOIN agents viewer ON viewer.project_id = d.project_id \
                             LEFT JOIN project_mailbox_receipts pr \
                                    ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
                             WHERE d.message_id IN ({messages}) AND viewer.id IN ({agents}) \
                               AND {visible} \
                             GROUP BY viewer.id, {latency} LIMIT {}",
                            max_rows + 1
                        ),
                        &params,
                    )
                    .map_err(|error| error.to_string())?;
            if rows.len() > max_rows {
                return Err("shared acknowledgement groups exceeded their bound".to_string());
            }
            let mut observed = HashMap::<i64, u64>::new();
            for row in &rows {
                let id = row
                    .get_named::<i64>("agent_id")
                    .map_err(|error| error.to_string())?;
                if viewers.binary_search(&id).is_err() {
                    return Err("shared acknowledgement returned an unexpected viewer".to_string());
                }
                let count = ack_observation_counts(row)?
                    .into_iter()
                    .try_fold(0_u64, u64::checked_add)
                    .ok_or_else(|| "shared acknowledgement count overflow".to_string())?;
                let total = observed.entry(id).or_default();
                *total = total
                    .checked_add(count)
                    .ok_or_else(|| "shared acknowledgement count overflow".to_string())?;
                if *total > ids.len() as u64 {
                    return Err("shared acknowledgement duplicated an obligation".to_string());
                }
            }
            append_ack_observations(rows, stats, latencies)?;
        }
        Ok(())
    })
}

fn ack_observation_counts(row: &Row) -> Result<[u64; 3], String> {
    let count = |column| {
        let raw = row
            .get_named::<i64>(column)
            .map_err(|error| error.to_string())?;
        u64::try_from(raw).map_err(|_| "acknowledgement observation is negative".to_string())
    };
    Ok([
        count("ack_on_time")?,
        count("ack_late")?,
        count("ack_pending")?,
    ])
}

fn append_ack_observations(
    rows: Vec<Row>,
    stats: &mut HashMap<i64, AgentAckStats>,
    latencies: &mut HashMap<i64, Vec<u64>>,
) -> Result<(), String> {
    for row in rows {
        let agent_id = row
            .get_named::<i64>("agent_id")
            .map_err(|error| error.to_string())?;
        let [on_time, late, pending] = ack_observation_counts(&row)?;
        let entry = stats.entry(agent_id).or_default();
        for (total, count) in [
            (&mut entry.on_time_count, on_time),
            (&mut entry.late_count, late),
            (&mut entry.pending_count, pending),
        ] {
            *total = total
                .checked_add(count)
                .ok_or_else(|| "acknowledgement observation overflow".to_string())?;
        }
        if let Some(latency) = row
            .get_named::<Option<i64>>("ack_latency_micros")
            .map_err(|error| error.to_string())?
        {
            let samples = on_time
                .checked_add(late)
                .and_then(|samples| usize::try_from(samples).ok())
                .ok_or_else(|| "acknowledgement sample count overflow".to_string())?;
            let latency = u64::try_from(latency)
                .map_err(|_| "acknowledgement latency is negative".to_string())?;
            latencies
                .entry(agent_id)
                .or_default()
                .extend(std::iter::repeat_n(latency, samples));
        }
    }
    Ok(())
}

/// A message of the health window.
struct RecentMessage {
    sender_id: Option<i64>,
    created: i64,
}

/// The messages created since `window_start` that also meet `condition`.
///
/// They come off the index of their times, the receipts by agent, and the two
/// meet in memory: joined in one statement each, they cost the poller 39 seconds
/// of a full core after every change to a mailbox of 200,000 messages.
fn read_recent_messages(
    conn: &impl SyncQuery,
    sender_column: &str,
    condition: &str,
    window_start: i64,
) -> Result<HashMap<i64, RecentMessage>, String> {
    // Text sorts behind every number, so dates an older version wrote as text
    // pass the plain comparison; their exact time decides below.
    let created = timestamp_sort_expr("created_ts");
    let rows = conn
        .query_sync(
            &format!(
                "SELECT id, {sender_column} AS sender_id, {created} AS created FROM messages \
                 WHERE created_ts >= {window_start}{condition}"
            ),
            &[],
        )
        .map_err(|error| error.to_string())?;
    let mut messages = HashMap::with_capacity(rows.len());
    for row in &rows {
        let number = |name| {
            row.get_named::<i64>(name)
                .map_err(|error| error.to_string())
        };
        let created = number("created")?;
        if created >= window_start {
            let sender_id = parse_raw_i64(row, "sender_id");
            messages.insert(number("id")?, RecentMessage { sender_id, created });
        }
    }
    Ok(messages)
}

/// `(message, agent, value of the column)` of every receipt of these agents.
fn read_receipts(
    conn: &impl SyncQuery,
    agent_ids_sql: &str,
    column: &str,
) -> Result<Vec<(i64, i64, i64)>, String> {
    let rows = conn
        .query_sync(
            &format!(
                "SELECT message_id, agent_id, {column} AS value FROM message_recipients \
                 WHERE agent_id IN ({agent_ids_sql})"
            ),
            &[],
        )
        .map_err(|error| error.to_string())?;
    rows.iter()
        .map(|row| {
            let number = |name| {
                row.get_named::<i64>(name)
                    .map_err(|error| error.to_string())
            };
            Ok((number("message_id")?, number("agent_id")?, number("value")?))
        })
        .collect()
}

fn append_direct_ack_stats(
    conn: &impl SyncQuery,
    agent_ids_sql: &str,
    window_start: i64,
    stats: &mut HashMap<i64, AgentAckStats>,
    latencies: &mut HashMap<i64, Vec<u64>>,
) -> Result<(), String> {
    let messages = read_recent_messages(conn, "NULL", " AND ack_required != 0", window_start)?;
    if messages.is_empty() {
        return Ok(());
    }
    let ack_expr = timestamp_sort_expr("ack_ts");
    for (message_id, agent_id, acked) in read_receipts(conn, agent_ids_sql, &ack_expr)? {
        let Some(message) = messages.get(&message_id) else {
            continue;
        };
        let entry = stats.entry(agent_id).or_default();
        if acked <= 0 {
            entry.pending_count += 1;
            continue;
        }
        let latency = nonnegative_i64_to_u64(acked.saturating_sub(message.created));
        if latency <= nonnegative_i64_to_u64(ACK_ON_TIME_THRESHOLD_MICROS) {
            entry.on_time_count += 1;
        } else {
            entry.late_count += 1;
        }
        latencies.entry(agent_id).or_default().push(latency);
    }
    Ok(())
}

fn fetch_agent_ack_stats(
    conn: &DbConn,
    agent_ids_sql: &str,
    window_start: i64,
) -> HashMap<i64, AgentAckStats> {
    if agent_ids_sql.is_empty() {
        return HashMap::new();
    }
    with_poller_read_snapshot(conn, || {
        let shared = ExplorerQuery::shared_mailbox_schema_available(conn)
            .map_err(|error| error.to_string())?;
        let mut stats = HashMap::new();
        let mut latencies = HashMap::new();
        append_direct_ack_stats(
            conn,
            agent_ids_sql,
            window_start,
            &mut stats,
            &mut latencies,
        )?;
        if shared {
            append_shared_ack_stats(
                conn,
                agent_ids_sql,
                window_start,
                &mut stats,
                &mut latencies,
            )?;
        }
        for (agent_id, mut values) in latencies {
            if let Some(entry) = stats.get_mut(&agent_id) {
                entry.p50_latency_micros = Some(median_micros(&mut values));
            }
        }
        Ok(stats)
    })
    .map_err(|error| {
        tracing::warn!(%error, "tui poller agent acknowledgement statistics unavailable");
    })
    .unwrap_or_default()
}

fn median_micros(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        values[mid - 1].saturating_add(values[mid]) / 2
    }
}

fn nonnegative_i64_to_u64(value: i64) -> u64 {
    value.max(0).cast_unsigned()
}

fn fetch_agent_reservation_stats(
    conn: &DbConn,
    agent_ids_sql: &str,
    window_start: i64,
    now: i64,
) -> HashMap<i64, AgentReservationStats> {
    if agent_ids_sql.is_empty() {
        return HashMap::new();
    }
    let created_expr = timestamp_sort_expr("created_ts");
    let expires_expr = timestamp_sort_expr("expires_ts");
    let released_expr = timestamp_sort_expr("released_ts");
    let sql = format!(
        "SELECT \
            agent_id AS agent_id, \
            SUM(CASE \
                    WHEN {created_expr} >= {window_start} \
                     AND {released_expr} > 0 \
                     AND {released_expr} <= {expires_expr} \
                    THEN 1 ELSE 0 END) AS clean_count, \
            SUM(CASE \
                    WHEN {created_expr} >= {window_start} \
                     AND {released_expr} > {expires_expr} \
                    THEN 1 ELSE 0 END) AS late_count, \
            SUM(CASE \
                    WHEN {created_expr} >= {window_start} \
                     AND {released_expr} <= 0 \
                     AND {expires_expr} < {now} \
                    THEN 1 ELSE 0 END) AS expired_count, \
            SUM(CASE \
                    WHEN {created_expr} >= {window_start} \
                     AND {released_expr} <= 0 \
                     AND {expires_expr} >= {now} \
                    THEN 1 ELSE 0 END) AS active_count \
         FROM file_reservations \
         WHERE agent_id IN ({agent_ids_sql}) \
         GROUP BY agent_id"
    );
    conn.query_sync(&sql, &[])
        .ok()
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    let agent_id = parse_raw_i64(&row, "agent_id")?;
                    Some((
                        agent_id,
                        AgentReservationStats {
                            clean: nonnegative_i64_to_u64(
                                parse_raw_i64(&row, "clean_count").unwrap_or(0),
                            ),
                            late_release: nonnegative_i64_to_u64(
                                parse_raw_i64(&row, "late_count").unwrap_or(0),
                            ),
                            expired: nonnegative_i64_to_u64(
                                parse_raw_i64(&row, "expired_count").unwrap_or(0),
                            ),
                            active: nonnegative_i64_to_u64(
                                parse_raw_i64(&row, "active_count").unwrap_or(0),
                            ),
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Per-recipient contact-policy outcomes over the health window.
///
/// The approved links, the recent messages and the receipts are read one after
/// the other and the respected/violation classification runs in Rust. Expressing
/// the link check as a correlated `EXISTS` over a CTE made the engine re-run the
/// CTE for every recipient row in the 30-day window, which pegged the poller
/// thread at a full core once the window held enough mail (br-bdo5g).
///
/// All of them share one read snapshot. Otherwise a commit between the queries
/// can classify a new delivery using a revoked old link.
fn fetch_agent_contact_stats(
    conn: &impl SyncQuery,
    agent_ids_sql: &str,
    window_start: i64,
    now: i64,
) -> HashMap<i64, AgentContactStats> {
    if agent_ids_sql.is_empty() {
        return HashMap::new();
    }
    with_poller_read_snapshot(conn, || {
        let Some(approved_links) = fetch_approved_contact_links(conn, now) else {
            return Ok(HashMap::new());
        };
        let mut stats: HashMap<i64, AgentContactStats> = HashMap::new();
        let messages = read_recent_messages(conn, "sender_id", "", window_start)?;
        if messages.is_empty() {
            return Ok(stats);
        }
        let policies: HashMap<i64, Option<String>> = conn
            .query_sync(
                &format!("SELECT id, contact_policy FROM agents WHERE id IN ({agent_ids_sql})"),
                &[],
            )
            .map_err(|error| error.to_string())?
            .iter()
            .filter_map(|row| {
                Some((
                    parse_raw_i64(row, "id")?,
                    row.get_named("contact_policy").ok(),
                ))
            })
            .collect();
        for (message_id, recipient_id, _) in read_receipts(conn, agent_ids_sql, "0")? {
            let (Some(message), Some(policy)) =
                (messages.get(&message_id), policies.get(&recipient_id))
            else {
                continue;
            };
            let (respected, violation) = classify_contact_policy_rows(
                policy.as_deref(),
                message.sender_id,
                recipient_id,
                &approved_links,
            );
            let entry = stats.entry(recipient_id).or_default();
            entry.respected_count += u64::from(respected);
            entry.violation_count += u64::from(violation);
        }
        Ok(stats)
    })
    .map_err(|error| {
        tracing::warn!(%error, "tui poller contact policy statistics unavailable");
    })
    .unwrap_or_default()
}

/// Directed (sender, recipient) pairs allowed by an approved, unexpired link.
/// A link permits messages in both directions. `None` when the query fails.
fn fetch_approved_contact_links(conn: &impl SyncQuery, now: i64) -> Option<HashSet<(i64, i64)>> {
    let link_expires_expr = timestamp_sort_expr("al.expires_ts");
    let rows = conn
        .query_sync(
            &format!(
                "SELECT a_agent_id AS a_agent_id, b_agent_id AS b_agent_id \
                 FROM agent_links al \
                 WHERE status IN ('approved', 'accepted') \
                   AND ({link_expires_expr} <= 0 OR {link_expires_expr} > {now})"
            ),
            &[],
        )
        .ok()?;
    let mut pairs = HashSet::with_capacity(rows.len() * 2);
    for row in rows {
        if let (Some(a), Some(b)) = (
            parse_raw_i64(&row, "a_agent_id"),
            parse_raw_i64(&row, "b_agent_id"),
        ) {
            pairs.insert((a, b));
            pairs.insert((b, a));
        }
    }
    Some(pairs)
}

/// `(respected, violation)` for messages from `sender_id` to `recipient_id`
/// under the recipient's contact policy. Mirrors SQL comparison semantics: a
/// NULL sender matches neither the self-send nor the link rules.
fn classify_contact_policy_rows(
    policy: Option<&str>,
    sender_id: Option<i64>,
    recipient_id: i64,
    approved_links: &HashSet<(i64, i64)>,
) -> (bool, bool) {
    let self_send = sender_id == Some(recipient_id);
    let linked = sender_id.is_some_and(|sender| approved_links.contains(&(sender, recipient_id)));
    let foreign_sender = sender_id.is_some_and(|sender| sender != recipient_id);
    let respected = matches!(policy, Some("open" | "auto"))
        || self_send
        || (policy == Some("contacts_only") && linked);
    let violation = match policy {
        Some("contacts_only") => foreign_sender && !linked,
        Some("block_all") => foreign_sender,
        _ => false,
    };
    (respected, violation)
}

/// Fetch the project list with per-project agent/message/reservation counts.
#[cfg(test)]
fn fetch_projects_list(conn: &DbConn) -> Vec<ProjectSummary> {
    fetch_projects_list_with_reservation_counts(conn, None)
}

fn fetch_projects_list_with_reservation_counts(
    conn: &DbConn,
    reservation_counts_override: Option<&HashMap<i64, u64>>,
) -> Vec<ProjectSummary> {
    let created_at_sort = timestamp_sort_expr("created_at");
    let sql = format!(
        "WITH recent_projects AS ( \
           SELECT id, slug, human_key, created_at \
           FROM projects \
           ORDER BY {created_at_sort} DESC, id DESC \
           LIMIT {MAX_PROJECTS} \
         ), \
         agent_counts AS ( \
           SELECT project_id, COUNT(*) AS cnt \
           FROM agents \
           WHERE project_id IN (SELECT id FROM recent_projects) \
           GROUP BY project_id \
         ), \
         message_counts AS ( \
           SELECT project_id, COUNT(*) AS cnt \
           FROM messages \
           WHERE project_id IN (SELECT id FROM recent_projects) \
           GROUP BY project_id \
         ) \
         SELECT p.id, p.slug, p.human_key, p.created_at, \
                COALESCE(ac.cnt, 0) AS agent_count, \
                COALESCE(mc.cnt, 0) AS message_count \
         FROM recent_projects p \
         LEFT JOIN agent_counts ac ON ac.project_id = p.id \
         LEFT JOIN message_counts mc ON mc.project_id = p.id \
         ORDER BY {created_at_sort} DESC, p.id DESC"
    );
    let fallback_reservation_counts = reservation_counts_override
        .is_none()
        .then(|| fetch_active_reservation_counts_by_project(conn, now_micros()));
    let reservation_counts = reservation_counts_override.unwrap_or_else(|| {
        fallback_reservation_counts
            .as_ref()
            .unwrap_or_else(|| unreachable!("fallback reservation counts should exist"))
    });
    match conn.query_sync(&sql, &[]) {
        Ok(rows) => parse_project_summary_rows(rows, reservation_counts),
        Err(err) => {
            tracing::debug!(
                error = ?err,
                "tui_poller.fetch_projects_list aggregate query failed; falling back to minimal project rows"
            );
            let mut projects = fetch_projects_list_minimal(conn, reservation_counts);
            hydrate_project_summary_counts(conn, &mut projects);
            projects
        }
    }
}

pub(crate) fn fetch_project_count_map(
    conn: &DbConn,
    table: &str,
    project_ids: &[i64],
) -> HashMap<i64, u64> {
    if project_ids.is_empty() {
        return HashMap::new();
    }
    let ids = project_ids
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT project_id, COUNT(*) AS cnt \
         FROM {table} \
         WHERE project_id IN ({ids}) \
         GROUP BY project_id"
    );
    conn.query_sync(&sql, &[])
        .ok()
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    Some((
                        row.get_named::<i64>("project_id")
                            .ok()
                            .or_else(|| row.get_as::<i64>(0).ok())?,
                        row.get_named::<i64>("cnt")
                            .ok()
                            .or_else(|| row.get_as::<i64>(1).ok())
                            .and_then(|count| u64::try_from(count.max(0)).ok())
                            .unwrap_or(0),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn hydrate_project_summary_counts(conn: &DbConn, projects: &mut [ProjectSummary]) {
    let project_ids: Vec<i64> = projects.iter().map(|project| project.id).collect();
    let agent_counts = fetch_project_count_map(conn, "agents", &project_ids);
    let message_counts = fetch_project_count_map(conn, "messages", &project_ids);
    for project in projects {
        project.agent_count = agent_counts.get(&project.id).copied().unwrap_or(0);
        project.message_count = message_counts.get(&project.id).copied().unwrap_or(0);
    }
}

fn parse_project_summary_rows(
    rows: Vec<mcp_agent_mail_db::sqlmodel::Row>,
    reservation_counts: &HashMap<i64, u64>,
) -> Vec<ProjectSummary> {
    rows.into_iter()
        .filter_map(|row| {
            let project_id = row
                .get_named::<i64>("id")
                .ok()
                .or_else(|| row.get_as::<i64>(0).ok())?;
            let slug = row
                .get_named::<String>("slug")
                .ok()
                .or_else(|| row.get_as::<String>(1).ok())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| format!("[unknown-project-{project_id}]"));
            let human_key = row
                .get_named::<String>("human_key")
                .ok()
                .or_else(|| row.get_as::<String>(2).ok())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| format!("[missing-human-key-{project_id}]"));
            Some(ProjectSummary {
                id: project_id,
                slug,
                human_key,
                agent_count: row
                    .get_named::<i64>("agent_count")
                    .ok()
                    .or_else(|| row.get_as::<i64>(4).ok())
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                message_count: row
                    .get_named::<i64>("message_count")
                    .ok()
                    .or_else(|| row.get_as::<i64>(5).ok())
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                reservation_count: reservation_counts.get(&project_id).copied().unwrap_or(0),
                created_at: parse_raw_ts_with_index(&row, "created_at", 3),
            })
        })
        .collect()
}

fn fetch_projects_list_minimal(
    conn: &DbConn,
    reservation_counts: &HashMap<i64, u64>,
) -> Vec<ProjectSummary> {
    let created_at_sort = timestamp_sort_expr("created_at");
    let sql = format!(
        "SELECT id, slug, human_key, created_at \
         FROM projects \
         ORDER BY {created_at_sort} DESC, id DESC \
         LIMIT {MAX_PROJECTS}"
    );
    conn.query_sync(&sql, &[])
        .ok()
        .map(|rows| {
            let mut projects = parse_project_summary_rows(rows, reservation_counts);
            backfill_project_group_counts(conn, &mut projects);
            projects
        })
        .unwrap_or_default()
}

fn backfill_project_group_counts(conn: &DbConn, projects: &mut [ProjectSummary]) {
    let project_ids: Vec<i64> = projects.iter().map(|project| project.id).collect();
    if project_ids.is_empty() {
        return;
    }

    let agent_counts = fetch_project_group_count_map(conn, "agents", &project_ids);
    let message_counts = fetch_project_group_count_map(conn, "messages", &project_ids);
    for project in projects {
        project.agent_count = agent_counts.get(&project.id).copied().unwrap_or(0);
        project.message_count = message_counts.get(&project.id).copied().unwrap_or(0);
    }
}

fn fetch_project_group_count_map(
    conn: &DbConn,
    table: &str,
    project_ids: &[i64],
) -> HashMap<i64, u64> {
    if project_ids.is_empty() {
        return HashMap::new();
    }

    let ids = project_ids
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT project_id, COUNT(*) AS cnt \
         FROM {table} \
         WHERE project_id IN ({ids}) \
         GROUP BY project_id"
    );
    conn.query_sync(&sql, &[])
        .ok()
        .map(|rows| {
            rows.into_iter()
                .filter_map(|row| {
                    Some((
                        row.get_named::<i64>("project_id")
                            .ok()
                            .or_else(|| row.get_as::<i64>(0).ok())?,
                        row.get_named::<i64>("cnt")
                            .ok()
                            .or_else(|| row.get_as::<i64>(1).ok())
                            .and_then(|count| u64::try_from(count.max(0)).ok())
                            .unwrap_or(0),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn fetch_active_reservation_counts_by_project(
    conn: &DbConn,
    now: i64,
) -> HashMap<i64, u64> {
    let Ok(rows) = conn.query_sync(
        "SELECT project_id, expires_ts AS raw_expires_ts, released_ts AS raw_released_ts FROM file_reservations",
        &[],
    ) else {
        return HashMap::new();
    };
    #[cfg(test)]
    if let Some(first) = rows.first() {
        debug_row_shape("fetch_active_reservation_counts_by_project", first);
    }
    let mut counts = HashMap::new();
    for row in rows {
        if !is_active_reservation_row(&row, now, "raw_expires_ts", "raw_released_ts") {
            continue;
        }
        let Some(project_id) = parse_raw_i64(&row, "project_id") else {
            continue;
        };
        *counts.entry(project_id).or_insert(0) += 1;
    }
    counts
}

/// Fetch the contact links list with agent names resolved.
fn fetch_contacts_list(conn: &DbConn) -> Vec<ContactSummary> {
    let updated_sort = timestamp_sort_expr("al.updated_ts");
    conn.query_sync(
        &format!(
            "SELECT \
             al.id, \
             al.a_agent_id AS raw_from_agent_id, al.b_agent_id AS raw_to_agent_id, \
             al.a_project_id AS raw_from_project_id, al.b_project_id AS raw_to_project_id, \
             a1.name AS from_agent, a2.name AS to_agent, \
             p1.slug AS from_project, p2.slug AS to_project, \
             al.status, al.reason, al.updated_ts, al.expires_ts \
             FROM agent_links al \
             LEFT JOIN agents a1 ON a1.id = al.a_agent_id \
             LEFT JOIN agents a2 ON a2.id = al.b_agent_id \
             LEFT JOIN projects p1 ON p1.id = al.a_project_id \
             LEFT JOIN projects p2 ON p2.id = al.b_project_id \
             ORDER BY {updated_sort} DESC, al.id DESC \
             LIMIT {MAX_CONTACTS}"
        ),
        &[],
    )
    .ok()
    .map(|rows| {
        rows.into_iter()
            .map(|row| {
                let read_raw_id = |name: &str, index: usize| {
                    row.get_named::<i64>(name)
                        .ok()
                        .or_else(|| row.get_as::<i64>(index).ok())
                        .unwrap_or(0)
                };
                let from_agent_id = read_raw_id("raw_from_agent_id", 1);
                let to_agent_id = read_raw_id("raw_to_agent_id", 2);
                let from_project_id = read_raw_id("raw_from_project_id", 3);
                let to_project_id = read_raw_id("raw_to_project_id", 4);
                let read_text = |name: &str, fallback: String| {
                    row.get_named::<String>(name)
                        .ok()
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                        .unwrap_or(fallback)
                };
                ContactSummary {
                    from_agent: read_text("from_agent", format!("[unknown-agent-{from_agent_id}]")),
                    to_agent: read_text("to_agent", format!("[unknown-agent-{to_agent_id}]")),
                    from_project_slug: read_text(
                        "from_project",
                        format!("[unknown-project-{from_project_id}]"),
                    ),
                    to_project_slug: read_text(
                        "to_project",
                        format!("[unknown-project-{to_project_id}]"),
                    ),
                    status: read_text("status", "[unknown-status]".to_string()),
                    reason: row.get_named::<String>("reason").ok().unwrap_or_default(),
                    updated_ts: parse_raw_ts(&row, "updated_ts"),
                    expires_ts: parse_optional_raw_ts(&row, "expires_ts"),
                }
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Parse a raw timestamp value (integer or text) into microseconds.
///
/// Handles:
/// - Integer/real → returned as-is (assumed microseconds)
/// - Text containing only digits → parsed as integer microseconds
/// - Text in `YYYY-MM-DD HH:MM:SS.ffffff` format → parsed via chrono-free manual conversion
/// - Anything else → 0
pub(crate) fn parse_raw_ts(row: &Row, col: &str) -> i64 {
    match row.get_by_name(col) {
        Some(Value::Timestamp(v) | Value::TimestampTz(v) | Value::Time(v) | Value::BigInt(v)) => *v,
        Some(Value::Date(v) | Value::Int(v)) => i64::from(*v),
        Some(Value::SmallInt(v)) => i64::from(*v),
        Some(Value::TinyInt(v)) => i64::from(*v),
        Some(Value::Bool(v)) => i64::from(*v),
        Some(Value::Double(v)) => parse_float_ts(*v),
        Some(Value::Float(v)) => parse_float_ts(f64::from(*v)),
        Some(Value::Decimal(s) | Value::Text(s)) => parse_text_timestamp(s),
        _ => 0,
    }
}

fn parse_raw_ts_with_index(row: &Row, col: &str, index: usize) -> i64 {
    match row.get_by_name(col) {
        Some(_) => parse_raw_ts(row, col),
        None => row
            .get_as::<i64>(index)
            .ok()
            .or_else(|| {
                row.get_as::<String>(index)
                    .ok()
                    .map(|value| parse_text_timestamp(&value))
            })
            .unwrap_or(0),
    }
}

fn parse_optional_raw_ts(row: &Row, col: &str) -> Option<i64> {
    match row.get_by_name(col) {
        None | Some(Value::Null) => None,
        Some(_) => Some(parse_raw_ts(row, col)),
    }
}

fn parse_raw_i64(row: &Row, col: &str) -> Option<i64> {
    match row.get_by_name(col) {
        Some(Value::Timestamp(v) | Value::TimestampTz(v) | Value::Time(v) | Value::BigInt(v)) => {
            Some(*v)
        }
        Some(Value::Date(v) | Value::Int(v)) => Some(i64::from(*v)),
        Some(Value::SmallInt(v)) => Some(i64::from(*v)),
        Some(Value::TinyInt(v)) => Some(i64::from(*v)),
        Some(Value::Bool(v)) => Some(i64::from(*v)),
        Some(Value::Double(v)) => Some(parse_float_ts(*v)),
        Some(Value::Float(v)) => Some(parse_float_ts(f64::from(*v))),
        Some(Value::Decimal(s) | Value::Text(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Convert a floating timestamp into microseconds with saturation.
#[allow(clippy::cast_possible_truncation)]
fn parse_float_ts(value: f64) -> i64 {
    const I64_MAX_F64: f64 = 9_223_372_036_854_775_807.0;
    const I64_MIN_F64: f64 = -9_223_372_036_854_775_808.0;

    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated >= I64_MAX_F64 {
        i64::MAX
    } else if truncated <= I64_MIN_F64 {
        i64::MIN
    } else {
        truncated as i64
    }
}

/// Convert a text timestamp to microseconds.
///
/// Mirrors the migration-layer timestamp contract so mixed-format legacy rows
/// are interpreted consistently across migration, query, and TUI code paths.
fn parse_text_timestamp(s: &str) -> i64 {
    let s = s.trim();
    if s.is_empty() {
        return 0;
    }
    // Pure numeric string → microseconds
    if let Ok(v) = s.parse::<i64>() {
        return v;
    }
    // Decimal numeric text is also treated as microseconds.
    if let Ok(v) = s.parse::<f64>() {
        return parse_float_ts(v);
    }
    mcp_agent_mail_db::migrate::text_to_micros(s, "tui_poller", "timestamp", 0)
        .ok()
        .flatten()
        .unwrap_or(0)
}

pub(crate) fn is_active_reservation_row(
    row: &Row,
    now: i64,
    expires_col: &str,
    released_col: &str,
) -> bool {
    parse_raw_ts(row, expires_col) > now && released_ts_is_active(row.get_by_name(released_col))
}

fn released_ts_is_active(raw: Option<&Value>) -> bool {
    match raw {
        None | Some(Value::Null) => true,
        Some(Value::Timestamp(v) | Value::TimestampTz(v) | Value::Time(v) | Value::BigInt(v)) => {
            *v <= 0
        }
        Some(Value::Date(v) | Value::Int(v)) => *v <= 0,
        Some(Value::SmallInt(v)) => *v <= 0,
        Some(Value::TinyInt(v)) => *v <= 0,
        Some(Value::Bool(v)) => !*v,
        Some(Value::Double(v)) => *v <= 0.0,
        Some(Value::Float(v)) => *v <= 0.0,
        Some(Value::Decimal(s) | Value::Text(s)) => released_text_is_active(s),
        _ => false,
    }
}

fn released_text_is_active(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "0" | "null" | "none") {
        return true;
    }
    trimmed.parse::<f64>().is_ok_and(|number| number <= 0.0)
}

#[cfg(test)]
fn debug_row_shape(context: &str, row: &Row) {
    if std::env::var("AM_DEBUG_TUI_POLLER").ok().as_deref() != Some("1") {
        return;
    }
    let columns: Vec<String> = row.column_names().map(ToString::to_string).collect();
    let values: Vec<Value> = row.values().cloned().collect();
    eprintln!("{context}: columns={columns:?} values={values:?}");
}

fn has_file_reservations_released_ts_column(conn: &DbConn) -> bool {
    conn.query_sync("PRAGMA table_info(file_reservations)", &[])
        .is_ok_and(|rows| {
            rows.iter()
                .any(|row| row.get_named::<String>("name").ok().as_deref() == Some("released_ts"))
        })
}

fn has_file_reservation_release_ledger(conn: &DbConn) -> bool {
    conn.query_sync(
        "SELECT 1
         FROM sqlite_master
         WHERE type = 'table' AND name = 'file_reservation_releases'
         LIMIT 1",
        &[],
    )
    .is_ok_and(|rows| !rows.is_empty())
}

/// GH#274/GH#180: SQL-side *candidate* predicate for active reservations —
/// the cheap `released_ts`-only check with no release-ledger anti-join. The
/// ledger anti-join (`LEFT JOIN file_reservation_releases … IS NULL`)
/// degrades to O(N·M) under sqlmodel-frankensqlite join execution, so
/// callers fetch candidate rows with this predicate and subtract the
/// ledger's reservation IDs in Rust via [`ReleaseLedgerIndex`].
fn active_reservation_candidate_sql(
    has_legacy_released_ts_column: bool,
    table_ref: &str,
) -> String {
    if has_legacy_released_ts_column {
        mcp_agent_mail_db::queries::active_reservation_candidate_predicate_for(table_ref)
    } else {
        "1 = 1".to_string()
    }
}

/// Select expression for the legacy `released_ts` column, or SQL `NULL` on
/// schemas that dropped it. Ledger release timestamps are merged in Rust via
/// [`ReleaseLedgerIndex`], mirroring the former SQL
/// `COALESCE(ledger.released_ts, fr.released_ts)`.
fn legacy_released_ts_select_sql(has_legacy_released_ts_column: bool, table_ref: &str) -> String {
    if has_legacy_released_ts_column {
        format!("{table_ref}.released_ts")
    } else {
        "NULL".to_string()
    }
}

/// In-memory image of the `file_reservation_releases` sidecar ledger
/// (GH#274): fetched once per poll (a two-column scan, cheap in any engine)
/// so reservation queries can subtract released rows in Rust instead of via
/// the O(N·M) SQL anti-join. Ledger membership marks a reservation released
/// regardless of the stored timestamp, matching the former
/// `release.reservation_id IS NULL` filter.
#[derive(Debug, Default)]
struct ReleaseLedgerIndex {
    released_ts_by_id: HashMap<i64, Value>,
}

impl ReleaseLedgerIndex {
    fn fetch(conn: &DbConn, has_release_ledger: bool) -> Option<Self> {
        if !has_release_ledger {
            return Some(Self::default());
        }
        let rows = match conn.query_sync(
            "SELECT reservation_id, released_ts FROM file_reservation_releases",
            &[],
        ) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::debug!(
                    error = ?err,
                    "tui_poller release ledger query failed"
                );
                return None;
            }
        };
        let mut released_ts_by_id = HashMap::with_capacity(rows.len());
        for row in &rows {
            let Some(id) = parse_raw_i64(row, "reservation_id") else {
                continue;
            };
            let value = row
                .get_by_name("released_ts")
                .cloned()
                .unwrap_or(Value::Null);
            released_ts_by_id.insert(id, value);
        }
        Some(Self { released_ts_by_id })
    }

    fn contains(&self, reservation_id: i64) -> bool {
        self.released_ts_by_id.contains_key(&reservation_id)
    }

    /// Row-level released check equivalent to the former SQL
    /// `COALESCE(ledger.released_ts, fr.released_ts)` feeding
    /// [`released_ts_is_active`]: a non-NULL ledger value wins, a NULL (or
    /// absent) ledger value falls back to the row's legacy column.
    fn row_released_value_is_active(
        &self,
        reservation_id: Option<i64>,
        legacy_raw: Option<&Value>,
    ) -> bool {
        match reservation_id.and_then(|id| self.released_ts_by_id.get(&id)) {
            Some(Value::Null) | None => released_ts_is_active(legacy_raw),
            Some(ledger_value) => released_ts_is_active(Some(ledger_value)),
        }
    }
}

fn reservation_legacy_scan_sql(has_legacy_released_ts_column: bool) -> String {
    let released_ts_sql = legacy_released_ts_select_sql(has_legacy_released_ts_column, "fr");
    format!(
        "SELECT \
           fr.id, \
           fr.project_id AS raw_project_id, \
           COALESCE(p.slug, '[unknown-project]') AS project_slug, \
           COALESCE(a.name, '[unknown-agent]') AS agent_name, \
           fr.path_pattern, \
           fr.\"exclusive\", \
           fr.created_ts AS raw_created_ts, \
           fr.expires_ts AS raw_expires_ts, \
           {released_ts_sql} AS raw_released_ts \
         FROM file_reservations fr \
         LEFT JOIN projects p ON p.id = fr.project_id \
         LEFT JOIN agents a ON a.id = fr.agent_id"
    )
}

fn reservation_legacy_scan_minimal_sql(has_legacy_released_ts_column: bool) -> String {
    let released_ts_sql = legacy_released_ts_select_sql(has_legacy_released_ts_column, "fr");
    format!(
        "SELECT \
           fr.id, \
           fr.project_id AS raw_project_id, \
           fr.path_pattern, \
           fr.\"exclusive\", \
           fr.created_ts AS raw_created_ts, \
           fr.expires_ts AS raw_expires_ts, \
           {released_ts_sql} AS raw_released_ts \
         FROM file_reservations fr"
    )
}

// GH#274: the fast-path queries fetch *candidate* rows (released_ts-only
// predicate, no ledger anti-join); callers subtract ledger-released rows in
// Rust. The former SQL `LIMIT {MAX_RESERVATIONS}` moved to Rust for the same
// reason — a SQL limit over candidates could under-fill after subtraction.
fn reservation_active_fast_snapshots_sql(has_legacy_released_ts_column: bool) -> String {
    let active_reservation_predicate =
        active_reservation_candidate_sql(has_legacy_released_ts_column, "fr");
    format!(
        "SELECT \
           fr.id, \
           fr.project_id AS raw_project_id, \
           COALESCE(p.slug, '[unknown-project]') AS project_slug, \
           COALESCE(a.name, '[unknown-agent]') AS agent_name, \
           fr.path_pattern, \
           fr.\"exclusive\", \
           fr.created_ts AS raw_created_ts, \
           fr.expires_ts AS raw_expires_ts \
         FROM file_reservations fr \
         LEFT JOIN projects p ON p.id = fr.project_id \
         LEFT JOIN agents a ON a.id = fr.agent_id \
         WHERE ({active_reservation_predicate}) AND expires_ts > ? \
         ORDER BY fr.expires_ts ASC, fr.id ASC"
    )
}

fn reservation_active_fast_snapshots_minimal_sql(has_legacy_released_ts_column: bool) -> String {
    let active_reservation_predicate =
        active_reservation_candidate_sql(has_legacy_released_ts_column, "fr");
    format!(
        "SELECT \
           fr.id, \
           fr.project_id AS raw_project_id, \
           fr.path_pattern, \
           fr.\"exclusive\", \
           fr.created_ts AS raw_created_ts, \
           fr.expires_ts AS raw_expires_ts \
         FROM file_reservations fr \
         WHERE ({active_reservation_predicate}) AND expires_ts > ? \
         ORDER BY fr.expires_ts ASC, fr.id ASC"
    )
}

fn reservation_active_fast_counts_sql(has_legacy_released_ts_column: bool) -> String {
    let active_reservation_predicate =
        active_reservation_candidate_sql(has_legacy_released_ts_column, "fr");
    format!(
        "SELECT \
           fr.project_id AS raw_project_id, \
           fr.id AS id \
         FROM file_reservations fr \
         WHERE ({active_reservation_predicate}) AND expires_ts > ?"
    )
}

fn reservation_scan_mode(conn: &DbConn, sqlite_path: Option<&str>) -> ReservationScanMode {
    let now = Instant::now();
    if let Some(path) = sqlite_path {
        let cache = RESERVATION_SCAN_MODE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.get(path)
                && now.duration_since(entry.checked_at) < RESERVATION_SCAN_MODE_CACHE_TTL
            {
                return entry.mode;
            }
        }
        let mode = detect_reservation_scan_mode(conn);
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                path.to_string(),
                ReservationScanCacheEntry {
                    mode,
                    checked_at: now,
                },
            );
        return mode;
    }

    detect_reservation_scan_mode(conn)
}

fn detect_reservation_scan_mode(conn: &DbConn) -> ReservationScanMode {
    // Conservative policy: if detection is uncertain, keep legacy full-scan
    // semantics so we never drop active reservations from the UI.
    let Some(expires_declared_text) = file_reservations_expires_declared_text(conn) else {
        return ReservationScanMode::FullLegacy;
    };
    if expires_declared_text {
        return ReservationScanMode::FullLegacy;
    }

    let Some(released_declared_text) = file_reservations_released_declared_text(conn) else {
        return ReservationScanMode::FullLegacy;
    };
    if released_declared_text {
        return ReservationScanMode::FullLegacy;
    }

    let Some(expires_has_text_values) = file_reservations_contains_text_expires_values(conn) else {
        return ReservationScanMode::FullLegacy;
    };
    if expires_has_text_values {
        return ReservationScanMode::FullLegacy;
    }

    let Some(released_has_text_values) = file_reservations_contains_text_released_values(conn)
    else {
        return ReservationScanMode::FullLegacy;
    };
    if released_has_text_values {
        ReservationScanMode::FullLegacy
    } else {
        ReservationScanMode::ActiveFast
    }
}

fn file_reservations_expires_declared_text(conn: &DbConn) -> Option<bool> {
    let rows = conn
        .query_sync("PRAGMA table_info(file_reservations)", &[])
        .ok()?;
    for row in rows {
        let Ok(name) = row.get_named::<String>("name") else {
            continue;
        };
        if name != "expires_ts" {
            continue;
        }
        let declared = row.get_named::<String>("type").ok().unwrap_or_default();
        let upper = declared.to_ascii_uppercase();
        return Some(upper.contains("TEXT") || upper.contains("CHAR") || upper.contains("CLOB"));
    }
    None
}

fn file_reservations_contains_text_expires_values(conn: &DbConn) -> Option<bool> {
    conn.query_sync(
        "SELECT 1 AS has_text \
         FROM file_reservations \
         WHERE typeof(expires_ts) = 'text' \
         LIMIT 1",
        &[],
    )
    .ok()
    .map(|rows| !rows.is_empty())
}

fn file_reservations_released_declared_text(conn: &DbConn) -> Option<bool> {
    let rows = conn
        .query_sync("PRAGMA table_info(file_reservations)", &[])
        .ok()?;
    for row in rows {
        let Ok(name) = row.get_named::<String>("name") else {
            continue;
        };
        if name != "released_ts" {
            continue;
        }
        let declared = row.get_named::<String>("type").ok().unwrap_or_default();
        let upper = declared.to_ascii_uppercase();
        return Some(upper.contains("TEXT") || upper.contains("CHAR") || upper.contains("CLOB"));
    }
    None
}

fn file_reservations_contains_text_released_values(conn: &DbConn) -> Option<bool> {
    conn.query_sync(
        "SELECT 1 AS has_text \
         FROM file_reservations \
         WHERE typeof(released_ts) = 'text' \
         LIMIT 1",
        &[],
    )
    .ok()
    .map(|rows| !rows.is_empty())
}

#[allow(clippy::too_many_lines)]
fn fetch_reservation_snapshot_bundle(
    conn: &DbConn,
    now: i64,
    sqlite_path: Option<&str>,
    previous: Option<&DbStatSnapshot>,
) -> ReservationSnapshotBundle {
    try_fetch_reservation_snapshot_bundle(conn, now, sqlite_path)
        .unwrap_or_else(|| previous_reservation_snapshot_bundle(previous))
}

fn previous_reservation_snapshot_bundle(
    previous: Option<&DbStatSnapshot>,
) -> ReservationSnapshotBundle {
    previous.map_or_else(ReservationSnapshotBundle::default, |snapshot| {
        ReservationSnapshotBundle {
            active_count: snapshot.file_reservations,
            active_counts_by_project: snapshot
                .projects_list
                .iter()
                .map(|project| (project.id, project.reservation_count))
                .collect(),
            snapshots: snapshot.reservation_snapshots.clone(),
        }
    })
}

fn previous_count(
    previous: Option<&DbStatSnapshot>,
    selector: impl FnOnce(&DbStatSnapshot) -> u64,
) -> u64 {
    previous.map_or(0, selector)
}

#[allow(clippy::too_many_lines)]
fn try_fetch_reservation_snapshot_bundle(
    conn: &DbConn,
    now: i64,
    sqlite_path: Option<&str>,
) -> Option<ReservationSnapshotBundle> {
    let has_release_ledger = has_file_reservation_release_ledger(conn);
    let has_legacy_released_ts_column = has_file_reservations_released_ts_column(conn);
    let release_ledger = ReleaseLedgerIndex::fetch(conn, has_release_ledger)?;
    let scan_mode = reservation_scan_mode(conn, sqlite_path);
    if scan_mode == ReservationScanMode::ActiveFast {
        return try_fetch_reservation_snapshot_bundle_fast(
            conn,
            now,
            &release_ledger,
            has_legacy_released_ts_column,
        );
    }
    let rows = match scan_mode {
        ReservationScanMode::ActiveFast => unreachable!("handled by fast-path early return"),
        ReservationScanMode::FullLegacy => conn.query_sync(
            &reservation_legacy_scan_sql(has_legacy_released_ts_column),
            &[],
        ),
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(
                mode = ?scan_mode,
                error = ?err,
                "tui_poller.fetch_reservation_snapshots query failed; falling back to minimal reservation rows"
            );
            match conn.query_sync(
                &reservation_legacy_scan_minimal_sql(has_legacy_released_ts_column),
                &[],
            ) {
                Ok(rows) => rows,
                Err(fallback_err) => {
                    tracing::debug!(
                        mode = ?scan_mode,
                        error = ?fallback_err,
                        "tui_poller.fetch_reservation_snapshots minimal fallback also failed"
                    );
                    return None;
                }
            }
        }
    };
    #[cfg(test)]
    if let Some(first) = rows.first() {
        debug_row_shape("fetch_reservation_snapshots", first);
    }

    let mut active_count = 0_u64;
    let mut active_counts_by_project: HashMap<i64, u64> = HashMap::new();
    let mut snapshots = BinaryHeap::new();

    for row in rows {
        // Former SQL COALESCE(ledger.released_ts, fr.released_ts) merge, now
        // in Rust: a non-NULL ledger entry for this row wins over the legacy
        // column (GH#274).
        let row_id = parse_raw_i64(&row, "id");
        let row_is_active = parse_raw_ts(&row, "raw_expires_ts") > now
            && release_ledger
                .row_released_value_is_active(row_id, row.get_by_name("raw_released_ts"));
        if !row_is_active {
            continue;
        }

        active_count = active_count.saturating_add(1);
        if let Some(project_id) = parse_raw_i64(&row, "raw_project_id") {
            let count = active_counts_by_project.entry(project_id).or_insert(0_u64);
            *count = (*count).saturating_add(1_u64);
        }

        if MAX_RESERVATIONS == 0 {
            continue;
        }

        let Some(id) = parse_raw_i64(&row, "id") else {
            continue;
        };
        let path_pattern = row
            .get_named::<String>("path_pattern")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("[missing-path-pattern-{id}]"));
        let snapshot = ReservationSnapshot {
            id,
            project_slug: row
                .get_named::<String>("project_slug")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "[unknown-project]".to_string()),
            agent_name: row
                .get_named::<String>("agent_name")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "[unknown-agent]".to_string()),
            path_pattern,
            exclusive: row
                .get_named::<i64>("exclusive")
                .ok()
                .is_none_or(|value| value != 0),
            granted_ts: parse_raw_ts(&row, "raw_created_ts"),
            expires_ts: parse_raw_ts(&row, "raw_expires_ts"),
            released_ts: None,
        };
        let entry = SnapshotHeapEntry {
            sort_key: (snapshot.expires_ts, snapshot.id),
            snapshot,
        };
        if snapshots.len() < MAX_RESERVATIONS {
            snapshots.push(entry);
            continue;
        }
        if snapshots
            .peek()
            .is_some_and(|worst| entry.sort_key < worst.sort_key)
        {
            let _ = snapshots.pop();
            snapshots.push(entry);
        }
    }

    let mut snapshots: Vec<_> = snapshots.into_iter().map(|entry| entry.snapshot).collect();
    snapshots.sort_by_key(|snapshot| (snapshot.expires_ts, snapshot.id));
    Some(ReservationSnapshotBundle {
        active_count,
        active_counts_by_project,
        snapshots,
    })
}

#[allow(clippy::too_many_lines)]
fn try_fetch_reservation_snapshot_bundle_fast(
    conn: &DbConn,
    now: i64,
    release_ledger: &ReleaseLedgerIndex,
    has_legacy_released_ts_column: bool,
) -> Option<ReservationSnapshotBundle> {
    let count_rows = match conn.query_sync(
        &reservation_active_fast_counts_sql(has_legacy_released_ts_column),
        &[Value::BigInt(now)],
    ) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(
                mode = ?ReservationScanMode::ActiveFast,
                error = ?err,
                "tui_poller.fetch_reservation_snapshots count query failed"
            );
            return None;
        }
    };

    let mut active_count = 0_u64;
    let mut active_counts_by_project: HashMap<i64, u64> = HashMap::new();
    for row in count_rows {
        // Candidate rows: subtract ledger-released reservations in Rust
        // (GH#274).
        if parse_raw_i64(&row, "id").is_some_and(|id| release_ledger.contains(id)) {
            continue;
        }
        let Some(project_id) = parse_raw_i64(&row, "raw_project_id") else {
            continue;
        };
        let count = active_counts_by_project.entry(project_id).or_insert(0_u64);
        *count = (*count).saturating_add(1);
        active_count = active_count.saturating_add(1);
    }

    if MAX_RESERVATIONS == 0 || active_count == 0 {
        return Some(ReservationSnapshotBundle {
            active_count,
            active_counts_by_project,
            snapshots: Vec::new(),
        });
    }

    let snapshot_rows = match conn.query_sync(
        &reservation_active_fast_snapshots_sql(has_legacy_released_ts_column),
        &[Value::BigInt(now)],
    ) {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(
                mode = ?ReservationScanMode::ActiveFast,
                error = ?err,
                "tui_poller.fetch_reservation_snapshots snapshot query failed; falling back to minimal reservation rows"
            );
            match conn.query_sync(
                &reservation_active_fast_snapshots_minimal_sql(has_legacy_released_ts_column),
                &[Value::BigInt(now)],
            ) {
                Ok(rows) => rows,
                Err(fallback_err) => {
                    tracing::debug!(
                        mode = ?ReservationScanMode::ActiveFast,
                        error = ?fallback_err,
                        "tui_poller.fetch_reservation_snapshots minimal fallback also failed"
                    );
                    return Some(ReservationSnapshotBundle {
                        active_count,
                        active_counts_by_project,
                        snapshots: Vec::new(),
                    });
                }
            }
        }
    };

    let mut snapshots = Vec::with_capacity(snapshot_rows.len().min(MAX_RESERVATIONS));
    for row in snapshot_rows {
        // Rust-side replacements for the former SQL ledger anti-join and
        // LIMIT (GH#274): skip ledger-released candidates, stop at the cap.
        if snapshots.len() >= MAX_RESERVATIONS {
            break;
        }
        let Some(id) = parse_raw_i64(&row, "id") else {
            continue;
        };
        if release_ledger.contains(id) {
            continue;
        }
        let path_pattern = row
            .get_named::<String>("path_pattern")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("[missing-path-pattern-{id}]"));
        snapshots.push(ReservationSnapshot {
            id,
            project_slug: row
                .get_named::<String>("project_slug")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "[unknown-project]".to_string()),
            agent_name: row
                .get_named::<String>("agent_name")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "[unknown-agent]".to_string()),
            path_pattern,
            exclusive: row
                .get_named::<i64>("exclusive")
                .ok()
                .is_none_or(|value| value != 0),
            granted_ts: parse_raw_ts(&row, "raw_created_ts"),
            expires_ts: parse_raw_ts(&row, "raw_expires_ts"),
            released_ts: None,
        });
    }

    Some(ReservationSnapshotBundle {
        active_count,
        active_counts_by_project,
        snapshots,
    })
}

/// Fetch active file reservations with project and agent names.
///
/// This is reused by the reservations screen as a direct fallback when the
/// background poller snapshot is unavailable or stale.
#[allow(clippy::too_many_lines)]
#[allow(dead_code)]
pub(crate) fn fetch_reservation_snapshots(conn: &DbConn) -> Vec<ReservationSnapshot> {
    fetch_reservation_snapshots_with_path(conn, None)
}

/// Fetch active file reservations with an optional `SQLite` path cache key.
///
/// Passing `sqlite_path` enables reservation scan-mode cache reuse so fallback
/// callers don't repeatedly re-detect schema compatibility.
pub(crate) fn fetch_reservation_snapshots_with_path(
    conn: &DbConn,
    sqlite_path: Option<&str>,
) -> Vec<ReservationSnapshot> {
    fetch_reservation_snapshot_bundle(conn, now_micros(), sqlite_path, None).snapshots
}

/// Read `CONSOLE_POLL_INTERVAL_MS` from environment, default 2000ms.
/// Values below [`MIN_POLL_INTERVAL`] are clamped to avoid tight spin loops.
fn poll_interval_from_env() -> Duration {
    std::env::var("CONSOLE_POLL_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_POLL_INTERVAL, |ms| {
            Duration::from_millis(ms).max(MIN_POLL_INTERVAL)
        })
}

// ──────────────────────────────────────────────────────────────────────
// Delta detection helpers (public for testing)
// ──────────────────────────────────────────────────────────────────────

/// Compute which fields changed between two snapshots.
#[must_use]
pub fn snapshot_delta(prev: &DbStatSnapshot, curr: &DbStatSnapshot) -> SnapshotDelta {
    SnapshotDelta {
        projects_changed: prev.projects != curr.projects,
        agents_changed: prev.agents != curr.agents,
        messages_changed: prev.messages != curr.messages,
        reservations_changed: prev.file_reservations != curr.file_reservations,
        contacts_changed: prev.contact_links != curr.contact_links,
        ack_changed: prev.ack_pending != curr.ack_pending,
        agents_list_changed: prev.agents_list != curr.agents_list,
        projects_list_changed: prev.projects_list != curr.projects_list,
        contacts_list_changed: prev.contacts_list != curr.contacts_list,
        reservation_snapshots_changed: prev.reservation_snapshots != curr.reservation_snapshots,
    }
}

/// Which fields changed between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SnapshotDelta {
    pub projects_changed: bool,
    pub agents_changed: bool,
    pub messages_changed: bool,
    pub reservations_changed: bool,
    pub contacts_changed: bool,
    pub ack_changed: bool,
    pub agents_list_changed: bool,
    pub projects_list_changed: bool,
    pub contacts_list_changed: bool,
    pub reservation_snapshots_changed: bool,
}

impl SnapshotDelta {
    /// Whether any field changed.
    #[must_use]
    pub const fn any_changed(&self) -> bool {
        self.projects_changed
            || self.agents_changed
            || self.messages_changed
            || self.reservations_changed
            || self.contacts_changed
            || self.ack_changed
            || self.agents_list_changed
            || self.projects_list_changed
            || self.contacts_list_changed
            || self.reservation_snapshots_changed
    }

    /// Count of changed fields.
    #[must_use]
    pub fn changed_count(&self) -> usize {
        [
            self.projects_changed,
            self.agents_changed,
            self.messages_changed,
            self.reservations_changed,
            self.contacts_changed,
            self.ack_changed,
            self.agents_list_changed,
            self.projects_list_changed,
            self.contacts_list_changed,
            self.reservation_snapshots_changed,
        ]
        .iter()
        .filter(|&&b| b)
        .count()
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_agent_mail_core::Config;
    use mcp_agent_mail_db::queries::ACTIVE_RESERVATION_PREDICATE;

    const FAR_FUTURE_MICROS: i64 = 4_102_444_800_000_000; // 2100-01-01T00:00:00Z

    // ── Delta detection ──────────────────────────────────────────────

    #[test]
    fn delta_detects_no_change() {
        let a = DbStatSnapshot::default();
        let b = DbStatSnapshot::default();
        let d = snapshot_delta(&a, &b);
        assert!(!d.any_changed());
        assert_eq!(d.changed_count(), 0);
    }

    #[test]
    fn delta_detects_single_field_change() {
        let a = DbStatSnapshot::default();
        let mut b = a.clone();
        b.messages = 42;
        let d = snapshot_delta(&a, &b);
        assert!(d.any_changed());
        assert!(d.messages_changed);
        assert!(!d.projects_changed);
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn delta_detects_multiple_changes() {
        let a = DbStatSnapshot {
            projects: 1,
            agents: 2,
            messages: 10,
            file_reservations: 3,
            contact_links: 1,
            ack_pending: 0,
            agents_list: vec![],
            timestamp_micros: 100,
            ..Default::default()
        };
        let b = DbStatSnapshot {
            projects: 2,
            agents: 2,
            messages: 15,
            file_reservations: 3,
            contact_links: 1,
            ack_pending: 1,
            agents_list: vec![],
            timestamp_micros: 200,
            ..Default::default()
        };
        let d = snapshot_delta(&a, &b);
        assert!(d.projects_changed);
        assert!(d.messages_changed);
        assert!(d.ack_changed);
        assert!(!d.agents_changed);
        assert!(!d.reservations_changed);
        assert!(!d.reservation_snapshots_changed);
        assert_eq!(d.changed_count(), 3);
    }

    #[test]
    fn delta_detects_agents_list_change() {
        let a = DbStatSnapshot {
            agents_list: vec![AgentSummary {
                project: String::new(),
                name: "GoldFox".into(),
                program: "claude-code".into(),
                model: String::new(),
                last_active_ts: 100,
                health: None,
            }],
            ..Default::default()
        };
        let mut b = a.clone();
        b.agents_list[0].last_active_ts = 200;
        let d = snapshot_delta(&a, &b);
        assert!(d.agents_list_changed);
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn delta_detects_reservation_snapshot_change_without_count_change() {
        let a = DbStatSnapshot {
            file_reservations: 1,
            reservation_snapshots: vec![ReservationSnapshot {
                id: 1,
                project_slug: "proj".into(),
                agent_name: "BlueLake".into(),
                path_pattern: "src/**".into(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 20,
                released_ts: None,
            }],
            ..Default::default()
        };
        let b = DbStatSnapshot {
            file_reservations: 1,
            reservation_snapshots: vec![ReservationSnapshot {
                id: 1,
                project_slug: "proj".into(),
                agent_name: "BlueLake".into(),
                path_pattern: "tests/**".into(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 20,
                released_ts: None,
            }],
            ..Default::default()
        };

        let d = snapshot_delta(&a, &b);
        assert!(!d.reservations_changed);
        assert!(d.reservation_snapshots_changed);
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn delta_detects_all_fields_changed() {
        let a = DbStatSnapshot::default();
        let b = DbStatSnapshot {
            projects: 1,
            agents: 1,
            messages: 1,
            file_reservations: 1,
            contact_links: 1,
            ack_pending: 1,
            agents_list: vec![AgentSummary {
                project: String::new(),
                name: "X".into(),
                program: "Y".into(),
                model: String::new(),
                last_active_ts: 1,
                health: None,
            }],
            projects_list: vec![ProjectSummary {
                id: 1,
                slug: "p".into(),
                ..Default::default()
            }],
            contacts_list: vec![ContactSummary {
                from_agent: "A".into(),
                to_agent: "B".into(),
                ..Default::default()
            }],
            reservation_snapshots: vec![ReservationSnapshot {
                id: 1,
                project_slug: "p".into(),
                agent_name: "A".into(),
                path_pattern: "*.rs".into(),
                exclusive: true,
                granted_ts: 1,
                expires_ts: 999,
                released_ts: None,
            }],
            timestamp_micros: 1,
        };
        let d = snapshot_delta(&a, &b);
        assert_eq!(d.changed_count(), 10);
    }

    // ── Poll interval ────────────────────────────────────────────────

    #[test]
    fn default_poll_interval() {
        // Without env var set, should use default
        let interval = DEFAULT_POLL_INTERVAL;
        assert_eq!(interval.as_millis(), 2000);
    }

    // ── DbPoller construction ────────────────────────────────────────

    #[test]
    fn poller_construction_and_interval_override() {
        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller = DbPoller::new(Arc::clone(&state), "sqlite:///test.db".into())
            .with_interval(Duration::from_millis(500));
        assert_eq!(poller.interval, Duration::from_millis(500));
        assert!(!poller.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn pragma_table_info_column_name_uses_index_fallback() {
        let conn = DbConn::open_memory().expect("open");
        let rows = conn
            .query_sync("SELECT 0 AS cid, 'slug' AS other", &[])
            .expect("query rows");
        let name = pragma_table_info_column_name(&rows[0]);
        assert_eq!(name.as_deref(), Some("slug"));
    }

    #[test]
    fn poller_interval_override_clamps_zero() {
        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller = DbPoller::new(Arc::clone(&state), "sqlite:///test.db".into())
            .with_interval(Duration::ZERO);
        assert_eq!(poller.interval, MIN_OVERRIDE_POLL_INTERVAL);
    }

    #[test]
    fn poller_spawn_failure_marks_failed_state_and_logs_console_message() {
        let config = Config::default();
        let state = TuiSharedState::new(&config);

        handle_poller_spawn_failure(&state, &std::io::Error::other("boom"));

        assert_eq!(state.db_warmup_state(), DbWarmupState::Failed);
        let logs = state.console_log_since(0);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].1, "TUI startup: DB poller failed to start (boom)");
    }

    // ── Handle stop semantics ────────────────────────────────────────

    #[test]
    fn handle_stop_is_idempotent() {
        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller = DbPoller::new(Arc::clone(&state), "sqlite:///nonexistent.db".into())
            .with_interval(Duration::from_millis(50));
        let mut handle = poller.start();

        // Stop twice should be fine
        handle.stop();
        handle.stop();
    }

    #[test]
    fn handle_signal_and_join() {
        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller = DbPoller::new(Arc::clone(&state), "sqlite:///nonexistent.db".into())
            .with_interval(Duration::from_millis(50));
        let mut handle = poller.start();

        handle.signal_stop();
        handle.join();
    }

    // ── Integration: poller pushes stats ─────────────────────────────

    #[test]
    fn poller_pushes_snapshot_on_change() {
        // Create a temp DB with the expected tables
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_poller.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        // Create tables
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);

        // Insert some data
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('proj1', 'hk1', 100)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, last_active_ts)
             VALUES (1, 'GoldFox', 'claude-code', 200)",
            &[],
        )
        .expect("insert agent");
        conn.execute_sync("INSERT INTO messages (id, project_id) VALUES (1, 1)", &[])
            .expect("insert message");
        drop(conn);

        // Start poller
        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller =
            DbPoller::new(Arc::clone(&state), db_url).with_interval(Duration::from_millis(50));
        let mut handle = poller.start();
        state.mark_db_ready();

        // Wait for at least one poll cycle
        thread::sleep(Duration::from_millis(200));

        // Check that stats were pushed
        let snapshot = state.db_stats_snapshot().expect("should have stats");
        assert_eq!(snapshot.projects, 1);
        assert_eq!(snapshot.agents, 1);
        assert_eq!(snapshot.messages, 1);
        assert_eq!(snapshot.agents_list.len(), 1);
        assert_eq!(snapshot.agents_list[0].name, "GoldFox");

        // Check a HealthPulse event was emitted
        let events = state.recent_events(10);
        assert!(
            events
                .iter()
                .any(|e| e.kind() == crate::tui_events::MailEventKind::HealthPulse),
            "expected a HealthPulse event"
        );

        handle.stop();
    }

    #[test]
    fn poller_cold_start_wakes_early_when_db_ready_is_marked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_poller_ready.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('proj1', 'hk1', 100)",
            &[],
        )
        .expect("insert project");
        drop(conn);

        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller =
            DbPoller::new(Arc::clone(&state), db_url).with_interval(Duration::from_secs(5));
        let mut handle = poller.start();

        thread::sleep(Duration::from_millis(75));
        let before = state.db_stats_snapshot().unwrap_or_default();
        assert_eq!(
            before.timestamp_micros, 0,
            "cold-start poller should not query SQLite before readiness is signaled"
        );

        state.mark_db_ready();

        let deadline = Instant::now() + Duration::from_millis(750);
        let mut woke = false;
        while Instant::now() < deadline {
            if state
                .db_stats_snapshot()
                .is_some_and(|snapshot| snapshot.timestamp_micros > 0 && snapshot.projects == 1)
            {
                woke = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        handle.stop();
        assert!(
            woke,
            "db-ready signal should wake the poller before the full interval elapses"
        );
    }

    #[test]
    fn poller_pending_warmup_timeout_does_not_pay_interval_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_poller_pending_timeout.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('proj1', 'hk1', 100)",
            &[],
        )
        .expect("insert project");
        drop(conn);

        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller =
            DbPoller::new(Arc::clone(&state), db_url).with_interval(Duration::from_millis(250));
        let mut handle = poller.start();

        thread::sleep(Duration::from_millis(300));
        state.mark_db_ready();

        let deadline = Instant::now() + Duration::from_millis(150);
        let mut woke = false;
        while Instant::now() < deadline {
            if state
                .db_stats_snapshot()
                .is_some_and(|snapshot| snapshot.timestamp_micros > 0 && snapshot.projects == 1)
            {
                woke = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        handle.stop();
        assert!(
            woke,
            "poller should retry immediately after a pending warmup timeout instead of sleeping a second full interval"
        );
    }

    #[test]
    fn poller_skips_update_when_no_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_no_change.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        drop(conn);

        let config = Config::default();
        let state = TuiSharedState::with_event_capacity(&config, 100);
        let poller =
            DbPoller::new(Arc::clone(&state), db_url).with_interval(Duration::from_millis(50));
        let mut handle = poller.start();
        state.mark_db_ready();

        // Wait for multiple poll cycles
        thread::sleep(Duration::from_millis(300));
        assert!(
            state.data_generation().db_stats_gen > 0,
            "initial zero snapshot should still count as delivered poller data"
        );

        // Should only have emitted ONE HealthPulse (the initial change from default -> zeroed+timestamp)
        let events = state.recent_events(100);
        let pulse_count = events
            .iter()
            .filter(|e| e.kind() == crate::tui_events::MailEventKind::HealthPulse)
            .count();

        // At most 1-2 (initial change detection), not one per cycle
        assert!(
            pulse_count <= 2,
            "expected at most 2 health pulses for unchanged DB, got {pulse_count}"
        );

        handle.stop();
    }

    #[test]
    fn open_poller_connection_state_rejects_non_sqlite_startup_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("malformed_startup.db");
        std::fs::write(&db_path, b"not-a-database").expect("write malformed db");
        let db_url = format!("sqlite:///{}", db_path.display());

        assert!(
            open_poller_connection_state(&db_url, dir.path()).is_none(),
            "non-sqlite startup file should not produce a poller connection state"
        );
    }

    // ── Message counts ───────────────────────────────────────────────

    fn mailbox_with_three_agents() -> DbConn {
        let conn = DbConn::open_memory().expect("open");
        create_empty_mail_schema(&conn);
        conn.execute_raw(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha'), (2, 'beta');
             INSERT INTO agents (id, project_id, name) VALUES
                (1, 1, 'RedFox'), (2, 1, 'BlueLake'), (3, 2, 'RedFox');",
        )
        .expect("seed agents");
        conn
    }

    fn add_message(conn: &DbConn, id: i64, sender: i64, recipients: &[i64]) {
        conn.execute_raw(&format!(
            "INSERT INTO messages (id, project_id, sender_id) VALUES ({id}, 1, {sender})"
        ))
        .expect("insert message");
        for recipient in recipients {
            conn.execute_raw(&format!(
                "INSERT INTO message_recipients (message_id, agent_id, kind) \
                 VALUES ({id}, {recipient}, 'to')"
            ))
            .expect("insert recipient");
        }
    }

    fn message_total(conn: &DbConn) -> u64 {
        DbStatQueryBatcher::new(conn)
            .run_count_query("SELECT COUNT(*) AS c FROM messages", &[])
            .expect("count messages")
    }

    /// The definition the running counts have to agree with: messages an agent
    /// sent or received, each counted once.
    fn counts_by_definition(conn: &DbConn) -> HashMap<i64, u64> {
        let mut messages: HashMap<i64, HashSet<i64>> = HashMap::new();
        for sql in [
            "SELECT sender_id, id FROM messages",
            "SELECT agent_id, message_id FROM message_recipients",
        ] {
            for (agent, message) in query_id_pairs(conn, sql).expect("read pairs") {
                messages.entry(agent).or_default().insert(message);
            }
        }
        messages
            .into_iter()
            .map(|(agent, messages)| (agent, u64::try_from(messages.len()).unwrap()))
            .collect()
    }

    #[test]
    fn running_message_counts_follow_new_restored_and_removed_messages() {
        let conn = mailbox_with_three_agents();
        let mut counts = RunningMessageCounts::default();
        counts.refresh(&conn, 0, || true).expect("empty mailbox");
        assert!(counts.complete);
        assert!(counts.by_agent.is_empty());

        // Sent, received, to oneself, and to oneself among others.
        add_message(&conn, 10, 1, &[2]);
        add_message(&conn, 11, 1, &[1]);
        add_message(&conn, 12, 2, &[1, 2, 3]);
        counts.refresh(&conn, 3, || true).expect("first messages");
        assert_eq!(counts.by_agent, HashMap::from([(1, 3), (2, 2), (3, 1)]));
        assert_eq!(counts.by_agent, counts_by_definition(&conn));

        add_message(&conn, 13, 3, &[]);
        counts.refresh(&conn, 4, || true).expect("one more");
        assert_eq!(counts.by_agent, counts_by_definition(&conn));
        assert!(counts.recounted.is_none(), "nothing asked for a recount");

        // A repair restores a message below the highest id: only a recount
        // finds it.
        add_message(&conn, 5, 2, &[3]);
        counts
            .refresh(&conn, message_total(&conn), || true)
            .expect("restored message");
        assert_eq!(counts.by_agent, counts_by_definition(&conn));
        assert!(counts.recounted.is_some());

        // Recounts are spaced out; the counts are exact again after the pause.
        conn.execute_raw(
            "DELETE FROM message_recipients WHERE message_id = 12;
             DELETE FROM messages WHERE id = 12;",
        )
        .expect("remove a message");
        let before = counts.by_agent.clone();
        counts
            .refresh(&conn, message_total(&conn), || true)
            .expect("within the pause");
        assert_eq!(counts.by_agent, before);
        counts.recounted = Instant::now()
            .checked_sub(MESSAGE_RECOUNT_INTERVAL)
            .map(|at| (at, Duration::ZERO));
        counts
            .refresh(&conn, message_total(&conn), || true)
            .expect("after the pause");
        assert_eq!(counts.by_agent, counts_by_definition(&conn));
    }

    #[test]
    fn running_message_counts_cross_pages_and_stop_between_them() {
        let conn = mailbox_with_three_agents();
        let last = i64::try_from(MESSAGE_COUNT_PAGE).unwrap() + 3;
        for (table, columns, others) in [
            ("messages", "id, project_id, sender_id", "1, 1"),
            ("message_recipients", "message_id, agent_id", "2"),
        ] {
            let values = (1..=last)
                .map(|id| format!("({id}, {others})"))
                .collect::<Vec<_>>()
                .join(", ");
            conn.execute_raw(&format!("INSERT INTO {table} ({columns}) VALUES {values}"))
                .expect("seed two pages");
        }
        let total = u64::try_from(last).unwrap();

        let mut steps = 0;
        let mut counts = RunningMessageCounts::default();
        counts
            .refresh(&conn, total, || {
                steps += 1;
                steps == 1
            })
            .expect("first page");
        assert!(!counts.complete);
        assert_eq!(counts.counted, MESSAGE_COUNT_PAGE as u64);

        counts.refresh(&conn, total, || true).expect("the rest");
        assert!(counts.complete);
        assert_eq!(counts.by_agent, HashMap::from([(1, total), (2, total)]));
        assert!(counts.recounted.is_none());
    }

    #[test]
    fn message_counts_carry_the_names_of_the_listed_agents() {
        let conn = mailbox_with_three_agents();
        add_message(&conn, 1, 3, &[1]);
        add_message(&conn, 2, 3, &[2]);
        let mut counts = RunningMessageCounts::default();
        counts.refresh(&conn, 2, || true).expect("count");
        let listed = |project: &str, name: &str| AgentSummary {
            project: project.to_string(),
            name: name.to_string(),
            ..AgentSummary::default()
        };
        let mut named = counts
            .of_listed_agents(
                &conn,
                &[listed("alpha", "RedFox"), listed("beta", "RedFox")],
            )
            .expect("names");
        named.sort_by(|a, b| a.project.cmp(&b.project));
        assert_eq!(
            named
                .iter()
                .map(|count| (count.project.as_str(), count.name.as_str(), count.messages))
                .collect::<Vec<_>>(),
            [("alpha", "RedFox", 1), ("beta", "RedFox", 2)]
        );
    }

    // ── The mailbox the screens share ────────────────────────────────

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn screens_get_the_polled_mailbox_and_hear_about_a_replaced_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("mail.sqlite3");
        let seed = |path: &std::path::Path, agent: &str| {
            let conn = DbConn::open_file(path.to_string_lossy().as_ref()).expect("open");
            create_empty_mail_schema(&conn);
            conn.execute_raw(&format!(
                "INSERT INTO projects (id, slug, human_key, created_at) \
                 VALUES (1, 'alpha', '/alpha', 1);
                 INSERT INTO agents (id, project_id, name, program, last_active_ts) \
                 VALUES (1, 1, '{agent}', 'codex-cli', 5);
                 INSERT INTO messages (id, project_id, sender_id) VALUES (1, 1, 1);"
            ))
            .expect("seed");
            mcp_agent_mail_db::close_db_conn(conn, "shared mailbox test");
        };
        seed(&db_path, "GoldFox");
        let config = Config {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root: dir.path().join("archive"),
            ..Config::default()
        };
        let state = TuiSharedState::new(&config);
        assert!(matches!(
            state.terminal_mailbox(),
            crate::TerminalMailbox::Unwatched { .. }
        ));

        let mut handle = DbPoller::new(Arc::clone(&state), config.database_url)
            .with_interval(Duration::from_millis(50))
            .start();
        // The poller waits for the database here, and the screens for it.
        let waiting = state.terminal_mailbox();
        assert!(matches!(waiting, crate::TerminalMailbox::Unreadable));
        assert!(waiting.open("test").expect("no verdict yet").is_none());

        state.mark_db_ready();
        wait_until("the first counts", || {
            state.agent_message_counts().is_some()
        });
        let first = state.terminal_mailbox();
        assert!(first.supersedes(&waiting));
        assert!(!state.terminal_mailbox().supersedes(&first));
        let open = first.open("test").expect("open").expect("mailbox");
        assert_eq!(open.sqlite_path, db_path.to_string_lossy());
        assert!(!open.uses_archive_snapshot());
        drop(open);
        let counts = state.agent_message_counts().expect("counts");
        assert_eq!(
            (counts[0].name.as_str(), counts[0].messages),
            ("GoldFox", 1)
        );

        // A repair moves the open file and everything beside it out of the
        // way, lock records included, and puts its own file there.
        let repaired = dir.path().join("repaired.sqlite3");
        seed(&repaired, "RedStone");
        let aside = dir.path().join("aside");
        std::fs::create_dir(&aside).expect("aside");
        let mut family: Vec<_> = std::fs::read_dir(dir.path())
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().starts_with("mail.sqlite3"))
            .collect();
        family.sort();
        for name in family {
            std::fs::rename(dir.path().join(&name), aside.join(&name)).expect("move aside");
        }
        std::fs::rename(&repaired, &db_path).expect("replace the database");
        wait_until("the replaced file", || {
            state.terminal_mailbox().supersedes(&first)
                && state
                    .db_stats_snapshot()
                    .is_some_and(|stats| stats.agents_list[0].name == "RedStone")
        });
        handle.stop();
    }

    #[test]
    fn an_archive_that_grew_beside_a_live_file_is_noticed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("mail.sqlite3");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("schema");
        mcp_agent_mail_db::close_db_conn(conn, "archive look test");
        let config = Config {
            database_url: format!("sqlite:///{}", db_path.display()),
            storage_root: dir.path().join("archive"),
            ..Config::default()
        };
        let state = TuiSharedState::new(&config);
        let poller = DbPoller::new(Arc::clone(&state), config.database_url);
        let (mut watch, mut published) = (None, None);
        poller.renew_watch(&mut watch, &mut published);
        assert!(!published.as_ref().expect("live file").is_rebuilt_copy());

        let project = config.storage_root.join("projects/alpha");
        let month = project.join("messages/2026/03");
        std::fs::create_dir_all(&month).expect("folders");
        std::fs::write(
            project.join("project.json"),
            r#"{"slug":"alpha","human_key":"/alpha","created_at":0}"#,
        )
        .expect("project");
        std::fs::write(
            month.join("2026-03-22T12-00-00Z__pulled__1.md"),
            "---json\n{\"id\": 1, \"from\": \"RedFox\", \"to\": [\"BlueLake\"], \
             \"subject\": \"Pulled\", \"importance\": \"normal\", \
             \"created_ts\": \"2026-03-22T12:00:00Z\"}\n---\n\nbody\n",
        )
        .expect("message");
        // Not looked at again before its time.
        poller.renew_watch(&mut watch, &mut published);
        let look = &mut watch.as_mut().expect("watch").archive_look;
        assert!(look.running.is_none());

        look.took = Duration::ZERO;
        look.last = Instant::now()
            .checked_sub(ARCHIVE_LOOK_INTERVAL)
            .expect("clock");
        wait_until("the mail of the archive", || {
            poller.renew_watch(&mut watch, &mut published);
            published
                .as_ref()
                .is_some_and(|found| found.is_rebuilt_copy())
        });
        let open = state
            .terminal_mailbox()
            .open("test")
            .expect("open")
            .expect("mailbox");
        assert!(open.uses_archive_snapshot());
        assert_eq!(message_total(&watch.expect("watch").connection.conn), 1);
    }

    fn create_empty_mail_schema(conn: &DbConn) {
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT,
                human_key TEXT,
                created_at INTEGER
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                name TEXT,
                program TEXT,
                last_active_ts INTEGER
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                sender_id INTEGER
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                \"exclusive\" INTEGER,
                reason TEXT NOT NULL DEFAULT '',
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create file_reservations");
        conn.execute_sync(
            "CREATE TABLE agent_links (
                id INTEGER PRIMARY KEY,
                a_agent_id INTEGER,
                b_agent_id INTEGER,
                a_project_id INTEGER,
                b_project_id INTEGER,
                status TEXT,
                reason TEXT,
                updated_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create agent_links");
        conn.execute_sync(
            "CREATE TABLE message_recipients (
                id INTEGER PRIMARY KEY,
                message_id INTEGER,
                agent_id INTEGER,
                kind TEXT,
                read_ts INTEGER,
                ack_ts INTEGER
            )",
            &[],
        )
        .expect("create message_recipients");
    }

    fn seed_atc_decisions(primary: &std::path::Path, subject: &str, count: u64) {
        let primary = primary.to_str().expect("test path");
        let atc_path = mcp_agent_mail_db::pool::atc_sidecar_sqlite_path(primary);
        let atc = mcp_agent_mail_db::CanonicalDbConn::open_file(&atc_path).expect("create sidecar");
        atc.execute_raw(
            "CREATE TABLE IF NOT EXISTS atc_experiences (decision_id INTEGER PRIMARY KEY,
                 trace_id TEXT NOT NULL DEFAULT 'poller-test', subject TEXT, project_key TEXT, created_ts INTEGER)",
        )
        .expect("ensure ATC experiences table");
        for _ in 0..count {
            atc.execute_sync(
                "INSERT INTO atc_experiences (subject, created_ts) VALUES (?, ?)",
                &[
                    Value::Text(subject.to_string()),
                    Value::BigInt(now_micros()),
                ],
            )
            .expect("insert ATC decision");
        }
    }

    #[test]
    fn quiet_mailbox_refreshes_sidecar_decisions_and_their_rolling_window() {
        let (_dir, mut state) = retired_poller_fixture();
        state.conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, last_active_ts) VALUES (3, 1, 'GoldFox', 'test', 1)",
            &[],
        ).expect("insert active agent");
        let start = now_micros();
        let boundary = start + 30_000_000;
        let reservation_expiry = start + 3_600_000_000;
        state.conn.execute_sync(
            "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts)
             VALUES (1, 1, 3, 'src/**', 1, ?, ?)",
            &[Value::BigInt(start), Value::BigInt(reservation_expiry)],
        ).expect("insert active reservation");
        let previous = require_snapshot_update(fetch_db_stats_with_clock(
            &mut state,
            &DbStatSnapshot::default(),
            || start,
        ));
        let count = |snapshot: &DbStatSnapshot| {
            assert_eq!(snapshot.agents_list.len(), 1);
            let agent = &snapshot.agents_list[0];
            assert_eq!(agent.name, "GoldFox");
            agent.health.as_ref().expect("health").decision_count
        };
        assert_eq!(count(&previous), 0);
        assert_eq!(previous.file_reservations, 1);
        let version = state.last_data_version.expect("file-backed data_version");
        seed_atc_decisions(
            std::path::Path::new(&state.primary_sqlite_path),
            "GoldFox",
            2,
        );
        let sidecar = open_atc_sidecar_conn(&state.primary_sqlite_path).expect("open sidecar");
        sidecar
            .execute_sync(
                "UPDATE atc_experiences SET created_ts = ? WHERE decision_id = 1",
                &[Value::BigInt(boundary - AGENT_HEALTH_WINDOW_MICROS)],
            )
            .expect("place one decision exactly on the window boundary");
        assert_eq!(
            query_data_version(&state.conn, Some(&state.sqlite_path)),
            Some(version)
        );
        assert!(matches!(
            fetch_db_stats_with_clock(&mut state, &previous, || boundary - 1),
            Some(DbPollSnapshotUpdate::TimestampOnly(_))
        ));
        let appended =
            require_snapshot_update(fetch_db_stats_with_clock(&mut state, &previous, || {
                boundary
            }));
        assert_eq!(count(&appended), 2);
        assert_eq!(appended.file_reservations, 1);
        let aged =
            require_snapshot_update(fetch_db_stats_with_clock(&mut state, &appended, || {
                reservation_expiry
            }));
        assert_eq!(count(&aged), 1);
        assert_eq!(aged.file_reservations, 0);
        assert_eq!(aged.projects_list[0].reservation_count, 0);
        assert!(matches!(
            fetch_db_stats_with_clock(&mut state, &aged, || reservation_expiry + 30_000_000),
            Some(DbPollSnapshotUpdate::TimestampOnly(_))
        ));
        sidecar
            .execute_raw("ALTER TABLE atc_experiences RENAME TO held_experiences")
            .expect("make the independent read fail");
        assert!(
            matches!(
                fetch_db_stats_with_clock(&mut state, &aged, || reservation_expiry + 60_000_000),
                Some(DbPollSnapshotUpdate::TimestampOnly(_))
            ),
            "a failed query must preserve the last observed count"
        );
        drop(sidecar);
        let path = mcp_agent_mail_db::pool::atc_sidecar_sqlite_path(&state.primary_sqlite_path);
        std::fs::rename(&path, format!("{path}.parked")).expect("park sidecar");
        let absent = require_snapshot_update(fetch_db_stats_with_clock(&mut state, &aged, || {
            reservation_expiry + 90_000_000
        }));
        assert_eq!(count(&absent), 0);
        assert_eq!(
            state.last_full_snapshot_micros, start,
            "decision updates must not rerun the full mailbox projection"
        );
    }

    #[test]
    fn agent_health_decisions_follow_the_observed_mailbox() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut fixtures = Vec::new();
        for (name, count) in [("selected", 2), ("ambient", 5), ("no-telemetry", 0)] {
            let mailbox = root.path().join(name);
            std::fs::create_dir(&mailbox).expect("create mailbox directory");
            let primary = mailbox.join("storage.sqlite3");
            let conn = DbConn::open_file(primary.to_str().expect("test path")).expect("open");
            create_empty_mail_schema(&conn);
            conn.execute_sync(
                "INSERT INTO projects VALUES (1, 'agents', '/agents', 1)",
                &[],
            )
            .expect("insert project");
            conn.execute_sync(
                "INSERT INTO agents VALUES (1, 1, 'BlueLake', 'fixture', 1)",
                &[],
            )
            .expect("insert agent");
            drop(conn);
            if count > 0 {
                seed_atc_decisions(&primary, "BlueLake", count);
            }
            fixtures.push((mailbox, format!("sqlite://{}", primary.display()), count));
        }

        let ambient_url = &fixtures[1].1;
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("DATABASE_URL", ambient_url)],
            || {
                for (mailbox, url, expected) in &fixtures {
                    let mut state =
                        open_poller_connection_state(url, mailbox).expect("open selected mailbox");
                    let snapshot = require_snapshot_update(fetch_db_stats_with_connection(
                        &mut state,
                        &DbStatSnapshot::default(),
                    ));
                    assert_eq!(snapshot.agents_list.len(), 1);
                    let agent = &snapshot.agents_list[0];
                    assert_eq!(agent.name, "BlueLake");
                    assert_eq!(
                        agent.health.as_ref().expect("health").decision_count,
                        *expected,
                        "wrong decision count for {}",
                        mailbox.display()
                    );
                }
            },
        );
    }

    #[test]
    fn agent_health_decisions_require_mailbox_wide_name_uniqueness() {
        let root = tempfile::tempdir().expect("tempdir");
        let primary = root.path().join("storage.sqlite3");
        let conn = DbConn::open_file(primary.to_str().expect("test path")).expect("open mailbox");
        create_empty_mail_schema(&conn);
        conn.execute_sync("BEGIN IMMEDIATE", &[])
            .expect("seed transaction");
        conn.execute_sync(
            "INSERT INTO projects VALUES (1, 'visible', '/visible', 1), (2, 'older', '/older', 1)",
            &[],
        )
        .expect("insert projects");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, last_active_ts) VALUES
                (1, 'BlueLake', 'fixture', 10),
                (1, 'GreenStone', 'fixture', 10),
                (1, 'GoldFox', 'fixture', 10),
                (2, 'BlueLake', 'fixture', 1),
                (2, 'greenstone', 'fixture', 1)",
            &[],
        )
        .expect("insert witnesses");
        for index in 0..MAX_AGENTS - 3 {
            conn.execute_sync(
                "INSERT INTO agents (project_id, name, program, last_active_ts)
                 VALUES (1, ?, 'fixture', 9)",
                &[Value::Text(format!("Filler{index}"))],
            )
            .expect("fill visible list");
        }
        conn.execute_sync("COMMIT", &[]).expect("commit fixtures");
        drop(conn);

        seed_atc_decisions(&primary, "BlueLake", 2);
        seed_atc_decisions(&primary, "GreenStone", 3);
        seed_atc_decisions(&primary, "GoldFox", 4);

        let db_url = format!("sqlite://{}", primary.display());
        let mut state = open_poller_connection_state(&db_url, root.path()).expect("open poller");
        let snapshot = require_snapshot_update(fetch_db_stats_with_connection(
            &mut state,
            &DbStatSnapshot::default(),
        ));
        assert_eq!(snapshot.agents, u64::try_from(MAX_AGENTS + 2).unwrap());
        assert_eq!(snapshot.agents_list.len(), MAX_AGENTS);
        assert!(
            snapshot
                .agents_list
                .iter()
                .all(|row| row.project == "visible")
        );
        let decision_count = |name| {
            snapshot
                .agents_list
                .iter()
                .find(|agent| agent.name == name)
                .expect("visible agent")
                .health
                .as_ref()
                .expect("agent health")
                .decision_count
        };
        assert_eq!(decision_count("GoldFox"), 4);
        assert_eq!(decision_count("BlueLake"), 0);
        assert_eq!(decision_count("GreenStone"), 0);
    }

    #[test]
    fn fetch_db_stats_with_connection_allows_empty_healthy_startup_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("empty_startup.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        drop(conn);

        let (conn, sqlite_path) = open_sync_connection_with_path(&db_url).expect("open conn");
        let mut state = PollerConnectionState {
            conn,
            primary_sqlite_path: sqlite_path.clone(),
            sqlite_path,
            _snapshot_dir: None,
            last_data_version: None,
            last_reservation_snapshot_gap_refresh_micros: 0,
            last_full_snapshot_micros: 0,
            last_decision_refresh_micros: 0,
        };

        let update = fetch_db_stats_with_connection(&mut state, &DbStatSnapshot::default());
        assert!(
            matches!(update, Some(DbPollSnapshotUpdate::Snapshot(_))),
            "healthy empty sqlite should still yield a real first snapshot"
        );
    }

    #[test]
    fn open_sync_connection_with_path_uses_shared_server_resolver() {
        const CHILD_CWD: &str = "AM_TUI_POLLER_RESOLVER_TEST_CWD";
        if let Some(expected_cwd) = std::env::var_os(CHILD_CWD) {
            assert_eq!(
                std::env::current_dir()
                    .expect("child cwd")
                    .canonicalize()
                    .unwrap(),
                std::path::PathBuf::from(expected_cwd)
                    .canonicalize()
                    .unwrap(),
                "the resolver child must run in its private working directory"
            );
        } else {
            // The malformed relative candidate needs a cwd-relative shadow.
            // Keep its entire ancestor tree out of the checkout, and avoid
            // changing the cwd shared by other tests in this process.
            let working = tempfile::tempdir().expect("private resolver cwd");
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "tui_poller::tests::open_sync_connection_with_path_uses_shared_server_resolver",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD_CWD, working.path())
                .current_dir(working.path())
                .output()
                .expect("run isolated resolver test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "isolated resolver test failed\nstdout: {stdout}\nstderr: {stderr}"
            );
            assert!(
                stdout.contains("1 passed; 0 failed"),
                "the isolated resolver case must actually execute: {stdout}"
            );
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        // The resolver reports canonical paths; macOS temp dirs sit behind the
        // /var -> /private/var symlink.
        let absolute_db = dir
            .path()
            .canonicalize()
            .expect("canonical tempdir")
            .join("poller_fallback.sqlite3");
        let conn = DbConn::open_file(absolute_db.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        drop(conn);

        let relative_path = absolute_db
            .to_string_lossy()
            .trim_start_matches('/')
            .to_string();
        // A drive-prefixed spelling is already absolute; its "shadow" would
        // overwrite the healthy candidate instead of creating a second file.
        if std::path::Path::new(&relative_path).is_relative() {
            let relative_parent = std::path::Path::new(&relative_path)
                .parent()
                .expect("relative db parent");
            let shadow_root = std::env::current_dir().expect("cwd").join(relative_parent);
            std::fs::create_dir_all(&shadow_root).expect("create relative shadow root");
            std::fs::write(
                shadow_root.join("poller_fallback.sqlite3"),
                b"not a sqlite database",
            )
            .expect("write corrupt shadow");
        }

        let db_url = format!("sqlite:///{relative_path}");
        let (_conn, sqlite_path) =
            open_sync_connection_with_path(&db_url).expect("open poller fallback db");

        assert_eq!(
            sqlite_path,
            absolute_db.to_string_lossy(),
            "poller sync opens should use the shared resolver and prefer the healthy absolute candidate"
        );
    }

    #[test]
    fn poller_archive_snapshot_uses_the_original_mailbox_for_atc_decisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let db_path = dir.path().join("poller-stale.sqlite3");
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .expect("write project metadata");
        std::fs::write(agent_dir.join("profile.json"), "{}").expect("write agent profile");
        std::fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__first__1.md"),
            r#"---json
{
  "id": 1,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "First copy",
  "importance": "normal",
  "created_ts": "2026-03-22T12:00:00Z"
}
---

first body
"#,
        )
        .expect("write canonical message");

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open db");
        create_empty_mail_schema(&conn);
        drop(conn);
        seed_atc_decisions(&db_path, "Alice", 3);

        let db_url = format!("sqlite:///{}", db_path.display());
        let mut state =
            open_poller_connection_state(&db_url, &storage_root).expect("open poller snapshot db");
        assert!(
            state._snapshot_dir.is_some(),
            "poller should hold an archive-backed snapshot when the live db lags"
        );
        assert_ne!(
            state.sqlite_path,
            db_path.to_string_lossy(),
            "poller should switch away from the stale live sqlite file"
        );
        let rows = state
            .conn
            .query_sync("SELECT COUNT(*) AS c FROM messages", &[])
            .expect("query snapshot messages");
        assert_eq!(rows[0].get_named::<i64>("c").unwrap_or(0), 1);
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("DATABASE_URL", "sqlite:///:memory:")],
            || {
                let snapshot = require_snapshot_update(fetch_db_stats_with_connection(
                    &mut state,
                    &DbStatSnapshot::default(),
                ));
                let alice = snapshot
                    .agents_list
                    .iter()
                    .find(|agent| agent.name == "Alice")
                    .expect("archived agent");
                assert_eq!(alice.health.as_ref().expect("health").decision_count, 3);
            },
        );
    }

    #[test]
    fn fetch_db_stats_with_connection_rejects_empty_missing_schema_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("wrong_schema_startup.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        conn.execute_sync("CREATE TABLE unrelated (id INTEGER PRIMARY KEY)", &[])
            .expect("create unrelated");
        drop(conn);

        let (conn, sqlite_path) = open_sync_connection_with_path(&db_url).expect("open conn");
        let mut state = PollerConnectionState {
            conn,
            primary_sqlite_path: sqlite_path.clone(),
            sqlite_path,
            _snapshot_dir: None,
            last_data_version: None,
            last_reservation_snapshot_gap_refresh_micros: 0,
            last_full_snapshot_micros: 0,
            last_decision_refresh_micros: 0,
        };

        let update = fetch_db_stats_with_connection(&mut state, &DbStatSnapshot::default());
        assert!(
            update.is_none(),
            "empty snapshot from a non-mail schema must not count as valid DB context"
        );
    }

    #[test]
    fn fetch_db_stats_with_connection_rejects_empty_partial_schema_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("partial_schema_startup.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        conn.execute_sync("CREATE TABLE projects (id INTEGER PRIMARY KEY)", &[])
            .expect("create projects");
        conn.execute_sync("CREATE TABLE agents (id INTEGER PRIMARY KEY)", &[])
            .expect("create agents");
        conn.execute_sync("CREATE TABLE messages (id INTEGER PRIMARY KEY)", &[])
            .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY)",
            &[],
        )
        .expect("create file_reservations");
        conn.execute_sync("CREATE TABLE agent_links (id INTEGER PRIMARY KEY)", &[])
            .expect("create agent_links");
        conn.execute_sync(
            "CREATE TABLE message_recipients (id INTEGER PRIMARY KEY)",
            &[],
        )
        .expect("create message_recipients");
        drop(conn);

        let (conn, sqlite_path) = open_sync_connection_with_path(&db_url).expect("open conn");
        let mut state = PollerConnectionState {
            conn,
            primary_sqlite_path: sqlite_path.clone(),
            sqlite_path,
            _snapshot_dir: None,
            last_data_version: None,
            last_reservation_snapshot_gap_refresh_micros: 0,
            last_full_snapshot_micros: 0,
            last_decision_refresh_micros: 0,
        };

        let update = fetch_db_stats_with_connection(&mut state, &DbStatSnapshot::default());
        assert!(
            update.is_none(),
            "empty snapshot from a partial mail schema must not count as valid DB context"
        );
    }

    #[test]
    fn fetch_db_stats_with_connection_rejects_missing_reservation_columns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("reservation_columns_startup.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT,
                human_key TEXT,
                created_at INTEGER
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                name TEXT,
                program TEXT,
                last_active_ts INTEGER
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                sender_id INTEGER
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                path_pattern TEXT,
                \"exclusive\" INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create file_reservations");
        conn.execute_sync(
            "CREATE TABLE agent_links (
                id INTEGER PRIMARY KEY,
                a_agent_id INTEGER,
                b_agent_id INTEGER,
                a_project_id INTEGER,
                b_project_id INTEGER,
                status TEXT,
                reason TEXT,
                updated_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create agent_links");
        conn.execute_sync(
            "CREATE TABLE message_recipients (
                id INTEGER PRIMARY KEY,
                message_id INTEGER,
                ack_ts INTEGER
            )",
            &[],
        )
        .expect("create message_recipients");
        drop(conn);

        let (conn, sqlite_path) = open_sync_connection_with_path(&db_url).expect("open conn");
        let mut state = PollerConnectionState {
            conn,
            primary_sqlite_path: sqlite_path.clone(),
            sqlite_path,
            _snapshot_dir: None,
            last_data_version: None,
            last_reservation_snapshot_gap_refresh_micros: 0,
            last_full_snapshot_micros: 0,
            last_decision_refresh_micros: 0,
        };

        let update = fetch_db_stats_with_connection(&mut state, &DbStatSnapshot::default());
        assert!(
            update.is_none(),
            "missing reservation columns used by the poller must not count as valid DB context"
        );
    }

    #[test]
    fn poller_refreshes_snapshot_timestamp_without_data_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_snapshot_refresh.db");
        let db_url = format!("sqlite:///{}", db_path.display());

        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        create_empty_mail_schema(&conn);
        drop(conn);

        let config = Config::default();
        let state = TuiSharedState::new(&config);
        let poller =
            DbPoller::new(Arc::clone(&state), db_url).with_interval(Duration::from_millis(50));
        let mut handle = poller.start();
        state.mark_db_ready();

        thread::sleep(Duration::from_millis(120));
        let first = state.db_stats_snapshot().expect("first snapshot");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut second = first.clone();
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
            second = state.db_stats_snapshot().expect("second snapshot");
            if second.timestamp_micros > first.timestamp_micros {
                break;
            }
        }

        assert!(
            second.timestamp_micros > first.timestamp_micros,
            "expected timestamp_micros to advance even with unchanged counts"
        );

        handle.stop();
    }

    #[test]
    fn reservation_expiry_requires_time_refresh_when_expiry_due() {
        let mut snapshot = DbStatSnapshot {
            file_reservations: 1,
            reservation_snapshots: vec![ReservationSnapshot {
                id: 1,
                project_slug: "proj".to_string(),
                agent_name: "agent".to_string(),
                path_pattern: "src/**".to_string(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 100,
                released_ts: None,
            }],
            ..DbStatSnapshot::default()
        };

        assert!(
            !reservation_expiry_requires_time_refresh(&snapshot, 99),
            "should not force refresh before expiry"
        );
        assert!(
            reservation_expiry_requires_time_refresh(&snapshot, 100),
            "should force refresh once reservation reaches expiry"
        );

        snapshot.reservation_snapshots[0].released_ts = Some(90);
        assert!(
            !reservation_expiry_requires_time_refresh(&snapshot, 100),
            "released reservations should not force refresh"
        );
    }

    #[test]
    fn reservation_snapshot_gap_requires_refresh_uses_retry_cooldown() {
        let snapshot = DbStatSnapshot {
            file_reservations: 2,
            reservation_snapshots: Vec::new(),
            ..DbStatSnapshot::default()
        };
        assert!(
            reservation_snapshot_gap_requires_refresh(&snapshot, 1_000_000, 0),
            "first missing-row retry should refresh immediately"
        );
        assert!(
            !reservation_snapshot_gap_requires_refresh(&snapshot, 1_500_000, 1_000_000),
            "missing-row retry should not fire every poll cycle"
        );
        assert!(
            reservation_snapshot_gap_requires_refresh(
                &snapshot,
                1_000_000
                    + i64::try_from(RESERVATION_SNAPSHOT_GAP_REFRESH_INTERVAL.as_micros())
                        .unwrap_or(i64::MAX),
                1_000_000,
            ),
            "missing-row retry should resume after the cooldown"
        );
    }

    #[test]
    fn reservation_time_refresh_updates_only_reservation_fields() {
        let previous = DbStatSnapshot {
            projects: 2,
            agents: 3,
            messages: 5,
            file_reservations: 2,
            contact_links: 7,
            ack_pending: 11,
            agents_list: vec![AgentSummary {
                project: String::new(),
                name: "BlueLake".to_string(),
                program: "codex".to_string(),
                model: String::new(),
                last_active_ts: 10,
                health: None,
            }],
            projects_list: vec![
                ProjectSummary {
                    id: 1,
                    slug: "alpha".to_string(),
                    human_key: "/tmp/alpha".to_string(),
                    agent_count: 1,
                    message_count: 3,
                    reservation_count: 2,
                    created_at: 10,
                },
                ProjectSummary {
                    id: 2,
                    slug: "beta".to_string(),
                    human_key: "/tmp/beta".to_string(),
                    agent_count: 2,
                    message_count: 2,
                    reservation_count: 0,
                    created_at: 9,
                },
            ],
            contacts_list: vec![ContactSummary {
                from_agent: "BlueLake".to_string(),
                to_agent: "RedStone".to_string(),
                from_project_slug: "alpha".to_string(),
                to_project_slug: "beta".to_string(),
                status: "accepted".to_string(),
                reason: String::new(),
                updated_ts: 10,
                expires_ts: None,
            }],
            reservation_snapshots: vec![ReservationSnapshot {
                id: 1,
                project_slug: "alpha".to_string(),
                agent_name: "BlueLake".to_string(),
                path_pattern: "src/**".to_string(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 20,
                released_ts: None,
            }],
            timestamp_micros: 100,
        };
        let bundle = ReservationSnapshotBundle {
            active_count: 1,
            active_counts_by_project: HashMap::from([(2, 1)]),
            snapshots: vec![ReservationSnapshot {
                id: 2,
                project_slug: "beta".to_string(),
                agent_name: "RedStone".to_string(),
                path_pattern: "tests/**".to_string(),
                exclusive: false,
                granted_ts: 30,
                expires_ts: 40,
                released_ts: None,
            }],
        };

        let refreshed = apply_reservation_bundle_to_snapshot(&previous, bundle, 250);

        assert_eq!(refreshed.projects, previous.projects);
        assert_eq!(refreshed.agents, previous.agents);
        assert_eq!(refreshed.messages, previous.messages);
        assert_eq!(refreshed.contact_links, previous.contact_links);
        assert_eq!(refreshed.ack_pending, previous.ack_pending);
        assert_eq!(refreshed.agents_list, previous.agents_list);
        assert_eq!(refreshed.contacts_list, previous.contacts_list);
        assert_eq!(refreshed.file_reservations, 1);
        assert_eq!(refreshed.projects_list[0].reservation_count, 0);
        assert_eq!(refreshed.projects_list[1].reservation_count, 1);
        assert_eq!(refreshed.reservation_snapshots.len(), 1);
        assert_eq!(refreshed.reservation_snapshots[0].id, 2);
        assert_eq!(refreshed.timestamp_micros, 250);
    }

    #[test]
    fn reservation_time_refresh_keeps_previous_snapshot_on_query_failure() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        let state = PollerConnectionState {
            conn,
            sqlite_path: ":memory:".to_string(),
            primary_sqlite_path: ":memory:".to_string(),
            _snapshot_dir: None,
            last_data_version: None,
            last_reservation_snapshot_gap_refresh_micros: 0,
            last_full_snapshot_micros: 0,
            last_decision_refresh_micros: 0,
        };
        let previous = DbStatSnapshot {
            file_reservations: 2,
            projects_list: vec![ProjectSummary {
                id: 1,
                slug: "alpha".to_string(),
                human_key: "/tmp/alpha".to_string(),
                agent_count: 1,
                message_count: 0,
                reservation_count: 2,
                created_at: 10,
            }],
            reservation_snapshots: vec![ReservationSnapshot {
                id: 7,
                project_slug: "alpha".to_string(),
                agent_name: "BlueLake".to_string(),
                path_pattern: "src/**".to_string(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 20,
                released_ts: None,
            }],
            timestamp_micros: 100,
            ..DbStatSnapshot::default()
        };

        let refreshed = refresh_reservation_time_sensitive_snapshot(&state, &previous, 250);

        assert_eq!(refreshed.file_reservations, previous.file_reservations);
        assert_eq!(refreshed.projects_list, previous.projects_list);
        assert_eq!(
            refreshed.reservation_snapshots,
            previous.reservation_snapshots
        );
        assert_eq!(refreshed.timestamp_micros, 250);
    }

    #[test]
    fn apply_reservation_bundle_preserves_previous_snapshots_when_detail_rows_are_partial() {
        let previous = DbStatSnapshot {
            file_reservations: 2,
            projects_list: vec![ProjectSummary {
                id: 1,
                slug: "alpha".to_string(),
                human_key: "/tmp/alpha".to_string(),
                agent_count: 0,
                message_count: 0,
                reservation_count: 2,
                created_at: 10,
            }],
            reservation_snapshots: vec![
                ReservationSnapshot {
                    id: 7,
                    project_slug: "alpha".to_string(),
                    agent_name: "BlueLake".to_string(),
                    path_pattern: "src/**".to_string(),
                    exclusive: true,
                    granted_ts: 10,
                    expires_ts: 20,
                    released_ts: None,
                },
                ReservationSnapshot {
                    id: 8,
                    project_slug: "alpha".to_string(),
                    agent_name: "RedStone".to_string(),
                    path_pattern: "tests/**".to_string(),
                    exclusive: false,
                    granted_ts: 11,
                    expires_ts: 21,
                    released_ts: None,
                },
            ],
            timestamp_micros: 100,
            ..DbStatSnapshot::default()
        };
        let bundle = ReservationSnapshotBundle {
            active_count: 2,
            active_counts_by_project: HashMap::from([(1, 2)]),
            snapshots: vec![ReservationSnapshot {
                id: 7,
                project_slug: "alpha".to_string(),
                agent_name: "BlueLake".to_string(),
                path_pattern: "src/**".to_string(),
                exclusive: true,
                granted_ts: 10,
                expires_ts: 20,
                released_ts: None,
            }],
        };

        let refreshed = apply_reservation_bundle_to_snapshot(&previous, bundle, 250);

        assert_eq!(refreshed.file_reservations, 2);
        assert_eq!(refreshed.projects_list[0].reservation_count, 2);
        assert_eq!(
            refreshed.reservation_snapshots,
            previous.reservation_snapshots
        );
        assert_eq!(refreshed.timestamp_micros, 250);
    }

    #[test]
    fn warmup_failure_retry_due_honors_cooldown() {
        let base = Instant::now();
        assert!(!warmup_failure_retry_due(
            base,
            base + Duration::from_secs(4),
            Duration::from_secs(5),
        ));
        assert!(warmup_failure_retry_due(
            base,
            base + Duration::from_secs(5),
            Duration::from_secs(5),
        ));
    }

    #[test]
    fn batcher_fetch_counts_aggregates_metrics_in_single_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_batch_counts.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, ack_required INTEGER)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, released_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "CREATE TABLE agent_links (id INTEGER PRIMARY KEY, a_agent_id INTEGER, b_agent_id INTEGER, a_project_id INTEGER, b_project_id INTEGER, status TEXT, reason TEXT, updated_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create links");
        conn.execute_sync(
            "CREATE TABLE message_recipients (id INTEGER PRIMARY KEY, message_id INTEGER, ack_ts INTEGER)",
            &[],
        )
        .expect("create recipients");

        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES
             (1, 'proj-a', 'hk-a', 100), (2, 'proj-b', 'hk-b', 200)",
            &[],
        )
        .expect("insert projects");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, last_active_ts) VALUES
             (1, 1, 'BlueLake', 'codex', 100), (2, 1, 'RedFox', 'claude', 101), (3, 2, 'GoldPeak', 'codex', 102)",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, ack_required) VALUES
             (10, 1, 1, 1), (11, 1, 2, 0)",
            &[],
        )
        .expect("insert messages");
        conn.execute_sync(
            "INSERT INTO file_reservations (id, project_id, released_ts, expires_ts) VALUES
             (20, 1, NULL, 4102444800000000), (21, 1, 12345, 4102444800000000)",
            &[],
        )
        .expect("insert reservations");
        conn.execute_sync(
            "INSERT INTO agent_links (id, a_agent_id, b_agent_id, a_project_id, b_project_id, status, reason, updated_ts, expires_ts) VALUES
             (30, 1, 2, 1, 1, 'accepted', '', 0, NULL),
             (31, 2, 3, 1, 2, 'accepted', '', 0, NULL)",
            &[],
        )
        .expect("insert links");
        conn.execute_sync(
            "INSERT INTO message_recipients (id, message_id, ack_ts) VALUES
             (40, 10, NULL), (41, 10, 99999), (42, 11, NULL)",
            &[],
        )
        .expect("insert recipients");

        let counts = DbStatQueryBatcher::new(&conn).fetch_counts();
        assert_eq!(
            counts,
            DbSnapshotCounts {
                projects: 2,
                agents: 3,
                messages: 2,
                file_reservations: 1,
                contact_links: 2,
                ack_pending: 1,
            }
        );
    }

    #[test]
    fn db_stat_query_batcher_reuses_previous_snapshot_when_busy_lock_blocks_queries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("poller_busy_snapshot.db");
        let db_path_str = db_path.to_string_lossy().to_string();
        let conn = DbConn::open_file(&db_path_str).expect("open");
        create_empty_mail_schema(&conn);
        conn.execute_sync("ALTER TABLE messages ADD COLUMN ack_required INTEGER", &[])
            .expect("add ack_required");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'proj-a', 'hk-a', 100)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, last_active_ts) VALUES (1, 1, 'BlueLake', 'codex', 100)",
            &[],
        )
        .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, ack_required) VALUES (10, 1, 1)",
            &[],
        )
        .expect("insert message");
        conn.execute_sync(
            "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts, released_ts) VALUES (20, 1, 1, 'src/**', 1, 10, 4102444800000000, NULL)",
            &[],
        )
        .expect("insert reservation");
        conn.execute_sync(
            "INSERT INTO agent_links (id, a_agent_id, b_agent_id, a_project_id, b_project_id, status, reason, updated_ts, expires_ts) VALUES (30, 1, 1, 1, 1, 'accepted', '', 0, NULL)",
            &[],
        )
        .expect("insert link");
        conn.execute_sync(
            "INSERT INTO message_recipients (id, message_id, ack_ts) VALUES (40, 10, NULL)",
            &[],
        )
        .expect("insert recipient");

        let previous = DbStatQueryBatcher::new_with_paths(&conn, &db_path_str, &db_path_str)
            .fetch_snapshot(None);

        let lock_conn = DbConn::open_file(&db_path_str).expect("open lock conn");
        lock_conn
            .execute_sync("BEGIN EXCLUSIVE", &[])
            .expect("acquire exclusive lock");

        let read_conn = DbConn::open_file(&db_path_str).expect("open read conn");
        read_conn
            .execute_sync("PRAGMA busy_timeout = 1", &[])
            .expect("set busy timeout");

        let snapshot = DbStatQueryBatcher::new_with_paths(&read_conn, &db_path_str, &db_path_str)
            .fetch_snapshot(Some(&previous));

        lock_conn
            .execute_sync("ROLLBACK", &[])
            .expect("release lock");

        assert_eq!(snapshot.projects, previous.projects);
        assert_eq!(snapshot.agents, previous.agents);
        assert_eq!(snapshot.messages, previous.messages);
        assert_eq!(snapshot.file_reservations, previous.file_reservations);
        assert_eq!(snapshot.contact_links, previous.contact_links);
        assert_eq!(snapshot.ack_pending, previous.ack_pending);
        assert_eq!(snapshot.agents_list.len(), previous.agents_list.len());
        assert_eq!(snapshot.projects_list.len(), previous.projects_list.len());
        assert_eq!(snapshot.contacts_list.len(), previous.contacts_list.len());
        assert_eq!(
            snapshot.reservation_snapshots.len(),
            previous.reservation_snapshots.len()
        );
        assert_eq!(
            snapshot.projects_list[0].reservation_count,
            previous.projects_list[0].reservation_count
        );
        assert_eq!(
            snapshot.reservation_snapshots[0].path_pattern,
            previous.reservation_snapshots[0].path_pattern
        );
    }

    #[test]
    fn fetch_snapshot_preserves_previous_project_rollups_when_group_count_queries_fail() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'proj-a', 'hk-a', 100)",
            &[],
        )
        .expect("insert project");

        let previous = DbStatSnapshot {
            projects: 1,
            agents: 2,
            messages: 3,
            projects_list: vec![ProjectSummary {
                id: 1,
                slug: "proj-a".to_string(),
                human_key: "hk-a".to_string(),
                agent_count: 2,
                message_count: 3,
                reservation_count: 0,
                created_at: 100,
            }],
            timestamp_micros: 50,
            ..DbStatSnapshot::default()
        };

        let snapshot = DbStatQueryBatcher::new(&conn).fetch_snapshot(Some(&previous));

        assert_eq!(snapshot.projects, 1);
        assert_eq!(snapshot.agents, previous.agents);
        assert_eq!(snapshot.messages, previous.messages);
        assert_eq!(snapshot.projects_list.len(), 1);
        assert_eq!(snapshot.projects_list[0].slug, "proj-a");
        assert_eq!(snapshot.projects_list[0].agent_count, 2);
        assert_eq!(snapshot.projects_list[0].message_count, 3);
    }

    #[test]
    fn fetch_snapshot_preserves_previous_agents_list_when_current_rows_are_partially_truncated() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT,
                program TEXT,
                last_active_ts INTEGER
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "INSERT INTO agents (id, name, program, last_active_ts) VALUES
                (1, 'BlueLake', 'codex', 100),
                (2, 'RedStone', NULL, 90)",
            &[],
        )
        .expect("insert agents");

        let previous = DbStatSnapshot {
            agents: 2,
            agents_list: vec![
                AgentSummary {
                    project: String::new(),
                    name: "BlueLake".to_string(),
                    program: "codex".to_string(),
                    model: String::new(),
                    last_active_ts: 100,
                    health: None,
                },
                AgentSummary {
                    project: String::new(),
                    name: "RedStone".to_string(),
                    program: "claude".to_string(),
                    model: String::new(),
                    last_active_ts: 90,
                    health: None,
                },
            ],
            timestamp_micros: 50,
            ..DbStatSnapshot::default()
        };

        let snapshot = DbStatQueryBatcher::new(&conn).fetch_snapshot(Some(&previous));

        assert_eq!(snapshot.agents, 2);
        assert_eq!(snapshot.agents_list, previous.agents_list);
    }

    #[test]
    fn fetch_snapshot_preserves_previous_contacts_when_join_backfill_drops_uncapped_rows() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync("CREATE TABLE messages (id INTEGER PRIMARY KEY)", &[])
            .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE agent_links (
                id INTEGER PRIMARY KEY,
                a_agent_id INTEGER NOT NULL,
                b_agent_id INTEGER NOT NULL,
                a_project_id INTEGER NOT NULL,
                b_project_id INTEGER NOT NULL,
                status TEXT,
                reason TEXT,
                updated_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create agent_links");
        conn.execute_sync(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha'), (2, 'beta')",
            &[],
        )
        .expect("insert projects");
        conn.execute_sync(
            "INSERT INTO agents (id, name) VALUES
                (1, 'BlueLake'),
                (2, 'RedStone'),
                (3, 'GreenField')",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO agent_links
                (id, a_agent_id, b_agent_id, a_project_id, b_project_id, status, reason, updated_ts, expires_ts)
             VALUES
                (1, 1, 2, 1, 2, 'accepted', 'ok', 100, NULL),
                (2, 1, 3, 1, 99, 'pending', 'missing project join', 90, NULL)",
            &[],
        )
        .expect("insert contact links");

        let previous = DbStatSnapshot {
            contact_links: 2,
            contacts_list: vec![
                ContactSummary {
                    from_agent: "BlueLake".to_string(),
                    to_agent: "RedStone".to_string(),
                    from_project_slug: "alpha".to_string(),
                    to_project_slug: "beta".to_string(),
                    status: "accepted".to_string(),
                    reason: "ok".to_string(),
                    updated_ts: 100,
                    expires_ts: None,
                },
                ContactSummary {
                    from_agent: "BlueLake".to_string(),
                    to_agent: "GreenField".to_string(),
                    from_project_slug: "alpha".to_string(),
                    to_project_slug: "gamma".to_string(),
                    status: "pending".to_string(),
                    reason: "missing project join".to_string(),
                    updated_ts: 90,
                    expires_ts: None,
                },
            ],
            timestamp_micros: 50,
            ..DbStatSnapshot::default()
        };

        let snapshot = DbStatQueryBatcher::new(&conn).fetch_snapshot(Some(&previous));

        assert_eq!(snapshot.contact_links, 2);
        assert_eq!(snapshot.contacts_list, previous.contacts_list);
    }

    #[test]
    fn restore_missing_agent_fields_keeps_project_specific_identity() {
        let previous = vec![
            AgentSummary {
                project: "alpha".to_string(),
                name: "BlueLake".to_string(),
                program: "claude-code".to_string(),
                model: String::new(),
                last_active_ts: 10,
                health: None,
            },
            AgentSummary {
                project: "beta".to_string(),
                name: "BlueLake".to_string(),
                program: "codex".to_string(),
                model: String::new(),
                last_active_ts: 20,
                health: None,
            },
        ];
        let mut current = vec![AgentSummary {
            project: "beta".to_string(),
            name: "BlueLake".to_string(),
            program: String::new(),
            model: String::new(),
            last_active_ts: 0,
            health: None,
        }];

        restore_missing_agent_fields_from_previous(&mut current, &previous, None);

        assert_eq!(current[0].program, "codex");
        assert_eq!(current[0].last_active_ts, 20);
    }

    #[test]
    fn restore_missing_contact_project_slugs_leaves_ambiguous_pairs_unpatched() {
        let previous = vec![
            ContactSummary {
                from_agent: "BlueLake".to_string(),
                to_agent: "RedStone".to_string(),
                from_project_slug: "alpha".to_string(),
                to_project_slug: "shared".to_string(),
                status: "accepted".to_string(),
                reason: "ok".to_string(),
                updated_ts: 100,
                expires_ts: None,
            },
            ContactSummary {
                from_agent: "BlueLake".to_string(),
                to_agent: "RedStone".to_string(),
                from_project_slug: "beta".to_string(),
                to_project_slug: "shared".to_string(),
                status: "accepted".to_string(),
                reason: "ok".to_string(),
                updated_ts: 100,
                expires_ts: None,
            },
        ];
        let mut current = vec![ContactSummary {
            from_agent: "BlueLake".to_string(),
            to_agent: "RedStone".to_string(),
            from_project_slug: "[unknown-project-11]".to_string(),
            to_project_slug: "shared".to_string(),
            status: "accepted".to_string(),
            reason: "ok".to_string(),
            updated_ts: 100,
            expires_ts: None,
        }];

        restore_missing_contact_project_slugs_from_previous(&mut current, &previous, None);

        assert_eq!(current[0].from_project_slug, "[unknown-project-11]");
        assert_eq!(current[0].to_project_slug, "shared");
    }

    // ── fetch_db_stats with nonexistent DB ───────────────────────────

    #[test]
    fn fetch_stats_returns_none_on_bad_url() {
        // Use 4 slashes for absolute path; /dev/null is a file so subdir creation fails.
        assert!(fetch_db_stats("sqlite:////dev/null/impossible.db").is_none());
    }

    #[test]
    fn fetch_stats_returns_none_on_empty_url() {
        assert!(fetch_db_stats("").is_none());
    }

    // ── open_sync_connection ─────────────────────────────────────────

    #[test]
    fn open_sync_connection_returns_none_on_bad_path() {
        // Use 4 slashes for absolute path; /dev/null is a file so subdir creation fails.
        assert!(open_sync_connection("sqlite:////dev/null/impossible.db").is_none());
    }

    #[test]
    fn open_sync_connection_succeeds_with_valid_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let url = format!("sqlite:///{}", db_path.display());
        assert!(open_sync_connection(&url).is_some());
    }

    #[test]
    fn open_sync_connection_uses_best_effort_busy_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("busy_timeout.db");
        let url = format!("sqlite:///{}", db_path.display());
        let conn = open_sync_connection(&url).expect("open");

        let configured = conn
            .query_sync("PRAGMA busy_timeout", &[])
            .expect("pragma query")
            .into_iter()
            .next()
            .and_then(|row| {
                row.get_named::<i64>("timeout")
                    .ok()
                    .or_else(|| row.get_as(0).ok())
            })
            .unwrap_or_default();
        assert_eq!(
            configured,
            i64::from(crate::BEST_EFFORT_SYNC_DB_BUSY_TIMEOUT_MS)
        );
    }

    #[test]
    fn open_sync_connection_returns_none_for_memory_url() {
        assert!(open_sync_connection("sqlite:///:memory:").is_none());
        assert!(open_sync_connection("sqlite:///:memory:?cache=shared").is_none());
    }

    #[test]
    fn catch_optional_panic_returns_value_when_no_panic() {
        let result = catch_optional_panic(|| Some(7_u64));
        assert_eq!(result.expect("no panic expected"), Some(7));
    }

    #[test]
    fn catch_optional_panic_converts_panic_to_error() {
        let result = catch_optional_panic::<u64, _>(|| panic!("boom"));
        assert!(result.is_err(), "panic should be captured");
    }

    #[test]
    fn reservation_snapshots_keep_rows_when_agent_or_project_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_orphans.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 111, 222, 'src/**', 1, 1000000, 4102444800000000, NULL)",
            &[],
        )
        .expect("insert orphan reservation");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].project_slug, "[unknown-project]");
        assert_eq!(rows[0].agent_name, "[unknown-agent]");
        assert_eq!(rows[0].path_pattern, "src/**");
    }

    #[test]
    fn reservation_snapshots_accept_legacy_text_timestamps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_legacy_timestamps.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts TEXT,
                expires_ts TEXT,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (2, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 2, 'src/**', 1, '2099-12-31 10:00:00.123456', '2099-12-31 11:00:00.123456', NULL),
                (2, 1, 2, 'tests/**', 0, '2099-12-31 10:10:00.000000', '2099-12-31 11:10:00.000000', ''),
                (3, 1, 2, 'docs/**', 0, '2099-12-31 10:20:00.000000', '2099-12-31 11:20:00.000000', '2099-12-31 10:30:00.000000')",
            &[],
        )
        .expect("insert reservations");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path_pattern, "src/**");
        assert_eq!(rows[1].path_pattern, "tests/**");
        assert!(rows[0].granted_ts > 0);
        assert!(rows[0].expires_ts > rows[0].granted_ts);
        assert!(rows.iter().all(|row| row.released_ts.is_none()));
    }

    #[test]
    fn reservation_snapshots_keep_invalid_text_timestamp_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_invalid_timestamps.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts TEXT,
                expires_ts TEXT,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES (1, 1, 1, 'broken/**', 1, 'not-a-date', '4102444800000000', NULL)",
            &[],
        )
        .expect("insert reservation");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path_pattern, "broken/**");
        assert_eq!(rows[0].granted_ts, 0);
        assert_eq!(rows[0].expires_ts, FAR_FUTURE_MICROS);
    }

    #[test]
    fn reservation_snapshots_treat_zero_released_ts_as_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_zero_released.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, 1000, 4102444800000000, 0),
                (2, 1, 1, 'tests/**', 1, 1000, 4102444800000000, NULL),
                (3, 1, 1, 'docs/**', 1, 1000, 4102444800000000, 123456)",
            &[],
        )
        .expect("insert reservations");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.path_pattern == "src/**"));
        assert!(rows.iter().any(|row| row.path_pattern == "tests/**"));
    }

    #[test]
    fn reservation_snapshots_accept_numeric_text_micros() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_numeric_text.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts TEXT,
                expires_ts TEXT,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, '1771210958613964', '4102444800000000', '0'),
                (2, 1, 1, 'docs/**', 1, '1771210958613999', '4102444800000000', '1771211000000000')",
            &[],
        )
        .expect("insert reservations");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path_pattern, "src/**");
        assert_eq!(rows[0].granted_ts, 1_771_210_958_613_964);
        assert_eq!(rows[0].expires_ts, FAR_FUTURE_MICROS);
    }

    #[test]
    fn reservation_snapshots_treat_numeric_text_zero_variants_as_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_numeric_zero_variants.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, 1000, 4102444800000000, '0.0'),
                (2, 1, 1, 'tests/**', 0, 1000, 4102444800000000, '-1'),
                (3, 1, 1, 'docs/**', 1, 1000, 4102444800000000, '1771211000000000')",
            &[],
        )
        .expect("insert reservations");

        let rows = fetch_reservation_snapshots(&conn);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.path_pattern == "src/**"));
        assert!(rows.iter().any(|row| row.path_pattern == "tests/**"));
    }

    #[test]
    fn fetch_counts_treats_legacy_active_released_ts_sentinels_as_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_counts_legacy_released_ts.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync("CREATE TABLE projects (id INTEGER PRIMARY KEY)", &[])
            .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync("CREATE TABLE messages (id INTEGER PRIMARY KEY)", &[])
            .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE message_recipients (message_id INTEGER, ack_ts INTEGER)",
            &[],
        )
        .expect("create recipients");
        conn.execute_sync("CREATE TABLE agent_links (id INTEGER PRIMARY KEY)", &[])
            .expect("create links");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, 1000, 4102444800000000, NULL),
                (2, 1, 1, 'tests/**', 1, 1000, 4102444800000000, '0'),
                (3, 1, 1, 'docs/**', 1, 1000, 4102444800000000, 'null'),
                (4, 1, 1, 'tmp/**', 1, 1000, 4102444800000000, '0.0'),
                (5, 1, 1, 'build/**', 1, 1000, 4102444800000000, '1771211000000000')",
            &[],
        )
        .expect("insert reservations");

        let counts = DbStatQueryBatcher::new(&conn).fetch_counts();
        assert_eq!(counts.file_reservations, 4);
    }

    #[test]
    fn reservation_snapshot_bundle_supports_release_ledger_without_legacy_released_ts_column() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_release_ledger_only.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "CREATE TABLE file_reservation_releases (
                reservation_id INTEGER PRIMARY KEY,
                released_ts INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create release ledger");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, 1000, 4102444800000000),
                (2, 1, 1, 'docs/**', 1, 1000, 4102444800000000)",
            &[],
        )
        .expect("insert reservations");
        conn.execute_sync(
            "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (2, 2000)",
            &[],
        )
        .expect("insert release");

        assert_eq!(
            detect_reservation_scan_mode(&conn),
            ReservationScanMode::FullLegacy
        );

        let bundle = fetch_reservation_snapshot_bundle(&conn, now_micros(), None, None);
        assert_eq!(bundle.active_count, 1);
        assert_eq!(bundle.snapshots.len(), 1);
        assert_eq!(bundle.snapshots[0].path_pattern, "src/**");
    }

    #[test]
    fn reservation_snapshot_bundle_fast_path_supports_legacy_schema_without_release_ledger() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservation_no_release_ledger.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                exclusive INTEGER,
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'proj')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations
                (id, project_id, agent_id, path_pattern, exclusive, created_ts, expires_ts, released_ts)
             VALUES
                (1, 1, 1, 'src/**', 1, 1000, 4102444800000000, NULL),
                (2, 1, 1, 'docs/**', 1, 1000, 4102444800000000, 2000)",
            &[],
        )
        .expect("insert reservations");

        assert_eq!(
            detect_reservation_scan_mode(&conn),
            ReservationScanMode::ActiveFast
        );

        let bundle = fetch_reservation_snapshot_bundle(&conn, now_micros(), None, None);
        assert_eq!(bundle.active_count, 1);
        assert_eq!(bundle.snapshots.len(), 1);
        assert_eq!(bundle.snapshots[0].path_pattern, "src/**");
    }

    // ── Additional coverage tests ────────────────────────────────────

    #[test]
    fn db_snapshot_counts_default() {
        let counts = DbSnapshotCounts::default();
        assert_eq!(counts.projects, 0);
        assert_eq!(counts.agents, 0);
        assert_eq!(counts.messages, 0);
        assert_eq!(counts.file_reservations, 0);
        assert_eq!(counts.contact_links, 0);
        assert_eq!(counts.ack_pending, 0);
    }

    #[test]
    fn snapshot_delta_identical_nondefault_no_change() {
        let snap = DbStatSnapshot {
            projects: 5,
            agents: 3,
            messages: 100,
            file_reservations: 10,
            contact_links: 2,
            ack_pending: 1,
            agents_list: vec![AgentSummary {
                project: String::new(),
                name: "GoldFox".into(),
                program: "claude-code".into(),
                model: String::new(),
                last_active_ts: 1000,
                health: None,
            }],
            ..Default::default()
        };
        let d = snapshot_delta(&snap, &snap);
        assert!(!d.any_changed());
        assert_eq!(d.changed_count(), 0);
    }

    #[test]
    fn snapshot_delta_projects_list_change() {
        let a = DbStatSnapshot::default();
        let b = DbStatSnapshot {
            projects_list: vec![ProjectSummary {
                id: 1,
                slug: "test".into(),
                human_key: "hk".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let d = snapshot_delta(&a, &b);
        assert!(d.projects_list_changed);
        assert!(!d.projects_changed); // count didn't change
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn snapshot_delta_contacts_list_change() {
        let a = DbStatSnapshot::default();
        let b = DbStatSnapshot {
            contacts_list: vec![ContactSummary {
                from_agent: "A".into(),
                to_agent: "B".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let d = snapshot_delta(&a, &b);
        assert!(d.contacts_list_changed);
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn snapshot_delta_ack_only() {
        let a = DbStatSnapshot {
            ack_pending: 0,
            ..Default::default()
        };
        let b = DbStatSnapshot {
            ack_pending: 5,
            ..Default::default()
        };
        let d = snapshot_delta(&a, &b);
        assert!(d.ack_changed);
        assert!(!d.messages_changed);
        assert_eq!(d.changed_count(), 1);
    }

    #[test]
    fn active_reservation_predicate_is_nonempty() {
        assert_ne!(ACTIVE_RESERVATION_PREDICATE, "");
        assert!(ACTIVE_RESERVATION_PREDICATE.contains("released_ts IS NULL"));
    }

    #[test]
    fn reservation_scan_sql_never_reintroduces_release_ledger_anti_join() {
        // GH#274/GH#180: the ledger anti-join degrades to O(N·M) under
        // sqlmodel-frankensqlite; the ledger subtraction lives in Rust now.
        for has_legacy in [true, false] {
            for sql in [
                reservation_legacy_scan_sql(has_legacy),
                reservation_legacy_scan_minimal_sql(has_legacy),
                reservation_active_fast_snapshots_sql(has_legacy),
                reservation_active_fast_snapshots_minimal_sql(has_legacy),
                reservation_active_fast_counts_sql(has_legacy),
            ] {
                assert!(
                    !sql.contains("file_reservation_releases"),
                    "ledger anti-join reintroduced in: {sql}"
                );
            }
        }
    }

    #[test]
    fn max_constants_are_positive() {
        const {
            assert!(MAX_AGENTS > 0);
            assert!(MAX_PROJECTS > 0);
            assert!(MAX_CONTACTS > 0);
            assert!(MAX_RESERVATIONS > 0);
        }
    }

    #[test]
    fn batcher_fetch_counts_fallback_on_empty_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_fallback_counts.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync("CREATE TABLE projects (id INTEGER PRIMARY KEY)", &[])
            .expect("create");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create");
        conn.execute_sync("CREATE TABLE messages (id INTEGER PRIMARY KEY)", &[])
            .expect("create");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, released_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create");
        conn.execute_sync("CREATE TABLE agent_links (id INTEGER PRIMARY KEY)", &[])
            .expect("create");
        conn.execute_sync(
            "CREATE TABLE message_recipients (id INTEGER PRIMARY KEY, message_id INTEGER, ack_ts INTEGER)",
            &[],
        )
        .expect("create");

        let counts = DbStatQueryBatcher::new(&conn).fetch_counts();
        assert_eq!(counts, DbSnapshotCounts::default());
    }

    #[test]
    fn unavailable_roster_reuses_previous_membership_and_empty_roster_clears_it() {
        let conn = DbConn::open_memory().expect("open database");
        let previous = DbStatSnapshot {
            agents: 1,
            agents_list: vec![AgentSummary {
                project: "quiet".to_string(),
                name: "BlueLake".to_string(),
                program: "test".to_string(),
                model: String::new(),
                last_active_ts: 1,
                health: None,
            }],
            ..DbStatSnapshot::default()
        };
        let batcher = DbStatQueryBatcher::new(&conn);
        assert!(fetch_agents_list(&conn, None).is_none());
        let unavailable = batcher.fetch_snapshot(Some(&previous));
        assert_eq!(unavailable.agents_list, previous.agents_list);

        create_empty_mail_schema(&conn);
        assert_eq!(fetch_agents_list(&conn, None), Some(Vec::new()));
        let empty = batcher.fetch_snapshot(Some(&unavailable));
        assert_eq!(empty.agents, 0);
        assert_eq!(empty.agents_list, Vec::<AgentSummary>::new());
    }

    #[test]
    fn fetch_projects_list_returns_empty_for_no_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_no_table.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        let projects = fetch_projects_list(&conn);
        assert_eq!(projects, [] as [ProjectSummary; 0]);
    }

    #[test]
    fn refill_missing_detail_lists_from_sqlite_repairs_empty_agents_and_projects_lists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_refill_missing_detail_lists.db");
        let db_path_str = db_path.to_string_lossy().into_owned();
        let conn = DbConn::open_file(&db_path_str).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT NOT NULL,
                human_key TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL,
                name TEXT NOT NULL,
                program TEXT NOT NULL,
                last_active_ts INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at)
             VALUES (1, 'proj-a', '/tmp/proj-a', 1000)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, last_active_ts)
             VALUES (1, 1, 'BlueLake', 'codex-cli', 2000)",
            &[],
        )
        .expect("insert agent");
        conn.execute_sync("INSERT INTO messages (id, project_id) VALUES (1, 1)", &[])
            .expect("insert message");

        let mut snapshot = DbStatSnapshot {
            projects: 1,
            agents: 1,
            messages: 1,
            ..DbStatSnapshot::default()
        };
        refill_missing_detail_lists_from_sqlite(
            &mut snapshot,
            Some(&db_path_str),
            Some(&db_path_str),
            true,
            &HashMap::new(),
        );

        assert_eq!(snapshot.agents_list.len(), 1);
        assert_eq!(snapshot.agents_list[0].name, "BlueLake");
        assert_eq!(snapshot.projects_list.len(), 1);
        assert_eq!(snapshot.projects_list[0].slug, "proj-a");
        assert_eq!(snapshot.projects_list[0].agent_count, 1);
        assert_eq!(snapshot.projects_list[0].message_count, 1);
    }

    #[test]
    fn fetch_contacts_list_returns_empty_for_no_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_contacts_no_table.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        let contacts = fetch_contacts_list(&conn);
        assert_eq!(contacts, [] as [ContactSummary; 0]);
    }

    #[test]
    fn fetch_contacts_list_keeps_rows_with_missing_joined_agent_or_project() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE agent_links (
                id INTEGER PRIMARY KEY,
                a_agent_id INTEGER NOT NULL,
                b_agent_id INTEGER NOT NULL,
                a_project_id INTEGER NOT NULL,
                b_project_id INTEGER NOT NULL,
                status TEXT,
                reason TEXT,
                updated_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create agent_links");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'alpha')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO agent_links
                (id, a_agent_id, b_agent_id, a_project_id, b_project_id, status, reason, updated_ts, expires_ts)
             VALUES
                (1, 1, 99, 1, 77, 'pending', 'missing joins', 100, NULL)",
            &[],
        )
        .expect("insert contact link");

        let contacts = fetch_contacts_list(&conn);
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0],
            ContactSummary {
                from_agent: "BlueLake".to_string(),
                to_agent: "[unknown-agent-99]".to_string(),
                from_project_slug: "alpha".to_string(),
                to_project_slug: "[unknown-project-77]".to_string(),
                status: "pending".to_string(),
                reason: "missing joins".to_string(),
                updated_ts: 100,
                expires_ts: None,
            }
        );
    }

    #[test]
    fn fetch_contacts_list_keeps_rows_with_missing_status_text() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE agent_links (
                id INTEGER PRIMARY KEY,
                a_agent_id INTEGER NOT NULL,
                b_agent_id INTEGER NOT NULL,
                a_project_id INTEGER NOT NULL,
                b_project_id INTEGER NOT NULL,
                status TEXT,
                reason TEXT,
                updated_ts INTEGER,
                expires_ts INTEGER
            )",
            &[],
        )
        .expect("create agent_links");
        conn.execute_sync(
            "INSERT INTO projects (id, slug) VALUES (1, 'alpha'), (2, 'beta')",
            &[],
        )
        .expect("insert projects");
        conn.execute_sync(
            "INSERT INTO agents (id, name) VALUES (1, 'BlueLake'), (2, 'RedStone')",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO agent_links
                (id, a_agent_id, b_agent_id, a_project_id, b_project_id, status, reason, updated_ts, expires_ts)
             VALUES
                (1, 1, 2, 1, 2, NULL, 'status missing', 100, NULL)",
            &[],
        )
        .expect("insert contact link");

        let contacts = fetch_contacts_list(&conn);
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].status, "[unknown-status]");
        assert_eq!(contacts[0].reason, "status missing");
    }

    #[test]
    fn fetch_reservation_snapshots_returns_empty_for_no_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_reservations_no_table.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");
        let reservations = fetch_reservation_snapshots(&conn);
        assert_eq!(reservations, [] as [ReservationSnapshot; 0]);
    }

    #[test]
    fn reservation_snapshot_bundle_fast_falls_back_to_minimal_rows_when_joins_fail() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                \"exclusive\" INTEGER,
                reason TEXT NOT NULL DEFAULT '',
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "INSERT INTO file_reservations (
                id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts, released_ts
            ) VALUES (1, 99, 77, 'src/**', 1, 10, 1000000, NULL)",
            &[],
        )
        .expect("insert reservation");

        let bundle = fetch_reservation_snapshot_bundle(&conn, 100, None, None);
        assert_eq!(bundle.active_count, 1);
        assert_eq!(bundle.active_counts_by_project.get(&99), Some(&1));
        assert_eq!(bundle.snapshots.len(), 1);
        assert_eq!(bundle.snapshots[0].project_slug, "[unknown-project]");
        assert_eq!(bundle.snapshots[0].agent_name, "[unknown-agent]");
        assert_eq!(bundle.snapshots[0].path_pattern, "src/**");
    }

    #[test]
    fn reservation_snapshot_bundle_fast_keeps_rows_with_missing_path_pattern() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                \"exclusive\" INTEGER,
                reason TEXT NOT NULL DEFAULT '',
                created_ts INTEGER,
                expires_ts INTEGER,
                released_ts INTEGER
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'alpha')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations (
                id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts, released_ts
            ) VALUES (1, 1, 1, NULL, 1, 10, 1000000, NULL)",
            &[],
        )
        .expect("insert reservation");

        let bundle = fetch_reservation_snapshot_bundle(&conn, 100, None, None);
        assert_eq!(bundle.active_count, 1);
        assert_eq!(bundle.snapshots.len(), 1);
        assert_eq!(bundle.snapshots[0].path_pattern, "[missing-path-pattern-1]");
    }

    #[test]
    fn reservation_snapshot_bundle_legacy_keeps_rows_with_missing_path_pattern() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE file_reservations (
                id INTEGER PRIMARY KEY,
                project_id INTEGER,
                agent_id INTEGER,
                path_pattern TEXT,
                \"exclusive\" INTEGER,
                created_ts INTEGER,
                expires_ts TEXT,
                released_ts TEXT
            )",
            &[],
        )
        .expect("create reservations");
        conn.execute_sync(
            "CREATE TABLE projects (
                id INTEGER PRIMARY KEY,
                slug TEXT
            )",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync("INSERT INTO projects (id, slug) VALUES (1, 'alpha')", &[])
            .expect("insert project");
        conn.execute_sync("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')", &[])
            .expect("insert agent");
        conn.execute_sync(
            "INSERT INTO file_reservations (
                id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts, released_ts
            ) VALUES (1, 1, 1, NULL, 1, 10, '1000000', NULL)",
            &[],
        )
        .expect("insert reservation");

        let bundle = fetch_reservation_snapshot_bundle(&conn, 100, None, None);
        assert_eq!(bundle.active_count, 1);
        assert_eq!(bundle.snapshots.len(), 1);
        assert_eq!(bundle.snapshots[0].path_pattern, "[missing-path-pattern-1]");
    }

    #[test]
    fn legacy_roster_without_activity_column_uses_identity_order() {
        let conn = DbConn::open_memory().expect("open database");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT)",
            &[],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO agents (id, name) VALUES (1, 'BlueLake'), (2, 'GreenStone')",
            &[],
        )
        .unwrap();

        let agents = fetch_agents_list(&conn, None).expect("read legacy roster");
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "GreenStone");
        assert_eq!(agents[1].name, "BlueLake");
    }

    #[test]
    fn fetch_agents_list_ordered_by_last_active_desc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_agents_order.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create");
        conn.execute_sync(
            "INSERT INTO agents (name, program, last_active_ts) VALUES
             ('OldAgent', 'codex', 100),
             ('NewAgent', 'claude', 300),
             ('MidAgent', 'gemini', 200)",
            &[],
        )
        .expect("insert");

        let agents = fetch_agents_list(&conn, None).expect("read roster");
        assert_eq!(agents.len(), 3);
        assert_eq!(agents[0].name, "NewAgent");
        assert_eq!(agents[1].name, "MidAgent");
        assert_eq!(agents[2].name, "OldAgent");
    }

    #[test]
    fn fetch_agents_list_excludes_retired_and_deregistered_identities() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_agents_lifecycle_filter.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY,
                name TEXT,
                program TEXT,
                last_active_ts INTEGER,
                retired_at INTEGER
            )",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE agent_deregistrations (
                agent_id INTEGER PRIMARY KEY,
                deregistered_at INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create lifecycle ledger");
        conn.execute_sync(
            "INSERT INTO agents (id, name, program, last_active_ts, retired_at) VALUES
             (1, 'ActiveAgent', 'codex', 100, NULL),
             (2, 'RetiredAgent', 'codex', 300, 200),
             (3, 'GoneAgent', 'codex', 400, NULL)",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (3, 250)",
            &[],
        )
        .expect("insert deregistration");

        let agents = fetch_agents_list(&conn, None).expect("read roster");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].name, "ActiveAgent");
    }

    #[test]
    fn fetch_agents_list_uses_id_tiebreak_for_stable_ordering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_agents_order_tie.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create");
        conn.execute_sync(
            "INSERT INTO agents (id, name, program, last_active_ts) VALUES
             (41, 'Alpha', 'codex', 500),
             (42, 'Beta', 'claude', 500)",
            &[],
        )
        .expect("insert");

        let agents = fetch_agents_list(&conn, None).expect("read roster");
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "Beta");
        assert_eq!(agents[1].name, "Alpha");
    }

    #[test]
    fn fetch_agents_list_orders_mixed_text_and_integer_timestamps_by_actual_recency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_agents_order_mixed_types.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, program TEXT, last_active_ts)",
            &[],
        )
        .expect("create");
        conn.execute_sync(
            "INSERT INTO agents (id, name, program, last_active_ts) VALUES
             (1, 'LegacyAgent', 'python', '2026-02-24 15:31:02'),
             (2, 'FreshAgent', 'rust', 1800000000000000)",
            &[],
        )
        .expect("insert");

        let agents = fetch_agents_list(&conn, None).expect("read roster");
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "FreshAgent");
        assert_eq!(agents[1].name, "LegacyAgent");
        assert!(agents[1].last_active_ts > 0);
    }

    #[test]
    fn fetch_agents_list_keeps_rows_with_missing_name_or_program() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_agents_missing_text_fields.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create");
        conn.execute_sync(
            "INSERT INTO agents (id, name, program, last_active_ts) VALUES
             (7, NULL, NULL, 200),
             (8, 'NamedAgent', 'codex', 100)",
            &[],
        )
        .expect("insert");

        let agents = fetch_agents_list(&conn, None).expect("read roster");
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "[unknown-agent-7]");
        assert_eq!(agents[0].program, "");
        assert_eq!(agents[1].name, "NamedAgent");
    }

    #[test]
    fn fetch_projects_list_includes_aggregate_counts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_aggregates.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, released_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create reservations");

        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'proj', 'hk', 100)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, last_active_ts) VALUES (1, 'A', 'x', 0), (1, 'B', 'y', 0)",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO messages (project_id) VALUES (1), (1), (1)",
            &[],
        )
        .expect("insert messages");
        conn.execute_sync(
            "INSERT INTO file_reservations (project_id, released_ts, expires_ts) VALUES (1, NULL, 4102444800000000)",
            &[],
        )
        .expect("insert reservation");

        let projects = fetch_projects_list(&conn);
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].slug, "proj");
        assert_eq!(projects[0].agent_count, 2);
        assert_eq!(projects[0].message_count, 3);
        assert_eq!(projects[0].reservation_count, 1);
    }

    #[test]
    fn fetch_projects_list_keeps_rows_with_missing_slug_or_human_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_missing_text_fields.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (5, NULL, NULL, 100)",
            &[],
        )
        .expect("insert project");

        let projects = fetch_projects_list(&conn);
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, 5);
        assert_eq!(projects[0].slug, "[unknown-project-5]");
        assert_eq!(projects[0].human_key, "[missing-human-key-5]");
    }

    #[test]
    fn fetch_projects_list_falls_back_to_minimal_rows_when_aggregate_query_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_minimal_fallback.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (7, 'proj', '/tmp/proj', 100)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, last_active_ts) VALUES (7, 'A', 'x', 0), (7, 'B', 'y', 0)",
            &[],
        )
        .expect("insert agents");

        let projects = fetch_projects_list(&conn);
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, 7);
        assert_eq!(projects[0].slug, "proj");
        assert_eq!(projects[0].human_key, "/tmp/proj");
        assert_eq!(projects[0].agent_count, 2);
        assert_eq!(projects[0].message_count, 0);
    }

    #[test]
    fn fetch_projects_list_minimal_backfills_counts_with_group_queries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_minimal_count_backfill.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (7, 'proj', '/tmp/proj', 100)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, last_active_ts) VALUES (7, 'A', 'x', 0), (7, 'B', 'y', 0)",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO messages (project_id) VALUES (7), (7), (7)",
            &[],
        )
        .expect("insert messages");

        let projects = fetch_projects_list_minimal(&conn, &HashMap::new());
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].agent_count, 2);
        assert_eq!(projects[0].message_count, 3);
    }

    #[test]
    fn parse_project_summary_rows_falls_back_to_column_positions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_positional_parse.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (9, 'proj', '/tmp/proj', 123)",
            &[],
        )
        .expect("insert project");

        let rows = conn
            .query_sync(
                "SELECT id AS project_id, slug AS project_slug, human_key AS project_key, \
                        created_at AS created_micros, 2 AS agents_total, 3 AS messages_total \
                 FROM projects",
                &[],
            )
            .expect("query rows");

        let projects = parse_project_summary_rows(rows, &HashMap::new());
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, 9);
        assert_eq!(projects[0].slug, "proj");
        assert_eq!(projects[0].human_key, "/tmp/proj");
        assert_eq!(projects[0].created_at, 123);
        assert_eq!(projects[0].agent_count, 2);
        assert_eq!(projects[0].message_count, 3);
    }

    #[test]
    fn fetch_projects_list_orders_mixed_text_and_integer_timestamps_by_actual_recency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_order_mixed_types.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, released_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create reservations");

        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES
             (1, 'legacy', '/p/legacy', '2026-02-24 15:30:00.123456'),
             (2, 'fresh', '/p/fresh', 1800000000000000)",
            &[],
        )
        .expect("insert projects");

        let projects = fetch_projects_list(&conn);
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].slug, "fresh");
        assert_eq!(projects[1].slug, "legacy");
        assert!(projects[1].created_at > 0);
    }

    #[test]
    fn parse_text_timestamp_accepts_rfc3339_and_date_only_values() {
        assert_eq!(
            parse_text_timestamp("2026-02-24T15:30:00Z"),
            parse_text_timestamp("2026-02-24 15:30:00")
        );
        assert_eq!(
            parse_text_timestamp("2026-02-24"),
            parse_text_timestamp("2026-02-24T00:00:00")
        );
    }

    #[test]
    fn fetch_projects_list_uses_id_tiebreak_for_stable_ordering() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test_projects_order_tie.db");
        let conn = DbConn::open_file(db_path.to_string_lossy().as_ref()).expect("open");

        conn.execute_sync(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            &[],
        )
        .expect("create projects");
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, last_active_ts INTEGER)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, released_ts INTEGER, expires_ts INTEGER)",
            &[],
        )
        .expect("create reservations");

        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES
             (11, 'alpha', '/p/a', 1000),
             (12, 'beta', '/p/b', 1000)",
            &[],
        )
        .expect("insert projects");

        let projects = fetch_projects_list(&conn);
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].slug, "beta");
        assert_eq!(projects[1].slug, "alpha");
    }

    #[test]
    fn health_pulse_heartbeat_interval_is_reasonable() {
        assert!(HEALTH_PULSE_HEARTBEAT_INTERVAL.as_secs() >= 5);
        assert!(HEALTH_PULSE_HEARTBEAT_INTERVAL.as_secs() <= 60);
    }

    // ── B6: Count/List Consistency Contract ──────────────────────────

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn agents_list_cap_is_explicit_and_bounded() {
        // Documents the contract: MAX_AGENTS caps the list the poller
        // delivers to screens. Screens can detect capping by comparing
        // db.agents (global COUNT) vs db.agents_list.len().
        assert!(
            MAX_AGENTS >= 100,
            "cap must be large enough for real deployments"
        );
        assert!(
            MAX_AGENTS <= 10_000,
            "cap must be bounded to prevent OOM on large DBs"
        );
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn projects_list_cap_is_explicit_and_bounded() {
        // Same contract for projects.
        assert!(
            MAX_PROJECTS >= 100,
            "cap must be large enough for real deployments"
        );
        assert!(
            MAX_PROJECTS <= 10_000,
            "cap must be bounded to prevent OOM on large DBs"
        );
    }

    #[test]
    fn fetch_agents_list_sql_has_explicit_limit() {
        // Documents that the agents list query uses ORDER BY + LIMIT.
        // Without LIMIT, the list would grow unbounded with agent count.
        let last_active_sort = timestamp_sort_expr("last_active_ts");
        let sql = format!(
            "SELECT id, name, program, last_active_ts FROM agents \
             ORDER BY {last_active_sort} DESC, id DESC LIMIT {MAX_AGENTS}"
        );
        assert!(
            sql.contains("LIMIT"),
            "agents list query must include LIMIT"
        );
        assert!(
            sql.contains("ORDER BY"),
            "agents list query must be ordered to make LIMIT deterministic"
        );
    }

    #[test]
    fn fetch_projects_list_sql_has_explicit_limit() {
        // Documents that the projects list query uses ORDER BY + LIMIT.
        let created_at_sort = timestamp_sort_expr("created_at");
        let sql = format!(
            "SELECT id, slug, human_key, created_at FROM projects \
             ORDER BY {created_at_sort} DESC, id DESC LIMIT {MAX_PROJECTS}"
        );
        assert!(
            sql.contains("LIMIT"),
            "projects list query must include LIMIT"
        );
        assert!(
            sql.contains("ORDER BY"),
            "projects list query must be ordered to make LIMIT deterministic"
        );
    }

    #[test]
    fn snapshot_count_vs_list_length_consistency() {
        // Documents: when a snapshot has agents < agents_list.len(),
        // it means the COUNT query returned stale/lower data than the
        // actual list fetch. Both are valid but screens must handle this.
        let snap = DbStatSnapshot {
            agents: 5,
            agents_list: vec![
                AgentSummary {
                    project: String::new(),
                    name: "RedFox".to_string(),
                    program: "cc".to_string(),
                    model: String::new(),
                    last_active_ts: 1,
                    health: None,
                },
                AgentSummary {
                    project: String::new(),
                    name: "BlueLake".to_string(),
                    program: "cc".to_string(),
                    model: String::new(),
                    last_active_ts: 2,
                    health: None,
                },
            ],
            projects: 10,
            projects_list: vec![ProjectSummary {
                slug: "alpha".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        // Agents: count=5 but list has 2 (capped at MAX_AGENTS or race)
        assert!(
            snap.agents >= snap.agents_list.len() as u64 || snap.agents_list.len() <= MAX_AGENTS,
            "either count >= list or list is within cap"
        );
        // Projects: count=10 but list has 1 (capped or race)
        assert!(
            snap.projects >= snap.projects_list.len() as u64
                || snap.projects_list.len() <= MAX_PROJECTS,
            "either count >= list or list is within cap"
        );
    }

    #[test]
    fn fetch_agent_ack_stats_uses_p50_latency() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                created_ts INTEGER NOT NULL,
                ack_required INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE message_recipients (
                message_id INTEGER NOT NULL,
                agent_id INTEGER NOT NULL,
                ack_ts INTEGER
            )",
            &[],
        )
        .expect("create recipients");

        conn.execute_sync(
            "INSERT INTO messages (id, created_ts, ack_required) VALUES
                (1, 1000000, 1),
                (2, 2000000, 1),
                (3, 3000000, 1),
                (4, 4000000, 1)",
            &[],
        )
        .expect("insert messages");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, ack_ts) VALUES
                (1, 7, 301000000),
                (2, 7, 1802000000),
                (3, 7, 7203000000),
                (4, 7, NULL)",
            &[],
        )
        .expect("insert recipients");

        let stats = fetch_agent_ack_stats(&conn, "7", 0);
        let agent = stats.get(&7).expect("agent stats present");

        assert_eq!(agent.on_time_count, 2);
        assert_eq!(agent.late_count, 1);
        assert_eq!(agent.pending_count, 1);
        assert_eq!(agent.p50_latency_micros, Some(1_800_000_000));
    }

    /// What one joined statement says about direct acknowledgements. It is what
    /// the poller asked before, and far too slow for a long history.
    fn joined_ack_counts(conn: &DbConn, agent_ids_sql: &str, start: i64) -> Vec<[i64; 4]> {
        let created = timestamp_sort_expr("m.created_ts");
        let acked = timestamp_sort_expr("mr.ack_ts");
        let latency = format!("CASE WHEN {acked} > {created} THEN {acked} - {created} ELSE 0 END");
        conn.query_sync(
            &format!(
                "SELECT mr.agent_id AS agent_id, \
                    SUM(CASE WHEN {acked} > 0 AND {latency} <= {ACK_ON_TIME_THRESHOLD_MICROS} \
                        THEN 1 ELSE 0 END) AS on_time, \
                    SUM(CASE WHEN {acked} > 0 AND {latency} > {ACK_ON_TIME_THRESHOLD_MICROS} \
                        THEN 1 ELSE 0 END) AS late, \
                    SUM(CASE WHEN {acked} <= 0 THEN 1 ELSE 0 END) AS pending \
                 FROM message_recipients mr JOIN messages m ON m.id = mr.message_id \
                 WHERE mr.agent_id IN ({agent_ids_sql}) AND m.ack_required != 0 \
                   AND {created} >= {start} \
                 GROUP BY mr.agent_id ORDER BY mr.agent_id"
            ),
            &[],
        )
        .expect("joined acknowledgement counts")
        .iter()
        .map(|row| {
            ["agent_id", "on_time", "late", "pending"]
                .map(|column| row.get_named::<i64>(column).expect(column))
        })
        .collect()
    }

    #[test]
    fn acknowledgements_count_as_in_one_joined_statement() {
        let directory = tempfile::tempdir().expect("private database directory");
        let path = directory.path().join("ack.sqlite3");
        let conn = DbConn::open_file(path.to_str().expect("UTF-8 database path")).expect("open");
        // Columns without a type keep what an older version stored in them.
        conn.execute_raw(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, created_ts, ack_required INTEGER); \
             CREATE INDEX idx_messages_created_ts ON messages(created_ts); \
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, ack_ts); \
             CREATE INDEX idx_mr_agent ON message_recipients(agent_id, message_id); \
             INSERT INTO messages VALUES \
                 (1, 1767225600000000, 1), (2, 1767225600000000, 0), \
                 (3, '2026-01-01 00:00:00.5', 1), (4, '2020-01-01 00:00:00', 1), \
                 (5, 1577836800000000, 1), (6, '1767225600000000', 1), \
                 (7, 1767225599999999, 1), (8, 1767229200000000.0, 1); \
             INSERT INTO message_recipients VALUES \
                 (1, 1, 1767225601000000), (1, 2, 1767312000000000), (1, 3, NULL), (1, 9, NULL), \
                 (2, 1, NULL), (3, 1, '2026-01-01T00:00:02Z'), (3, 2, 0), (4, 1, NULL), \
                 (5, 1, NULL), (6, 1, 1767225599000000), (6, 2, NULL), (7, 1, NULL), \
                 (8, 3, 1767229201000000), (77, 1, NULL);",
        )
        .expect("seed receipts of every kind");

        let start = 1_767_225_600_000_000;
        let expected = joined_ack_counts(&conn, "1,2,3,4", start);
        assert_eq!(expected, [[1, 3, 0, 0], [2, 0, 1, 2], [3, 1, 0, 1]]);
        let mut counts: Vec<[i64; 4]> = fetch_agent_ack_stats(&conn, "1,2,3,4", start)
            .into_iter()
            .map(|(agent, stats)| {
                let count = |number: u64| i64::try_from(number).unwrap();
                [
                    agent,
                    count(stats.on_time_count),
                    count(stats.late_count),
                    count(stats.pending_count),
                ]
            })
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, expected);
    }
    fn shared_ack_stats_db() -> DbConn {
        let conn = DbConn::open_memory().expect("shared acknowledgement fixture");
        conn.execute_raw(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT); \
             CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, inception_ts INTEGER, \
                 retired_at INTEGER, contact_policy TEXT); \
             CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY); \
             CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, \
                 created_ts INTEGER, ack_required INTEGER); \
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, ack_ts INTEGER, \
                 PRIMARY KEY(message_id, agent_id)); \
             CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY, project_id INTEGER); \
             CREATE TABLE project_mailbox_receipts (message_id INTEGER, agent_id INTEGER, ack_ts INTEGER, \
                 PRIMARY KEY(message_id, agent_id));",
        )
        .unwrap();
        conn
    }

    fn seed_shared_ack_obligations(conn: &DbConn) {
        conn.execute_raw(
            "INSERT INTO projects VALUES (1,'alpha'),(2,'beta'); \
             INSERT INTO agents VALUES \
                 (1,1,0,NULL,'auto'),(2,1,1000000,NULL,'auto'),(3,1,0,NULL,'open'), \
                 (4,1,10000000,NULL,'open'),(5,1,0,NULL,'BLOCK_ALL'), \
                 (6,1,0,500,'open'),(7,1,0,NULL,'open'), \
                 (8,2,0,NULL,'auto'),(9,2,0,NULL,'auto'); \
             INSERT INTO agent_deregistrations VALUES (7); \
             INSERT INTO messages VALUES \
                 (10,1,1,1000000,1),(11,1,1,2000000,1),(12,1,1,3000000,1), \
                 (13,1,1,999999,1),(14,2,8,1000000,1),(15,2,8,1000000,1), \
                 (16,1,1,1000000,0); \
             INSERT INTO message_recipients VALUES (11,2,NULL),(12,2,63000000); \
             INSERT INTO project_mailbox_deliveries VALUES \
                 (10,1),(11,1),(12,1),(13,1),(14,2),(15,1),(16,1); \
             INSERT INTO project_mailbox_receipts VALUES \
                 (11,2,3000000),(11,3,1802001000),(12,2,NULL),(12,3,123000000),(14,2,9);",
        )
        .unwrap();
    }

    #[test]
    fn shared_ack_counts_and_health_follow_effective_recipient_obligations() {
        let conn = shared_ack_stats_db();
        seed_shared_ack_obligations(&conn);
        let batcher = DbStatQueryBatcher::new(&conn);
        // Two current shared viewers, one direct pending recipient, one older
        // obligation (the boundary-registered viewer was not eligible), and
        // one obligation in a project outside the selected health viewers.
        assert_eq!(batcher.fetch_ack_pending_count(), Some(5));
        let stats = fetch_agent_ack_stats(&conn, "2,3", 1_000_000);
        let blue = &stats[&2];
        assert_eq!(
            (blue.on_time_count, blue.late_count, blue.pending_count),
            (1, 0, 2)
        );
        assert_eq!(blue.p50_latency_micros, Some(60_000_000));
        let red = &stats[&3];
        assert_eq!(
            (red.on_time_count, red.late_count, red.pending_count),
            (1, 1, 1)
        );
        assert_eq!(red.p50_latency_micros, Some(960_000_500));
        assert_eq!(stats.len(), 2);
        let all = fetch_agent_ack_stats(&conn, "1,2,3,4,5,6,7,8,9", 1_000_000);
        assert_eq!(
            all.len(),
            3,
            "sender and ineligible viewers have no shared obligations"
        );
        assert_eq!(all[&9].pending_count, 1);

        // The existing materialized direct fast path stays usable. Shared
        // receipts do not update this direct-only table or create its rows.
        conn.execute_raw(
            "CREATE TABLE inbox_stats (agent_id INTEGER PRIMARY KEY, ack_pending_count INTEGER); \
             INSERT INTO inbox_stats VALUES (2,1);",
        )
        .unwrap();
        assert_eq!(batcher.fetch_ack_pending_count(), Some(5));
        for (table, expected) in [
            ("message_recipients", 2),
            ("project_mailbox_receipts", 5),
            ("inbox_stats", 1),
        ] {
            assert_eq!(
                conn.query_sync(&format!("SELECT COUNT(*) AS c FROM {table}"), &[])
                    .unwrap()[0]
                    .get_named::<i64>("c")
                    .unwrap(),
                expected,
                "read-only counters must preserve {table}"
            );
        }
        conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (10,2,1000001)")
            .unwrap();
        assert_eq!(batcher.fetch_ack_pending_count(), Some(4));
        assert_eq!(
            fetch_agent_ack_stats(&conn, "2", 1_000_000)[&2].pending_count,
            1
        );
    }

    #[test]
    fn shared_ack_stats_preserve_receipt_sentinels_and_outer_read_transactions() {
        let conn = shared_ack_stats_db();
        conn.execute_raw(
            "INSERT INTO agents VALUES (1,1,0,NULL,'auto'),(2,1,0,NULL,'auto'),(3,1,0,NULL,'auto'); \
             INSERT INTO messages VALUES (1,1,1,1000000,1); \
             INSERT INTO message_recipients VALUES (1,2,0); \
             INSERT INTO project_mailbox_deliveries VALUES (1,1); \
             INSERT INTO project_mailbox_receipts VALUES (1,3,0); \
             BEGIN;",
        )
        .unwrap();
        assert_eq!(
            DbStatQueryBatcher::new(&conn).fetch_ack_pending_count(),
            Some(0)
        );
        let stats = fetch_agent_ack_stats(&conn, "2,3", 0);
        for id in [2, 3] {
            assert_eq!(stats[&id].pending_count, 1);
            assert_eq!(stats[&id].on_time_count, 0);
            assert_eq!(stats[&id].p50_latency_micros, None);
        }
        // Savepoint release must not commit an outer caller's transaction.
        conn.execute_raw("ROLLBACK")
            .expect("outer transaction remains active");
    }

    #[test]
    fn shared_ack_schema_errors_preserve_previous_backlog_and_discard_partial_health() {
        let conn = shared_ack_stats_db();
        seed_shared_ack_obligations(&conn);
        conn.execute_raw("ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts")
            .unwrap();
        let batcher = DbStatQueryBatcher::new(&conn);
        assert_eq!(batcher.fetch_ack_pending_count(), None);
        assert!(fetch_agent_ack_stats(&conn, "2,3", 0).is_empty());
        let previous = DbStatSnapshot {
            ack_pending: 77,
            ..DbStatSnapshot::default()
        };
        assert_eq!(
            batcher
                .fetch_counts_with_reservation_count(0, Some(&previous))
                .ack_pending,
            77
        );
        conn.execute_raw(
            "ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries; \
             CREATE TABLE inbox_delivery_cursor_state (agent_id INTEGER);",
        )
        .unwrap();
        assert_eq!(
            batcher.fetch_ack_pending_count(),
            None,
            "durable shared authority forbids a false legacy fallback"
        );
        assert!(fetch_agent_ack_stats(&conn, "2,3", 0).is_empty());
        // An unsuccessful observation cleans up its own read transaction.
        conn.execute_raw("BEGIN; ROLLBACK;").unwrap();
    }

    #[test]
    fn shared_ack_legacy_schema_keeps_direct_counts_and_health() {
        let conn = DbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, created_ts INTEGER, ack_required INTEGER); \
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, ack_ts INTEGER); \
             INSERT INTO messages VALUES (1,1000000,1),(2,2000000,1); \
             INSERT INTO message_recipients VALUES (1,7,NULL),(2,7,3000000);",
        )
        .unwrap();
        assert_eq!(
            DbStatQueryBatcher::new(&conn).fetch_ack_pending_count(),
            Some(1)
        );
        let stats = fetch_agent_ack_stats(&conn, "7", 0);
        assert_eq!(stats[&7].pending_count, 1);
        assert_eq!(stats[&7].on_time_count, 1);
        assert_eq!(stats[&7].p50_latency_micros, Some(1_000_000));
    }

    #[test]
    fn shared_ack_pages_cross_message_and_viewer_boundaries_without_truncation() {
        let conn = shared_ack_stats_db();
        conn.execute_raw("BEGIN; INSERT INTO agents VALUES (1,1,0,NULL,'auto');")
            .unwrap();
        let viewer_count = SHARED_ACK_VIEWER_PAGE + 1;
        for offset in 0..viewer_count {
            let id = i64::try_from(offset + 2).unwrap();
            conn.execute_sync(
                "INSERT INTO agents VALUES (?,1,0,NULL,'auto')",
                &[Value::BigInt(id)],
            )
            .unwrap();
        }
        let count = SHARED_ACK_MESSAGE_PAGE + 1;
        for offset in 0..count {
            let id = i64::try_from(offset + 1).unwrap();
            conn.execute_sync(
                "INSERT INTO messages VALUES (?,1,1,1000000,1)",
                &[Value::BigInt(id)],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO project_mailbox_deliveries VALUES (?,1)",
                &[Value::BigInt(id)],
            )
            .unwrap();
        }
        // A settled first page must not hide the final pending page. Identical
        // acknowledged latency buckets retain all samples in the exact p50.
        conn.execute_raw(&format!(
            "INSERT INTO project_mailbox_receipts \
             SELECT d.message_id,a.id,2000000 FROM project_mailbox_deliveries d \
             JOIN agents a ON a.id <> 1 WHERE d.message_id <= {SHARED_ACK_MESSAGE_PAGE}; \
             INSERT INTO project_mailbox_receipts VALUES ({count},2,10000000); \
             COMMIT;"
        ))
        .unwrap();
        assert_eq!(
            DbStatQueryBatcher::new(&conn).fetch_ack_pending_count(),
            Some((viewer_count - 1) as u64)
        );
        let ids = (2..=viewer_count + 1)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let stats = fetch_agent_ack_stats(&conn, &ids, 0);
        assert_eq!(stats.len(), viewer_count);
        for (id, entry) in &stats {
            let final_ack = u64::from(*id == 2);
            assert_eq!(
                entry.on_time_count,
                SHARED_ACK_MESSAGE_PAGE as u64 + final_ack
            );
            assert_eq!(entry.pending_count, 1 - final_ack);
            assert_eq!(entry.p50_latency_micros, Some(1_000_000));
        }
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS c FROM message_recipients", &[])
                .unwrap()[0]
                .get_named::<i64>("c")
                .unwrap(),
            0,
            "observing a large virtual audience never materializes direct delivery rows"
        );
    }

    #[test]
    fn shared_ack_global_backlog_is_not_limited_to_health_viewers_or_window() {
        let conn = shared_ack_stats_db();
        conn.execute_raw(
            "BEGIN; INSERT INTO agents VALUES (1,1,0,NULL,'auto'); \
             INSERT INTO messages VALUES (1,1,1,1,1); \
             INSERT INTO project_mailbox_deliveries VALUES (1,1);",
        )
        .unwrap();
        for id in 2..=MAX_AGENTS + 2 {
            conn.execute_sync(
                "INSERT INTO agents VALUES (?,1,0,NULL,'auto')",
                &[Value::BigInt(i64::try_from(id).unwrap())],
            )
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        assert_eq!(
            DbStatQueryBatcher::new(&conn).fetch_ack_pending_count(),
            Some((MAX_AGENTS + 1) as u64)
        );
        assert!(fetch_agent_ack_stats(&conn, "2", 2).is_empty());
        let selected = fetch_agent_ack_stats(&conn, "2", 0);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[&2].pending_count, 1);
    }

    #[test]
    fn fetch_agent_ack_stats_keeps_agents_separate() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                created_ts INTEGER NOT NULL,
                ack_required INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE message_recipients (
                message_id INTEGER NOT NULL,
                agent_id INTEGER NOT NULL,
                ack_ts INTEGER
            )",
            &[],
        )
        .expect("create recipients");

        conn.execute_sync(
            "INSERT INTO messages (id, created_ts, ack_required) VALUES
                (1, 1000000, 1),
                (2, 2000000, 1),
                (3, 3000000, 1)",
            &[],
        )
        .expect("insert messages");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, ack_ts) VALUES
                (1, 7, 301000000),
                (2, 7, NULL),
                (3, 9, 7203000000)",
            &[],
        )
        .expect("insert recipients");

        let stats = fetch_agent_ack_stats(&conn, "7,9", 0);
        let first = stats.get(&7).expect("first agent stats present");
        let second = stats.get(&9).expect("second agent stats present");

        assert_eq!(first.on_time_count, 1);
        assert_eq!(first.late_count, 0);
        assert_eq!(first.pending_count, 1);
        assert_eq!(first.p50_latency_micros, Some(300_000_000));

        assert_eq!(second.on_time_count, 0);
        assert_eq!(second.late_count, 1);
        assert_eq!(second.pending_count, 0);
        assert_eq!(second.p50_latency_micros, Some(7_200_000_000));
    }

    #[test]
    fn fetch_agent_health_inputs_keeps_ack_when_optional_sources_missing() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_sync(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                created_ts INTEGER NOT NULL,
                ack_required INTEGER NOT NULL
            )",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE message_recipients (
                message_id INTEGER NOT NULL,
                agent_id INTEGER NOT NULL,
                ack_ts INTEGER
            )",
            &[],
        )
        .expect("create recipients");

        let now = now_micros();
        let ack_created = now.saturating_sub(120_000_000);
        let ack_ts = now.saturating_sub(60_000_000);
        let pending_created = now.saturating_sub(30_000_000);
        conn.execute_sync(
            "INSERT INTO messages (id, created_ts, ack_required) VALUES (?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(ack_created),
                Value::BigInt(1),
            ],
        )
        .expect("insert acked message");
        conn.execute_sync(
            "INSERT INTO messages (id, created_ts, ack_required) VALUES (?, ?, ?)",
            &[
                Value::BigInt(2),
                Value::BigInt(pending_created),
                Value::BigInt(1),
            ],
        )
        .expect("insert pending message");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, ack_ts) VALUES (?, ?, ?)",
            &[Value::BigInt(1), Value::BigInt(7), Value::BigInt(ack_ts)],
        )
        .expect("insert acked recipient");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, ack_ts) VALUES (?, ?, NULL)",
            &[Value::BigInt(2), Value::BigInt(7)],
        )
        .expect("insert pending recipient");

        let inputs = fetch_agent_health_inputs(
            &conn,
            &[AgentListRow {
                id: 7,
                project: "proj".to_string(),
                name: "BlueLake".to_string(),
                program: "codex-cli".to_string(),
                model: String::new(),
                last_active_ts: now.saturating_sub(1_000_000),
            }],
            None,
        );

        let input = inputs.get(&7).expect("health input retained");
        assert_eq!(input.ack_on_time_count, 1);
        assert_eq!(input.ack_pending_count, 1);
        assert_eq!(input.reservation_active_count, 0);
        assert_eq!(input.contact_policy_respected_count, None);
        assert!(input.last_active_age_micros.is_some());
    }

    /// The pre-br-bdo5g query (correlated `EXISTS` over a CTE), kept as the
    /// oracle the subquery-free implementation must agree with.
    fn legacy_contact_stats(
        conn: &DbConn,
        agent_ids_sql: &str,
        window_start: i64,
        now: i64,
    ) -> HashMap<i64, AgentContactStats> {
        let message_created_expr = timestamp_sort_expr("m.created_ts");
        let link_expires_expr = timestamp_sort_expr("al.expires_ts");
        let sql = format!(
            "WITH approved_links AS ( \
                SELECT a_agent_id AS sender_id, b_agent_id AS recipient_id \
                FROM agent_links al \
                WHERE status IN ('approved', 'accepted') \
                  AND ({link_expires_expr} <= 0 OR {link_expires_expr} > {now}) \
                UNION \
                SELECT b_agent_id AS sender_id, a_agent_id AS recipient_id \
                FROM agent_links al \
                WHERE status IN ('approved', 'accepted') \
                  AND ({link_expires_expr} <= 0 OR {link_expires_expr} > {now}) \
             ) \
             SELECT \
                mr.agent_id AS agent_id, \
                SUM(CASE \
                        WHEN recipient.contact_policy IN ('open', 'auto') THEN 1 \
                        WHEN m.sender_id = mr.agent_id THEN 1 \
                        WHEN recipient.contact_policy = 'contacts_only' AND EXISTS ( \
                            SELECT 1 FROM approved_links link \
                            WHERE link.sender_id = m.sender_id \
                              AND link.recipient_id = mr.agent_id \
                        ) THEN 1 \
                        ELSE 0 END) AS respected_count, \
                SUM(CASE \
                        WHEN recipient.contact_policy = 'contacts_only' \
                         AND m.sender_id != mr.agent_id \
                         AND NOT EXISTS ( \
                            SELECT 1 FROM approved_links link \
                            WHERE link.sender_id = m.sender_id \
                              AND link.recipient_id = mr.agent_id \
                        ) THEN 1 \
                        WHEN recipient.contact_policy = 'block_all' \
                         AND m.sender_id != mr.agent_id \
                        THEN 1 \
                        ELSE 0 END) AS violation_count \
             FROM message_recipients mr \
             JOIN messages m ON m.id = mr.message_id \
             JOIN agents recipient ON recipient.id = mr.agent_id \
             WHERE mr.agent_id IN ({agent_ids_sql}) \
               AND {message_created_expr} >= {window_start} \
             GROUP BY mr.agent_id"
        );
        conn.query_sync(&sql, &[])
            .expect("legacy contact stats query")
            .into_iter()
            .map(|row| {
                (
                    parse_raw_i64(&row, "agent_id").expect("agent_id"),
                    AgentContactStats {
                        respected_count: nonnegative_i64_to_u64(
                            parse_raw_i64(&row, "respected_count").unwrap_or(0),
                        ),
                        violation_count: nonnegative_i64_to_u64(
                            parse_raw_i64(&row, "violation_count").unwrap_or(0),
                        ),
                    },
                )
            })
            .collect()
    }

    fn contact_stats(respected_count: u64, violation_count: u64) -> AgentContactStats {
        AgentContactStats {
            respected_count,
            violation_count,
        }
    }

    fn seed_contact_stats_fixture(conn: &DbConn) -> (i64, i64) {
        conn.execute_sync(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, contact_policy TEXT)",
            &[],
        )
        .expect("create agents");
        conn.execute_sync(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, sender_id INTEGER, created_ts INTEGER NOT NULL)",
            &[],
        )
        .expect("create messages");
        conn.execute_sync(
            "CREATE TABLE message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL)",
            &[],
        )
        .expect("create recipients");
        conn.execute_sync(
            "CREATE TABLE agent_links (id INTEGER PRIMARY KEY, a_agent_id INTEGER, b_agent_id INTEGER, status TEXT, expires_ts INTEGER)",
            &[],
        )
        .expect("create agent_links");

        let now = now_micros();
        let window_start = now.saturating_sub(86_400_000_000);
        let inside = now.saturating_sub(3_600_000_000);
        let outside = now.saturating_sub(2 * 86_400_000_000);

        // Recipients 1-8 cover every policy branch; 10-12 are plain senders.
        conn.execute_sync(
            "INSERT INTO agents (id, contact_policy) VALUES \
             (1, 'auto'), (2, 'open'), (3, 'contacts_only'), (4, 'block_all'), \
             (5, 'contacts_only'), (6, 'contacts_only'), (7, 'contacts_only'), (8, NULL), \
             (10, 'auto'), (11, 'auto'), (12, 'auto')",
            &[],
        )
        .expect("insert agents");
        conn.execute_sync(
            "INSERT INTO agent_links (id, a_agent_id, b_agent_id, status, expires_ts) VALUES (?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(10),
                Value::BigInt(3),
                Value::Text("approved".into()),
                Value::BigInt(0),
            ],
        )
        .expect("insert never-expiring link 10<->3");
        conn.execute_sync(
            "INSERT INTO agent_links (id, a_agent_id, b_agent_id, status, expires_ts) VALUES (?, ?, ?, ?, NULL)",
            &[
                Value::BigInt(2),
                Value::BigInt(5),
                Value::BigInt(11),
                Value::Text("accepted".into()),
            ],
        )
        .expect("insert reverse-direction link 5<->11");
        for (id, a, b, status, expires) in [
            (3, 10, 6, "pending", 0),
            (4, 11, 6, "approved", now.saturating_sub(1_000)),
            (5, 12, 6, "approved", now.saturating_add(1_000_000_000)),
            (6, 10, 7, "rejected", 0),
        ] {
            conn.execute_sync(
                "INSERT INTO agent_links (id, a_agent_id, b_agent_id, status, expires_ts) VALUES (?, ?, ?, ?, ?)",
                &[
                    Value::BigInt(id),
                    Value::BigInt(a),
                    Value::BigInt(b),
                    Value::Text(status.into()),
                    Value::BigInt(expires),
                ],
            )
            .expect("insert link");
        }
        for (id, sender, created) in [
            (1, 10, inside),
            (2, 11, inside),
            (3, 12, inside),
            (4, 3, inside),
            (5, 4, inside),
            (6, 10, outside),
            (7, 11, inside),
        ] {
            conn.execute_sync(
                "INSERT INTO messages (id, sender_id, created_ts) VALUES (?, ?, ?)",
                &[
                    Value::BigInt(id),
                    Value::BigInt(sender),
                    Value::BigInt(created),
                ],
            )
            .expect("insert message");
        }
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id) VALUES \
             (1, 1), (1, 2), (1, 3), (1, 4), (1, 5), (1, 6), (1, 7), (1, 8), \
             (2, 3), (2, 5), (2, 6), \
             (3, 6), (3, 4), \
             (4, 3), (5, 4), (6, 3), (7, 1)",
            &[],
        )
        .expect("insert recipients");

        (window_start, now)
    }

    #[test]
    fn fetch_agent_contact_stats_matches_legacy_correlated_query() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        let (window_start, now) = seed_contact_stats_fixture(&conn);
        let ids = "1,2,3,4,5,6,7,8";
        let current = fetch_agent_contact_stats(&conn, ids, window_start, now);
        let legacy = legacy_contact_stats(&conn, ids, window_start, now);
        assert_eq!(
            current, legacy,
            "subquery-free stats diverged from the legacy query"
        );

        let expected: HashMap<i64, AgentContactStats> = [
            (1, contact_stats(2, 0)), // auto: everything respected
            (2, contact_stats(1, 0)), // open
            (3, contact_stats(2, 1)), // linked 10, self-send; unlinked 11; out-of-window 10 ignored
            (4, contact_stats(1, 2)), // block_all: self-send respected, others violate
            (5, contact_stats(1, 1)), // link stored as (5, 11) admits 11 -> 5; 10 unlinked
            (6, contact_stats(1, 2)), // pending and expired links do not count; future expiry does
            (7, contact_stats(0, 1)), // rejected link does not count
            (8, contact_stats(0, 0)), // NULL policy: neither respected nor violated
        ]
        .into_iter()
        .collect();
        assert_eq!(current, expected);
    }

    #[test]
    #[ignore = "manual paired real-engine comparison for br-bdo5g; run explicitly"]
    fn contact_stats_realistic_query_comparison() {
        let directory = tempfile::tempdir().expect("private comparison directory");
        let path = directory.path().join("contact-comparison.sqlite3");
        let conn = DbConn::open_file(path.to_str().expect("UTF-8 comparison path"))
            .expect("open real file-backed FrankenSQLite");
        conn.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        let (window_start, now) = seed_contact_stats_fixture(&conn);
        conn.execute_raw(
            "CREATE INDEX idx_message_recipients_agent ON message_recipients(agent_id); \
             CREATE INDEX idx_message_recipients_agent_message ON message_recipients(agent_id, message_id); \
             CREATE INDEX idx_messages_created_ts ON messages(created_ts); \
             BEGIN;",
        )
        .unwrap();
        // Nine doublings retain the original policy mix: 3,584 messages and
        // 8,704 stored deliveries, including 512 outside the health window.
        for generation in 0..9 {
            let offset = 7_i64 << generation;
            let params = [Value::BigInt(offset), Value::BigInt(offset)];
            conn.execute_sync(
                "INSERT INTO messages (id, sender_id, created_ts) \
                 SELECT id + ?, sender_id, created_ts FROM messages WHERE id <= ?",
                &params,
            )
            .expect("duplicate bounded message generation");
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id) \
                 SELECT message_id + ?, agent_id FROM message_recipients WHERE message_id <= ?",
                &params,
            )
            .expect("duplicate bounded delivery generation");
        }
        conn.execute_raw("COMMIT").unwrap();
        let count = |sql: &str| {
            conn.query_sync(sql, &[])
                .unwrap()
                .first()
                .unwrap()
                .get_named::<i64>("c")
                .unwrap()
        };
        assert_eq!(count("SELECT COUNT(*) AS c FROM messages"), 3_584);
        assert_eq!(count("SELECT COUNT(*) AS c FROM message_recipients"), 8_704);
        let in_window = conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM message_recipients mr \
                 JOIN messages m ON m.id=mr.message_id WHERE m.created_ts >= ?",
                &[Value::BigInt(window_start)],
            )
            .unwrap();
        assert_eq!(in_window[0].get_named::<i64>("c").unwrap(), 8_192);
        let expected: HashMap<i64, AgentContactStats> = [
            (1, contact_stats(1_024, 0)),
            (2, contact_stats(512, 0)),
            (3, contact_stats(1_024, 512)),
            (4, contact_stats(512, 1_024)),
            (5, contact_stats(512, 512)),
            (6, contact_stats(512, 1_024)),
            (7, contact_stats(0, 512)),
            (8, contact_stats(0, 0)),
        ]
        .into_iter()
        .collect();
        let ids = "1,2,3,4,5,6,7,8";
        let current = || {
            let started = Instant::now();
            let result =
                std::hint::black_box(fetch_agent_contact_stats(&conn, ids, window_start, now));
            let elapsed = started.elapsed().as_nanos();
            assert_eq!(result, expected, "current real-engine counts");
            elapsed
        };
        let legacy = || {
            let started = Instant::now();
            let result = std::hint::black_box(legacy_contact_stats(&conn, ids, window_start, now));
            let elapsed = started.elapsed().as_nanos();
            assert_eq!(result, expected, "incumbent real-engine counts");
            elapsed
        };
        for _ in 0..3 {
            let _ = legacy();
            let _ = current();
        }
        let mut current_ns = [0_u128; 10];
        let mut legacy_ns = [0_u128; 10];
        for index in 0..10 {
            if index % 2 == 0 {
                legacy_ns[index] = legacy();
                current_ns[index] = current();
            } else {
                current_ns[index] = current();
                legacy_ns[index] = legacy();
            }
        }
        let summary = |samples: [u128; 10]| {
            let mut sorted = samples;
            sorted.sort_unstable();
            serde_json::json!({
                "raw_ns": samples,
                "p50_ns": u128::midpoint(sorted[4], sorted[5]),
                "p95_ns": sorted[9],
                "p99_ns": sorted[9],
            })
        };
        eprintln!(
            "CONTACT_STATS_COMPARISON {}",
            serde_json::json!({
                "engine": "FrankenSQLite",
                "storage": "private file-backed WAL",
                "in_window_deliveries": 8192,
                "stored_deliveries": 8704,
                "messages": 3584,
                "warmup_pairs": 3,
                "timed_pairs": 10,
                "order": "alternating legacy/current and current/legacy",
                "current": summary(current_ns),
                "legacy": summary(legacy_ns),
                "no_claim": "query comparison only; no whole-daemon, GH354, native macOS or release claim",
            })
        );
    }

    fn assert_contact_stats_keep_one_read_snapshot(
        reader: &impl SyncQuery,
        writer: &impl SyncQuery,
    ) {
        struct PublishBetweenQueries<'a> {
            reader: &'a dyn SyncQuery,
            writer: &'a dyn SyncQuery,
            published: std::cell::Cell<bool>,
        }

        impl SyncQuery for PublishBetweenQueries<'_> {
            fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, SqlError> {
                let rows = self
                    .reader
                    .query_sync(sql, params)
                    .expect("real contact reader query must succeed");
                if sql.contains("FROM agent_links al") && !self.published.get() {
                    // The real writer revokes the link and publishes a delivery
                    // in one commit after the real reader selected its links.
                    self.writer
                        .execute_raw("BEGIN")
                        .expect("begin real interleaved writer");
                    self.writer
                        .execute_raw("DELETE FROM agent_links")
                        .expect("revoke the real contact link");
                    self.writer
                        .execute_raw(
                            "INSERT INTO messages (id, sender_id, created_ts) VALUES (1, 2, 100)",
                        )
                        .expect("publish real interleaved message");
                    self.writer
                        .execute_raw(
                            "INSERT INTO message_recipients (message_id, agent_id) VALUES (1, 1)",
                        )
                        .expect("publish real interleaved delivery");
                    self.writer
                        .execute_raw("COMMIT")
                        .expect("commit real interleaved publication");
                    self.published.set(true);
                }
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), SqlError> {
                self.reader.execute_raw(sql)
            }
        }

        reader
            .execute_raw(
                "CREATE TABLE agents (id INTEGER PRIMARY KEY, contact_policy TEXT); \
                 CREATE TABLE messages (id INTEGER PRIMARY KEY, sender_id INTEGER, created_ts INTEGER NOT NULL); \
                 CREATE TABLE message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL); \
                 CREATE TABLE agent_links (id INTEGER PRIMARY KEY, a_agent_id INTEGER, b_agent_id INTEGER, status TEXT, expires_ts INTEGER); \
                 INSERT INTO agents VALUES (1, 'contacts_only'), (2, 'auto'); \
                 INSERT INTO agent_links VALUES (1, 2, 1, 'approved', 0);",
            )
            .expect("seed real contact snapshot fixture");
        let interleaved = PublishBetweenQueries {
            reader,
            writer,
            published: std::cell::Cell::new(false),
        };
        let before = fetch_agent_contact_stats(&interleaved, "1", 0, 1_000);
        assert!(interleaved.published.get(), "the real writer must commit");
        assert!(
            before.is_empty(),
            "the earlier snapshot has no delivery; mixing old links with the new delivery invents a respected message: {before:?}"
        );
        assert_eq!(
            fetch_agent_contact_stats(&interleaved, "1", 0, 1_000),
            std::iter::once((1, contact_stats(0, 1))).collect(),
            "after releasing the read snapshot, the revoked-link delivery must be a violation"
        );
        reader.execute_raw("PRAGMA query_only=ON").unwrap();
        assert_eq!(
            fetch_agent_contact_stats(reader, "1", 0, 1_000),
            std::iter::once((1, contact_stats(0, 1))).collect(),
            "query-only callers must still receive the real contact counts"
        );
        reader.execute_raw("PRAGMA query_only=OFF").unwrap();
        reader.execute_raw("BEGIN").unwrap();
        reader
            .execute_raw(
                "INSERT INTO messages VALUES (2, 1, 100); \
                 INSERT INTO message_recipients VALUES (2, 1);",
            )
            .unwrap();
        assert_eq!(
            fetch_agent_contact_stats(reader, "1", 0, 1_000),
            std::iter::once((1, contact_stats(1, 1))).collect(),
            "the caller's own uncommitted delivery stays visible"
        );
        let published_rows = writer
            .query_sync("SELECT COUNT(*) AS c FROM messages", &[])
            .unwrap();
        assert_eq!(
            published_rows[0].get_named::<i64>("c").unwrap(),
            1,
            "contact reads must not commit their caller's transaction"
        );
        reader.execute_raw("ROLLBACK").unwrap();
        assert_eq!(
            fetch_agent_contact_stats(reader, "1", 0, 1_000),
            std::iter::once((1, contact_stats(0, 1))).collect()
        );
    }

    #[test]
    fn contact_stats_keep_one_read_snapshot_during_real_franken_commit() {
        let directory = tempfile::tempdir().expect("private database directory");
        let path = directory.path().join("contact-snapshot.sqlite3");
        let path = path.to_str().expect("UTF-8 database path");
        let reader = DbConn::open_file(path).expect("open real Franken reader");
        reader.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        let writer = DbConn::open_file(path).expect("open real Franken writer");
        assert_contact_stats_keep_one_read_snapshot(&reader, &writer);
    }

    #[test]
    fn contact_stats_keep_one_read_snapshot_during_real_canonical_commit() {
        let directory = tempfile::tempdir().expect("private database directory");
        let path = directory.path().join("contact-snapshot.sqlite3");
        let path = path.to_str().expect("UTF-8 database path");
        let reader = mcp_agent_mail_db::CanonicalDbConn::open_file(path)
            .expect("open real canonical reader");
        reader.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        let writer = mcp_agent_mail_db::CanonicalDbConn::open_file(path)
            .expect("open real canonical writer");
        assert_contact_stats_keep_one_read_snapshot(&reader, &writer);
    }

    #[test]
    fn classify_contact_policy_rows_treats_null_sender_like_sql() {
        let links: HashSet<(i64, i64)> = [(10, 3), (3, 10)].into_iter().collect();
        assert_eq!(
            classify_contact_policy_rows(Some("auto"), None, 3, &links),
            (true, false)
        );
        assert_eq!(
            classify_contact_policy_rows(Some("contacts_only"), None, 3, &links),
            (false, false)
        );
        assert_eq!(
            classify_contact_policy_rows(Some("block_all"), None, 3, &links),
            (false, false)
        );
        assert_eq!(
            classify_contact_policy_rows(Some("contacts_only"), Some(10), 3, &links),
            (true, false)
        );
        assert_eq!(
            classify_contact_policy_rows(Some("Contacts_Only"), Some(11), 3, &links),
            (false, false),
            "policy comparison is exact, like SQLite's BINARY collation"
        );
    }

    // GH#354: the clock is injected, but database/version probes and the
    // lifecycle-filtered projections use the actual file-backed engine.
    fn retired_poller_fixture() -> (tempfile::TempDir, PollerConnectionState) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("retired-poller.sqlite3");
        let sqlite_path = path.to_string_lossy().into_owned();
        let conn = DbConn::open_file(&sqlite_path).expect("open database");
        create_empty_mail_schema(&conn);
        conn.execute_sync("ALTER TABLE agents ADD COLUMN retired_at INTEGER", &[])
            .expect("add retirement column");
        conn.execute_sync(
            "CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER NOT NULL)",
            &[],
        )
        .expect("create lifecycle ledger");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'quiet', '/quiet', 1)",
            &[],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, last_active_ts, retired_at) VALUES (1, 1, 'BlueLake', 'test', 1, 2), (2, 1, 'GreenStone', 'test', 1, NULL)",
            &[],
        )
        .expect("insert retired and deregistered agents");
        conn.execute_sync(
            "INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (2, 2)",
            &[],
        )
        .expect("deregister second agent");
        (
            dir,
            PollerConnectionState {
                conn,
                primary_sqlite_path: sqlite_path.clone(),
                sqlite_path,
                _snapshot_dir: None,
                last_data_version: None,
                last_reservation_snapshot_gap_refresh_micros: 0,
                last_full_snapshot_micros: 0,
                last_decision_refresh_micros: 0,
            },
        )
    }

    fn require_snapshot_update(update: Option<DbPollSnapshotUpdate>) -> DbStatSnapshot {
        match update {
            Some(DbPollSnapshotUpdate::Snapshot(snapshot)) => snapshot,
            _ => panic!("expected updated snapshot data"),
        }
    }

    #[test]
    fn snapshot_drops_agents_as_they_retire_and_deregister() {
        let (_dir, state) = retired_poller_fixture();
        let conn = &state.conn;
        conn.execute_sync("UPDATE agents SET retired_at = NULL", &[])
            .unwrap();
        conn.execute_sync("DELETE FROM agent_deregistrations", &[])
            .unwrap();
        let batcher = DbStatQueryBatcher::new(conn);
        let before = batcher.fetch_snapshot(None);
        assert_eq!(before.agents_list.len(), 2);
        assert_eq!(before.agents_list[0].name, "GreenStone");

        // A missing field can be recovered without replacing today's ordering.
        conn.execute_sync(
            "UPDATE agents SET last_active_ts = 10, program = NULL WHERE id = 1",
            &[],
        )
        .unwrap();
        let active = batcher.fetch_snapshot(Some(&before));
        assert_eq!(active.agents_list[0].name, "BlueLake");
        assert_eq!(active.agents_list[0].program, "test");

        conn.execute_sync("UPDATE agents SET retired_at = 3 WHERE id = 1", &[])
            .unwrap();
        let retired = batcher.fetch_snapshot(Some(&active));
        assert_eq!(retired.agents, 2);
        assert_eq!(retired.agents_list.len(), 1);
        assert_eq!(retired.agents_list[0].name, "GreenStone");

        conn.execute_sync(
            "INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (2, 4)",
            &[],
        )
        .unwrap();
        let gone = batcher.fetch_snapshot(Some(&retired));
        assert_eq!(gone.agents, 2);
        assert_eq!(gone.agents_list, Vec::<AgentSummary>::new());
    }

    #[test]
    fn gh354_retired_only_mailbox_does_not_repeat_full_projection_each_poll() {
        let (_dir, mut state) = retired_poller_fixture();
        let start = now_micros();
        let mut previous = DbStatSnapshot::default();
        let mut full_refreshes = Vec::new();
        for second in 0_i64..=120 {
            let now = start + second * 1_000_000;
            match fetch_db_stats_with_clock(&mut state, &previous, || now) {
                Some(DbPollSnapshotUpdate::Snapshot(snapshot)) => {
                    full_refreshes.push(second);
                    assert_eq!(snapshot.agents, 2, "do not hide historical identities");
                    assert!(
                        snapshot.agents_list.is_empty(),
                        "do not resurrect retired identities"
                    );
                    assert_eq!(snapshot.projects, 1);
                    previous = snapshot;
                }
                Some(DbPollSnapshotUpdate::TimestampOnly(timestamp)) => {
                    assert_eq!(timestamp, now);
                    previous.timestamp_micros = timestamp;
                }
                None => panic!("healthy mailbox lost its observable state"),
            }
        }
        assert_eq!(full_refreshes, [0, 30, 60, 90, 120]);
        let rows = state
            .conn
            .query_sync("SELECT COUNT(*) AS n FROM agents", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 2);
    }

    #[test]
    fn gh354_slow_detail_projection_keeps_a_completion_based_pause() {
        let (_dir, mut state) = retired_poller_fixture();
        let start = now_micros();
        let completed = start + 120_000_000;
        let mut ticks = [start, completed].into_iter();
        let previous = require_snapshot_update(fetch_db_stats_with_clock(
            &mut state,
            &DbStatSnapshot::default(),
            || ticks.next().expect("unexpected clock read"),
        ));
        assert!(ticks.next().is_none());
        assert_eq!(state.last_full_snapshot_micros, completed);
        for now in [completed, completed + 1, completed + 29_999_999] {
            assert!(matches!(
                fetch_db_stats_with_clock(&mut state, &previous, || now),
                Some(DbPollSnapshotUpdate::TimestampOnly(_)),
            ));
        }
        let next = completed + 30_000_000;
        let refreshed =
            require_snapshot_update(fetch_db_stats_with_clock(&mut state, &previous, || next));
        assert_eq!(refreshed.agents, 2);
        assert_eq!(refreshed.agents_list.len(), 0);
    }

    #[test]
    fn gh354_first_snapshot_and_recovered_version_bypass_detail_retry_pause() {
        let (_dir, mut state) = retired_poller_fixture();
        let now = now_micros();
        state.last_full_snapshot_micros = now;
        let previous = require_snapshot_update(fetch_db_stats_with_clock(
            &mut state,
            &DbStatSnapshot::default(),
            || now,
        ));
        assert_eq!(previous.agents, 2);
        // Simulate loss of the prior version observation, not the next probe.
        // The actual engine still owns its version-availability behavior.
        let available_version = query_data_version(&state.conn, Some(&state.sqlite_path));
        state.last_data_version = None;
        let update = fetch_db_stats_with_clock(&mut state, &previous, || now + 1);
        if available_version.is_some() {
            assert!(matches!(update, Some(DbPollSnapshotUpdate::Snapshot(_))));
        } else {
            assert!(matches!(
                update,
                Some(DbPollSnapshotUpdate::TimestampOnly(_))
            ));
        }
    }

    #[test]
    fn gh354_new_agent_becomes_visible_without_waiting_for_an_unrelated_gap_retry() {
        mcp_agent_mail_core::config::with_isolated_default_storage_root_for_test(|_| {
            let (_dir, mut state) = retired_poller_fixture();
            let now = now_micros();
            let previous = require_snapshot_update(fetch_db_stats_with_clock(
                &mut state,
                &DbStatSnapshot::default(),
                || now,
            ));
            let before_version = state.last_data_version;
            let writer = DbConn::open_file(&state.sqlite_path).expect("open independent writer");
            writer.execute_sync(
                "INSERT INTO agents (id, project_id, name, program, last_active_ts) VALUES (3, 1, 'RedFox', 'test', 3)",
                &[],
            )
            .expect("register visible agent");
            let after_version = query_data_version(&state.conn, Some(&state.sqlite_path));
            let changed_version = matches!(
                (before_version, after_version),
                (Some(a), Some(b)) if a != b
            );
            // Without an engine change notification the existing 30s fallback
            // remains the freshness contract; do not claim event-driven reads.
            let observed_at = if changed_version {
                now + 1
            } else {
                now + 30_000_000
            };
            let refreshed =
                require_snapshot_update(fetch_db_stats_with_clock(&mut state, &previous, || {
                    observed_at
                }));
            assert_eq!(refreshed.agents, 3);
            assert_eq!(refreshed.agents_list.len(), 1);
            assert_eq!(refreshed.agents_list[0].name, "RedFox");
            assert!(matches!(
                fetch_db_stats_with_clock(&mut state, &refreshed, || observed_at + 1),
                Some(DbPollSnapshotUpdate::TimestampOnly(_)),
            ));
        });
    }

    #[test]
    fn gh354_detail_gap_cooldown_does_not_block_reservation_expiry() {
        let (_dir, mut state) = retired_poller_fixture();
        let now = now_micros();
        let mut previous = require_snapshot_update(fetch_db_stats_with_clock(
            &mut state,
            &DbStatSnapshot::default(),
            || now,
        ));
        state.conn.execute_sync(
            "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, \"exclusive\", created_ts, expires_ts) VALUES (1, 1, 1, 'src/**', 1, 1, 2)",
            &[],
        )
        .unwrap();
        state.last_data_version = query_data_version(&state.conn, Some(&state.sqlite_path));
        previous.file_reservations = 1;
        previous.projects_list[0].reservation_count = 1;
        previous.reservation_snapshots = vec![ReservationSnapshot {
            id: 1,
            project_slug: "quiet".into(),
            agent_name: "BlueLake".into(),
            path_pattern: "src/**".into(),
            exclusive: true,
            granted_ts: 1,
            expires_ts: 2,
            released_ts: None,
        }];
        let refreshed =
            require_snapshot_update(fetch_db_stats_with_clock(&mut state, &previous, || now + 1));
        assert_eq!(refreshed.file_reservations, 0);
        assert_eq!(refreshed.projects_list[0].reservation_count, 0);
        assert_eq!(refreshed.reservation_snapshots.len(), 0);
        assert_eq!(refreshed.agents, 2);
        assert_eq!(refreshed.agents_list.len(), 0);
        let rows = state
            .conn
            .query_sync("SELECT id FROM file_reservations", &[])
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "observability must not delete the expired lease"
        );
    }

    #[test]
    fn gh354_full_snapshot_retry_clock_boundaries_are_safe() {
        let start = 1_000_000;
        assert!(projection_refresh_due(start, 0));
        assert!(!projection_refresh_due(start, start));
        assert!(!projection_refresh_due(start + 29_999_999, start));
        assert!(projection_refresh_due(start + 30_000_000, start));
        assert!(projection_refresh_due(start - 1, start));
        assert!(projection_refresh_due(i64::MAX, 1));
        assert!(projection_refresh_due(i64::MIN, i64::MAX));
    }
}
