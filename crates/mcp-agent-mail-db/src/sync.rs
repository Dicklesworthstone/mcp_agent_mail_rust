//! Synchronous database helpers.
//!
//! Exposes blocking DB queries used by UI loops and backgrounds threads
//! that cannot easily integrate with the async `sqlmodel_pool`.

use crate::DbConn;
use crate::error::DbError;
#[cfg(test)]
use crate::models::MessageRow;
use crate::queries::{InboxRow, UNKNOWN_SENDER_DISPLAY};
use crate::recovery_state::ReceiptPublication;
use crate::turn_queue::{
    Place, SQLITE_WRITER_WAIT, SharedLine, SharedLines, SharedTurn, TakenWork, Turn,
};
use sqlmodel_core::Value;

pub(crate) mod inbox;
pub(crate) use inbox::with_snapshot as with_read_snapshot;

const MAX_SYNC_IN_CLAUSE_ITEMS: usize = 500;

/// Negotiated by project-resource readers before selecting the live daemon.
pub const PROJECT_TIMELINE_CAPABILITY: &str = "timeline_v1";
pub const PROJECT_TIMELINE_MAX_EVENTS: usize = 10_000;
pub const PROJECT_TIMELINE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Complete project history for one time window, from one read snapshot.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ProjectTimelineSnapshot {
    pub schema_version: u32,
    pub complete: bool,
    pub project: crate::message_context::ContextProject,
    pub captured_ts: i64,
    pub since_ts: i64,
    pub kind: Option<String>,
    pub source: Option<String>,
    pub event_count: usize,
    pub events: Vec<ProjectTimelineEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProjectTimelineEvent {
    pub id: i64,
    pub project_id: i64,
    pub timestamp: i64,
    pub source: String,
    pub detail: ProjectTimelineEventDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectTimelineEventDetail {
    Message {
        subject: String,
        importance: String,
    },
    Reservation {
        path_pattern: String,
        released: bool,
    },
    Agent {
        program: String,
    },
}

impl ProjectTimelineEventDetail {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Message { .. } => "message",
            Self::Reservation { .. } => "reservation",
            Self::Agent { .. } => "agent",
        }
    }
}

fn timeline_limit_error() -> DbError {
    DbError::invalid(
        "timeline",
        "complete timeline exceeds its 10000-event or 4 MiB limit; narrow --since, --kind, or --source",
    )
}

fn timeline_sql_error(error: sqlmodel_core::Error) -> DbError {
    DbError::Sqlite(error.to_string())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn timeline_numeric_micros(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    if !(i64::MIN as f64..=i64::MAX as f64).contains(&truncated) {
        return None;
    }
    Some(truncated as i64)
}

/// Match the existing robot timeline's historical timestamp interpretation.
/// SQL date conversion can round subsecond values or reinterpret numeric text.
fn timeline_release_micros(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Null => None,
        Value::Bool(value) => Some(i64::from(*value)),
        Value::TinyInt(value) => Some(i64::from(*value)),
        Value::SmallInt(value) => Some(i64::from(*value)),
        Value::Int(value) | Value::Date(value) => Some(i64::from(*value)),
        Value::BigInt(value)
        | Value::Time(value)
        | Value::Timestamp(value)
        | Value::TimestampTz(value) => Some(*value),
        Value::Float(value) => timeline_numeric_micros(f64::from(*value)),
        Value::Double(value) => timeline_numeric_micros(*value),
        Value::Decimal(text) | Value::Text(text) => {
            let text = text.trim();
            text.parse::<i64>()
                .ok()
                .or_else(|| text.parse::<f64>().ok().and_then(timeline_numeric_micros))
                .or_else(|| crate::iso_to_micros(text))
        }
        _ => None,
    }
}

/// Bound strings before materializing them, and reject a changed/truncated
/// result rather than passing an apparently complete window to the client.
fn timeline_rows(
    conn: &impl crate::pool::SyncQuery,
    columns: &str,
    from: &str,
    order: &str,
    bytes_expression: &str,
    params: &[Value],
    remaining_bytes: &mut i64,
) -> Result<Vec<sqlmodel_core::Row>, DbError> {
    let bounds = conn
        .query_sync(
            &format!(
                "SELECT COUNT(*) AS n, COALESCE(SUM({bytes_expression}),0) AS bytes FROM {from}"
            ),
            params,
        )
        .map_err(timeline_sql_error)?;
    let bound = bounds
        .first()
        .ok_or_else(|| DbError::Internal("missing timeline bounds".into()))?;
    let count = bound.get_named::<i64>("n").map_err(timeline_sql_error)?;
    let bytes = bound
        .get_named::<i64>("bytes")
        .map_err(timeline_sql_error)?;
    *remaining_bytes = remaining_bytes
        .checked_sub(bytes)
        .ok_or_else(timeline_limit_error)?;
    if count < 0
        || count > i64::try_from(PROJECT_TIMELINE_MAX_EVENTS).unwrap_or(i64::MAX)
        || bytes < 0
        || *remaining_bytes < 0
    {
        return Err(timeline_limit_error());
    }
    let rows = conn
        .query_sync(
            &format!(
                "SELECT {columns} FROM {from} ORDER BY {order} LIMIT {}",
                PROJECT_TIMELINE_MAX_EVENTS + 1
            ),
            params,
        )
        .map_err(timeline_sql_error)?;
    if usize::try_from(count).ok() != Some(rows.len()) {
        return Err(DbError::Internal(
            "timeline row count changed inside its read snapshot".into(),
        ));
    }
    Ok(rows)
}

/// Read the serving mailbox with cancellation checkpoints between queries.
pub fn project_timeline_snapshot(
    cx: &asupersync::Cx,
    conn: &impl crate::pool::SyncQuery,
    expected_project: &crate::models::ProjectRow,
    since_ts: i64,
    kind: Option<&str>,
    source: Option<&str>,
    request_live: &dyn Fn() -> bool,
) -> asupersync::Outcome<ProjectTimelineSnapshot, DbError> {
    let read = inbox::CancellableRead::new(conn, cx).with_request_liveness(request_live);
    read.finish(project_timeline_snapshot_from_conn(
        &read,
        expected_project,
        since_ts,
        kind,
        source,
    ))
}

/// Read the same message, reservation and registration events as robot
/// timeline, without opening another connection to the serving mailbox.
///
/// Historical agents remain visible, and the release ledger takes precedence
/// over the legacy release column. No read/ack receipts or identities change.
#[allow(clippy::too_many_lines)]
pub fn project_timeline_snapshot_from_conn(
    conn: &impl crate::pool::SyncQuery,
    expected_project: &crate::models::ProjectRow,
    since_ts: i64,
    kind: Option<&str>,
    source: Option<&str>,
) -> Result<ProjectTimelineSnapshot, DbError> {
    if kind.is_some_and(|kind| !matches!(kind, "message" | "reservation" | "agent")) {
        return Err(DbError::invalid(
            "kind",
            "expected message, reservation, or agent",
        ));
    }
    let source = source.map(str::trim).filter(|source| !source.is_empty());
    let project_id = expected_project
        .id
        .ok_or_else(|| DbError::invalid("project", "stored project required"))?;
    with_read_snapshot(conn, || {
        let mut remaining_bytes = i64::try_from(PROJECT_TIMELINE_MAX_BYTES).unwrap_or(i64::MAX);
        let projects = timeline_rows(
            conn,
            "id,slug,human_key,created_at",
            "projects WHERE id=?",
            "id",
            "192 + COALESCE(length(CAST(slug AS BLOB)),0) + COALESCE(length(CAST(human_key AS BLOB)),0)",
            &[Value::BigInt(project_id)],
            &mut remaining_bytes,
        )?;
        let row = projects
            .first()
            .ok_or_else(|| DbError::not_found("Project", project_id.to_string()))?;
        let project = crate::message_context::ContextProject {
            id: row.get_named("id").map_err(timeline_sql_error)?,
            slug: row.get_named("slug").map_err(timeline_sql_error)?,
            human_key: row.get_named("human_key").map_err(timeline_sql_error)?,
            created_at: row.get_named("created_at").map_err(timeline_sql_error)?,
        };
        if project.slug != expected_project.slug
            || project.human_key != expected_project.human_key
            || project.created_at != expected_project.created_at
        {
            return Err(DbError::invalid(
                "project",
                "project identity changed during timeline read",
            ));
        }
        let captured_ts = crate::now_micros();
        let mut events = Vec::new();
        let params = [
            Value::BigInt(project_id),
            Value::BigInt(since_ts),
            source.map_or(Value::Null, |name| Value::Text(name.to_string())),
        ];

        if kind.is_none_or(|kind| kind == "message") {
            let mut params = params.to_vec();
            params.push(Value::Text(UNKNOWN_SENDER_DISPLAY.to_string()));
            let from = "messages m LEFT JOIN agents a ON a.id=m.sender_id \
                WHERE m.project_id=?1 AND m.created_ts>?2 \
                AND (?3 IS NULL OR COALESCE(a.name,?4)=?3 COLLATE NOCASE)";
            for row in timeline_rows(
                conn,
                "m.id,m.created_ts,m.subject,m.importance,COALESCE(a.name,?4) AS source",
                from,
                "m.created_ts,m.id",
                "192 + COALESCE(length(CAST(m.subject AS BLOB)),0) + COALESCE(length(CAST(m.importance AS BLOB)),0) \
                    + length(CAST(COALESCE(a.name,?4) AS BLOB))",
                &params,
                &mut remaining_bytes,
            )? {
                events.push(ProjectTimelineEvent {
                    id: row.get_named("id").map_err(timeline_sql_error)?,
                    project_id,
                    timestamp: row.get_named("created_ts").map_err(timeline_sql_error)?,
                    source: row.get_named("source").map_err(timeline_sql_error)?,
                    detail: ProjectTimelineEventDetail::Message {
                        subject: row.get_named("subject").map_err(timeline_sql_error)?,
                        importance: row.get_named("importance").map_err(timeline_sql_error)?,
                    },
                });
            }
        }

        if kind.is_none_or(|kind| kind == "reservation") {
            let has_legacy_release = conn
                .query_sync("PRAGMA table_info(file_reservations)", &[])
                .map_err(timeline_sql_error)?
                .iter()
                .any(|row| {
                    row.get_named::<String>("name")
                        .is_ok_and(|name| name == "released_ts")
                });
            let has_ledger = !conn
                .query_sync("PRAGMA table_info(file_reservation_releases)", &[])
                .map_err(timeline_sql_error)?
                .is_empty();
            let legacy = if has_legacy_release {
                "fr.released_ts"
            } else {
                "NULL"
            };
            let (release_join, ledger) = if has_ledger {
                (
                    " LEFT JOIN file_reservation_releases rr ON rr.reservation_id=fr.id",
                    "rr.released_ts",
                )
            } else {
                ("", "NULL")
            };
            let holder = "COALESCE(NULLIF(a.name,''),'[unknown-agent-' || fr.agent_id || ']')";
            // Look up releases by primary key, with no release anti-join under
            // the holder join (GH#274). Modern integers are time-filtered in
            // SQL. Other historical storage types are conservatively included
            // and parsed in Rust so precision and legacy fallback stay exact.
            let from = format!(
                "file_reservations fr{release_join} LEFT JOIN agents a ON a.id=fr.agent_id \
                 WHERE fr.project_id=?1 AND (fr.created_ts>?2 OR COALESCE({ledger},{legacy})>?2 \
                     OR typeof({ledger}) NOT IN ('integer','null') OR typeof({legacy}) NOT IN ('integer','null')) \
                 AND (?3 IS NULL OR {holder}=?3 COLLATE NOCASE)"
            );
            let rows = timeline_rows(
                conn,
                &format!(
                    "fr.id,fr.path_pattern,fr.created_ts,{legacy} AS legacy_released_ts,\
                     {ledger} AS ledger_released_ts,{holder} AS source"
                ),
                &from,
                "fr.created_ts,fr.id",
                &format!(
                    "384 + 2*COALESCE(length(CAST(fr.path_pattern AS BLOB)),0) + 2*length(CAST({holder} AS BLOB)) \
                     + COALESCE(length(CAST({legacy} AS BLOB)),0) + COALESCE(length(CAST({ledger} AS BLOB)),0)"
                ),
                &params,
                &mut remaining_bytes,
            )?;
            for row in rows {
                let id = row.get_named("id").map_err(timeline_sql_error)?;
                let path_pattern: String =
                    row.get_named("path_pattern").map_err(timeline_sql_error)?;
                let source: String = row.get_named("source").map_err(timeline_sql_error)?;
                let created: i64 = row.get_named("created_ts").map_err(timeline_sql_error)?;
                let released = timeline_release_micros(row.get_by_name("ledger_released_ts"))
                    .or_else(|| timeline_release_micros(row.get_by_name("legacy_released_ts")));
                for (timestamp, released) in [(Some(created), false), (released, true)] {
                    if let Some(timestamp) = timestamp.filter(|timestamp| *timestamp > since_ts) {
                        events.push(ProjectTimelineEvent {
                            id,
                            project_id,
                            timestamp,
                            source: source.clone(),
                            detail: ProjectTimelineEventDetail::Reservation {
                                path_pattern: path_pattern.clone(),
                                released,
                            },
                        });
                    }
                }
            }
        }

        if kind.is_none_or(|kind| kind == "agent") {
            for row in timeline_rows(
                conn,
                "id,name,program,inception_ts",
                "agents WHERE project_id=?1 AND inception_ts>?2 \
                 AND (?3 IS NULL OR name=?3 COLLATE NOCASE)",
                "inception_ts,id",
                "192 + COALESCE(length(CAST(name AS BLOB)),0) + COALESCE(length(CAST(program AS BLOB)),0)",
                &params,
                &mut remaining_bytes,
            )? {
                events.push(ProjectTimelineEvent {
                    id: row.get_named("id").map_err(timeline_sql_error)?,
                    project_id,
                    timestamp: row.get_named("inception_ts").map_err(timeline_sql_error)?,
                    source: row.get_named("name").map_err(timeline_sql_error)?,
                    detail: ProjectTimelineEventDetail::Agent {
                        program: row.get_named("program").map_err(timeline_sql_error)?,
                    },
                });
            }
        }
        if events.len() > PROJECT_TIMELINE_MAX_EVENTS {
            return Err(timeline_limit_error());
        }
        // Stable sorting preserves message/reservation/registration lane order
        // for equal timestamps, as the local timeline has always done.
        events.sort_by_key(|event| event.timestamp);
        Ok(ProjectTimelineSnapshot {
            schema_version: 1,
            complete: true,
            project,
            captured_ts,
            since_ts,
            kind: kind.map(str::to_string),
            source: source.map(str::to_string),
            event_count: events.len(),
            events,
        })
    })
}

/// Keep request cancellation distinct from SQL failures while synchronous
/// receipt transactions unwind. A rollback failure remains a database error.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReceiptWriteError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("inbox read receipt request was cancelled")]
    Cancelled(asupersync::CancelReason),
    #[error("archive recovery state lock is busy")]
    ArchiveBusy,
}

impl ReceiptWriteError {
    pub(crate) fn for_publication(self) -> Self {
        match self {
            Self::Database(error) => {
                Self::Database(crate::recovery_state::receipt_publication_error(error))
            }
            error => error,
        }
    }

    fn is_publication_failure(&self) -> bool {
        match self {
            Self::ArchiveBusy => true,
            Self::Database(error) => crate::recovery_state::is_publication_error(error),
            Self::Cancelled(_) => false,
        }
    }

    pub(crate) fn into_database_error(self) -> DbError {
        match self {
            Self::Database(error) => error,
            Self::ArchiveBusy => crate::recovery_state::receipt_publication_busy(),
            Self::Cancelled(_) => {
                DbError::Internal("unguarded read receipt reported cancellation".to_string())
            }
        }
    }
}

pub(crate) fn receipt_write_checkpoint(
    cx: &asupersync::Cx,
    request_live: &dyn Fn() -> bool,
) -> Result<(), ReceiptWriteError> {
    if cx.checkpoint().is_ok() && request_live() {
        Ok(())
    } else {
        Err(ReceiptWriteError::Cancelled(
            cx.cancel_reason().unwrap_or_else(|| {
                asupersync::CancelReason::user("inbox read receipt request is no longer live")
            }),
        ))
    }
}

pub(crate) fn receipt_write_outcome<T>(
    result: Result<T, ReceiptWriteError>,
) -> asupersync::Outcome<T, DbError> {
    match result {
        Ok(value) => asupersync::Outcome::Ok(value),
        Err(ReceiptWriteError::Database(error)) => asupersync::Outcome::Err(error),
        Err(ReceiptWriteError::Cancelled(reason)) => asupersync::Outcome::Cancelled(reason),
        Err(ReceiptWriteError::ArchiveBusy) => {
            asupersync::Outcome::Err(crate::recovery_state::receipt_publication_busy())
        }
    }
}

pub(crate) fn retry_receipt_archive_contention<T>(
    publication: Option<&ReceiptPublication<'_>>,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
    attempt: impl FnMut() -> Result<T, ReceiptWriteError>,
) -> Result<T, ReceiptWriteError> {
    let deadline = std::time::Instant::now() + crate::recovery_state::LOCK_TIMEOUT;
    // Keep other receipts of this process out from before the transaction until
    // its publication is sealed. Without this, four in five contended receipts
    // found the lock taken again at commit and threw their work away.
    let turn = match publication {
        Some(publication) => {
            publication.wait_for_turn(crate::recovery_state::LOCK_TIMEOUT, checkpoint)?
        }
        None => None,
    };
    retry_receipt_while_archive_busy(publication, turn.as_ref(), deadline, checkpoint, attempt)
}

/// Run `attempt` until it no longer finds the archive lock held, or `deadline`
/// passes. `turn` is the caller's place among this process's publishers.
fn retry_receipt_while_archive_busy<T>(
    publication: Option<&ReceiptPublication<'_>>,
    turn: Option<&Turn>,
    deadline: std::time::Instant,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
    mut attempt: impl FnMut() -> Result<T, ReceiptWriteError>,
) -> Result<T, ReceiptWriteError> {
    if let (Some(publication), None) = (publication, turn) {
        // The line did not reach us in time. A transaction started while the
        // lock is held would occupy the SQLite writer only to be rolled back,
        // and make every wait behind it run out as well.
        publication.wait_for_lock(std::time::Duration::ZERO, checkpoint)?;
    }
    loop {
        let result = attempt();
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let (Err(ReceiptWriteError::ArchiveBusy), Some(publication)) = (&result, publication)
        else {
            return result;
        };
        if remaining.is_zero() {
            return result;
        }
        // The failed attempt has rolled back and released its SQLite writer.
        // While waiting, stop as soon as the request loses liveness.
        publication.wait_for_lock(remaining, checkpoint)?;
    }
}

/// A body-free, durable delivery event for one inbox recipient.
///
/// `seq` is a recipient-local cursor, not a message identifier. Consumers
/// must persist it only after processing the matching event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxDeliveryEvent {
    pub seq: i64,
    pub message_id: i64,
    pub kind: String,
    pub delivered_ts: i64,
    pub subject: String,
    pub sender_name: String,
    pub importance: String,
    pub ack_required: bool,
}

/// One oldest-first cursor page from [`inbox_delivery_events_from_conn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxDeliveryEventPage {
    pub events: Vec<InboxDeliveryEvent>,
    /// Persist after processing this page, even when it contains no events.
    /// An exhausted page advances through invisible candidates to its tail.
    pub next_cursor: i64,
    pub has_more: bool,
    pub oldest_available_cursor: Option<i64>,
    pub tail_cursor: i64,
}

/// Starting position for a durable recipient monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxEventPosition {
    /// Read events after the last processed cursor, or bootstrap from retained history.
    After(Option<i64>),
    /// Observe the current tail without consuming event payloads.
    Now,
}

impl From<Option<i64>> for InboxEventPosition {
    fn from(after: Option<i64>) -> Self {
        Self::After(after)
    }
}

/// One immutable observation that a message-specific recipient signal was
/// written to a delivery route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDeliverySignalReceipt {
    pub delivery_route: String,
    pub signal_path_digest: String,
    pub observed_ts: i64,
}

/// Per-recipient delivery facts for one persisted message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDeliveryRecipientReceipt {
    pub recipient: String,
    pub kind: String,
    pub acknowledged_ts: Option<i64>,
    pub signal_receipts: Vec<MessageDeliverySignalReceipt>,
}

/// A message-ID-bound view of durable persistence, signal observations, and
/// acknowledgement state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDeliveryReceipt {
    pub message_id: i64,
    pub project_id: i64,
    pub persisted_ts: i64,
    pub recipients: Vec<MessageDeliveryRecipientReceipt>,
    /// The project shared-mailbox delivery (GH#282) and each visible agent's
    /// read/ack state, when the message was addressed to the project.
    pub project_mailbox: Option<crate::project_mailbox::ProjectMailboxDeliveryReceipt>,
}

/// A cursor condition is explicit so monitor clients never confuse retention
/// loss or an invalid future position with a valid empty page.
#[derive(Debug, thiserror::Error)]
pub enum InboxDeliveryEventError {
    #[error("inbox delivery cursor {after} expired; oldest available cursor is {oldest_available}")]
    CursorExpired { after: i64, oldest_available: i64 },
    #[error("inbox delivery cursor {after} is ahead of durable tail {tail}")]
    CursorAhead { after: i64, tail: i64 },
    #[error("inbox delivery event query failed: {0}")]
    Database(#[from] DbError),
}

/// Append one successful signal observation for an exact message-recipient
/// pair.
///
/// `INSERT OR IGNORE` makes a retry idempotent without overwriting the
/// first durable observation or creating a second receipt.
pub fn append_message_delivery_signal_receipt(
    conn: &DbConn,
    message_id: i64,
    agent_id: i64,
    delivery_route: &str,
    signal_path_digest: &str,
    observed_ts: i64,
) -> Result<(), DbError> {
    conn.execute_sync(
        "INSERT OR IGNORE INTO message_delivery_signal_receipts \
             (message_id, agent_id, delivery_route, signal_path_digest, observed_ts) \
         SELECT ?, ?, ?, ?, ? \
         WHERE EXISTS (\
             SELECT 1 FROM message_recipients \
             WHERE message_id = ? AND agent_id = ?\
         )",
        &[
            Value::BigInt(message_id),
            Value::BigInt(agent_id),
            Value::Text(delivery_route.to_string()),
            Value::Text(signal_path_digest.to_string()),
            Value::BigInt(observed_ts),
            Value::BigInt(message_id),
            Value::BigInt(agent_id),
        ],
    )
    .map_err(|error| DbError::Sqlite(error.to_string()))?;

    let rows = conn
        .query_sync(
            "SELECT 1 FROM message_delivery_signal_receipts \
             WHERE message_id = ? AND agent_id = ? AND delivery_route = ? LIMIT 1",
            &[
                Value::BigInt(message_id),
                Value::BigInt(agent_id),
                Value::Text(delivery_route.to_string()),
            ],
        )
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    if rows.is_empty() {
        return Err(DbError::not_found(
            "MessageRecipient",
            format!("{message_id}:{agent_id}"),
        ));
    }

    Ok(())
}

/// Read persisted, signaled, and acknowledged facts for one exact message.
///
/// The mutable recipient `.signal` file is intentionally not read here: it is
/// a debounced latest-state hint that can point at another message. Only the
/// append-only receipt ledger establishes the `signaled` fact. Message,
/// direct-recipient, and shared-mailbox observations share one read snapshot
/// so a concurrent acknowledgement or lifecycle change cannot mix generations
/// of delivery facts. A caller's existing transaction remains owned by it.
pub fn message_delivery_receipt_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    message_id: i64,
) -> Result<MessageDeliveryReceipt, DbError> {
    with_read_snapshot(conn, || {
        message_delivery_receipt_in_snapshot(conn, project_id, message_id)
    })
}

fn message_delivery_receipt_in_snapshot(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    message_id: i64,
) -> Result<MessageDeliveryReceipt, DbError> {
    let message_rows = conn
        .query_sync(
            "SELECT id, project_id, created_ts FROM messages WHERE id = ? AND project_id = ? LIMIT 1",
            &[Value::BigInt(message_id), Value::BigInt(project_id)],
        )
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let message = message_rows
        .first()
        .ok_or_else(|| DbError::not_found("Message", message_id.to_string()))?;
    let persisted_ts = message
        .get_named("created_ts")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;

    let rows = conn
        .query_sync(
            "SELECT agent.name AS recipient, recipient.kind AS kind, recipient.ack_ts AS ack_ts, \
                    signal.delivery_route AS delivery_route, \
                    signal.signal_path_digest AS signal_path_digest, \
                    signal.observed_ts AS observed_ts \
             FROM message_recipients AS recipient \
             JOIN agents AS agent ON agent.id = recipient.agent_id \
             LEFT JOIN message_delivery_signal_receipts AS signal \
               ON signal.message_id = recipient.message_id AND signal.agent_id = recipient.agent_id \
             WHERE recipient.message_id = ? \
             ORDER BY recipient.agent_id ASC, signal.delivery_route ASC",
            &[Value::BigInt(message_id)],
        )
        .map_err(|error| DbError::Sqlite(error.to_string()))?;

    let mut recipients: Vec<MessageDeliveryRecipientReceipt> = Vec::new();
    for row in rows {
        let recipient: String = row
            .get_named("recipient")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let kind: String = row
            .get_named("kind")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        if recipients
            .last()
            .is_none_or(|previous| previous.recipient != recipient || previous.kind != kind)
        {
            let acknowledged_ts = row
                .get_named("ack_ts")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            recipients.push(MessageDeliveryRecipientReceipt {
                recipient: recipient.clone(),
                kind: kind.clone(),
                acknowledged_ts,
                signal_receipts: Vec::new(),
            });
        }

        let delivery_route: Option<String> = row
            .get_named("delivery_route")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let signal_path_digest: Option<String> = row
            .get_named("signal_path_digest")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let observed_ts: Option<i64> = row
            .get_named("observed_ts")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        if let (Some(delivery_route), Some(signal_path_digest), Some(observed_ts)) =
            (delivery_route, signal_path_digest, observed_ts)
            && let Some(current) = recipients.last_mut()
        {
            current.signal_receipts.push(MessageDeliverySignalReceipt {
                delivery_route,
                signal_path_digest,
                observed_ts,
            });
        }
    }

    let project_mailbox =
        crate::project_mailbox::project_mailbox_delivery_from_conn(conn, message_id)?;

    Ok(MessageDeliveryReceipt {
        message_id,
        project_id,
        persisted_ts,
        recipients,
        project_mailbox,
    })
}

/// The identities observed when an operator selects a message and its destination.
/// Thread keys are exact, project-scoped values, including standalone root IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageThreadMove {
    pub message_id: i64,
    pub source_project_slug: String,
    pub source_thread_id: String,
    pub target_project_slug: String,
    pub target_thread_id: String,
}

fn message_thread_exists(conn: &DbConn, project_id: i64, thread_id: &str) -> Result<bool, DbError> {
    let explicit = conn
        .query_sync(
            "SELECT id FROM messages WHERE project_id = ? AND thread_id = ? LIMIT 1",
            &[
                Value::BigInt(project_id),
                Value::Text(thread_id.to_string()),
            ],
        )
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    if !explicit.is_empty() {
        return Ok(true);
    }
    // Keep both probes indexed while the write transaction is held. Only the
    // exact decimal root ID aliases an unthreaded message; "007" stays distinct.
    let Some(root_id) = thread_id
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == thread_id)
    else {
        return Ok(false);
    };
    conn.query_sync(
        "SELECT id FROM messages WHERE id = ? AND project_id = ? \
         AND (thread_id IS NULL OR TRIM(thread_id) = '') LIMIT 1",
        &[Value::BigInt(root_id), Value::BigInt(project_id)],
    )
    .map(|rows| !rows.is_empty())
    .map_err(|error| DbError::Sqlite(error.to_string()))
}

/// Move a message only if its observed source and destination are still valid.
///
/// Scope checks, the immutable archive-thread ledger, and the live thread update
/// share one write transaction. Returns false for an already completed move so
/// the caller can retry publishing its recovery record after a filesystem error.
/// The caller must publish that record before reporting durable success.
pub fn update_message_thread_id(
    conn: &DbConn,
    request: &MessageThreadMove,
) -> Result<bool, DbError> {
    if request.message_id <= 0
        || request.source_project_slug.is_empty()
        || request.target_project_slug.is_empty()
        || request.source_thread_id.trim_matches(' ').is_empty()
        || request.target_thread_id.trim_matches(' ').is_empty()
    {
        return Err(DbError::invalid(
            "thread_move",
            "A message move requires its source and destination project and thread",
        ));
    }
    if request.source_project_slug != request.target_project_slug {
        return Err(DbError::invalid(
            "thread_project_mismatch",
            "Messages can only move between threads in the same project",
        ));
    }

    let transaction = SyncWriteTransaction::begin(conn)?;
    transaction.finish((|| {
        let rows = conn
            .query_sync(
                "SELECT m.project_id, m.thread_id, p.slug AS project_slug \
                 FROM messages m JOIN projects p ON p.id = m.project_id WHERE m.id = ?",
                &[Value::BigInt(request.message_id)],
            )
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let row = rows.first().ok_or_else(|| DbError::NotFound {
            entity: "Message",
            identifier: request.message_id.to_string(),
        })?;
        let project_slug: String = row
            .get_named("project_slug")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        if project_slug != request.source_project_slug {
            return Err(DbError::invalid(
                "thread_project_mismatch",
                "The selected message no longer belongs to the observed project",
            ));
        }
        let current_thread: Option<String> = row
            .get_named("thread_id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let current_key =
            crate::queries::canonical_thread_id(request.message_id, current_thread.as_deref());
        if current_key == request.target_thread_id {
            return Ok(false);
        }
        if current_key != request.source_thread_id {
            return Err(DbError::invalid(
                "thread_source_changed",
                "The message moved since it was selected; refresh and select it again",
            ));
        }
        let project_id: i64 = row
            .get_named("project_id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        if !message_thread_exists(conn, project_id, &request.target_thread_id)? {
            return Err(DbError::NotFound {
                entity: "Thread",
                identifier: format!("{project_slug}/{}", request.target_thread_id),
            });
        }
        crate::recovery_state::record_thread_assignment(
            conn,
            request.message_id,
            current_thread.as_deref(),
            &request.target_thread_id,
        )?;
        conn.execute_sync(
            "UPDATE messages SET thread_id = ? WHERE id = ?",
            &[
                Value::Text(request.target_thread_id.clone()),
                Value::BigInt(request.message_id),
            ],
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
        Ok(true)
    })())
}

pub fn fetch_inbox_rows_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    urgent_only: bool,
    unread_only: bool,
    ack_required_only: bool,
    since_ts: Option<i64>,
    limit: usize,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_inbox_rows_from_conn_impl(
        conn,
        project_id,
        agent_id,
        since_ts,
        limit,
        InboxFetchOptions {
            urgent_only,
            unread_only,
            ack_required_only,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::Full,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_inbox_metadata_rows_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    urgent_only: bool,
    unread_only: bool,
    ack_required_only: bool,
    since_ts: Option<i64>,
    limit: usize,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_inbox_rows_from_conn_impl(
        conn,
        project_id,
        agent_id,
        since_ts,
        limit,
        InboxFetchOptions {
            urgent_only,
            unread_only,
            ack_required_only,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::MetadataOnly,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_inbox_ack_overdue_rows_from_conn(
    conn: &DbConn,
    project_id: i64,
    agent_id: i64,
    urgent_only: bool,
    since_ts: Option<i64>,
    limit: usize,
    ack_overdue_before: i64,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_inbox_rows_from_conn_impl(
        conn,
        project_id,
        agent_id,
        since_ts,
        limit,
        InboxFetchOptions {
            urgent_only,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: Some(ack_overdue_before),
            topic: None,
            body_policy: InboxBodyPolicy::Full,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn fetch_inbox_ack_overdue_metadata_rows_from_conn(
    conn: &DbConn,
    project_id: i64,
    agent_id: i64,
    urgent_only: bool,
    since_ts: Option<i64>,
    limit: usize,
    ack_overdue_before: i64,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_inbox_rows_from_conn_impl(
        conn,
        project_id,
        agent_id,
        since_ts,
        limit,
        InboxFetchOptions {
            urgent_only,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: Some(ack_overdue_before),
            topic: None,
            body_policy: InboxBodyPolicy::MetadataOnly,
        },
    )
}

/// Whether inbox rows materialize `body_md` or metadata only.
#[derive(Clone, Copy)]
pub enum InboxBodyPolicy {
    Full,
    MetadataOnly,
}

/// Filter set for [`fetch_inbox_filtered_rows_from_conn`].
#[derive(Clone, Copy)]
pub struct InboxFetchOptions<'a> {
    pub urgent_only: bool,
    pub unread_only: bool,
    pub ack_required_only: bool,
    pub ack_overdue_before: Option<i64>,
    pub topic: Option<&'a str>,
    pub body_policy: InboxBodyPolicy,
}

/// Maximum final row count for a coherent priority inbox read.
pub const MAX_PRIORITY_INBOX_ROWS: usize = 1000;
/// Maximum source string bytes in a priority snapshot's selected payload.
/// Wire callers must also enforce this limit after JSON serialization.
pub const MAX_PRIORITY_INBOX_BYTES: usize = 4 * 1024 * 1024;
const PRIORITY_INBOX_ACK_OVERDUE_US: i64 = 30 * 60 * 1_000_000;

/// Robot inbox filters, in precedence order: urgent, overdue, all, unread.
#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub struct InboxPriorityOptions {
    pub urgent: bool,
    pub ack_overdue: bool,
    pub unread: bool,
    pub all: bool,
    pub limit: usize,
    pub include_bodies: bool,
}

/// One identity, priority cutoff and message window from one read snapshot.
#[derive(Debug)]
pub struct InboxPrioritySnapshot {
    pub project: crate::models::ProjectRow,
    /// Registration tokens are deliberately not loaded by this read surface.
    pub agent: crate::models::AgentRow,
    pub captured_ts: i64,
    pub ack_overdue_before: i64,
    pub rows: Vec<InboxRow>,
}

fn priority_inbox_sql_error(error: impl std::fmt::Display) -> DbError {
    DbError::Sqlite(error.to_string())
}

fn priority_inbox_bound_error() -> DbError {
    DbError::invalid(
        "inbox",
        "priority inbox snapshot exceeds its 4 MiB byte limit",
    )
}

/// Count the rows of `sql` and charge their `bytes` before their text is read.
///
/// One size per row, added up here: with bound values the engine answers a
/// `COUNT(*)` or `SUM(...)` over a key and a second condition by reading the
/// whole table (br-nk0bk).
fn priority_inbox_preflight(
    conn: &impl crate::pool::SyncQuery,
    sql: &str,
    params: &[Value],
    bytes: &mut i64,
) -> Result<usize, DbError> {
    let rows = conn
        .query_sync(sql, params)
        .map_err(priority_inbox_sql_error)?;
    for row in &rows {
        let size = row
            .get_named::<i64>("bytes")
            .map_err(priority_inbox_sql_error)?;
        *bytes = bytes
            .checked_add(size)
            .filter(|_| size >= 0)
            .filter(|total| *total <= i64::try_from(MAX_PRIORITY_INBOX_BYTES).unwrap_or(i64::MAX))
            .ok_or_else(priority_inbox_bound_error)?;
    }
    Ok(rows.len())
}

fn priority_inbox_identity(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    bytes: &mut i64,
) -> Result<(crate::models::ProjectRow, crate::models::AgentRow), DbError> {
    let project_params = [Value::BigInt(project_id)];
    if priority_inbox_preflight(
        conn,
        "SELECT COALESCE(length(CAST(slug AS BLOB)),0) + COALESCE(length(CAST(human_key AS BLOB)),0) AS bytes FROM projects WHERE id = ?",
        &project_params,
        bytes,
    )? != 1
    {
        return Err(DbError::not_found("Project", project_id.to_string()));
    }
    let projects = conn
        .query_sync(
            "SELECT id, slug, human_key, created_at FROM projects WHERE id = ?",
            &project_params,
        )
        .map_err(priority_inbox_sql_error)?;
    let row = projects
        .first()
        .ok_or_else(|| DbError::not_found("Project", project_id.to_string()))?;
    let project = crate::models::ProjectRow {
        id: Some(row.get_named("id").map_err(priority_inbox_sql_error)?),
        slug: row.get_named("slug").map_err(priority_inbox_sql_error)?,
        human_key: row
            .get_named("human_key")
            .map_err(priority_inbox_sql_error)?,
        created_at: row
            .get_named("created_at")
            .map_err(priority_inbox_sql_error)?,
    };
    let agent_params = [Value::BigInt(agent_id), Value::BigInt(project_id)];
    if priority_inbox_preflight(
        conn,
        "SELECT COALESCE(length(CAST(name AS BLOB)),0) + COALESCE(length(CAST(program AS BLOB)),0) + COALESCE(length(CAST(model AS BLOB)),0) + COALESCE(length(CAST(task_description AS BLOB)),0) + COALESCE(length(CAST(attachments_policy AS BLOB)),0) + COALESCE(length(CAST(contact_policy AS BLOB)),0) AS bytes FROM agents WHERE id = ? AND project_id = ?",
        &agent_params,
        bytes,
    )? != 1
    {
        return Err(DbError::not_found(
            "Agent",
            format!("{project_id}:{agent_id}"),
        ));
    }
    let agents = conn.query_sync(
        "SELECT id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy, reaper_exempt, retired_at FROM agents WHERE id = ? AND project_id = ?",
        &agent_params).map_err(priority_inbox_sql_error)?;
    let row = agents
        .first()
        .ok_or_else(|| DbError::not_found("Agent", agent_id.to_string()))?;
    let agent = crate::models::AgentRow {
        id: Some(row.get_named("id").map_err(priority_inbox_sql_error)?),
        project_id: row
            .get_named("project_id")
            .map_err(priority_inbox_sql_error)?,
        name: row.get_named("name").map_err(priority_inbox_sql_error)?,
        program: row.get_named("program").map_err(priority_inbox_sql_error)?,
        model: row.get_named("model").map_err(priority_inbox_sql_error)?,
        task_description: row
            .get_named("task_description")
            .map_err(priority_inbox_sql_error)?,
        inception_ts: row
            .get_named("inception_ts")
            .map_err(priority_inbox_sql_error)?,
        last_active_ts: row
            .get_named("last_active_ts")
            .map_err(priority_inbox_sql_error)?,
        attachments_policy: row
            .get_named("attachments_policy")
            .map_err(priority_inbox_sql_error)?,
        contact_policy: row
            .get_named("contact_policy")
            .map_err(priority_inbox_sql_error)?,
        reaper_exempt: row
            .get_named("reaper_exempt")
            .map_err(priority_inbox_sql_error)?,
        registration_token: None,
        retired_at: row
            .get_named("retired_at")
            .map_err(priority_inbox_sql_error)?,
    };
    if project.id != Some(project_id)
        || agent.id != Some(agent_id)
        || agent.project_id != project_id
    {
        return Err(DbError::Internal(
            "priority inbox identity changed inside its snapshot".into(),
        ));
    }
    Ok((project, agent))
}

fn priority_inbox_bucket(row: &InboxRow, ack_overdue_before: i64) -> u8 {
    if matches!(row.message.importance.as_str(), "urgent" | "high") && row.read_ts.is_none() {
        1
    } else if priority_inbox_ack_overdue(row, ack_overdue_before) {
        2
    } else if row.message.ack_required == 1 && row.ack_ts.is_none() && row.read_ts.is_none() {
        3
    } else if row.read_ts.is_none() {
        4
    } else if row.message.ack_required == 1 && row.ack_ts.is_none() {
        5
    } else {
        6
    }
}

fn priority_inbox_ack_overdue(row: &InboxRow, ack_overdue_before: i64) -> bool {
    row.message.ack_required == 1
        && row.ack_ts.is_none()
        && row.message.created_ts < ack_overdue_before
}

fn priority_inbox_windows(
    options: InboxPriorityOptions,
    ack_overdue_before: i64,
) -> Vec<InboxFetchOptions<'static>> {
    let base = InboxFetchOptions {
        urgent_only: false,
        unread_only: false,
        ack_required_only: false,
        ack_overdue_before: None,
        topic: None,
        body_policy: InboxBodyPolicy::MetadataOnly,
    };
    let urgent = InboxFetchOptions {
        urgent_only: true,
        unread_only: true,
        ..base
    };
    let overdue = InboxFetchOptions {
        ack_overdue_before: Some(ack_overdue_before),
        ..base
    };
    if options.urgent {
        return vec![urgent];
    }
    if options.ack_overdue {
        return vec![
            InboxFetchOptions {
                ack_overdue_before: Some(ack_overdue_before),
                ..urgent
            },
            overdue,
        ];
    }
    let mut windows = vec![
        urgent,
        overdue,
        InboxFetchOptions {
            ack_required_only: true,
            unread_only: true,
            ..base
        },
        InboxFetchOptions {
            unread_only: true,
            ..base
        },
    ];
    if options.all || !options.unread {
        windows.push(InboxFetchOptions {
            ack_required_only: true,
            ..base
        });
    }
    if options.all {
        windows.push(base);
    }
    windows
}

fn priority_inbox_hydrate(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    candidates: Vec<InboxRow>,
    include_bodies: bool,
    bytes: &mut i64,
) -> Result<Vec<InboxRow>, DbError> {
    let body = if include_bodies { "m.body_md" } else { "''" };
    for chunk in candidates.chunks(256) {
        let mut params = vec![Value::Text(UNKNOWN_SENDER_DISPLAY.to_string())];
        for row in chunk {
            params.push(Value::BigInt(row.message.id.ok_or_else(|| {
                DbError::Internal("priority candidate has no ID".into())
            })?));
            *bytes = bytes
                .checked_add(
                    i64::try_from(row.kind.len()).map_err(|_| priority_inbox_bound_error())?,
                )
                .ok_or_else(priority_inbox_bound_error)?;
        }
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let count = priority_inbox_preflight(
            conn,
            &format!(
                "SELECT COALESCE(length(CAST(m.subject AS BLOB)),0) + COALESCE(length(CAST(m.thread_id AS BLOB)),0) + COALESCE(length(CAST(m.topic AS BLOB)),0) + COALESCE(length(CAST(m.importance AS BLOB)),0) + COALESCE(length(CAST(m.recipients_json AS BLOB)),0) + COALESCE(length(CAST(m.attachments AS BLOB)),0) + COALESCE(length(CAST({body} AS BLOB)),0) + length(CAST(COALESCE((SELECT a.name FROM agents a WHERE a.id = m.sender_id), ?) AS BLOB)) AS bytes FROM messages m WHERE m.id IN ({placeholders})"
            ),
            &params,
            bytes,
        )?;
        if count != chunk.len() {
            return Err(DbError::Internal(
                "priority inbox selection changed inside its snapshot".into(),
            ));
        }
    }
    inbox::hydrate_priority_rows(
        conn,
        project_id,
        candidates,
        if include_bodies {
            InboxBodyPolicy::Full
        } else {
            InboxBodyPolicy::MetadataOnly
        },
    )
}

/// Read an actionable inbox without receipt, activity or notification writes.
///
/// Every candidate window, identity lookup and final hydration shares one
/// snapshot and one acknowledgment cutoff. Each bucket contributes at most
/// the requested limit; older urgent or pending-ack mail cannot be displaced
/// by a history of newer ordinary messages. Only final rows load display
/// metadata or bodies, after their aggregate byte preflight.
pub fn priority_inbox_snapshot_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    options: InboxPriorityOptions,
) -> Result<InboxPrioritySnapshot, DbError> {
    if options.limit == 0 || options.limit > MAX_PRIORITY_INBOX_ROWS {
        return Err(DbError::invalid(
            "limit",
            "priority inbox limit must be between 1 and 1000",
        ));
    }
    if project_id <= 0 || agent_id <= 0 {
        return Err(DbError::invalid(
            "identity",
            "priority inbox requires persisted project and agent IDs",
        ));
    }
    with_read_snapshot(conn, || {
        let mut bytes = 0;
        let (project, agent) = priority_inbox_identity(conn, project_id, agent_id, &mut bytes)?;
        let captured_ts = crate::now_micros();
        let ack_overdue_before = captured_ts.saturating_sub(PRIORITY_INBOX_ACK_OVERDUE_US);
        let mut selected = std::collections::BTreeMap::new();
        for filters in priority_inbox_windows(options, ack_overdue_before) {
            let direct = inbox::fetch_direct_with_policy(
                conn,
                project_id,
                agent_id,
                None,
                options.limit,
                filters,
                true,
            )?;
            let shared = crate::project_mailbox::fetch_project_mailbox_rows_with_policy(
                conn,
                project_id,
                agent_id,
                None,
                options.limit,
                filters,
                true,
            )?;
            for row in crate::project_mailbox::merge_inbox_rows(direct, shared, options.limit) {
                let id = row.message.id.filter(|id| *id > 0).ok_or_else(|| {
                    DbError::Internal("priority inbox candidate has no persisted ID".into())
                })?;
                if row.message.project_id != project_id {
                    return Err(DbError::Internal(
                        "priority inbox candidate belongs to another project".into(),
                    ));
                }
                selected.entry(id).or_insert(row);
            }
        }
        let rank = |row: &InboxRow| {
            (
                priority_inbox_bucket(row, ack_overdue_before),
                std::cmp::Reverse(row.message.created_ts),
                std::cmp::Reverse(row.message.id),
            )
        };
        let mut rows = selected
            .into_values()
            .filter(|row| {
                let bucket = priority_inbox_bucket(row, ack_overdue_before);
                if options.urgent {
                    bucket == 1
                } else if options.ack_overdue {
                    priority_inbox_ack_overdue(row, ack_overdue_before)
                } else if options.all {
                    true
                } else if options.unread {
                    bucket <= 4
                } else {
                    bucket <= 5
                }
            })
            .collect::<Vec<_>>();
        rows.sort_unstable_by_key(rank);
        rows.truncate(options.limit);
        let mut rows =
            priority_inbox_hydrate(conn, project_id, rows, options.include_bodies, &mut bytes)?;
        rows.sort_unstable_by_key(rank);
        Ok(InboxPrioritySnapshot {
            project,
            agent,
            captured_ts,
            ack_overdue_before,
            rows,
        })
    })
}

/// Fetch inbox rows with the complete filter set used by the MCP tool.
pub fn fetch_inbox_filtered_rows_from_conn(
    conn: &DbConn,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_inbox_rows_from_conn_impl(conn, project_id, agent_id, since_ts, limit, options)
}

/// The request-aware inbox lane stops between bounded SQL pages when its
/// dispatch context is cancelled. It never returns a partial inbox window.
pub(crate) fn fetch_inbox_filtered_rows_with_cx(
    cx: &asupersync::Cx,
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> asupersync::Outcome<Vec<InboxRow>, DbError> {
    let checked = inbox::CancellableRead::new(conn, cx);
    let result =
        fetch_inbox_rows_from_conn_impl(&checked, project_id, agent_id, since_ts, limit, options);
    checked.finish(result)
}

fn fetch_inbox_rows_from_conn_impl(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    let _ = conn.execute_raw("PRAGMA busy_timeout = 250");
    with_read_snapshot(conn, || {
        let direct = inbox::fetch_direct(conn, project_id, agent_id, since_ts, limit, options)?;
        // Once the direct lane fills the global window, older shared mail
        // cannot enter it. Without this bound, even one old shared delivery
        // makes a five-message inbox read traverse the entire project history
        // looking for five shared messages (GH#374). Keep the boundary
        // timestamp inclusive: a shared row with a higher ID at the same time
        // can still displace the oldest direct row. A partial direct window
        // supplies no bound, so sparse mailboxes remain complete.
        let shared_since = direct
            .last()
            .filter(|_| direct.len() == limit)
            .and_then(|row| row.message.created_ts.checked_sub(1))
            .map_or(since_ts, |floor| {
                Some(since_ts.map_or(floor, |ts| ts.max(floor)))
            });
        let shared = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
            conn,
            project_id,
            agent_id,
            shared_since,
            limit,
            options,
        )?;
        Ok(crate::project_mailbox::merge_inbox_rows(
            direct, shared, limit,
        ))
    })
}

#[cfg(test)]
fn reference_inbox_rows_from_conn_impl(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    let _ = conn.execute_raw("PRAGMA busy_timeout = 250");
    let body_select = match options.body_policy {
        InboxBodyPolicy::Full => "m.body_md",
        InboxBodyPolicy::MetadataOnly => "'' AS body_md",
    };

    let mut sql = format!(
        "SELECT m.id, m.project_id, m.sender_id, m.thread_id, m.topic, m.subject, {body_select}, \
                m.importance, m.ack_required, m.created_ts, m.recipients_json, m.attachments, \
                r.kind, COALESCE(s.name, '{UNKNOWN_SENDER_DISPLAY}') AS sender_name, r.read_ts, r.ack_ts \
         FROM message_recipients r \
         JOIN messages m ON m.id = r.message_id \
         LEFT JOIN agents s ON s.id = m.sender_id \
         WHERE r.agent_id = ? AND m.project_id = ?"
    );

    let mut params = vec![Value::BigInt(agent_id), Value::BigInt(project_id)];
    if options.urgent_only {
        sql.push_str(" AND m.importance IN ('high', 'urgent')");
    }
    if options.unread_only {
        sql.push_str(" AND r.read_ts IS NULL");
    }
    if options.ack_required_only {
        sql.push_str(" AND m.ack_required = 1 AND r.ack_ts IS NULL");
    }
    if let Some(threshold) = options.ack_overdue_before {
        sql.push_str(" AND m.ack_required = 1 AND r.ack_ts IS NULL AND m.created_ts < ?");
        params.push(Value::BigInt(threshold));
    }
    if let Some(ts) = since_ts {
        sql.push_str(" AND m.created_ts > ?");
        params.push(Value::BigInt(ts));
    }
    if let Some(topic) = options.topic {
        sql.push_str(" AND m.topic = ? COLLATE NOCASE");
        params.push(Value::Text(topic.to_string()));
    }

    let limit_i64 =
        i64::try_from(limit).map_err(|_| DbError::invalid("limit", "limit exceeds i64::MAX"))?;
    sql.push_str(" ORDER BY m.created_ts DESC LIMIT ?");
    params.push(Value::BigInt(limit_i64));

    let rows = conn
        .query_sync(&sql, &params)
        .map_err(|e| DbError::Sqlite(e.to_string()))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row
            .get_named("id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let project_id: i64 = row
            .get_named("project_id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let sender_id: i64 = row
            .get_named("sender_id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let thread_id: Option<String> = row
            .get_named("thread_id")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let topic: Option<String> = row
            .get_named("topic")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let subject: String = row
            .get_named("subject")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let body_md: String = row
            .get_named("body_md")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let importance: String = row
            .get_named("importance")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let ack_required: i64 = row
            .get_named("ack_required")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let created_ts: i64 = row
            .get_named("created_ts")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let recipients_json: String = row
            .get_named("recipients_json")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let attachments: String = row
            .get_named("attachments")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let kind: String = row
            .get_named("kind")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let sender_name: String = row
            .get_named("sender_name")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let read_ts: Option<i64> = row
            .get_named("read_ts")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let ack_ts: Option<i64> = row
            .get_named("ack_ts")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;

        out.push(InboxRow {
            message: MessageRow {
                id: Some(id),
                project_id,
                sender_id,
                thread_id,
                topic,
                subject,
                body_md,
                importance,
                ack_required,
                created_ts,
                recipients_json,
                attachments,
            },
            kind,
            sender_name,
            read_ts,
            ack_ts,
        });
    }

    // GH#282: the agent's view of its project's shared mailbox, under the same
    // filters, merged into one newest-first window.
    let shared = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
        conn, project_id, agent_id, since_ts, limit, options,
    )?;
    Ok(crate::project_mailbox::merge_inbox_rows(out, shared, limit))
}

/// Read an append-only, recipient-scoped inbox delivery page.
///
/// This intentionally does not inspect `read_ts`: marking mail read changes a
/// snapshot but never changes which delivery events a monitor must observe.
/// Rows are ordered oldest-first so a consumer can safely persist
/// `next_cursor` after processing each page.
pub fn inbox_delivery_events_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    position: impl Into<InboxEventPosition>,
    limit: usize,
) -> Result<InboxDeliveryEventPage, InboxDeliveryEventError> {
    // Range, direct events and shared visibility are one observation. A
    // peer commit between those queries must not advance next_cursor past
    // our advertised tail, remove retained events, or mix membership eras.
    // The inner result preserves typed cursor errors; the outer result
    // admits/cleans up only our nested read scope, including on error.
    with_read_snapshot(conn, || {
        Ok(inbox_delivery_events_in_snapshot(
            conn,
            project_id,
            agent_id,
            position.into(),
            limit,
        ))
    })
    .map_err(InboxDeliveryEventError::Database)?
}

fn inbox_delivery_events_in_snapshot(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    position: InboxEventPosition,
    limit: usize,
) -> Result<InboxDeliveryEventPage, InboxDeliveryEventError> {
    if limit == 0 {
        return Err(InboxDeliveryEventError::Database(DbError::invalid(
            "limit",
            "inbox event limit must be at least 1",
        )));
    }
    let limit_with_probe = limit.checked_add(1).ok_or_else(|| {
        InboxDeliveryEventError::Database(DbError::invalid(
            "limit",
            "inbox event limit is too large",
        ))
    })?;
    i64::try_from(limit_with_probe).map_err(|_| {
        InboxDeliveryEventError::Database(DbError::invalid(
            "limit",
            "inbox event limit exceeds i64::MAX",
        ))
    })?;

    // Retained bounds are metadata, never proof of loss: gaps in global seq
    // usually belong to other recipients. Probe each indexed scope separately
    // so a tail poll does not aggregate unrelated delivery history.
    let oldest_available_cursor =
        inbox::first_retained_delivery_cursor(conn, project_id, agent_id, None)
            .map_err(InboxDeliveryEventError::Database)?;

    let mut tail_cursor = 0;
    let mut pruned_through_cursor = 0;
    for (scope, scope_id) in [("agent", agent_id), ("project", project_id)] {
        let rows = conn
            .query_sync(
                "SELECT tail_seq AS tail_cursor, pruned_through_seq AS pruned_through_cursor \
                 FROM inbox_delivery_cursor_state \
                 WHERE project_id = ?1 AND scope = ?2 AND scope_id = ?3",
                &[
                    Value::BigInt(project_id),
                    Value::Text(scope.to_string()),
                    Value::BigInt(scope_id),
                ],
            )
            .map_err(|error| {
                InboxDeliveryEventError::Database(DbError::Sqlite(error.to_string()))
            })?;
        if let Some(row) = rows.first() {
            let tail = row.get_named::<i64>("tail_cursor").map_err(|error| {
                InboxDeliveryEventError::Database(DbError::Sqlite(error.to_string()))
            })?;
            tail_cursor = tail_cursor.max(tail);
            // Only the recipient's loss watermark proves that this viewer
            // missed an event. Invisible project deliveries cannot expire it.
            if scope == "agent" {
                pruned_through_cursor =
                    row.get_named::<i64>("pruned_through_cursor")
                        .map_err(|error| {
                            InboxDeliveryEventError::Database(DbError::Sqlite(error.to_string()))
                        })?;
            }
        }
    }

    if let InboxEventPosition::After(Some(after)) = position {
        // AFTER is the last processed event, so losing that event is harmless.
        // Only a later lost event expires it. The watermark also catches holes
        // inside retained history, even while another recipient keeps seq 1.
        // Shared losses are recorded only for viewers eligible at deletion;
        // an unrelated project delivery cannot expire a newcomer's cursor.
        if after < pruned_through_cursor {
            return Err(InboxDeliveryEventError::CursorExpired {
                after,
                // The error advertises a safe resume floor. The page's oldest
                // retained event can precede a hole and cause an expiry loop.
                // At the i64 ceiling, position_now is the recovery operation.
                oldest_available: pruned_through_cursor.saturating_add(1),
            });
        }
        if after > tail_cursor {
            return Err(InboxDeliveryEventError::CursorAhead {
                after,
                tail: tail_cursor,
            });
        }
    }

    // Even an empty page must establish that the shared schema is readable.
    // The ledger bounds and both scoped watermarks belong to this snapshot,
    // so a monitor already at its tail has no candidate events to inspect.
    let cursor = match position {
        InboxEventPosition::After(after) if after != Some(tail_cursor) => after.unwrap_or(0),
        InboxEventPosition::Now | InboxEventPosition::After(_) => {
            inbox::delivery_event_shared_schema(conn).map_err(InboxDeliveryEventError::Database)?;
            inbox::validate_delivery_cursor_tail(conn, project_id, agent_id, tail_cursor)
                .map_err(InboxDeliveryEventError::Database)?;
            return Ok(InboxDeliveryEventPage {
                events: Vec::new(),
                next_cursor: tail_cursor,
                has_more: false,
                oldest_available_cursor,
                tail_cursor,
            });
        }
    };
    let mut events =
        inbox::fetch_delivery_events(conn, project_id, agent_id, cursor, limit_with_probe)
            .map_err(InboxDeliveryEventError::Database)?;
    if let Some(event) = events.last()
        && event.seq > tail_cursor
    {
        return Err(InboxDeliveryEventError::Database(DbError::Internal(
            format!(
                "retained inbox delivery {} exceeds durable tail {tail_cursor}",
                event.seq
            ),
        )));
    }
    let has_more = events.len() > limit;
    let next_unreturned = if has_more {
        events.pop().map(|event| event.seq)
    } else {
        None
    };
    let last_delivered = events.last().map_or(cursor, |event| event.seq);
    // Bootstrap can see retained events below a later retention hole. Once
    // every visible event through the hole is returned, resume at its floor.
    // If another retained event still precedes it, report the actual position:
    // resuming can signal expiry, but must never silently skip that event.
    let next_cursor = if !has_more {
        // No unreturned visible event remains in either scoped lane. Consume
        // trailing invisible/orphan candidates too, or every subsequent poll
        // repeats their hydration without ever reaching the empty-tail path.
        // Visibility is evaluated when the page is read: hidden shared events
        // are already skipped between visible events, and a later policy
        // change does not retroactively insert them behind a consumed cursor.
        // Invisible and orphaned keys can also expose a damaged watermark;
        // checking only the hydrated events would miss those contradictions.
        inbox::validate_delivery_cursor_tail(conn, project_id, agent_id, tail_cursor)
            .map_err(InboxDeliveryEventError::Database)?;
        tail_cursor
    } else if next_unreturned.is_some_and(|seq| seq <= pruned_through_cursor) {
        last_delivered
    } else {
        last_delivered.max(pruned_through_cursor)
    };

    Ok(InboxDeliveryEventPage {
        events,
        next_cursor,
        has_more,
        oldest_available_cursor,
        tail_cursor,
    })
}

/// Fetch inbox rows using a short-lived synchronous FrankenSQLite connection.
#[allow(clippy::too_many_arguments)]
pub fn fetch_inbox_sync_by_ids(
    sqlite_path: &str,
    project_id: i64,
    agent_id: i64,
    urgent_only: bool,
    unread_only: bool,
    ack_required_only: bool,
    since_ts: Option<i64>,
    limit: usize,
) -> Result<Vec<InboxRow>, DbError> {
    let conn = if sqlite_path == ":memory:" {
        DbConn::open_memory()
    } else {
        DbConn::open_file(sqlite_path)
    }
    .map_err(|e| DbError::Sqlite(e.to_string()))?;

    let result = fetch_inbox_rows_from_conn(
        &conn,
        project_id,
        agent_id,
        urgent_only,
        unread_only,
        ack_required_only,
        since_ts,
        limit,
    );

    crate::close_db_conn(conn, "fetch_inbox_sync_by_ids connection");
    result
}

fn open_sync_conn(sqlite_path: &str) -> Result<DbConn, DbError> {
    let conn = if sqlite_path == ":memory:" {
        DbConn::open_memory()
    } else {
        DbConn::open_file(sqlite_path.to_string())
    }
    .map_err(|e| DbError::Sqlite(e.to_string()))?;

    // br-ovy6e: keep in lockstep with the runtime pragma bundles. These
    // blocking helpers serve UI loops and dispatch-adjacent sync paths, so
    // they must not out-sleep the 30s ecosystem client deadline.
    let _ = conn.execute_raw(&format!(
        "PRAGMA busy_timeout = {}",
        mcp_agent_mail_core::config::DB_RUNTIME_BUSY_TIMEOUT_MS
    ));
    Ok(conn)
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

/// `column = ?` for one value, `column IN (?,…)` for more. In an UPDATE the
/// engine takes five times as long to find the one row through `IN (?)`.
fn is_one_of(column: &str, count: usize) -> String {
    if count == 1 {
        format!("{column} = ?")
    } else {
        format!("{column} IN ({})", placeholders(count))
    }
}

fn is_missing_inbox_stats_table_error(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    lowered.contains("no such table") && lowered.contains("inbox_stats")
}

#[derive(Debug, Clone, Copy)]
struct SyncAgentInboxStatsRebuild {
    total_count: i64,
    unread_count: i64,
    ack_pending_count: i64,
    last_message_ts: Option<i64>,
}

fn compute_agent_inbox_stats_sync(
    conn: &DbConn,
    agent_id: i64,
) -> Result<Option<SyncAgentInboxStatsRebuild>, DbError> {
    // Match the async rebuild's PK JOIN instead of repeating message
    // subqueries. The inner join still excludes orphan recipient rows.
    let sql = "\
        SELECT \
            COUNT(*) AS total_count, \
            SUM(CASE WHEN mr.read_ts IS NULL THEN 1 ELSE 0 END) AS unread_count, \
            SUM(CASE WHEN mr.ack_ts IS NULL AND m.ack_required = 1 \
                THEN 1 ELSE 0 END) AS ack_pending_count, \
            MAX(m.created_ts) AS last_message_ts \
        FROM message_recipients mr \
        JOIN messages m ON m.id = mr.message_id \
        WHERE mr.agent_id = ?";
    let rows = conn
        .query_sync(sql, &[Value::BigInt(agent_id)])
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
    let row = rows.first().ok_or_else(|| {
        DbError::Internal(format!(
            "inbox_stats rebuild returned no aggregate row for agent_id={agent_id}"
        ))
    })?;
    let total_count = row.get_named::<i64>("total_count").unwrap_or(0);
    if total_count == 0 {
        return Ok(None);
    }
    Ok(Some(SyncAgentInboxStatsRebuild {
        total_count,
        unread_count: row.get_named::<i64>("unread_count").unwrap_or(0),
        ack_pending_count: row.get_named::<i64>("ack_pending_count").unwrap_or(0),
        last_message_ts: row.get_named::<i64>("last_message_ts").ok(),
    }))
}

fn insert_agent_inbox_stats_sync(
    conn: &DbConn,
    agent_id: i64,
    stats: SyncAgentInboxStatsRebuild,
) -> Result<(), DbError> {
    let sql = "INSERT INTO inbox_stats \
         (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
         VALUES (?, ?, ?, ?, ?)";
    let last_message_ts = stats.last_message_ts.map_or(Value::Null, Value::BigInt);
    conn.execute_sync(
        sql,
        &[
            Value::BigInt(agent_id),
            Value::BigInt(stats.total_count),
            Value::BigInt(stats.unread_count),
            Value::BigInt(stats.ack_pending_count),
            last_message_ts,
        ],
    )
    .map(|_| ())
    .map_err(|e| DbError::Sqlite(e.to_string()))
}

fn rebuild_agent_inbox_stats_sync(conn: &DbConn, agent_id: i64) -> Result<(), DbError> {
    let params = [Value::BigInt(agent_id)];
    match conn.execute_sync("DELETE FROM inbox_stats WHERE agent_id = ?", &params) {
        Ok(_) => {}
        Err(err) => {
            let message = err.to_string();
            if is_missing_inbox_stats_table_error(&message) {
                return Ok(());
            }
            return Err(DbError::Sqlite(message));
        }
    }

    let Some(stats) = compute_agent_inbox_stats_sync(conn, agent_id)? else {
        return Ok(());
    };
    match insert_agent_inbox_stats_sync(conn, agent_id, stats) {
        Ok(()) => Ok(()),
        Err(err) => {
            let message = err.to_string();
            if is_missing_inbox_stats_table_error(&message) {
                Ok(())
            } else {
                Err(DbError::Sqlite(message))
            }
        }
    }
}

/// How much an agent's `inbox_stats` row says it has yet to read and to
/// acknowledge.
///
/// Every receipt used to recount the agent's whole inbox, while all other
/// writers waited: 10 ms per transaction after eight minutes with 60 agents,
/// and more with every message (br-kp1in.13). Every start recounts, and each
/// write since then keeps the row exact, so a receipt only has to take itself
/// off. `None` and `false` below mean that the caller has to recount.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenInboxCounts {
    unread: i64,
    ack_pending: i64,
}

impl OpenInboxCounts {
    /// Read them in the transaction that writes the receipts, but before it does.
    fn read(conn: &DbConn, agent_id: i64) -> Option<Self> {
        let rows = conn
            .query_sync(
                "SELECT unread_count, ack_pending_count FROM inbox_stats WHERE agent_id = ?",
                &[Value::BigInt(agent_id)],
            )
            .ok()?;
        let row = rows.first()?;
        Some(Self {
            unread: row.get_named("unread_count").ok()?,
            ack_pending: row.get_named("ack_pending_count").ok()?,
        })
    }

    /// Take receipts off, unless the row cannot have counted them.
    fn without(self, read: i64, acknowledged: i64) -> Option<Self> {
        (self.unread >= read && self.ack_pending >= acknowledged).then(|| Self {
            unread: self.unread - read,
            ack_pending: self.ack_pending - acknowledged,
        })
    }

    /// What is left once the agent has read this message and, if `acknowledge`,
    /// acknowledged it. Call it before the receipt is written.
    pub(crate) fn after_receipt(
        conn: &DbConn,
        agent_id: i64,
        message_id: i64,
        acknowledge: bool,
    ) -> Option<Self> {
        let counts = Self::read(conn, agent_id)?;
        let receipts = direct_read_receipts(conn, agent_id, &[message_id]).ok()?;
        let Some((read_ts, ack_ts)) = receipts.get(&message_id) else {
            // Shared mail is not part of these counts.
            return Some(counts);
        };
        // Nor is a recipient row whose message is gone.
        let messages = conn
            .query_sync(
                "SELECT ack_required FROM messages WHERE id = ?",
                &[Value::BigInt(message_id)],
            )
            .ok()?;
        let ack_required: i64 = messages.first()?.get_named("ack_required").ok()?;
        counts.without(
            i64::from(read_ts.is_none()),
            i64::from(acknowledge && ack_ts.is_none() && ack_required == 1),
        )
    }

    /// Store the counts themselves instead of subtracting in SQL: a trigger
    /// that an import brought back may have counted the same receipts.
    pub(crate) fn store(self, conn: &DbConn, agent_id: i64) -> bool {
        conn.execute_sync(
            "UPDATE inbox_stats SET unread_count = ?, ack_pending_count = ? WHERE agent_id = ?",
            &[
                Value::BigInt(self.unread),
                Value::BigInt(self.ack_pending),
                Value::BigInt(agent_id),
            ],
        )
        .is_ok()
    }
}

/// Messages changed by a synchronous batch mark-read operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkMessagesReadBatch {
    /// Timestamp written to each updated recipient row.
    pub read_ts: i64,
    /// Message IDs whose recipient rows were previously unread and were updated.
    pub message_ids: Vec<i64>,
}

type SyncReadReceipts = std::collections::BTreeMap<i64, (Option<i64>, Option<i64>)>;

/// Receipt timestamps are authority, not best-effort display fields.
fn sync_receipt_timestamp(row: &sqlmodel_core::Row, field: &str) -> Result<Option<i64>, DbError> {
    match row.get_by_name(field) {
        Some(Value::Null) => Ok(None),
        Some(Value::BigInt(value)) => Ok(Some(*value)),
        Some(Value::Int(value)) => Ok(Some(i64::from(*value))),
        _ => Err(DbError::Sqlite(format!(
            "direct receipt {field} is missing or not an integer"
        ))),
    }
}

fn direct_read_receipts(
    conn: &DbConn,
    agent_id: i64,
    sorted_ids: &[i64],
) -> Result<SyncReadReceipts, DbError> {
    let mut receipts = SyncReadReceipts::new();
    for chunk in sorted_ids.chunks(crate::recovery_state::RECEIPT_LOOKUP_IDS) {
        let sql = format!(
            "SELECT message_id, read_ts, ack_ts FROM message_recipients \
             WHERE agent_id = ? AND message_id IN ({})",
            placeholders(chunk.len())
        );
        let mut params = Vec::with_capacity(chunk.len() + 1);
        params.push(Value::BigInt(agent_id));
        params.extend(chunk.iter().copied().map(Value::BigInt));
        for row in conn
            .query_sync(&sql, &params)
            .map_err(|e| DbError::Sqlite(e.to_string()))?
        {
            let id = row
                .get_named::<i64>("message_id")
                .map_err(|e| DbError::Sqlite(e.to_string()))?;
            let state = (
                sync_receipt_timestamp(&row, "read_ts")?,
                sync_receipt_timestamp(&row, "ack_ts")?,
            );
            if chunk.binary_search(&id).is_err() || receipts.insert(id, state).is_some() {
                return Err(DbError::Sqlite(
                    "direct receipt query returned a duplicate or unrequested message".into(),
                ));
            }
        }
    }
    Ok(receipts)
}

/// How many of `message_ids` the agent has read, whether they were addressed
/// to it or reached it through the project's shared mailbox.
pub fn count_read_messages(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<usize, DbError> {
    let mut ids = message_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let direct = direct_read_receipts(conn, agent_id, &ids)?;
    ids.retain(|id| !direct.contains_key(id));
    let shared = crate::project_mailbox::visible_receipts(conn, agent_id, &ids)?;
    let direct = direct.values().map(|(read_ts, _)| read_ts);
    let shared = shared.iter().map(|(_, read_ts, _)| read_ts);
    Ok(direct
        .chain(shared)
        .filter(|read_ts| read_ts.is_some())
        .count())
}

#[cfg(test)]
fn mark_messages_read_batch_sync_conn(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<Option<MarkMessagesReadBatch>, DbError> {
    mark_messages_read_batch_sync_conn_with_checkpoint(
        conn,
        agent_id,
        message_ids,
        None,
        &|| Ok(()),
    )
    .map_err(ReceiptWriteError::into_database_error)
}

fn mark_messages_read_batch_sync_conn_with_checkpoint(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
    publication: Option<&ReceiptPublication<'_>>,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<MarkMessagesReadBatch>, ReceiptWriteError> {
    checkpoint()?;
    if message_ids.is_empty() {
        return Ok(None);
    }

    let mut unique_message_ids = message_ids.to_vec();
    unique_message_ids.sort_unstable();
    unique_message_ids.dedup();
    let read_ts = crate::now_micros();

    let transaction = SyncWriteTransaction::begin_receipts(conn, "read receipt transaction")?;

    let result = (|| -> Result<Vec<i64>, ReceiptWriteError> {
        // BEGIN may have waited behind another writer after the request died.
        checkpoint()?;
        // Observe the entire request before any chunk can change receipts.
        let mut expected = direct_read_receipts(conn, agent_id, &unique_message_ids)?;
        let updated_message_ids =
            apply_direct_read_receipts(conn, agent_id, read_ts, &mut expected, checkpoint)?;
        // Successful SQL execution is not proof of a receipt. Verify after
        // ALL chunks and stats writes: a late trigger must not undo earlier
        // reads, alter ACK state, or change an already-read requested row.
        if direct_read_receipts(conn, agent_id, &unique_message_ids)? != expected {
            return Err(ReceiptWriteError::Database(DbError::Sqlite(
                "direct read receipts did not match the requested state".into(),
            )));
        }
        checkpoint()?;
        Ok(updated_message_ids)
    })();

    let updated_message_ids = transaction.finish_receipts(result, publication, checkpoint)?;
    Ok(
        (!updated_message_ids.is_empty()).then_some(MarkMessagesReadBatch {
            read_ts,
            message_ids: updated_message_ids,
        }),
    )
}

fn apply_direct_read_receipts(
    conn: &DbConn,
    agent_id: i64,
    read_ts: i64,
    expected: &mut SyncReadReceipts,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Vec<i64>, ReceiptWriteError> {
    let mut updated = Vec::new();
    let mut unacknowledged = Vec::new();
    for (&id, (existing_read, existing_ack)) in expected {
        if existing_read.is_none() {
            *existing_read = Some(read_ts);
            updated.push(id);
            if existing_ack.is_none() {
                unacknowledged.push(id);
            }
        }
    }
    if updated.is_empty() {
        return Ok(updated);
    }
    let counts = OpenInboxCounts::read(conn, agent_id);
    let existing =
        crate::recovery_state::record_reads_ahead(conn, false, agent_id, read_ts, &unacknowledged)
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
    for chunk in updated.chunks(MAX_SYNC_IN_CLAUSE_ITEMS) {
        checkpoint()?;
        let sql = format!(
            "UPDATE message_recipients SET read_ts = ? \
             WHERE agent_id = ? AND read_ts IS NULL AND {}",
            is_one_of("message_id", chunk.len())
        );
        let mut params = vec![Value::BigInt(read_ts), Value::BigInt(agent_id)];
        params.extend(chunk.iter().copied().map(Value::BigInt));
        conn.execute_sync(&sql, &params)
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
    }
    // The row counts only messages that exist, so take these off only if each
    // of them was found.
    let left = i64::try_from(updated.len())
        .ok()
        .filter(|_| existing == updated.len())
        .and_then(|read| counts?.without(read, 0));
    if !left.is_some_and(|left| left.store(conn, agent_id)) {
        rebuild_agent_inbox_stats_sync(conn, agent_id)?;
    }
    Ok(updated)
}

/// Most inbox reads recorded by one transaction, so that a long line of them
/// still leaves the `SQLite` writer to other work in between.
const MAX_INBOX_READS_PER_TRANSACTION: usize = 32;

/// Longest an inbox read waits for its receipts to be published, its turn
/// included. This is twice the usual [`crate::recovery_state::LOCK_TIMEOUT`]:
/// the agent gets no mail when it runs out, and a read waits only once, so it
/// still fits the 30 s dispatch deadline together with the `SQLite` writer.
/// With 5 s, two slow disk syncs in a row made 14 reads fail at once under 60
/// agents (br-kp1in.13).
const INBOX_READ_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The inbox reads waiting to be recorded.
///
/// Each used to run its own transaction and recovery publication, about 40 ms
/// apiece, while the rest waited for the same lock. Under 60 agents most waits
/// ran out (br-kp1in.13). Whoever holds the publication turn now records
/// everything that is waiting, so a longer line means fuller transactions.
static INBOX_READS: std::sync::LazyLock<SharedLines<InboxReceipts, Option<MarkMessagesReadBatch>>> =
    std::sync::LazyLock::new(std::sync::Mutex::default);

/// One inbox read's message IDs, sorted and without duplicates.
struct InboxReceipts {
    agent_id: i64,
    direct_ids: Vec<i64>,
    shared_ids: Vec<i64>,
    all_ids: Vec<i64>,
}

impl InboxReceipts {
    fn new(agent_id: i64, direct_ids: &[i64], shared_ids: &[i64]) -> Self {
        let sorted = |mut ids: Vec<i64>| {
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        Self {
            agent_id,
            direct_ids: sorted(direct_ids.to_vec()),
            shared_ids: sorted(shared_ids.to_vec()),
            all_ids: sorted([direct_ids, shared_ids].concat()),
        }
    }
}

/// Record one inbox read, together with any others that are waiting.
///
/// The caller holds write admission for the whole call, and so does every
/// request whose receipts are taken along.
fn record_inbox_read(
    pool: &crate::DbPool,
    receipts: InboxReceipts,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<MarkMessagesReadBatch>, ReceiptWriteError> {
    let (sqlite_path, storage_root) = (pool.sqlite_path(), pool.storage_root());
    let publishers = crate::turn_queue::recovery_state(storage_root);
    let line = SharedLine::of(&INBOX_READS, sqlite_path, storage_root);
    let limit = INBOX_READ_WAIT;
    let (place, turn, deadline) = match line.wait(&publishers, receipts, limit, checkpoint)? {
        SharedTurn::Done(batch) => return Ok(batch),
        SharedTurn::Own {
            place,
            turn,
            deadline,
        } => (place, turn, deadline),
    };
    // Declared after `turn`, so these are settled before the next one starts.
    let taken = line.take(turn.as_ref(), MAX_INBOX_READS_PER_TRANSACTION - 1);
    let database_scope = pool.message_id_allocator();
    let conn = match database_scope.receipt_writers().take() {
        Some(conn) => conn,
        None => open_sync_conn(sqlite_path)?,
    };
    let result = record_inbox_reads(
        &conn,
        storage_root,
        place.work(),
        taken,
        turn.as_ref(),
        deadline,
        checkpoint,
    );
    // What went wrong may be this connection's fault; the next one gets a new one.
    if result.is_ok() {
        database_scope.receipt_writers().keep(conn);
    } else {
        crate::close_db_conn(conn, "mark_inbox_read_batch_sync connection");
    }
    result
}

/// Record `own` and the reads in `taken` in one transaction, or `own` alone if
/// that is refused: the refusal may concern only one of the requests, and must
/// not reach the others.
fn record_inbox_reads(
    conn: &DbConn,
    storage_root: &std::path::Path,
    own: &InboxReceipts,
    taken: TakenWork<InboxReceipts, Option<MarkMessagesReadBatch>>,
    turn: Option<&Turn>,
    deadline: std::time::Instant,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<MarkMessagesReadBatch>, ReceiptWriteError> {
    let record = |reads: &[&InboxReceipts],
                  checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>| {
        let receipts = reads
            .iter()
            .map(|read| (read.agent_id, read.all_ids.as_slice()))
            .collect();
        let publication = ReceiptPublication::prepare_shared(conn, storage_root, receipts)?;
        retry_receipt_while_archive_busy(Some(&publication), turn, deadline, checkpoint, || {
            record_inbox_receipts_sync_conn(conn, reads, Some(&publication), checkpoint)
        })
    };

    if !taken.is_empty() {
        let reads: Vec<_> = std::iter::once(own).chain(taken.works()).collect();
        let recorded = record(&reads, &|| {
            checkpoint()?;
            if taken.any_ended() {
                return Err(ReceiptWriteError::Cancelled(
                    asupersync::CancelReason::user(
                        "a request in this shared receipt transaction ended",
                    ),
                ));
            }
            Ok(())
        });
        match recorded {
            Ok(batches) => {
                let mut batches = batches.into_iter();
                let batch = batches.next().flatten();
                taken.settle(batches);
                return Ok(batch);
            }
            // The archive is busy for each of them alike.
            Err(ReceiptWriteError::ArchiveBusy) => return Err(ReceiptWriteError::ArchiveBusy),
            Err(error) => {
                tracing::debug!(
                    requests = reads.len(),
                    %error,
                    "shared inbox receipts refused; recording each request on its own"
                );
            }
        }
    }
    drop(taken);
    record(&[own], checkpoint).map(|batches| batches.into_iter().next().flatten())
}

/// Consume a materialized inbox page with one transaction and recovery witness.
///
/// A shared receipt must not commit if the direct lane subsequently refuses:
/// unread-only retries need to see the entire failed page again.
///
/// Requests that arrive together share the transaction; see [`INBOX_READS`].
pub fn mark_inbox_read_batch_sync_if_live(
    cx: &asupersync::Cx,
    pool: &crate::DbPool,
    agent_id: i64,
    direct_ids: &[i64],
    shared_ids: &[i64],
    request_live: &dyn Fn() -> bool,
) -> asupersync::Outcome<Option<MarkMessagesReadBatch>, DbError> {
    let checkpoint = || receipt_write_checkpoint(cx, request_live);
    receipt_write_outcome((|| {
        checkpoint()?;
        if direct_ids.is_empty() && shared_ids.is_empty() {
            return Ok(None);
        }
        let receipts = InboxReceipts::new(agent_id, direct_ids, shared_ids);
        if pool.sqlite_path() == ":memory:" {
            // Nobody else can see this database, and it has no archive.
            let conn = open_sync_conn(":memory:")?;
            let result = record_inbox_receipts_sync_conn(&conn, &[&receipts], None, &checkpoint);
            crate::close_db_conn(conn, "mark_inbox_read_batch_sync connection");
            return result.map(|batches| batches.into_iter().next().flatten());
        }
        let _activity = crate::write_barrier::try_begin_write_activity().ok_or_else(|| {
            DbError::ResourceBusy(
                "inbox read receipt is blocked by recovery admission; retry".into(),
            )
        })?;
        record_inbox_read(pool, receipts, &checkpoint)
    })())
}

/// Record every read in `reads` in one transaction, or none of them. Returns
/// one entry per read, in order; `None` means all of it had been read before.
fn record_inbox_receipts_sync_conn(
    conn: &DbConn,
    reads: &[&InboxReceipts],
    publication: Option<&ReceiptPublication<'_>>,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Vec<Option<MarkMessagesReadBatch>>, ReceiptWriteError> {
    checkpoint()?;
    let read_ts = crate::now_micros();
    let transaction = SyncWriteTransaction::begin_receipts(conn, "inbox receipt transaction")?;
    let result = (|| {
        checkpoint()?;
        let mut observed = Vec::with_capacity(reads.len());
        let mut recorded = Vec::with_capacity(reads.len());
        for read in reads {
            // Capture both observations before either lane can invoke triggers.
            let mut direct = direct_read_receipts(conn, read.agent_id, &read.direct_ids)?;
            let mut shared =
                crate::project_mailbox::visible_receipts(conn, read.agent_id, &read.shared_ids)?;
            let mut updated = crate::project_mailbox::apply_read_receipts(
                conn,
                read.agent_id,
                read_ts,
                &mut shared,
                checkpoint,
            )?;
            updated.extend(apply_direct_read_receipts(
                conn,
                read.agent_id,
                read_ts,
                &mut direct,
                checkpoint,
            )?);
            updated.sort_unstable();
            updated.dedup();
            observed.push((read, direct, shared));
            recorded.push(updated);
        }
        // Verify all of it after every mutation: a later request, lane or stats
        // trigger must not undo an earlier read or change an existing ACK.
        for (read, direct, mut shared) in observed {
            if direct_read_receipts(conn, read.agent_id, &read.direct_ids)? != direct {
                return Err(ReceiptWriteError::Database(DbError::Sqlite(
                    "direct read receipts did not match the requested state".into(),
                )));
            }
            crate::project_mailbox::verify_read_receipts(
                conn,
                read.agent_id,
                &read.shared_ids,
                &mut shared,
            )?;
        }
        checkpoint()?;
        Ok(recorded)
    })();
    let recorded = transaction.finish_receipts(result, publication, checkpoint)?;
    Ok(recorded
        .into_iter()
        .map(|message_ids| {
            (!message_ids.is_empty()).then_some(MarkMessagesReadBatch {
                read_ts,
                message_ids,
            })
        })
        .collect())
}

/// Synchronously batch-mark multiple messages as read for a single agent.
///
/// This bypasses the async MVCC write path used by `fetch_inbox` follow-up
/// auto-read handling. It is intended for operational mailbox reads where a
/// direct SQLite transaction is more reliable than the pooled async path.
pub fn mark_messages_read_batch_sync(
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<Option<MarkMessagesReadBatch>, DbError> {
    mark_messages_read_batch_sync_with_checkpoint(
        sqlite_path,
        storage_root,
        agent_id,
        message_ids,
        &|| Ok(()),
    )
    .map_err(ReceiptWriteError::into_database_error)
}

/// Publish direct read receipts only while the consuming request is live.
///
/// The predicate carries transport cancellation, scope and deadline state not
/// present in the ambient `Cx`. It must be cheap and must not open a database
/// connection. Cancellation observed before commit rolls back the entire
/// batch. Once committed, recovery publication completes even if the request
/// subsequently expires; committed state is never reported as rolled back.
pub fn mark_messages_read_batch_sync_if_live(
    cx: &asupersync::Cx,
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
    request_live: &dyn Fn() -> bool,
) -> asupersync::Outcome<Option<MarkMessagesReadBatch>, DbError> {
    receipt_write_outcome(mark_messages_read_batch_sync_with_checkpoint(
        sqlite_path,
        storage_root,
        agent_id,
        message_ids,
        &|| receipt_write_checkpoint(cx, request_live),
    ))
}

fn mark_messages_read_batch_sync_with_checkpoint(
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<MarkMessagesReadBatch>, ReceiptWriteError> {
    checkpoint()?;
    if message_ids.is_empty() {
        return Ok(None);
    }

    // This operational path bypasses the async write pool. Hold admission
    // from before opening the live file through the durable recovery record,
    // so promotion cannot snapshot between the database and archive writes.
    let _write_activity = if sqlite_path == ":memory:" {
        None
    } else {
        Some(
            crate::write_barrier::try_begin_write_activity().ok_or_else(|| {
                DbError::ResourceBusy(
                    "inbox read receipt is blocked by recovery admission; retry".to_string(),
                )
            })?,
        )
    };
    let conn = open_sync_conn(sqlite_path)?;
    let result = (|| {
        let publication = (sqlite_path != ":memory:")
            .then(|| ReceiptPublication::prepare(&conn, storage_root, agent_id, message_ids))
            .transpose()?;
        retry_receipt_archive_contention(publication.as_ref(), checkpoint, || {
            mark_messages_read_batch_sync_conn_with_checkpoint(
                &conn,
                agent_id,
                message_ids,
                publication.as_ref(),
                checkpoint,
            )
        })
    })();
    crate::close_db_conn(conn, "mark_messages_read_batch_sync connection");
    result
}

/// Commit a short synchronous write only if all of its admission checks pass.
/// The callback holds the writer slot and must not wait on other writers.
pub fn with_sync_write_transaction<T>(
    conn: &DbConn,
    context: &'static str,
    write: impl FnOnce() -> Result<T, DbError>,
) -> Result<T, DbError> {
    let transaction = SyncWriteTransaction::begin_with_context(conn, context)?;
    transaction.finish(write())
}

/// The least a long wait for the turn leaves a write to wait inside `SQLite`.
const MIN_BUSY_TIMEOUT_MS: i64 = 1_000;

/// Take the time a write has waited for its turn off its `busy_timeout`, so
/// that both together last one `busy_timeout`. Two waits in a row outlast the
/// request, and its caller then never learns to queue the work (br-x6ufn).
///
/// Returns the setting to put back, if this changed it.
pub(crate) fn shorten_busy_timeout(
    conn: &DbConn,
    waited: std::time::Duration,
) -> Result<Option<i64>, sqlmodel_core::Error> {
    let waited = i64::try_from(waited.as_millis()).unwrap_or(i64::MAX);
    if waited < 100 {
        return Ok(None);
    }
    let rows = conn.query_sync("PRAGMA busy_timeout;", &[])?;
    let Some(timeout) = rows.first().and_then(crate::queries::row_first_i64) else {
        return Ok(None);
    };
    let left = timeout
        .saturating_sub(waited)
        .max(timeout.min(MIN_BUSY_TIMEOUT_MS));
    if left == timeout {
        return Ok(None);
    }
    conn.execute_raw(&format!("PRAGMA busy_timeout = {left};"))?;
    Ok(Some(timeout))
}

/// Own only a transaction successfully begun here. COMMIT failure and
/// unwinding must release it too. A refused nested BEGIN never gives us
/// ownership of the caller's transaction.
pub(crate) struct SyncWriteTransaction<'a> {
    conn: &'a DbConn,
    active: bool,
    failure_context: &'static str,
    /// Given up after COMMIT, or after the ROLLBACK in `drop`.
    writer_turn: Option<Turn>,
    /// Put back in `drop`, see [`shorten_busy_timeout`].
    busy_timeout: Option<i64>,
}

impl<'a> SyncWriteTransaction<'a> {
    fn begin(conn: &'a DbConn) -> Result<Self, DbError> {
        Self::begin_with_context(conn, "synchronous write")
    }

    pub(crate) fn begin_with_context(
        conn: &'a DbConn,
        failure_context: &'static str,
    ) -> Result<Self, DbError> {
        Self::begin_at(conn, failure_context, Place::Back)
    }

    /// Begin a receipt transaction next in line: its publication turn keeps
    /// every other receipt waiting until this one has committed.
    pub(crate) fn begin_receipts(
        conn: &'a DbConn,
        failure_context: &'static str,
    ) -> Result<Self, DbError> {
        Self::begin_at(conn, failure_context, Place::Front)
    }

    fn begin_at(
        conn: &'a DbConn,
        failure_context: &'static str,
        place: Place,
    ) -> Result<Self, DbError> {
        let started = std::time::Instant::now();
        let writer_turn = match crate::turn_queue::sqlite_writer(conn.path()) {
            Some(queue) => queue.wait(place, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))?,
            None => None,
        };
        let busy_timeout = shorten_busy_timeout(conn, started.elapsed())
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let mut transaction = Self {
            conn,
            active: false,
            failure_context,
            writer_turn,
            busy_timeout,
        };
        conn.execute_sync("BEGIN IMMEDIATE", &[])
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        transaction.active = true;
        Ok(transaction)
    }

    pub(crate) fn finish<T, E>(mut self, result: Result<T, E>) -> Result<T, E>
    where
        E: From<DbError> + std::fmt::Display,
    {
        let result = result.and_then(|value| self.commit().map(|()| value).map_err(E::from));
        self.finish_result(result)
    }

    pub(crate) fn finish_receipts<T>(
        mut self,
        result: Result<T, ReceiptWriteError>,
        publication: Option<&ReceiptPublication<'_>>,
        checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
    ) -> Result<T, ReceiptWriteError> {
        let conn = self.conn;
        let result = result.and_then(|value| {
            let commit = || {
                self.commit()?;
                Ok(value)
            };
            if let Some(publication) = publication {
                publication.commit(conn, checkpoint, commit)
            } else {
                checkpoint()?;
                commit()
            }
        });
        let publication_failed = result
            .as_ref()
            .is_err_and(ReceiptWriteError::is_publication_failure);
        let result = self.finish_result(result);
        if publication_failed {
            // Rollback can add SQL diagnostics. Keep recovery failure visible
            // to the inbox caller that otherwise treats SQL errors as best effort.
            result.map_err(ReceiptWriteError::for_publication)
        } else {
            result
        }
    }

    fn commit(&mut self) -> Result<(), DbError> {
        self.conn
            .execute_sync("COMMIT", &[])
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        self.active = false;
        // A receipt goes on to its archive publication, which needs no writer.
        drop(self.writer_turn.take());
        Ok(())
    }

    fn finish_result<T, E>(mut self, result: Result<T, E>) -> Result<T, E>
    where
        E: From<DbError> + std::fmt::Display,
    {
        match result {
            Err(error) if self.active => match self.conn.execute_sync("ROLLBACK", &[]) {
                Ok(_) => {
                    self.active = false;
                    Err(error)
                }
                Err(rollback) => {
                    // Drop makes one last attempt; report both failures,
                    // never a guarantee that this session is reusable.
                    Err(E::from(DbError::Sqlite(format!(
                        "{} failed ({error}); rollback failed ({rollback})",
                        self.failure_context
                    ))))
                }
            },
            result => result,
        }
    }
}

impl Drop for SyncWriteTransaction<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_sync("ROLLBACK", &[]);
        }
        if let Some(timeout) = self.busy_timeout {
            let _ = self
                .conn
                .execute_raw(&format!("PRAGMA busy_timeout = {timeout};"));
        }
    }
}

fn is_agent_name_unique_violation(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("unique constraint failed")
        && normalized.contains("agents.project_id")
        && normalized.contains("agents.name")
}

/// Resolve a participant after the message transaction has started. The TUI's
/// displayed roster can be stale; retirement and permanent deregistration are
/// authoritative even for an overseer that bypasses ordinary contact policy.
fn lookup_active_agent_id_by_name(
    conn: &DbConn,
    project_id: i64,
    agent_name: &str,
) -> Result<Option<i64>, DbError> {
    let rows = conn
        .query_sync(
            "SELECT a.id, a.name, a.retired_at, d.deregistered_at \
             FROM agents a LEFT JOIN agent_deregistrations d ON d.agent_id = a.id \
             WHERE a.project_id = ?1 AND a.name = ?2 COLLATE NOCASE \
             ORDER BY a.id ASC LIMIT 1",
            &[
                Value::BigInt(project_id),
                Value::Text(agent_name.trim().to_string()),
            ],
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;

    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let name = row
        .get_named::<String>("name")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    // Match ordinary message admission: a ledger entry wins over retirement,
    // and a timestamp of zero still means the identity is inactive.
    if let Some(timestamp) = row
        .get_named::<Option<i64>>("deregistered_at")
        .map_err(|error| DbError::Sqlite(error.to_string()))?
    {
        return Err(DbError::invalid(
            "agent_deregistered",
            format!("Agent '{name}' was deregistered at {timestamp}"),
        ));
    }
    if let Some(timestamp) = row
        .get_named::<Option<i64>>("retired_at")
        .map_err(|error| DbError::Sqlite(error.to_string()))?
    {
        return Err(DbError::invalid(
            "agent_retired",
            format!("Agent '{name}' was retired at {timestamp}"),
        ));
    }
    row.get_named::<i64>("id")
        .map(Some)
        .map_err(|error| DbError::Sqlite(error.to_string()))
}

fn resolve_root_project_id(conn: &DbConn) -> Result<i64, DbError> {
    let project_row = conn
        .query_sync("SELECT id FROM projects ORDER BY id LIMIT 1", &[])
        .map_err(|e| DbError::Sqlite(e.to_string()))?
        .into_iter()
        .next();

    project_row
        .and_then(|r| r.get_named::<i64>("id").ok())
        .ok_or_else(|| DbError::NotFound {
            entity: "Project",
            identifier: "any".into(),
        })
}

fn resolve_or_create_sender_id(
    conn: &DbConn,
    project_id: i64,
    sender_name: &str,
    now: i64,
) -> Result<i64, DbError> {
    if let Some(sender_id) = lookup_active_agent_id_by_name(conn, project_id, sender_name)? {
        return Ok(sender_id);
    }

    match conn.execute_sync(
        "INSERT INTO agents (project_id, name, program, model, task_description, inception_ts, last_active_ts) \
         VALUES (?1, ?2, 'tui-overseer', 'human', 'Human operator via TUI', ?3, ?4)",
        &[
            Value::BigInt(project_id),
            Value::Text(sender_name.trim().to_string()),
            Value::BigInt(now),
            Value::BigInt(now),
        ],
    ) {
        Ok(_) => {}
        Err(err) => {
            let message = err.to_string();
            if is_agent_name_unique_violation(&message)
                && let Some(sender_id) =
                    lookup_active_agent_id_by_name(conn, project_id, sender_name)?
            {
                return Ok(sender_id);
            }
            return Err(DbError::Sqlite(message));
        }
    }

    lookup_active_agent_id_by_name(conn, project_id, sender_name)?
        .ok_or_else(|| DbError::Internal("Failed to resolve sender ID after insert".into()))
}

struct RootMessageInput<'a> {
    subject: &'a str,
    body_md: &'a str,
    importance: &'a str,
    thread_id: Option<&'a str>,
}

fn insert_root_message(
    conn: &DbConn,
    project_id: i64,
    sender_id: i64,
    now: i64,
    message: &RootMessageInput<'_>,
) -> Result<i64, DbError> {
    let thread_id_val = message
        .thread_id
        .map(str::trim)
        .filter(|tid| !tid.is_empty())
        .map_or(Value::Null, |tid| Value::Text(tid.to_string()));

    // Compose accepts a thread key, not an immediate reply parent. Record
    // that known absence so DB-only threaded mail can reach the archive after
    // a restart; NULL is reserved for legacy rows with unknown reply metadata.
    conn.execute_sync(
        "INSERT INTO messages (project_id, sender_id, subject, body_md, importance, ack_required, thread_id, created_ts, archive_metadata_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, '{}')",
        &[
            Value::BigInt(project_id),
            Value::BigInt(sender_id),
            Value::Text(message.subject.to_string()),
            Value::Text(message.body_md.to_string()),
            Value::Text(message.importance.to_string()),
            thread_id_val,
            Value::BigInt(now),
        ],
    )
    .map_err(|e| DbError::Sqlite(e.to_string()))?;

    let msg_rows = conn
        .query_sync("SELECT last_insert_rowid() AS id", &[])
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
    msg_rows
        .into_iter()
        .next()
        .and_then(|r| r.get_named::<i64>("id").ok())
        .ok_or_else(|| DbError::Internal("Message insert returned no ID".into()))
}

fn insert_message_recipients(
    conn: &DbConn,
    project_id: i64,
    msg_id: i64,
    recipients: &[(String, String)],
) -> Result<(), DbError> {
    use std::collections::HashSet;

    let mut inserted_recipient_ids: HashSet<i64> = HashSet::new();
    let mut missing_names: Vec<String> = Vec::new();
    let mut missing_seen: HashSet<String> = HashSet::new();

    for (name, kind) in recipients {
        let Some(aid) = lookup_active_agent_id_by_name(conn, project_id, name)? else {
            let normalized = name.trim().to_ascii_lowercase();
            if missing_seen.insert(normalized) {
                missing_names.push(name.trim().to_string());
            }
            continue;
        };

        if inserted_recipient_ids.insert(aid) {
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, ?3)",
                &[
                    Value::BigInt(msg_id),
                    Value::BigInt(aid),
                    Value::Text(kind.clone()),
                ],
            )
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
            // Receipts and later sends count on from this row.
            rebuild_agent_inbox_stats_sync(conn, aid)?;
        }
    }

    if !missing_names.is_empty() {
        return Err(DbError::not_found(
            "Agent",
            format!(
                "unknown recipients in project {project_id}: {}",
                missing_names.join(", ")
            ),
        ));
    }

    Ok(())
}

fn sync_message_recipients_json(conn: &DbConn, msg_id: i64) -> Result<(), DbError> {
    let rows = conn
        .query_sync(
            "SELECT COALESCE(NULLIF(TRIM(a.name), ''), '[unknown-agent-' || mr.agent_id || ']') AS name, \
                    mr.kind AS kind \
             FROM message_recipients mr \
             LEFT JOIN agents a ON a.id = mr.agent_id \
             WHERE mr.message_id = ? \
             ORDER BY CASE mr.kind WHEN 'to' THEN 0 WHEN 'cc' THEN 1 WHEN 'bcc' THEN 2 ELSE 3 END, \
                     COALESCE(NULLIF(TRIM(a.name), ''), '[unknown-agent-' || mr.agent_id || ']') COLLATE NOCASE",
            &[Value::BigInt(msg_id)],
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;

    // Match the canonical envelope used by ordinary sends. Readers and archive
    // recovery require all three role arrays, including when a role is empty.
    let mut to_names = Vec::new();
    let mut cc_names = Vec::new();
    let mut bcc_names = Vec::new();
    for row in rows {
        let name = row
            .get_named::<String>("name")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let kind = row
            .get_named::<String>("kind")
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        match kind.as_str() {
            "to" => to_names.push(name),
            "cc" => cc_names.push(name),
            "bcc" => bcc_names.push(name),
            _ => {
                return Err(DbError::invalid(
                    "recipients",
                    format!("unsupported recipient kind {kind:?}; expected to, cc, or bcc"),
                ));
            }
        }
    }
    let recipients_json = serde_json::json!({
        "to": to_names,
        "cc": cc_names,
        "bcc": bcc_names,
    })
    .to_string();

    conn.execute_sync(
        "UPDATE messages SET recipients_json = ? WHERE id = ?",
        &[Value::Text(recipients_json), Value::BigInt(msg_id)],
    )
    .map(|_| ())
    .map_err(|e| DbError::Sqlite(e.to_string()))
}

/// Dispatch a message from the first available project (TUI context).
///
/// Handles project resolution, sender auto-registration (for overseer),
/// lifecycle admission, message insertion, and recipient linking in a single
/// transaction. Overseer contact-policy bypass never revives inactive agents.
pub fn dispatch_root_message(
    conn: &DbConn,
    sender_name: &str,
    subject: &str,
    body_md: &str,
    importance: &str,
    thread_id: Option<&str>,
    recipients: &[(String, String)], // (name, kind)
) -> Result<i64, DbError> {
    use crate::timestamps::now_micros;

    let project_id = resolve_root_project_id(conn)?;
    let transaction = SyncWriteTransaction::begin(conn)?;

    let dispatch_result = (|| -> Result<i64, DbError> {
        let now = now_micros();
        let sender_id = resolve_or_create_sender_id(conn, project_id, sender_name, now)?;
        let message_input = RootMessageInput {
            subject,
            body_md,
            importance,
            thread_id,
        };
        let msg_id = insert_root_message(conn, project_id, sender_id, now, &message_input)?;
        insert_message_recipients(conn, project_id, msg_id, recipients)?;
        sync_message_recipients_json(conn, msg_id)?;
        Ok(msg_id)
    })();

    let msg_id = transaction.finish(dispatch_result)?;
    // GH#227: every delivery path must invalidate the process-wide
    // search cache once the message row is committed. This sync path
    // is the TUI compose dispatch, which runs inside the server
    // process — without this, cached pre-delivery result sets keep
    // serving false-negatives for the full cache TTL.
    crate::search_service::invalidate_search_cache(
        crate::search_cache::InvalidationTrigger::IndexUpdate,
    );
    Ok(msg_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;

    fn block_on<F, Fut, T>(f: F) -> T
    where
        F: FnOnce(asupersync::Cx) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let cx = asupersync::Cx::for_testing();
        let rt = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(f(cx))
    }

    /// Helper: open an in-memory DB with the full schema applied.
    pub(super) fn test_conn() -> DbConn {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_raw(schema::PRAGMA_DB_INIT_SQL)
            .expect("apply PRAGMAs");
        block_on({
            let conn = &conn;
            move |cx| async move {
                schema::migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .expect("init schema migrations");
            }
        });
        conn
    }

    /// Insert a project and return its id.
    fn insert_project(conn: &DbConn) -> i64 {
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('test', '/tmp/test', 1000000)",
            &[],
        )
        .expect("insert project");
        conn.query_sync("SELECT last_insert_rowid() AS id", &[])
            .expect("query last id")
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("id").ok())
            .expect("get project id")
    }

    /// Insert an agent and return its id.
    fn insert_agent(conn: &DbConn, project_id: i64, name: &str) -> i64 {
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, task_description, inception_ts, last_active_ts) \
             VALUES (?1, ?2, 'test', 'test', 'test', 1000000, 1000000)",
            &[Value::BigInt(project_id), Value::Text(name.to_string())],
        )
        .expect("insert agent");
        conn.query_sync("SELECT last_insert_rowid() AS id", &[])
            .expect("query last id")
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("id").ok())
            .expect("get agent id")
    }

    /// Insert a message and return its id.
    fn insert_message(conn: &DbConn, project_id: i64, sender_id: i64, thread_id: &str) -> i64 {
        conn.execute_sync(
            "INSERT INTO messages (project_id, sender_id, subject, body_md, importance, ack_required, thread_id, created_ts) \
             VALUES (?1, ?2, 'test subject', 'test body', 'normal', 0, ?3, 1000000)",
            &[
                Value::BigInt(project_id),
                Value::BigInt(sender_id),
                Value::Text(thread_id.to_string()),
            ],
        )
        .expect("insert message");
        conn.query_sync("SELECT last_insert_rowid() AS id", &[])
            .expect("query last id")
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("id").ok())
            .expect("get message id")
    }

    fn timeline_test_project() -> crate::models::ProjectRow {
        crate::models::ProjectRow {
            id: Some(1),
            slug: "timeline".into(),
            human_key: "/work/timeline".into(),
            created_at: 1_000_000,
        }
    }

    fn timeline_test_schema(
        conn: &impl crate::pool::SyncQuery,
        legacy_release: bool,
        release_ledger: bool,
    ) {
        for sql in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT, human_key TEXT, created_at INTEGER)",
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, name TEXT, program TEXT, inception_ts INTEGER, retired_at INTEGER)",
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, subject TEXT, importance TEXT, created_ts INTEGER)",
            "INSERT INTO projects VALUES (1,'timeline','/work/timeline',1000000),(2,'other','/work/other',1000000)",
            "INSERT INTO agents VALUES (1,1,'BlueLake','codex',100,160),(2,1,'RedFox','claude',110,NULL),(3,2,'OtherAgent','codex',120,NULL)",
        ] {
            conn.execute_raw(sql).expect("create timeline fixture");
        }
        let release_column = if legacy_release { ", released_ts" } else { "" };
        conn.execute_raw(&format!(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, agent_id INTEGER, path_pattern TEXT, created_ts INTEGER{release_column})"
        ))
        .expect("create reservation fixture");
        if release_ledger {
            conn.execute_raw(
                "CREATE TABLE file_reservation_releases (reservation_id INTEGER PRIMARY KEY, released_ts)",
            )
            .expect("create release ledger");
        }
    }

    fn timeline_test_conn(legacy_release: bool, release_ledger: bool) -> DbConn {
        let conn = DbConn::open_memory().expect("open timeline fixture");
        timeline_test_schema(&conn, legacy_release, release_ledger);
        conn
    }

    #[test]
    fn timeline_snapshot_preserves_all_event_lanes_and_filters_without_writes() {
        assert_timeline_snapshot_events(timeline_test_conn(true, true));
        let canonical = crate::CanonicalDbConn::open_memory().expect("canonical timeline fixture");
        timeline_test_schema(&canonical, true, true);
        assert_timeline_snapshot_events(canonical);
    }

    #[test]
    fn timeline_snapshot_cancellation_stops_queries_and_preserves_the_callers_transaction() {
        use crate::pool::SyncQuery;
        use std::cell::Cell;

        struct CancelAfterMessageRead<'a> {
            conn: &'a DbConn,
            cx: &'a asupersync::Cx,
            request_cancelled: &'a Cell<bool>,
            cancel_context: bool,
            queries_after_cancel: Cell<usize>,
        }

        impl SyncQuery for CancelAfterMessageRead<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if self.cx.is_cancel_requested() || self.request_cancelled.get() {
                    self.queries_after_cancel
                        .set(self.queries_after_cancel.get() + 1);
                }
                let rows = self.conn.query_sync(sql, params)?;
                if sql.starts_with("SELECT m.id,m.created_ts,m.subject") {
                    assert_eq!(rows.len(), 1);
                    if self.cancel_context {
                        self.cx.set_cancel_requested(true);
                    } else {
                        self.request_cancelled.set(true);
                    }
                }
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }

        let conn = timeline_test_conn(true, true);
        let project = timeline_test_project();
        for cancel_context in [true, false] {
            conn.execute_raw("BEGIN").expect("begin caller transaction");
            conn.execute_raw("INSERT INTO messages VALUES (10,1,1,'Ready','high',130)")
                .expect("seed uncommitted message");
            let cx = asupersync::Cx::for_testing();
            let request_cancelled = Cell::new(false);
            let interrupted = CancelAfterMessageRead {
                conn: &conn,
                cx: &cx,
                request_cancelled: &request_cancelled,
                cancel_context,
                queries_after_cancel: Cell::new(0),
            };

            assert!(matches!(
                project_timeline_snapshot(&cx, &interrupted, &project, 100, None, None, &|| {
                    !request_cancelled.get()
                }),
                asupersync::Outcome::Cancelled(_)
            ));
            assert_eq!(cx.is_cancel_requested(), cancel_context);
            assert_eq!(interrupted.queries_after_cancel.get(), 0);
            assert!(conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err());
            assert_eq!(
                project_timeline_snapshot_from_conn(&conn, &project, 100, Some("message"), None)
                    .expect("read after cancellation")
                    .event_count,
                1
            );
            conn.execute_raw("ROLLBACK")
                .expect("caller may still roll back");
            assert_eq!(
                project_timeline_snapshot_from_conn(&conn, &project, 100, Some("message"), None)
                    .expect("read after caller rollback")
                    .event_count,
                0
            );
        }
    }

    fn assert_timeline_snapshot_events(conn: impl crate::pool::SyncQuery) {
        for sql in [
            "INSERT INTO messages VALUES (10,1,1,'Ready','high',130),(11,1,2,'Review','normal',140),(12,2,3,'Foreign','normal',150),(13,1,999,'Orphan','normal',145)",
            "INSERT INTO file_reservations VALUES (20,1,1,'src/old.rs',50,70),(21,1,2,'src/new.rs',120,170),(22,1,999,'src/orphan.rs',125,NULL),(23,2,3,'foreign.rs',125,180),(24,1,1,'overridden.rs',90,190)",
            "INSERT INTO file_reservation_releases VALUES (20,150),(24,90)",
            "PRAGMA query_only=ON",
        ] {
            conn.execute_raw(sql).expect("populate timeline fixture");
        }
        let project = timeline_test_project();
        let snapshot = project_timeline_snapshot_from_conn(&conn, &project, 100, None, None)
            .expect("complete read-only timeline");
        assert!(snapshot.complete);
        assert_eq!(snapshot.event_count, 8);
        assert_eq!(
            snapshot
                .events
                .iter()
                .map(|event| (event.id, event.timestamp, event.detail.kind()))
                .collect::<Vec<_>>(),
            vec![
                (2, 110, "agent"),
                (21, 120, "reservation"),
                (22, 125, "reservation"),
                (10, 130, "message"),
                (11, 140, "message"),
                (13, 145, "message"),
                (20, 150, "reservation"),
                (21, 170, "reservation")
            ]
        );
        assert_eq!(snapshot.events[2].source, "[unknown-agent-999]");
        assert_eq!(snapshot.events[5].source, UNKNOWN_SENDER_DISPLAY);
        let filtered =
            project_timeline_snapshot_from_conn(&conn, &project, 99, None, Some(" bluelake "))
                .expect("case-insensitive source across all lanes");
        assert_eq!(filtered.source.as_deref(), Some("bluelake"));
        assert_eq!(
            filtered
                .events
                .iter()
                .map(|event| event.timestamp)
                .collect::<Vec<_>>(),
            vec![100, 130, 150]
        );
        assert_eq!(
            filtered.events[0].detail.kind(),
            "agent",
            "retired identities retain their registration history"
        );
        let reservations =
            project_timeline_snapshot_from_conn(&conn, &project, 120, Some("reservation"), None)
                .expect("strict cutoff for create and release events");
        assert_eq!(
            reservations
                .events
                .iter()
                .map(|event| event.timestamp)
                .collect::<Vec<_>>(),
            vec![125, 150, 170]
        );
        let mut changed = project;
        changed.human_key = "/work/replaced".into();
        assert!(project_timeline_snapshot_from_conn(&conn, &changed, 100, None, None).is_err());
    }

    #[test]
    fn timeline_snapshot_keeps_legacy_timestamp_precision_and_release_fallback() {
        let conn = timeline_test_conn(true, true);
        conn.execute_raw(
            "INSERT INTO file_reservations VALUES \
             (20,1,1,'iso.rs',50,'1970-01-01T00:00:00.000180Z'),\
             (21,1,1,'numeric.rs',50,'190'),\
             (22,1,1,'precision.rs',50,'1970-01-01T00:00:00.999999Z'),\
             (23,1,1,'sentinel.rs',50,'none'),\
             (24,1,1,'nonfinite.rs',50,195)",
        )
        .unwrap();
        conn.execute_raw("INSERT INTO file_reservation_releases VALUES (20,'invalid'),(21,X'00')")
            .unwrap();
        // An invalid numeric ledger value must not hide the valid legacy
        // timestamp merely because SQL COALESCE selects the numeric value.
        conn.execute_sync(
            "INSERT INTO file_reservation_releases VALUES (24,?)",
            &[Value::Double(f64::NEG_INFINITY)],
        )
        .unwrap();
        let project = timeline_test_project();
        let snapshot =
            project_timeline_snapshot_from_conn(&conn, &project, 100, Some("reservation"), None)
                .unwrap();
        assert_eq!(
            snapshot
                .events
                .iter()
                .map(|event| event.timestamp)
                .collect::<Vec<_>>(),
            vec![180, 190, 195, 999_999]
        );
        assert!(snapshot.events.iter().all(|event| matches!(
            event.detail,
            ProjectTimelineEventDetail::Reservation { released: true, .. }
        )));
        assert_eq!(
            project_timeline_snapshot_from_conn(
                &conn,
                &project,
                999_999,
                Some("reservation"),
                None
            )
            .unwrap()
            .events,
            []
        );

        for (legacy, ledger) in [(false, false), (true, false), (false, true)] {
            let conn = timeline_test_conn(legacy, ledger);
            conn.execute_raw("INSERT INTO file_reservations (id,project_id,agent_id,path_pattern,created_ts) VALUES (20,1,1,'file.rs',110)").unwrap();
            if ledger {
                conn.execute_raw("INSERT INTO file_reservation_releases VALUES (20,120)")
                    .unwrap();
            }
            let snapshot = project_timeline_snapshot_from_conn(
                &conn,
                &project,
                100,
                Some("reservation"),
                None,
            )
            .unwrap();
            assert_eq!(snapshot.events.len(), if ledger { 2 } else { 1 });
        }
    }

    #[test]
    fn timeline_snapshot_refuses_oversize_data_without_null_poisoning_or_partial_results() {
        let project = timeline_test_project();
        let conn = timeline_test_conn(false, false);
        conn.execute_sync(
            "INSERT INTO messages VALUES (1,1,1,NULL,?,130)",
            &[Value::Text("x".repeat(PROJECT_TIMELINE_MAX_BYTES))],
        )
        .unwrap();
        let error =
            project_timeline_snapshot_from_conn(&conn, &project, 100, Some("message"), None)
                .unwrap_err();
        assert!(error.to_string().contains("4 MiB"));
        assert_eq!(
            project_timeline_snapshot_from_conn(
                &conn,
                &project,
                100,
                Some("message"),
                Some("RedFox")
            )
            .unwrap()
            .events,
            []
        );

        let conn = timeline_test_conn(false, false);
        conn.execute_raw("INSERT INTO messages VALUES (1,1,1,'small','normal',130)")
            .unwrap();
        for shift in 0..14 {
            conn.execute_sync(
                "INSERT INTO messages SELECT id+?,project_id,sender_id,subject,importance,created_ts FROM messages",
                &[Value::BigInt(1_i64 << shift)],
            ).unwrap();
        }
        let error =
            project_timeline_snapshot_from_conn(&conn, &project, 100, Some("message"), None)
                .unwrap_err();
        assert!(error.to_string().contains("10000-event"));
    }

    fn priority_options() -> InboxPriorityOptions {
        InboxPriorityOptions {
            urgent: false,
            ack_overdue: false,
            unread: true,
            all: false,
            limit: 20,
            include_bodies: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn priority_message(
        conn: &DbConn,
        project: i64,
        sender: i64,
        viewer: i64,
        created: i64,
        importance: &str,
        ack_required: bool,
        shared: bool,
        state: (Option<i64>, Option<i64>),
    ) -> i64 {
        let id = insert_message(conn, project, sender, "priority");
        conn.execute_sync(
            "UPDATE messages SET created_ts = ?, importance = ?, ack_required = ? WHERE id = ?",
            &[
                Value::BigInt(created),
                Value::Text(importance.to_string()),
                Value::BigInt(i64::from(ack_required)),
                Value::BigInt(id),
            ],
        )
        .unwrap();
        let read = state.0.map_or(Value::Null, Value::BigInt);
        let ack = state.1.map_or(Value::Null, Value::BigInt);
        if shared {
            conn.execute_sync(
                "INSERT INTO project_mailbox_deliveries(message_id, project_id, kind, delivered_ts) VALUES (?, ?, 'to', ?)",
                &[Value::BigInt(id), Value::BigInt(project), Value::BigInt(created)],
            ).unwrap();
            if state.0.is_some() || state.1.is_some() {
                conn.execute_sync("INSERT INTO project_mailbox_receipts(message_id, agent_id, read_ts, ack_ts) VALUES (?, ?, ?, ?)",
                    &[Value::BigInt(id), Value::BigInt(viewer), read, ack]).unwrap();
            }
        } else {
            conn.execute_sync("INSERT INTO message_recipients(message_id, agent_id, kind, read_ts, ack_ts) VALUES (?, ?, 'to', ?, ?)",
                &[Value::BigInt(id), Value::BigInt(viewer), read, ack]).unwrap();
        }
        id
    }

    #[test]
    fn priority_snapshot_surfaces_old_direct_and_shared_mail_past_a_thousand_newer_rows() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        let now = crate::now_micros();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        let direct_urgent = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now - 4 * PRIORITY_INBOX_ACK_OVERDUE_US,
            "urgent",
            false,
            false,
            (None, None),
        );
        let shared_urgent = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now - 4 * PRIORITY_INBOX_ACK_OVERDUE_US,
            "high",
            true,
            true,
            (None, None),
        );
        let overdue = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now - 2 * PRIORITY_INBOX_ACK_OVERDUE_US,
            "normal",
            true,
            false,
            (Some(77), None),
        );
        let pending = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now - 60_000_000,
            "normal",
            true,
            true,
            (None, None),
        );
        for index in 0..1100 {
            priority_message(
                &conn,
                project,
                sender,
                viewer,
                now - 1_000_000 + index,
                "normal",
                false,
                index % 2 == 0,
                (None, None),
            );
        }
        // A direct delivery wins over the same message's project receipt.
        conn.execute_sync("INSERT INTO project_mailbox_deliveries(message_id, project_id, kind, delivered_ts) VALUES (?, ?, 'to', ?)",
            &[Value::BigInt(overdue), Value::BigInt(project), Value::BigInt(now)]).unwrap();
        conn.execute_sync("INSERT INTO project_mailbox_receipts(message_id, agent_id, read_ts, ack_ts) VALUES (?, ?, 88, 99)",
            &[Value::BigInt(overdue), Value::BigInt(viewer)]).unwrap();
        conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();
        let snapshot = priority_inbox_snapshot_from_conn(
            &conn,
            project,
            viewer,
            InboxPriorityOptions {
                limit: 4,
                include_bodies: true,
                ..priority_options()
            },
        )
        .unwrap();
        assert_eq!(
            snapshot
                .rows
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            vec![shared_urgent, direct_urgent, overdue, pending]
        );
        assert_eq!(
            snapshot.rows[0].kind,
            crate::project_mailbox::PROJECT_MAILBOX_KIND
        );
        assert_eq!(snapshot.rows[2].kind, "to");
        assert_eq!(snapshot.rows[2].read_ts, Some(77));
        assert_eq!(snapshot.rows[2].ack_ts, None);
        assert!(
            snapshot
                .rows
                .iter()
                .all(|row| row.message.body_md == "test body")
        );
        assert_eq!(
            snapshot.ack_overdue_before,
            snapshot.captured_ts - PRIORITY_INBOX_ACK_OVERDUE_US
        );
        assert_eq!(snapshot.project.id, Some(project));
        assert_eq!(snapshot.agent.id, Some(viewer));
        assert_eq!(snapshot.agent.last_active_ts, 1_000_000);
        assert!(snapshot.agent.registration_token.is_none());
        let direct = conn.query_sync("SELECT read_ts, ack_ts FROM message_recipients WHERE message_id = ? AND agent_id = ?",
            &[Value::BigInt(overdue), Value::BigInt(viewer)]).unwrap();
        assert_eq!(
            direct[0].get_named::<Option<i64>>("read_ts").unwrap(),
            Some(77)
        );
        assert_eq!(direct[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
        let shared = conn.query_sync("SELECT read_ts, ack_ts FROM project_mailbox_receipts WHERE message_id = ? AND agent_id = ?",
            &[Value::BigInt(overdue), Value::BigInt(viewer)]).unwrap();
        assert_eq!(
            shared[0].get_named::<Option<i64>>("read_ts").unwrap(),
            Some(88)
        );
        assert_eq!(
            shared[0].get_named::<Option<i64>>("ack_ts").unwrap(),
            Some(99)
        );
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            1,
            "listing must not create shared read receipts"
        );
    }

    #[test]
    fn priority_snapshot_preserves_filter_precedence_and_all_six_buckets() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        let now = crate::now_micros();
        let old = now - 2 * PRIORITY_INBOX_ACK_OVERDUE_US;
        let urgent = priority_message(
            &conn,
            project,
            sender,
            viewer,
            old,
            "urgent",
            false,
            false,
            (None, None),
        );
        let urgent_overdue = priority_message(
            &conn,
            project,
            sender,
            viewer,
            old,
            "high",
            true,
            true,
            (None, None),
        );
        let overdue = priority_message(
            &conn,
            project,
            sender,
            viewer,
            old,
            "normal",
            true,
            true,
            (Some(1), None),
        );
        let pending = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now - 60_000_000,
            "normal",
            true,
            false,
            (None, None),
        );
        let unread = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now,
            "normal",
            false,
            true,
            (None, None),
        );
        let read_pending = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now,
            "normal",
            true,
            true,
            (Some(2), None),
        );
        let read = priority_message(
            &conn,
            project,
            sender,
            viewer,
            now,
            "urgent",
            true,
            false,
            (Some(3), Some(4)),
        );
        let cases = [
            (
                priority_options(),
                vec![urgent_overdue, urgent, overdue, pending, unread],
            ),
            (
                InboxPriorityOptions {
                    urgent: true,
                    ack_overdue: true,
                    all: true,
                    ..priority_options()
                },
                vec![urgent_overdue, urgent],
            ),
            (
                InboxPriorityOptions {
                    ack_overdue: true,
                    all: true,
                    ..priority_options()
                },
                vec![urgent_overdue, overdue],
            ),
            (
                InboxPriorityOptions {
                    unread: false,
                    ..priority_options()
                },
                vec![
                    urgent_overdue,
                    urgent,
                    overdue,
                    pending,
                    unread,
                    read_pending,
                ],
            ),
            (
                InboxPriorityOptions {
                    all: true,
                    ..priority_options()
                },
                vec![
                    urgent_overdue,
                    urgent,
                    overdue,
                    pending,
                    unread,
                    read_pending,
                    read,
                ],
            ),
            (
                InboxPriorityOptions {
                    all: true,
                    limit: 2,
                    ..priority_options()
                },
                vec![urgent_overdue, urgent],
            ),
        ];
        for (options, expected) in cases {
            let snapshot =
                priority_inbox_snapshot_from_conn(&conn, project, viewer, options).unwrap();
            assert_eq!(
                snapshot
                    .rows
                    .iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                snapshot
                    .rows
                    .iter()
                    .all(|row| row.message.body_md.is_empty())
            );
        }
    }

    #[test]
    fn priority_snapshot_bounds_final_payload_before_hydration_and_rejects_bad_scope() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        let id = priority_message(
            &conn,
            project,
            sender,
            viewer,
            crate::now_micros(),
            "normal",
            false,
            false,
            (None, None),
        );
        conn.execute_raw(&format!(
            "UPDATE messages SET body_md=zeroblob({}) WHERE id={id}",
            MAX_PRIORITY_INBOX_BYTES + 1
        ))
        .unwrap();
        let metadata =
            priority_inbox_snapshot_from_conn(&conn, project, viewer, priority_options()).unwrap();
        assert_eq!(metadata.rows.len(), 1);
        assert_eq!(metadata.rows[0].message.body_md, "");
        struct NoBodyRead<'a> {
            conn: &'a DbConn,
        }
        impl crate::pool::SyncQuery for NoBodyRead<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                assert!(
                    !sql.contains("subject, body_md,"),
                    "body must not materialize before byte refusal"
                );
                self.conn.query_sync(sql, params)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let error = priority_inbox_snapshot_from_conn(
            &NoBodyRead { conn: &conn },
            project,
            viewer,
            InboxPriorityOptions {
                include_bodies: true,
                ..priority_options()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("4 MiB"));
        conn.execute_raw(&format!(
            "UPDATE messages SET body_md='small', subject=zeroblob({}) WHERE id={id}",
            MAX_PRIORITY_INBOX_BYTES + 1
        ))
        .unwrap();
        assert!(
            priority_inbox_snapshot_from_conn(&conn, project, viewer, priority_options())
                .unwrap_err()
                .to_string()
                .contains("4 MiB")
        );
        for limit in [0, MAX_PRIORITY_INBOX_ROWS + 1, usize::MAX] {
            assert!(
                priority_inbox_snapshot_from_conn(
                    &conn,
                    project,
                    viewer,
                    InboxPriorityOptions {
                        limit,
                        ..priority_options()
                    }
                )
                .is_err()
            );
        }
        for (project_id, agent_id) in [
            (0, viewer),
            (project, 0),
            (project + 1, viewer),
            (project, viewer + 100),
        ] {
            assert!(
                priority_inbox_snapshot_from_conn(&conn, project_id, agent_id, priority_options())
                    .is_err()
            );
        }
        conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
    }

    #[test]
    fn priority_snapshot_releases_failed_reads_without_committing_the_caller() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        priority_message(
            &conn,
            project,
            sender,
            viewer,
            crate::now_micros(),
            "urgent",
            false,
            false,
            (None, None),
        );
        struct Failed<'a> {
            conn: &'a DbConn,
            panic: bool,
            fired: std::cell::Cell<bool>,
        }
        impl crate::pool::SyncQuery for Failed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if sql.contains("FROM message_recipients WHERE agent_id")
                    && !self.fired.replace(true)
                {
                    assert!(!self.panic, "injected priority read panic");
                    return self
                        .conn
                        .query_sync("SELECT * FROM missing_priority_source", &[]);
                }
                self.conn.query_sync(sql, params)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        for panic in [false, true] {
            conn.execute_raw("BEGIN IMMEDIATE; UPDATE projects SET slug='caller-pending'")
                .unwrap();
            let failed = Failed {
                conn: &conn,
                panic,
                fired: std::cell::Cell::new(false),
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                priority_inbox_snapshot_from_conn(&failed, project, viewer, priority_options())
            }));
            assert!(failed.fired.get());
            if panic {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_err());
            }
            assert_eq!(
                conn.query_sync(
                    "SELECT slug FROM projects WHERE id = ?",
                    &[Value::BigInt(project)]
                )
                .unwrap()[0]
                    .get_named::<String>("slug")
                    .unwrap(),
                "caller-pending"
            );
            conn.execute_raw("ROLLBACK").unwrap();
            let recovered =
                priority_inbox_snapshot_from_conn(&conn, project, viewer, priority_options())
                    .unwrap();
            assert_eq!(recovered.project.slug, "test");
            assert_eq!(recovered.rows.len(), 1);
            conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        }
    }

    #[test]
    fn priority_snapshot_keeps_identity_receipts_and_arrivals_on_one_peer_commit_boundary() {
        event_snapshot_fixture(|reader, writer, project, viewer| {
            struct Race<'a> {
                reader: &'a DbConn,
                writer: &'a DbConn,
                project: i64,
                viewer: i64,
                fired: std::cell::Cell<bool>,
            }
            impl crate::pool::SyncQuery for Race<'_> {
                fn query_sync(
                    &self,
                    sql: &str,
                    params: &[Value],
                ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                    let rows = self.reader.query_sync(sql, params)?;
                    if sql.contains("FROM message_recipients WHERE agent_id")
                        && !self.fired.replace(true)
                    {
                        self.writer.execute_raw("BEGIN IMMEDIATE")?;
                        self.writer.execute_raw("UPDATE projects SET slug='peer-project'; UPDATE messages SET subject='peer changed'; UPDATE message_recipients SET read_ts=88")?;
                        self.writer.execute_sync(
                            "UPDATE agents SET name='PeerViewer' WHERE id=?",
                            &[Value::BigInt(self.viewer)],
                        )?;
                        let id = insert_message(self.writer, self.project, 1, "peer arrival");
                        self.writer.execute_sync("INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')", &[Value::BigInt(id), Value::BigInt(self.viewer)])?;
                        self.writer.execute_raw("COMMIT")?;
                    }
                    Ok(rows)
                }
                fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                    self.reader.execute_raw(sql)
                }
            }
            let race = Race {
                reader,
                writer,
                project,
                viewer,
                fired: std::cell::Cell::new(false),
            };
            let options = InboxPriorityOptions {
                all: true,
                ..priority_options()
            };
            let snapshot =
                priority_inbox_snapshot_from_conn(&race, project, viewer, options).unwrap();
            assert!(race.fired.get());
            assert_eq!(snapshot.project.slug, "test");
            assert_eq!(snapshot.agent.name, "Viewer");
            assert_eq!(snapshot.rows.len(), 2);
            assert!(
                snapshot
                    .rows
                    .iter()
                    .all(|row| row.message.subject == "test subject" && row.read_ts.is_none())
            );
            let fresh =
                priority_inbox_snapshot_from_conn(reader, project, viewer, options).unwrap();
            assert_eq!(fresh.project.slug, "peer-project");
            assert_eq!(fresh.agent.name, "PeerViewer");
            assert_eq!(fresh.rows.len(), 3);
            assert!(fresh.rows.iter().any(|row| row.read_ts == Some(88)));
            reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        });
    }

    #[test]
    fn fetch_inbox_metadata_rows_omit_body_payload() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let sender_id = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "Recipient");
        let msg_id = insert_message(&conn, pid, sender_id, "thread-1");
        conn.execute_sync(
            "UPDATE messages SET body_md = ? WHERE id = ?",
            &[
                Value::Text("large body payload that metadata reads should not load".repeat(8)),
                Value::BigInt(msg_id),
            ],
        )
        .expect("update message body");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[Value::BigInt(msg_id), Value::BigInt(recipient_id)],
        )
        .expect("insert recipient");

        let full_rows =
            fetch_inbox_rows_from_conn(&conn, pid, recipient_id, false, false, false, None, 10)
                .expect("full inbox fetch");
        assert_eq!(full_rows.len(), 1);
        assert!(
            full_rows[0]
                .message
                .body_md
                .starts_with("large body payload")
        );

        let metadata_rows = fetch_inbox_metadata_rows_from_conn(
            &conn,
            pid,
            recipient_id,
            false,
            false,
            false,
            None,
            10,
        )
        .expect("metadata inbox fetch");
        assert_eq!(metadata_rows.len(), 1);
        assert_eq!(metadata_rows[0].message.id, Some(msg_id));
        assert_eq!(metadata_rows[0].message.subject, "test subject");
        assert!(
            metadata_rows[0].message.body_md.is_empty(),
            "metadata-only inbox reads should not materialize message bodies"
        );
    }

    fn event_snapshot_fixture(test: impl FnOnce(&DbConn, &DbConn, i64, i64)) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("delivery-event-snapshot.sqlite3");
        let reader = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "event reader",
        );
        reader.execute_raw(schema::PRAGMA_DB_INIT_SQL).unwrap();
        block_on({
            let conn = &*reader;
            move |cx| async move {
                schema::migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap();
            }
        });
        let project = insert_project(&reader);
        let sender = insert_agent(&reader, project, "Sender");
        let viewer = insert_agent(&reader, project, "Viewer");
        let direct = insert_message(&reader, project, sender, "direct");
        let shared = insert_message(&reader, project, sender, "shared");
        reader
            .execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(direct), Value::BigInt(viewer)],
            )
            .unwrap();
        reader.execute_sync("INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES(?,?,'to',1000000)",
            &[Value::BigInt(shared),Value::BigInt(project)]).unwrap();
        reader
            .execute_sync(
                crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                &[
                    Value::BigInt(project),
                    Value::BigInt(shared),
                    Value::BigInt(1_000_000),
                ],
            )
            .unwrap();
        let writer = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "event peer writer",
        );
        test(&reader, &writer, project, viewer);
    }

    #[test]
    fn delivery_event_snapshot_preserves_query_only_caller_transactions_and_cursor_errors() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            reader.execute_raw("PRAGMA query_only=ON").unwrap();
            let page = inbox_delivery_events_from_conn(reader, project, viewer, None, 1).unwrap();
            assert!(page.has_more);
            assert_eq!(page.events.len(), 1);
            assert!(matches!(
                inbox_delivery_events_from_conn(
                    reader,
                    project,
                    viewer,
                    Some(page.tail_cursor + 1),
                    1
                ),
                Err(InboxDeliveryEventError::CursorAhead { .. })
            ));
            assert!(inbox_delivery_events_from_conn(reader, project, viewer, None, 0).is_err());
            assert!(
                inbox_delivery_events_from_conn(reader, project, viewer, None, usize::MAX).is_err()
            );
            assert_eq!(
                reader.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1
            );
            reader.execute_raw("PRAGMA query_only=OFF; BEGIN IMMEDIATE; UPDATE messages SET subject='caller pending'").unwrap();
            let pending =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert!(
                pending
                    .events
                    .iter()
                    .all(|event| event.subject == "caller pending")
            );
            reader
                .execute_raw("DELETE FROM inbox_delivery_events WHERE seq=1")
                .unwrap();
            assert!(matches!(
                inbox_delivery_events_from_conn(reader, project, viewer, Some(0), 1),
                Err(InboxDeliveryEventError::CursorExpired { .. })
            ));
            reader.execute_raw("ROLLBACK").unwrap();
            let restored =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(restored.events.len(), 2);
            assert!(
                restored
                    .events
                    .iter()
                    .all(|event| event.subject == "test subject")
            );
            reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        });
    }

    #[test]
    fn delivery_event_snapshot_cleans_up_failed_queries_admission_release_and_unwinding() {
        struct Failed<'a> {
            conn: &'a DbConn,
            mode: u8,
            fired: std::cell::Cell<bool>,
            releases: std::cell::Cell<usize>,
        }
        impl crate::pool::SyncQuery for Failed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if (self.mode == 0 || self.mode == 1)
                    && sql.contains("e.agent_id = ?")
                    && !self.fired.replace(true)
                {
                    assert_ne!(self.mode, 1, "injected event reader unwind");
                    return self
                        .conn
                        .query_sync("SELECT * FROM missing_event_source", &[]);
                }
                self.conn.query_sync(sql, params)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                if sql == "RELEASE SAVEPOINT am_inbox_read" {
                    self.releases.set(self.releases.get() + 1);
                }
                if ((self.mode == 2 && sql == "RELEASE SAVEPOINT am_inbox_read")
                    || (self.mode == 3 && sql == "SAVEPOINT am_inbox_read"))
                    && !self.fired.replace(true)
                {
                    return self
                        .conn
                        .query_sync("SELECT * FROM missing_event_control", &[])
                        .map(|_| ());
                }
                self.conn.execute_raw(sql)
            }
        }
        event_snapshot_fixture(|reader, _, project, viewer| {
            for mode in 0..4 {
                reader
                    .execute_raw("BEGIN IMMEDIATE; UPDATE messages SET subject='caller pending'")
                    .unwrap();
                let failed = Failed {
                    conn: reader,
                    mode,
                    fired: std::cell::Cell::new(false),
                    releases: std::cell::Cell::new(0),
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    inbox_delivery_events_from_conn(&failed, project, viewer, None, 10)
                }));
                if mode == 1 {
                    assert!(result.is_err());
                } else {
                    assert!(result.unwrap().is_err());
                }
                assert!(failed.fired.get());
                assert_eq!(
                    failed.releases.get(),
                    match mode {
                        2 => 2,
                        3 => 0,
                        _ => 1,
                    }
                );
                assert_eq!(
                    reader
                        .query_sync("SELECT subject FROM messages WHERE id=1", &[])
                        .unwrap()[0]
                        .get_named::<String>("subject")
                        .unwrap(),
                    "caller pending"
                );
                reader.execute_raw("ROLLBACK").unwrap();
                reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
                assert_eq!(
                    inbox_delivery_events_from_conn(reader, project, viewer, None, 10)
                        .unwrap()
                        .events
                        .len(),
                    2
                );
            }
        });
    }

    #[test]
    fn delivery_event_snapshot_refuses_missing_shared_schema_after_pruning() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            let tail = inbox_delivery_events_from_conn(reader, project, viewer, None, 10)
                .unwrap()
                .tail_cursor;
            reader
                .execute_raw(
                    "ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries; \
                ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts",
                )
                .unwrap();
            assert!(
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10)
                    .unwrap_err()
                    .to_string()
                    .contains("incomplete project mailbox schema")
            );
            // Removing the last shared event does not make an upgraded
            // database legacy: the durable cursor state preserves that proof.
            reader
                .execute_raw(
                    "DELETE FROM inbox_delivery_events WHERE kind='project'; PRAGMA query_only=ON",
                )
                .unwrap();
            for position in [
                InboxEventPosition::After(None),
                InboxEventPosition::After(Some(tail)),
                InboxEventPosition::Now,
            ] {
                let error = inbox_delivery_events_from_conn(reader, project, viewer, position, 10)
                    .expect_err("pruning cannot authorize a partial direct-only cursor page");
                assert!(
                    error
                        .to_string()
                        .contains("durable inbox delivery cursor state")
                );
            }
            reader
                .execute_raw("PRAGMA query_only=OFF; BEGIN IMMEDIATE; ROLLBACK")
                .unwrap();
        });
    }

    #[test]
    fn delivery_event_snapshot_catalog_failure_cannot_become_empty_shared_mail() {
        struct Broken<'a>(&'a DbConn);
        impl crate::pool::SyncQuery for Broken<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if sql.contains("FROM sqlite_master") {
                    return self
                        .0
                        .query_sync("SELECT * FROM missing_event_catalog", &[]);
                }
                self.0.query_sync(sql, params)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.0.execute_raw(sql)
            }
        }
        event_snapshot_fixture(|reader, _, project, viewer| {
            reader
                .execute_raw("ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries")
                .unwrap();
            let error = inbox_delivery_events_from_conn(&Broken(reader), project, viewer, None, 10)
                .unwrap_err();
            assert!(error.to_string().contains("missing_event_catalog"));
            reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        });
    }

    #[test]
    fn delivery_event_snapshot_refuses_incomplete_shared_schema() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            reader
                .execute_raw("ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries")
                .unwrap();
            let error=inbox_delivery_events_from_conn(reader,project,viewer,None,10)
                .expect_err("missing shared delivery authority must not return a partial direct-only success");
            assert!(
                error
                    .to_string()
                    .contains("incomplete project mailbox schema")
            );
            reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
            reader
                .execute_raw("ALTER TABLE retained_deliveries RENAME TO project_mailbox_deliveries")
                .unwrap();
            assert_eq!(
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10)
                    .unwrap()
                    .events
                    .len(),
                2
            );
        });
    }

    #[test]
    fn delivery_event_snapshot_preserves_tail_and_rows_across_peer_commit() {
        for prune in [false, true] {
            event_snapshot_fixture(|reader, writer, project, viewer| {
                let before =
                    inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
                assert_eq!(before.events.len(), 2);
                struct Race<'a> {
                    reader: &'a DbConn,
                    writer: &'a DbConn,
                    project: i64,
                    viewer: i64,
                    prune: bool,
                    fired: std::cell::Cell<bool>,
                }
                impl crate::pool::SyncQuery for Race<'_> {
                    fn query_sync(
                        &self,
                        sql: &str,
                        params: &[Value],
                    ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                        let rows = self.reader.query_sync(sql, params)?;
                        if sql.contains("AS tail_cursor") && !self.fired.replace(true) {
                            self.writer.execute_raw("BEGIN IMMEDIATE")?;
                            self.writer
                                .execute_raw("UPDATE messages SET subject='peer changed'")?;
                            if self.prune {
                                self.writer
                                    .execute_raw("DELETE FROM inbox_delivery_events")?;
                            }
                            let id = insert_message(self.writer, self.project, 1, "peer arrival");
                            self.writer.execute_sync("INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                                &[Value::BigInt(id),Value::BigInt(self.viewer)])?;
                            self.writer.execute_raw("COMMIT")?;
                        }
                        Ok(rows)
                    }
                    fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                        self.reader.execute_raw(sql)
                    }
                }
                let race = Race {
                    reader,
                    writer,
                    project,
                    viewer,
                    prune,
                    fired: std::cell::Cell::new(false),
                };
                let observed =
                    inbox_delivery_events_from_conn(&race, project, viewer, None, 10).unwrap();
                assert!(race.fired.get());
                assert_eq!(
                    observed, before,
                    "a page and its cursor range must describe one snapshot"
                );
                assert!(
                    observed
                        .events
                        .iter()
                        .all(|event| event.seq <= observed.tail_cursor)
                );
                let after =
                    inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
                assert_eq!(after.events.len(), if prune { 1 } else { 3 });
                assert!(after.tail_cursor > before.tail_cursor);
                reader.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
            });
        }
    }

    #[test]
    fn delivery_event_snapshot_keeps_direct_and_shared_membership_consistent() {
        event_snapshot_fixture(|reader, writer, project, viewer| {
            let before =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            struct Race<'a> {
                reader: &'a DbConn,
                writer: &'a DbConn,
                viewer: i64,
                fired: std::cell::Cell<bool>,
            }
            impl crate::pool::SyncQuery for Race<'_> {
                fn query_sync(
                    &self,
                    sql: &str,
                    params: &[Value],
                ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                    let rows = self.reader.query_sync(sql, params)?;
                    if sql.contains("e.agent_id = ?") && !self.fired.replace(true) {
                        self.writer.execute_sync(
                            "UPDATE agents SET retired_at=7 WHERE id=?",
                            &[Value::BigInt(self.viewer)],
                        )?;
                    }
                    Ok(rows)
                }
                fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                    self.reader.execute_raw(sql)
                }
            }
            let race = Race {
                reader,
                writer,
                viewer,
                fired: std::cell::Cell::new(false),
            };
            assert_eq!(
                inbox_delivery_events_from_conn(&race, project, viewer, None, 10).unwrap(),
                before
            );
            assert!(race.fired.get());
            let after = inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(after.events.len(), 1);
            assert_eq!(after.events[0].kind, "to");
        });
    }

    struct ObservedCursorRead<'a> {
        conn: &'a DbConn,
        calls: std::cell::RefCell<Vec<(String, Vec<Value>, usize)>>,
    }

    impl crate::pool::SyncQuery for ObservedCursorRead<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
            let rows = self.conn.query_sync(sql, params)?;
            self.calls
                .borrow_mut()
                .push((sql.to_string(), params.to_vec(), rows.len()));
            Ok(rows)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.conn.execute_raw(sql)
        }
    }

    fn seed_unrelated_cursor_history(conn: &DbConn, project: i64, first: i64, last: i64) {
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        for start in (first..=last).step_by(128) {
            let end = (start + 127).min(last);
            let agents = (start..=end)
                .map(|id| format!("({id},{project},'Noise{id}','test','test',1000000,1000000)"))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                 VALUES {agents}"
            ))
            .unwrap();
            let messages = (start..=end)
                .map(|id| {
                    format!("({id},{project},{id},'unrelated {id}','unrelated body',1000000)")
                })
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES {messages}"
            ))
            .unwrap();
            let recipients = (start..=end)
                .map(|id| format!("({id},{id},'to')"))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES {recipients}"
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
    }

    #[test]
    fn delivery_cursor_tail_poll_refuses_retained_events_beyond_damaged_watermarks() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            for (damage, tail) in [
                ("UPDATE inbox_delivery_cursor_state SET tail_seq=1", 1),
                ("DELETE FROM inbox_delivery_cursor_state", 0),
            ] {
                reader.execute_raw(damage).unwrap();
                for position in [
                    InboxEventPosition::After(None),
                    InboxEventPosition::After(Some(0)),
                    InboxEventPosition::After(Some(tail)),
                    InboxEventPosition::Now,
                ] {
                    let error =
                        inbox_delivery_events_from_conn(reader, project, viewer, position, 10)
                            .expect_err("a stale tail cannot hide retained delivery events");
                    assert!(
                        error.to_string().contains("exceeds durable tail"),
                        "{error}"
                    );
                }
            }
        });
    }

    #[test]
    fn exhausted_delivery_cursor_refuses_invisible_events_beyond_damaged_tail() {
        event_snapshot_fixture(|reader, _, project, _| {
            // The sender has no direct delivery and cannot see its own shared
            // message. A visible-event check cannot detect its retained key.
            let sender = reader
                .query_sync("SELECT id FROM agents WHERE name='Sender'", &[])
                .unwrap()[0]
                .get_named::<i64>("id")
                .unwrap();
            for damage in [
                "UPDATE inbox_delivery_cursor_state SET tail_seq=1",
                "DELETE FROM inbox_delivery_cursor_state",
            ] {
                reader.execute_raw(damage).unwrap();
                for position in [
                    InboxEventPosition::After(None),
                    InboxEventPosition::After(Some(0)),
                ] {
                    let error =
                        inbox_delivery_events_from_conn(reader, project, sender, position, 10)
                            .expect_err("invisible history must still agree with its durable tail");
                    assert!(
                        error.to_string().contains("exceeds durable tail"),
                        "{error}"
                    );
                    reader.execute_raw("BEGIN; ROLLBACK").unwrap();
                }
            }
        });
    }

    #[test]
    fn exhausted_delivery_cursor_refuses_orphaned_events_beyond_damaged_tail() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            let before =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            reader.execute_raw("PRAGMA foreign_keys=OFF").unwrap();
            reader
                .execute_sync(
                    "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
                     VALUES(?,?,10000,'to',1000000)",
                    &[Value::BigInt(project), Value::BigInt(viewer)],
                )
                .unwrap();
            let actual_tail = inbox_delivery_events_from_conn(
                reader,
                project,
                viewer,
                InboxEventPosition::Now,
                10,
            )
            .unwrap()
            .tail_cursor;
            let damage = "UPDATE inbox_delivery_cursor_state SET tail_seq=? \
                          WHERE scope='agent' AND scope_id=?";
            reader
                .execute_sync(
                    damage,
                    &[Value::BigInt(before.tail_cursor), Value::BigInt(viewer)],
                )
                .unwrap();
            reader.execute_raw("PRAGMA query_only=ON").unwrap();
            for after in [None, Some(before.events[0].seq)] {
                let error = inbox_delivery_events_from_conn(reader, project, viewer, after, 10)
                    .expect_err("an orphan beyond the watermark cannot produce a successful page");
                assert!(
                    error.to_string().contains("exceeds durable tail"),
                    "{error}"
                );
                reader.execute_raw("BEGIN; ROLLBACK").unwrap();
            }

            // A refused read issues no continuation and remains retryable
            // after the cursor state is repaired, including in query-only mode.
            reader.execute_raw("PRAGMA query_only=OFF").unwrap();
            reader
                .execute_sync(damage, &[Value::BigInt(actual_tail), Value::BigInt(viewer)])
                .unwrap();
            reader.execute_raw("PRAGMA query_only=ON").unwrap();
            let repaired =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(repaired.events, before.events);
            assert!(!repaired.has_more);
            assert_eq!(repaired.next_cursor, actual_tail);
        });
    }

    #[test]
    fn delivery_cursor_tail_poll_does_not_hydrate_unrelated_history() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            let baseline =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(baseline.events.len(), 2);
            let mut call_counts = Vec::new();
            for (first, last) in [(10_000, 10_031), (10_032, 11_023)] {
                seed_unrelated_cursor_history(reader, project, first, last);
                let observed = ObservedCursorRead {
                    conn: reader,
                    calls: std::cell::RefCell::new(Vec::new()),
                };
                let page = inbox_delivery_events_from_conn(
                    &observed,
                    project,
                    viewer,
                    Some(baseline.tail_cursor),
                    10,
                )
                .unwrap();
                assert_eq!(page.events, []);
                assert!(!page.has_more);
                assert_eq!(page.next_cursor, baseline.tail_cursor);
                assert_eq!(page.tail_cursor, baseline.tail_cursor);
                assert_eq!(
                    page.oldest_available_cursor,
                    baseline.oldest_available_cursor
                );
                let calls = observed.calls.into_inner();
                let positioned = ObservedCursorRead {
                    conn: reader,
                    calls: std::cell::RefCell::new(Vec::new()),
                };
                assert_eq!(
                    inbox_delivery_events_from_conn(
                        &positioned,
                        project,
                        viewer,
                        InboxEventPosition::Now,
                        1000,
                    )
                    .unwrap(),
                    page
                );
                assert_eq!(positioned.calls.into_inner(), calls);
                assert!(
                    calls.iter().all(|(sql, params, rows)| {
                        !sql.contains("FROM messages")
                            && !sql.contains("JOIN messages")
                            && !sql.contains("body_md")
                            && params.len() <= 5
                            && *rows <= 8
                    }),
                    "an empty tail must not read message history: {calls:?}"
                );
                for (sql, params, _) in calls.iter().filter(|(sql, _, _)| {
                    sql.contains("FROM inbox_delivery_events")
                        || sql.contains("FROM inbox_delivery_cursor_state")
                }) {
                    if sql.contains("FROM inbox_delivery_events") {
                        assert!(
                            sql.contains("e.cursor_seq ")
                                && sql.contains("ORDER BY e.cursor_seq ASC, e.seq ASC"),
                            "event probes must seek the generated cursor in order: {sql}"
                        );
                        assert!(
                            sql.ends_with("LIMIT 1"),
                            "position and tail polls should only seek ledger bounds: {sql}"
                        );
                    }
                    // EXPLAIN QUERY PLAN can label a bounded covering seek as
                    // SCAN on the pinned engine. Inspect the executed query's
                    // bytecode instead of accepting that ambiguous label.
                    let program = reader
                        .query_sync(&format!("EXPLAIN {sql}"), params)
                        .unwrap();
                    let opcodes = program
                        .iter()
                        .map(|row| row.get_as::<String>(1).unwrap())
                        .collect::<Vec<_>>();
                    assert!(
                        opcodes
                            .iter()
                            .any(|op| matches!(op.as_str(), "SeekGE" | "SeekGT")),
                        "cursor scope must begin with an index seek: {sql}: {opcodes:?}"
                    );
                    // The engine retains a scan fallback for noninteger
                    // range keys. Our bound cursors are integers, so only
                    // scans outside that guarded fallback are regressions.
                    let fallback = opcodes.iter().position(|op| op == "IsType");
                    assert!(
                        opcodes.iter().enumerate().all(|(at, op)| {
                            !matches!(op.as_str(), "Rewind" | "Last")
                                || fallback.is_some_and(|guard| guard < at)
                        }),
                        "cursor scope must not walk the ledger for integer keys: {sql}: {opcodes:?}"
                    );
                }
                call_counts.push(calls.len());
            }
            assert_eq!(call_counts[0], call_counts[1]);
            assert!(call_counts[0] <= 16, "bounded tail probes: {call_counts:?}");
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_cursor_merges_early_shared_mail_before_later_direct_orphans() {
        let mut controls = Vec::new();
        let mut work = Vec::new();
        for orphan_count in [256_i64, 1024] {
            let conn = test_conn();
            let project = insert_project(&conn);
            let sender = insert_agent(&conn, project, "Sender");
            let viewer = insert_agent(&conn, project, "Viewer");
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            let mut messages = Vec::new();
            for thread in [
                "shared-one",
                "shared-two",
                "shared-three",
                "shared-four",
                "shared-five",
            ] {
                let message = insert_message(&conn, project, sender, thread);
                conn.execute_sync(
                    "INSERT INTO project_mailbox_deliveries \
                     (message_id,project_id,kind,delivered_ts) VALUES(?,?,'to',1000000)",
                    &[Value::BigInt(message), Value::BigInt(project)],
                )
                .unwrap();
                conn.execute_sync(
                    crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                    &[
                        Value::BigInt(project),
                        Value::BigInt(message),
                        Value::BigInt(1_000_000),
                    ],
                )
                .unwrap();
                messages.push(message);
            }
            let foreign_project = project + 1;
            conn.execute_sync(
                "INSERT INTO projects(id,slug,human_key,created_at) \
                 VALUES(?,'foreign-cursor','/tmp/foreign-cursor',1000000)",
                &[Value::BigInt(foreign_project)],
            )
            .unwrap();
            let foreign_agent = insert_agent(&conn, foreign_project, "Foreign");
            let foreign_message = insert_message(&conn, foreign_project, foreign_agent, "foreign");
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(foreign_message), Value::BigInt(foreign_agent)],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO project_mailbox_deliveries \
                 (message_id,project_id,kind,delivered_ts) VALUES(?,?,'to',1000000)",
                &[
                    Value::BigInt(foreign_message),
                    Value::BigInt(foreign_project),
                ],
            )
            .unwrap();
            conn.execute_sync(
                crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                &[
                    Value::BigInt(foreign_project),
                    Value::BigInt(foreign_message),
                    Value::BigInt(1_000_000),
                ],
            )
            .unwrap();
            // An imported event can match the recipient index while belonging
            // to another project. Its header must never enter this page.
            conn.execute_sync(
                "INSERT INTO inbox_delivery_events \
                 (project_id,agent_id,message_id,kind,delivered_ts) VALUES(?,?,?,'to',1000000)",
                &[
                    Value::BigInt(foreign_project),
                    Value::BigInt(viewer),
                    Value::BigInt(foreign_message),
                ],
            )
            .unwrap();
            conn.execute_raw("COMMIT; PRAGMA foreign_keys=OFF; BEGIN IMMEDIATE")
                .unwrap();
            for first in (10_000..10_000 + orphan_count).step_by(128) {
                let last = (first + 127).min(9_999 + orphan_count);
                let rows = (first..=last)
                    .map(|id| format!("({project},{viewer},{id},'to',1000000)"))
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO inbox_delivery_events \
                     (project_id,agent_id,message_id,kind,delivered_ts) VALUES {rows}"
                ))
                .unwrap();
            }
            // Direct precedence is independent of the lookahead window: this
            // receipt suppresses shared 2 even though its direct event lies
            // beyond more than one page of orphan candidates. Visible order
            // is shared 1, 3, 4, 5, then this distant direct delivery.
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'bcc')",
                &[Value::BigInt(messages[1]), Value::BigInt(viewer)],
            )
            .unwrap();
            conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();

            let observed = ObservedCursorRead {
                conn: &conn,
                calls: std::cell::RefCell::new(Vec::new()),
            };
            let first = inbox_delivery_events_from_conn(&observed, project, viewer, Some(0), 3)
                .expect("early shared mail fills the page before the direct orphan suffix");
            assert_eq!(
                first
                    .events
                    .iter()
                    .map(|event| event.message_id)
                    .collect::<Vec<_>>(),
                [messages[0], messages[2], messages[3]]
            );
            assert!(first.has_more);
            assert!(
                first
                    .events
                    .windows(2)
                    .all(|pair| pair[0].seq < pair[1].seq)
            );
            assert!(
                first
                    .events
                    .iter()
                    .all(|event| { event.kind == "project" && event.sender_name == "Sender" })
            );
            assert_eq!(first.next_cursor, first.events.last().unwrap().seq);
            controls.push((
                first.events.clone(),
                first.next_cursor,
                first.oldest_available_cursor,
            ));

            let calls = observed.calls.into_inner();
            assert!(calls.iter().all(|(sql, params, rows)| {
                !sql.contains("body_md")
                    && params.len() <= inbox::PAGE_SIZE + 1
                    && *rows <= inbox::PAGE_SIZE
            }));
            let event_rows = calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("FROM inbox_delivery_events"))
                .map(|(_, _, rows)| *rows)
                .sum::<usize>();
            let header_queries = calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("FROM messages"))
                .collect::<Vec<_>>();
            let header_ids = header_queries
                .iter()
                .map(|(_, params, _)| params.len())
                .sum::<usize>();
            assert!(header_ids > 0, "the real message headers must be hydrated");
            assert!(
                header_queries.iter().all(|(_, params, _)| {
                    params
                        .iter()
                        .all(|value| !matches!(value, Value::BigInt(id) if *id == foreign_message))
                }),
                "foreign-scope headers must not be requested"
            );
            work.push((calls.len(), event_rows, header_ids));

            // Exhausting the next page must still traverse the orphan suffix;
            // that necessary work is separate from the bounded first page.
            let second =
                inbox_delivery_events_from_conn(&conn, project, viewer, Some(first.next_cursor), 3)
                    .unwrap();
            assert_eq!(second.events.len(), 2);
            assert_eq!(second.events[0].message_id, messages[4]);
            assert_eq!(second.events[0].kind, "project");
            assert_eq!(second.events[1].message_id, messages[1]);
            assert_eq!(second.events[1].kind, "bcc");
            assert!(
                second
                    .events
                    .iter()
                    .all(|event| event.sender_name == "Sender")
            );
            assert!(second.events[0].seq > first.next_cursor);
            assert!(second.events[0].seq < second.events[1].seq);
            assert!(
                second.events[1].seq - first.next_cursor > i64::try_from(inbox::PAGE_SIZE).unwrap(),
                "the direct override must remain beyond the first candidate buffer"
            );
            assert!(!second.has_more);
            assert_eq!(second.tail_cursor, first.tail_cursor);
            assert_eq!(second.next_cursor, first.tail_cursor);
            let empty = ObservedCursorRead {
                conn: &conn,
                calls: std::cell::RefCell::new(Vec::new()),
            };
            let tail = inbox_delivery_events_from_conn(
                &empty,
                project,
                viewer,
                Some(second.next_cursor),
                3,
            )
            .unwrap();
            assert_eq!(tail.events, Vec::<InboxDeliveryEvent>::new());
            assert!(!tail.has_more);
            assert_eq!(tail.next_cursor, second.next_cursor);
            assert!(
                empty.calls.into_inner().iter().all(|(sql, _, _)| {
                    !sql.contains("FROM messages") && !sql.contains("body_md")
                })
            );
        }
        assert_eq!(
            controls[0], controls[1],
            "history growth must preserve the first page"
        );
        assert_eq!(
            work[0], work[1],
            "first-page work must not grow with the direct orphan suffix"
        );
        for (_, event_rows, header_ids) in work {
            assert!(
                event_rows <= 2 * inbox::PAGE_SIZE + 4,
                "only bounded candidate lookahead is needed"
            );
            assert!(
                header_ids <= 2 * inbox::PAGE_SIZE,
                "late history must not be eagerly hydrated"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_cursor_fills_direct_page_without_hydrating_later_shared_history() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        let mut direct_messages = Vec::new();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        for thread in ["direct-one", "direct-two", "direct-three", "direct-four"] {
            let message = insert_message(&conn, project, sender, thread);
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(message), Value::BigInt(viewer)],
            )
            .unwrap();
            direct_messages.push(message);
        }
        conn.execute_raw("COMMIT").unwrap();
        let mut work = Vec::new();
        for (first, last) in [(10_000, 10_255), (10_256, 11_023)] {
            conn.execute_raw("PRAGMA query_only=OFF; BEGIN IMMEDIATE")
                .unwrap();
            for start in (first..=last).step_by(128) {
                let end = (start + 127).min(last);
                let messages = (start..=end)
                    .map(|id| {
                        let (author, created) = if id % 2 == 0 {
                            (viewer, 1_000_000)
                        } else {
                            (sender, 999_999)
                        };
                        format!("({id},{project},{author},'late shared candidate','private body',{created})")
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                     VALUES {messages}"
                ))
                .unwrap();
            }
            for sql in [
                "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
                 SELECT id,project_id,'to',created_ts FROM messages WHERE id BETWEEN ? AND ?",
                "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
                 SELECT project_id,NULL,id,'project',created_ts FROM messages \
                 WHERE id BETWEEN ? AND ? ORDER BY id",
            ] {
                conn.execute_sync(sql, &[Value::BigInt(first), Value::BigInt(last)])
                    .unwrap();
            }
            conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();
            let observed = ObservedCursorRead {
                conn: &conn,
                calls: std::cell::RefCell::new(Vec::new()),
            };
            let first = inbox_delivery_events_from_conn(&observed, project, viewer, Some(0), 3)
                .expect("direct deliveries fill the page before the shared suffix");
            assert_eq!(
                first
                    .events
                    .iter()
                    .map(|event| event.message_id)
                    .collect::<Vec<_>>(),
                direct_messages[..3]
            );
            assert!(first.has_more);
            assert!(
                first
                    .events
                    .windows(2)
                    .all(|pair| pair[0].seq < pair[1].seq)
            );
            assert!(first.events.iter().all(|event| event.kind == "to"));
            assert_eq!(first.next_cursor, first.events[2].seq);
            assert!(
                first.tail_cursor > first.next_cursor + 1,
                "shared history must exist beyond the fourth direct delivery"
            );
            let calls = observed.calls.into_inner();
            assert!(
                calls.iter().all(|(sql, params, rows)| {
                    !sql.contains("body_md")
                        && params.len() <= inbox::PAGE_SIZE + 1
                        && *rows <= inbox::PAGE_SIZE
                        && sql != crate::project_mailbox::SHARED_VIEWER_SQL
                        && !sql.contains("FROM message_recipients")
                        && (!sql.contains("FROM project_mailbox_deliveries")
                            || sql.ends_with("LIMIT 0"))
                        && (!sql.contains("FROM project_mailbox_receipts")
                            || sql.ends_with("LIMIT 0"))
                }),
                "late shared candidates must not trigger viewer, delivery, or receipt hydration"
            );
            let header_queries = calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("FROM messages"))
                .collect::<Vec<_>>();
            let header_ids = header_queries
                .iter()
                .map(|(_, params, _)| params.len())
                .sum::<usize>();
            assert_eq!(
                header_ids, 4,
                "hydrate only the requested direct page and its probe"
            );
            assert!(
                header_queries.iter().all(|(_, params, _)| {
                    params.iter().all(
                        |value| matches!(value, Value::BigInt(id) if direct_messages.contains(id)),
                    )
                }),
                "shared headers are beyond the completed visible window"
            );
            let event_rows = calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("FROM inbox_delivery_events"))
                .map(|(_, _, rows)| *rows)
                .sum::<usize>();
            assert!(event_rows <= 2 * inbox::PAGE_SIZE + 4);
            work.push((calls.len(), event_rows, header_ids));
        }
        assert_eq!(
            work[0], work[1],
            "growing shared history must not grow direct-page work"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_cursor_pages_past_invisible_and_dangling_candidates() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        // Retain broken imported references as candidates: the former JOIN
        // omitted these, and a bounded reader must continue past them too.
        conn.execute_raw("PRAGMA foreign_keys=OFF; BEGIN IMMEDIATE")
            .unwrap();
        for first in (1..=600).step_by(128) {
            let last = (first + 127).min(600);
            let messages = (first..=last)
                .map(|id| {
                    format!("({id},{project},{sender},'before membership','private body',999999)")
                })
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES {messages}"
            ))
            .unwrap();
        }
        conn.execute_raw(&format!(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',created_ts FROM messages; \
             INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
             SELECT project_id,NULL,id,'project',created_ts FROM messages ORDER BY id; \
             INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
             VALUES({project},{viewer},10000,'to',1000000), \
                   ({project},NULL,10001,'project',1000000); \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(10001,{project},'to',1000000)"
        ))
        .unwrap();
        let mut expected = Vec::new();
        for (id, kind, direct, author) in [
            (601, "bcc", true, sender),
            (602, "project", false, sender),
            (603, "to", true, sender),
            (604, "project", false, viewer),
            (605, "project", false, sender),
            (606, "project", false, viewer),
        ] {
            conn.execute_sync(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES(?,?,?,'visible subject','body must not be fetched',1000000)",
                &[
                    Value::BigInt(id),
                    Value::BigInt(project),
                    Value::BigInt(author),
                ],
            )
            .unwrap();
            conn.execute_sync(
                "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
                 VALUES(?,?,'to',1000000)",
                &[Value::BigInt(id), Value::BigInt(project)],
            )
            .unwrap();
            conn.execute_sync(
                crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                &[
                    Value::BigInt(project),
                    Value::BigInt(id),
                    Value::BigInt(1_000_000),
                ],
            )
            .unwrap();
            if direct {
                conn.execute_sync(
                    "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,?)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(viewer),
                        Value::Text(kind.to_string()),
                    ],
                )
                .unwrap();
            }
            if author != viewer {
                expected.push((id, kind.to_string()));
            }
        }
        // Exhaustion must consume dangling direct keys after visible mail,
        // just as it consumes the preceding invisible shared candidates.
        conn.execute_sync(
            "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
             VALUES(?,?,10002,'to',1000000)",
            &[Value::BigInt(project), Value::BigInt(viewer)],
        )
        .unwrap();
        conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();
        let observed = ObservedCursorRead {
            conn: &conn,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let first = inbox_delivery_events_from_conn(&observed, project, viewer, Some(0), 2)
            .expect("invisible pages do not end the cursor stream");
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| (event.message_id, event.kind.clone()))
                .collect::<Vec<_>>(),
            expected[..2]
        );
        assert!(first.has_more);
        assert_eq!(first.next_cursor, first.events[1].seq);
        let second =
            inbox_delivery_events_from_conn(&observed, project, viewer, Some(first.next_cursor), 2)
                .expect("resume after the processed page only");
        assert_eq!(
            second
                .events
                .iter()
                .map(|event| (event.message_id, event.kind.clone()))
                .collect::<Vec<_>>(),
            expected[2..]
        );
        assert!(!second.has_more);
        assert_eq!(second.tail_cursor, first.tail_cursor);
        assert_eq!(second.next_cursor, first.tail_cursor);
        assert!(second.events.last().unwrap().seq < second.next_cursor);
        assert!(second.events[0].seq > first.next_cursor);
        assert!(
            first
                .events
                .iter()
                .chain(&second.events)
                .all(|event| event.subject == "visible subject" && event.sender_name == "Sender")
        );
        let calls = observed.calls.into_inner();
        assert!(
            calls.iter().all(|(sql, params, rows)| {
                !sql.contains("body_md") && params.len() <= 257 && *rows <= 256
            }),
            "candidate hydration must remain page-bounded and body-free: {calls:?}"
        );
        let event_pages = calls
            .iter()
            .filter(|(sql, _, _)| {
                sql.contains("FROM inbox_delivery_events") && sql.contains("seq >")
            })
            .count();
        assert!(event_pages >= 3, "the fixture must cross candidate pages");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn exhausted_delivery_cursor_consumes_invisible_history_and_resumes_new_mail() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        let mut previous_tail = 0;
        let mut empty_poll_calls = Vec::new();
        for (first, last) in [(1, 32), (33, 1024)] {
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            for start in (first..=last).step_by(128) {
                let end = (start + 127).min(last);
                // Alternate permanently invisible shared candidates: the
                // viewer's own mail and messages sent before it registered.
                let messages = (start..=end)
                    .map(|id| {
                        let (author, created) = if id % 2 == 0 {
                            (viewer, 1_000_000)
                        } else {
                            (sender, 999_999)
                        };
                        format!(
                            "({id},{project},{author},'invisible {id}','private body',{created})"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                conn.execute_raw(&format!(
                    "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                     VALUES {messages}; \
                     INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
                     SELECT id,project_id,'to',created_ts FROM messages \
                     WHERE id BETWEEN {start} AND {end}; \
                     INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
                     SELECT project_id,NULL,id,'project',created_ts FROM messages \
                     WHERE id BETWEEN {start} AND {end} ORDER BY id"
                ))
                .unwrap();
            }
            conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();

            // Bootstrap still examines its retained candidates, and a normal
            // resumed scan consumes only the complete observed suffix.
            let observed = ObservedCursorRead {
                conn: &conn,
                calls: std::cell::RefCell::new(Vec::new()),
            };
            let page = inbox_delivery_events_from_conn(
                &observed,
                project,
                viewer,
                (first != 1).then_some(previous_tail),
                3,
            )
            .unwrap();
            assert_eq!(page.events, Vec::<InboxDeliveryEvent>::new());
            assert!(!page.has_more);
            assert!(page.tail_cursor > previous_tail);
            assert_eq!(page.next_cursor, page.tail_cursor);
            assert!(
                observed
                    .calls
                    .borrow()
                    .iter()
                    .any(|(sql, _, rows)| sql.contains("FROM messages") && *rows > 0),
                "the first scan must actually examine invisible candidates"
            );

            let polled = ObservedCursorRead {
                conn: &conn,
                calls: std::cell::RefCell::new(Vec::new()),
            };
            let empty = inbox_delivery_events_from_conn(
                &polled,
                project,
                viewer,
                Some(page.next_cursor),
                3,
            )
            .unwrap();
            assert_eq!(empty, page);
            let calls = polled.calls.into_inner();
            assert!(calls.iter().all(|(sql, _, rows)| {
                !sql.contains("FROM messages")
                    && !sql.contains("JOIN messages")
                    && !sql.contains("body_md")
                    && *rows <= 1
            }));
            empty_poll_calls.push(calls.len());
            previous_tail = page.next_cursor;
            conn.execute_raw("PRAGMA query_only=OFF").unwrap();
        }
        assert_eq!(empty_poll_calls[0], empty_poll_calls[1]);
        assert!(empty_poll_calls[0] <= 16);

        let fresh = insert_message(&conn, project, sender, "after empty poll");
        conn.execute_sync(
            "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
            &[Value::BigInt(fresh), Value::BigInt(viewer)],
        )
        .unwrap();
        let shared = insert_message(&conn, project, sender, "shared after empty poll");
        conn.execute_sync(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(?,?,'to',1000000)",
            &[Value::BigInt(shared), Value::BigInt(project)],
        )
        .unwrap();
        conn.execute_sync(
            crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
            &[
                Value::BigInt(project),
                Value::BigInt(shared),
                Value::BigInt(1_000_000),
            ],
        )
        .unwrap();
        let resumed =
            inbox_delivery_events_from_conn(&conn, project, viewer, Some(previous_tail), 3)
                .unwrap();
        assert_eq!(
            resumed
                .events
                .iter()
                .map(|event| event.message_id)
                .collect::<Vec<_>>(),
            [fresh, shared]
        );
        assert!(resumed.events.iter().all(|event| event.seq > previous_tail));
        assert_eq!(resumed.next_cursor, resumed.tail_cursor);
        assert!(!resumed.has_more);
    }

    #[test]
    fn consumed_delivery_cursor_keeps_snapshot_visibility_after_policy_changes() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            reader
                .execute_sync(
                    "UPDATE agents SET contact_policy='block_all' WHERE id=?",
                    &[Value::BigInt(viewer)],
                )
                .unwrap();
            let blocked =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(blocked.events.len(), 1);
            assert_eq!(blocked.events[0].kind, "to");
            assert_eq!(blocked.next_cursor, blocked.tail_cursor);

            reader
                .execute_sync(
                    "UPDATE agents SET contact_policy='auto' WHERE id=?",
                    &[Value::BigInt(viewer)],
                )
                .unwrap();
            let resumed = inbox_delivery_events_from_conn(
                reader,
                project,
                viewer,
                Some(blocked.next_cursor),
                10,
            )
            .unwrap();
            assert_eq!(resumed.events, Vec::<InboxDeliveryEvent>::new());
            assert_eq!(resumed.next_cursor, blocked.next_cursor);
            // Consuming a cursor does not remove history. An explicit replay
            // still applies the new visibility policy to retained events.
            let replay =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            assert_eq!(replay.events.len(), 2);
        });
    }

    #[test]
    fn inbox_delivery_events_are_append_only_paginated_and_cursor_checked() {
        let conn = test_conn();
        let project_id = insert_project(&conn);
        let sender_id = insert_agent(&conn, project_id, "Sender");
        let recipient_id = insert_agent(&conn, project_id, "Recipient");
        let mut message_ids = Vec::new();
        for thread_id in ["thread-1", "thread-2", "thread-3"] {
            let message_id = insert_message(&conn, project_id, sender_id, thread_id);
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
                &[Value::BigInt(message_id), Value::BigInt(recipient_id)],
            )
            .expect("insert recipient and durable delivery event");
            message_ids.push(message_id);
        }

        let first = inbox_delivery_events_from_conn(&conn, project_id, recipient_id, None, 2)
            .expect("first event page");
        assert_eq!(first.events.len(), 2);
        assert!(first.has_more);
        assert_eq!(
            first
                .events
                .iter()
                .map(|event| event.message_id)
                .collect::<Vec<_>>(),
            message_ids[..2]
        );
        assert!(
            first.events[0].seq < first.events[1].seq,
            "recipient events must be oldest-first by independent cursor"
        );
        assert_eq!(first.events[0].subject, "test subject");
        assert_eq!(first.events[0].sender_name, "Sender");
        assert_eq!(first.events[0].kind, "to");

        // Draining unread state changes the snapshot but never rewrites or
        // hides a delivery event that a restart-safe monitor still needs.
        conn.execute_sync(
            "UPDATE message_recipients SET read_ts = 2000000 WHERE agent_id = ?1",
            &[Value::BigInt(recipient_id)],
        )
        .expect("mark recipients read");
        let second = inbox_delivery_events_from_conn(
            &conn,
            project_id,
            recipient_id,
            Some(first.next_cursor),
            2,
        )
        .expect("second event page");
        assert_eq!(second.events.len(), 1);
        assert!(!second.has_more);
        assert_eq!(second.events[0].message_id, message_ids[2]);
        assert_eq!(second.next_cursor, second.events[0].seq);

        let ahead = inbox_delivery_events_from_conn(
            &conn,
            project_id,
            recipient_id,
            Some(second.tail_cursor + 1),
            1,
        )
        .expect_err("future cursors must never look like empty delivery");
        assert!(matches!(ahead, InboxDeliveryEventError::CursorAhead { .. }));

        conn.execute_sync(
            "DELETE FROM inbox_delivery_events WHERE seq = ?1",
            &[Value::BigInt(first.events[0].seq)],
        )
        .expect("simulate a pruned historical event");
        let expired = inbox_delivery_events_from_conn(&conn, project_id, recipient_id, Some(0), 1)
            .expect_err("cursor before retained floor must be explicit");
        assert!(matches!(
            expired,
            InboxDeliveryEventError::CursorExpired { .. }
        ));
    }

    #[test]
    fn bootstrap_cursor_survives_unrelated_recipients_advancing_global_seq() {
        // GH#238: `seq` is a global AUTOINCREMENT. A monitor that positioned
        // itself on an empty inbox (cursor 0) must receive its first delivery
        // even when unrelated recipients have advanced the global sequence in
        // the meantime — the gap below its own oldest event is other
        // recipients' traffic, not lost history, and must never read as
        // CURSOR_EXPIRED while nothing has been pruned.
        let conn = test_conn();
        let project_id = insert_project(&conn);
        let sender_id = insert_agent(&conn, project_id, "Sender");
        let other_id = insert_agent(&conn, project_id, "Other");
        let late_id = insert_agent(&conn, project_id, "Latecomer");

        // Position-now on an empty inbox: tail 0, no events.
        let empty = inbox_delivery_events_from_conn(&conn, project_id, late_id, None, 5)
            .expect("empty inbox page");
        assert_eq!(empty.events, [] as [InboxDeliveryEvent; 0]);
        assert_eq!(empty.tail_cursor, 0);

        // Unrelated traffic advances the global sequence well past 0.
        for _ in 0..5 {
            let noise_id = insert_message(&conn, project_id, sender_id, "noise-thread");
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
                &[Value::BigInt(noise_id), Value::BigInt(other_id)],
            )
            .expect("persist unrelated recipient");
        }

        // The latecomer's FIRST delivery lands at a high global seq.
        let handoff_id = insert_message(&conn, project_id, sender_id, "handoff-thread");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[Value::BigInt(handoff_id), Value::BigInt(late_id)],
        )
        .expect("persist latecomer recipient");

        // Resuming from the persisted cursor 0 must deliver it.
        let page = inbox_delivery_events_from_conn(&conn, project_id, late_id, Some(0), 5)
            .expect("bootstrap cursor must not expire while nothing was pruned (GH#238)");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].message_id, handoff_id);
        assert!(page.oldest_available_cursor.expect("own oldest") > 1);

        // Retaining no unrelated events must not turn that same valid
        // bootstrap cursor into a false expiry for this recipient.
        conn.execute_sync(
            "DELETE FROM inbox_delivery_events WHERE agent_id = ?",
            &[Value::BigInt(other_id)],
        )
        .expect("prune only another recipient's history");
        assert_eq!(
            inbox_delivery_events_from_conn(&conn, project_id, late_id, Some(0), 5)
                .expect("unrelated retention cannot expire a valid recipient cursor"),
            page
        );
    }

    #[test]
    fn delivery_cursor_records_own_holes_and_preserves_a_fully_pruned_tail() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let other = insert_agent(&conn, project, "Other");
        let viewer = insert_agent(&conn, project, "Viewer");
        for recipient in [other, viewer, viewer] {
            let message = insert_message(&conn, project, sender, "retention");
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(message), Value::BigInt(recipient)],
            )
            .unwrap();
        }
        let before = inbox_delivery_events_from_conn(&conn, project, viewer, None, 10).unwrap();
        assert_eq!(before.events.len(), 2);
        let lost = before.events[0].seq;
        conn.execute_sync(
            "DELETE FROM inbox_delivery_events WHERE seq = ?",
            &[Value::BigInt(lost)],
        )
        .unwrap();
        assert_eq!(
            conn.query_sync("SELECT MIN(seq) FROM inbox_delivery_events", &[])
                .unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1,
            "another recipient still retains the global first event"
        );
        let error = inbox_delivery_events_from_conn(&conn, project, viewer, Some(0), 10)
            .expect_err("a recipient loss is observable despite retained global seq 1");
        assert!(matches!(
            error,
            InboxDeliveryEventError::CursorExpired { oldest_available, .. }
                if oldest_available == lost + 1
        ));
        let resumed = inbox_delivery_events_from_conn(&conn, project, viewer, Some(lost), 10)
            .expect("the advertised recovery boundary can be used exactly once");
        assert_eq!(resumed.events, before.events[1..]);

        conn.execute_sync(
            "DELETE FROM inbox_delivery_events WHERE agent_id = ?",
            &[Value::BigInt(viewer)],
        )
        .unwrap();
        let empty =
            inbox_delivery_events_from_conn(&conn, project, viewer, Some(before.tail_cursor), 10)
                .expect("processing an event before retention keeps its cursor valid");
        assert_eq!(empty.events, [] as [InboxDeliveryEvent; 0]);
        assert_eq!(empty.oldest_available_cursor, None);
        assert_eq!(empty.tail_cursor, before.tail_cursor);
        assert_eq!(empty.next_cursor, before.tail_cursor);
        assert!(!empty.has_more);
        let fresh = inbox_delivery_events_from_conn(&conn, project, viewer, None, 10).unwrap();
        assert_eq!(fresh.events, empty.events);
        assert_eq!(fresh.next_cursor, before.tail_cursor);
        assert_eq!(
            inbox_delivery_events_from_conn(&conn, project, viewer, Some(fresh.next_cursor), 10)
                .expect("the first empty page must issue a resumable cursor"),
            fresh
        );
    }

    #[test]
    fn bootstrap_continuation_respects_retained_events_on_both_sides_of_a_hole() {
        let conn = test_conn();
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let viewer = insert_agent(&conn, project, "Viewer");
        for _ in 0..5 {
            let message = insert_message(&conn, project, sender, "retention");
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(message), Value::BigInt(viewer)],
            )
            .unwrap();
        }
        let page =
            |after, limit| inbox_delivery_events_from_conn(&conn, project, viewer, after, limit);
        let original = page(None, 5).unwrap();
        let hole = original.events[3].seq;
        conn.execute_sync(
            "DELETE FROM inbox_delivery_events WHERE seq = ?",
            &[Value::BigInt(hole)],
        )
        .unwrap();

        let partial = page(None, 2).unwrap();
        assert_eq!(partial.events, original.events[..2]);
        assert!(partial.has_more);
        assert_eq!(partial.next_cursor, original.events[1].seq);
        assert!(matches!(
            page(Some(partial.next_cursor), 2),
            Err(InboxDeliveryEventError::CursorExpired { .. })
        ));

        let through_hole = page(None, 3).unwrap();
        assert_eq!(through_hole.events, original.events[..3]);
        assert!(through_hole.has_more);
        assert_eq!(through_hole.next_cursor, hole);
        let resumed = page(Some(through_hole.next_cursor), 3).unwrap();
        assert_eq!(resumed.events, original.events[4..]);
        assert!(!resumed.has_more);
    }

    #[test]
    fn shared_cursor_loss_uses_viewer_visibility_and_rolls_back_with_message_deletion() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            let before =
                inbox_delivery_events_from_conn(reader, project, viewer, None, 10).unwrap();
            let shared = before
                .events
                .iter()
                .find(|event| event.kind == "project")
                .unwrap();
            let sender = reader
                .query_sync(
                    "SELECT sender_id FROM messages WHERE id = ?",
                    &[Value::BigInt(shared.message_id)],
                )
                .unwrap()[0]
                .get_as::<i64>(0)
                .unwrap();
            let late = insert_agent(reader, project, "Latecomer");
            let blocked = insert_agent(reader, project, "Blocked");
            reader
                .execute_sync(
                    "UPDATE agents SET inception_ts = 2000000 WHERE id = ?",
                    &[Value::BigInt(late)],
                )
                .unwrap();
            reader
                .execute_sync(
                    "UPDATE agents SET contact_policy = 'block_all' WHERE id = ?",
                    &[Value::BigInt(blocked)],
                )
                .unwrap();

            reader.execute_raw("BEGIN IMMEDIATE").unwrap();
            reader
                .execute_sync(
                    "DELETE FROM messages WHERE id = ?",
                    &[Value::BigInt(shared.message_id)],
                )
                .unwrap();
            assert!(matches!(
                inbox_delivery_events_from_conn(reader, project, viewer, Some(0), 10),
                Err(InboxDeliveryEventError::CursorExpired { oldest_available, .. })
                    if oldest_available == shared.seq + 1
            ));
            for excluded in [sender, late, blocked] {
                let page = inbox_delivery_events_from_conn(reader, project, excluded, Some(0), 10)
                    .expect("an invisible shared delivery cannot expire this viewer's cursor");
                assert_eq!(page.events, [] as [InboxDeliveryEvent; 0]);
                assert_eq!(page.tail_cursor, before.tail_cursor);
            }
            reader.execute_raw("ROLLBACK").unwrap();
            assert_eq!(
                inbox_delivery_events_from_conn(reader, project, viewer, Some(0), 10)
                    .expect("rollback must restore event rows and their loss watermark"),
                before
            );
        });
    }

    #[test]
    fn message_delivery_receipt_snapshot_keeps_direct_and_shared_facts_on_one_commit() {
        event_snapshot_fixture(|reader, writer, project, viewer| {
            let shared_viewer = insert_agent(reader, project, "SharedViewer");
            let message = reader
                .query_sync(
                    "SELECT message_id FROM message_recipients WHERE agent_id = ?",
                    &[Value::BigInt(viewer)],
                )
                .unwrap()[0]
                .get_named::<i64>("message_id")
                .unwrap();
            writer
                .execute_sync(
                    "INSERT INTO project_mailbox_deliveries \
                     (message_id, project_id, kind, delivered_ts) VALUES (?, ?, 'to', 1000000)",
                    &[Value::BigInt(message), Value::BigInt(project)],
                )
                .unwrap();
            reader.execute_raw("PRAGMA query_only = ON").unwrap();

            struct PeerCommit<'a> {
                reader: &'a DbConn,
                writer: &'a DbConn,
                message: i64,
                shared_viewer: i64,
                committed: std::cell::Cell<bool>,
            }
            impl crate::pool::SyncQuery for PeerCommit<'_> {
                fn query_sync(
                    &self,
                    sql: &str,
                    params: &[Value],
                ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                    let rows = self.reader.query_sync(sql, params)?;
                    if sql.starts_with("SELECT agent.name AS recipient")
                        && !self.committed.replace(true)
                    {
                        self.writer.execute_raw("BEGIN IMMEDIATE")?;
                        self.writer.execute_sync(
                            "UPDATE message_recipients SET ack_ts = 2000000 WHERE message_id = ?",
                            &[Value::BigInt(self.message)],
                        )?;
                        self.writer.execute_sync(
                            "UPDATE project_mailbox_deliveries SET kind = 'cc', delivered_ts = 2000000 \
                             WHERE message_id = ?",
                            &[Value::BigInt(self.message)],
                        )?;
                        self.writer.execute_sync(
                            "INSERT INTO project_mailbox_receipts \
                             (message_id, agent_id, read_ts, ack_ts) VALUES (?, ?, 2000000, 2000000)",
                            &[
                                Value::BigInt(self.message),
                                Value::BigInt(self.shared_viewer),
                            ],
                        )?;
                        self.writer.execute_raw("COMMIT")?;
                    }
                    Ok(rows)
                }

                fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                    self.reader.execute_raw(sql)
                }
            }

            let race = PeerCommit {
                reader,
                writer,
                message,
                shared_viewer,
                committed: std::cell::Cell::new(false),
            };
            let receipt = message_delivery_receipt_from_conn(&race, project, message).unwrap();
            assert!(
                race.committed.get(),
                "the real peer transaction must commit"
            );
            assert_eq!(receipt.recipients.len(), 1);
            assert_eq!(receipt.recipients[0].acknowledged_ts, None);
            let shared = receipt.project_mailbox.unwrap();
            assert_eq!(
                shared.kind, "to",
                "delivery facts must precede the peer commit"
            );
            assert_eq!(shared.delivered_ts, 1_000_000);
            assert_eq!(shared.agents.len(), 1);
            assert_eq!(shared.agents[0].agent_id, shared_viewer);
            assert_eq!(shared.agents[0].read_ts, None);
            assert_eq!(shared.agents[0].ack_ts, None);

            let fresh = message_delivery_receipt_from_conn(reader, project, message).unwrap();
            assert_eq!(fresh.recipients[0].acknowledged_ts, Some(2_000_000));
            let shared = fresh.project_mailbox.unwrap();
            assert_eq!(shared.kind, "cc");
            assert_eq!(shared.delivered_ts, 2_000_000);
            assert_eq!(shared.agents[0].read_ts, Some(2_000_000));
            assert_eq!(shared.agents[0].ack_ts, Some(2_000_000));
            assert_eq!(
                reader.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1
            );
            reader.execute_raw("BEGIN; ROLLBACK").unwrap();
        });
    }

    #[test]
    fn message_delivery_receipt_snapshot_preserves_caller_transaction_and_error_cleanup() {
        event_snapshot_fixture(|reader, _, project, viewer| {
            let message = reader
                .query_sync(
                    "SELECT message_id FROM message_recipients WHERE agent_id = ?",
                    &[Value::BigInt(viewer)],
                )
                .unwrap()[0]
                .get_named::<i64>("message_id")
                .unwrap();
            reader.execute_raw("BEGIN IMMEDIATE").unwrap();
            reader
                .execute_sync(
                    "UPDATE message_recipients SET ack_ts = 3000000 WHERE message_id = ?",
                    &[Value::BigInt(message)],
                )
                .unwrap();
            let pending = message_delivery_receipt_from_conn(reader, project, message).unwrap();
            assert_eq!(pending.recipients[0].acknowledged_ts, Some(3_000_000));
            assert!(matches!(
                message_delivery_receipt_from_conn(reader, project + 1, message),
                Err(DbError::NotFound {
                    entity: "Message",
                    ..
                })
            ));
            reader.execute_raw("ROLLBACK").unwrap();
            let restored = message_delivery_receipt_from_conn(reader, project, message).unwrap();
            assert_eq!(restored.recipients[0].acknowledged_ts, None);

            reader.execute_raw("PRAGMA query_only = ON").unwrap();
            assert!(matches!(
                message_delivery_receipt_from_conn(reader, project, i64::MAX),
                Err(DbError::NotFound {
                    entity: "Message",
                    ..
                })
            ));
            assert_eq!(
                message_delivery_receipt_from_conn(reader, project, message).unwrap(),
                restored
            );
            reader.execute_raw("BEGIN; ROLLBACK").unwrap();
        });
    }

    #[test]
    fn message_delivery_signal_receipts_are_message_bound_and_ack_separate() {
        let conn = test_conn();
        let project_id = insert_project(&conn);
        let sender_id = insert_agent(&conn, project_id, "Sender");
        let recipient_id = insert_agent(&conn, project_id, "Recipient");
        let first_message_id = insert_message(&conn, project_id, sender_id, "first-thread");
        let second_message_id = insert_message(&conn, project_id, sender_id, "second-thread");
        for message_id in [first_message_id, second_message_id] {
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
                &[Value::BigInt(message_id), Value::BigInt(recipient_id)],
            )
            .expect("persist recipient");
        }

        let persisted_only =
            message_delivery_receipt_from_conn(&conn, project_id, first_message_id)
                .expect("read persisted receipt");
        assert_eq!(persisted_only.recipients.len(), 1);
        assert_eq!(
            persisted_only.recipients[0].signal_receipts,
            [] as [MessageDeliverySignalReceipt; 0]
        );
        assert_eq!(persisted_only.recipients[0].acknowledged_ts, None);

        append_message_delivery_signal_receipt(
            &conn,
            first_message_id,
            recipient_id,
            "filesystem_signal",
            "first-path-digest",
            1_700_000_000_000_000,
        )
        .expect("append first message signal receipt");
        // A retry must not overwrite the first observation or append a second
        // receipt for the same (message, recipient, route).
        append_message_delivery_signal_receipt(
            &conn,
            first_message_id,
            recipient_id,
            "filesystem_signal",
            "retry-path-digest",
            1_700_000_000_000_001,
        )
        .expect("idempotent receipt retry");

        let first = message_delivery_receipt_from_conn(&conn, project_id, first_message_id)
            .expect("read signaled first message");
        assert_eq!(first.recipients[0].signal_receipts.len(), 1);
        assert_eq!(
            first.recipients[0].signal_receipts[0].signal_path_digest,
            "first-path-digest"
        );

        let second = message_delivery_receipt_from_conn(&conn, project_id, second_message_id)
            .expect("read un-signaled second message");
        assert!(
            second.recipients[0].signal_receipts.is_empty(),
            "a recipient's latest signal must not be attributed to another message"
        );

        conn.execute_sync(
            "UPDATE message_recipients SET ack_ts = ?1 WHERE message_id = ?2 AND agent_id = ?3",
            &[
                Value::BigInt(1_700_000_000_000_100),
                Value::BigInt(first_message_id),
                Value::BigInt(recipient_id),
            ],
        )
        .expect("acknowledge first message");
        let acknowledgement_rows = conn
            .query_sync(
                "SELECT ack_ts FROM message_recipients WHERE message_id = ?1 AND agent_id = ?2",
                &[Value::BigInt(first_message_id), Value::BigInt(recipient_id)],
            )
            .expect("read raw acknowledgement");
        let raw_acknowledged_ts: Option<i64> = acknowledgement_rows[0]
            .get_named("ack_ts")
            .expect("decode raw acknowledgement");
        assert_eq!(raw_acknowledged_ts, Some(1_700_000_000_000_100));
        let acknowledged = message_delivery_receipt_from_conn(&conn, project_id, first_message_id)
            .expect("read acknowledged receipt");
        assert_eq!(
            acknowledged.recipients[0].acknowledged_ts,
            Some(1_700_000_000_000_100)
        );
    }

    // ── update_message_thread_id tests ───────────────────────────────

    fn thread_move(message_id: i64, source: &str, target: &str) -> MessageThreadMove {
        MessageThreadMove {
            message_id,
            source_project_slug: "test".to_string(),
            source_thread_id: source.to_string(),
            target_project_slug: "test".to_string(),
            target_thread_id: target.to_string(),
        }
    }

    fn stored_thread(conn: &DbConn, message_id: i64) -> Option<String> {
        conn.query_sync(
            "SELECT thread_id FROM messages WHERE id = ?",
            &[Value::BigInt(message_id)],
        )
        .unwrap()[0]
            .get_named("thread_id")
            .unwrap()
    }

    #[test]
    fn update_thread_id_rejects_missing_scope_or_target() {
        let conn = test_conn();
        for target in ["", "   "] {
            assert!(update_message_thread_id(&conn, &thread_move(1, "old", target)).is_err());
        }
        let mut request = thread_move(1, "old", "new");
        request.source_project_slug.clear();
        assert!(update_message_thread_id(&conn, &request).is_err());
    }

    #[test]
    fn update_thread_id_nonexistent_message_returns_not_found() {
        let conn = test_conn();
        let err =
            update_message_thread_id(&conn, &thread_move(99999, "old", "new-thread")).unwrap_err();
        assert!(
            matches!(
                err,
                DbError::NotFound {
                    entity: "Message",
                    ..
                }
            ),
            "expected NotFound, got {err:?}"
        );
    }

    #[test]
    fn update_thread_id_same_value_returns_false() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, "original-thread");

        let result = update_message_thread_id(
            &conn,
            &thread_move(mid, "original-thread", "original-thread"),
        )
        .unwrap();
        assert!(
            !result,
            "should return false when thread_id is already the target"
        );
    }

    #[test]
    fn update_thread_id_moves_message_and_advances_search_rewrite_clock() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, "old-thread");
        insert_message(&conn, pid, aid, "new-thread");
        let before: i64 = conn
            .query_sync(
                "SELECT rewrite_revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named("rewrite_revision")
            .unwrap();
        let request = thread_move(mid, "old-thread", "new-thread");
        let result = update_message_thread_id(&conn, &request).unwrap();
        assert!(result, "should return true when thread_id changes");
        assert_eq!(stored_thread(&conn, mid).as_deref(), Some("new-thread"));
        let after: i64 = conn
            .query_sync(
                "SELECT rewrite_revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named("rewrite_revision")
            .unwrap();
        assert!(
            after > before,
            "search must rebuild historical thread facets"
        );
        assert!(
            !update_message_thread_id(&conn, &request).unwrap(),
            "the original request can retry recovery publication without a second move"
        );
    }

    #[test]
    fn update_thread_id_preserves_exact_thread_keys() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, " old ");
        insert_message(&conn, pid, aid, "  new:007  ");
        assert!(
            update_message_thread_id(&conn, &thread_move(mid, " old ", "  new:007  ")).unwrap()
        );
        assert_eq!(stored_thread(&conn, mid).as_deref(), Some("  new:007  "));
    }

    #[test]
    fn update_thread_id_supports_standalone_root_conversations() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, "");
        let target = insert_message(&conn, pid, aid, "   ");
        conn.execute_sync(
            "UPDATE messages SET thread_id = NULL WHERE id = ?",
            &[Value::BigInt(mid)],
        )
        .unwrap();
        assert!(
            update_message_thread_id(
                &conn,
                &thread_move(mid, &mid.to_string(), &target.to_string()),
            )
            .unwrap()
        );
        assert_eq!(stored_thread(&conn, mid), Some(target.to_string()));
    }

    #[test]
    fn update_thread_id_rejects_cross_project_and_forged_scope() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, "old");
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('other', '/tmp/other', 1)",
            &[],
        )
        .unwrap();
        let other: i64 = conn
            .query_sync("SELECT id FROM projects WHERE slug = 'other'", &[])
            .unwrap()[0]
            .get_named("id")
            .unwrap();
        let other_agent = insert_agent(&conn, other, "OtherAgent");
        insert_message(&conn, other, other_agent, "foreign-thread");
        let mut request = thread_move(mid, "old", "foreign-thread");
        request.target_project_slug = "other".to_string();
        assert!(update_message_thread_id(&conn, &request).is_err());
        request.source_project_slug = "other".to_string();
        assert!(update_message_thread_id(&conn, &request).is_err());
        request.source_project_slug = "test".to_string();
        request.target_project_slug = "test".to_string();
        assert!(matches!(
            update_message_thread_id(&conn, &request),
            Err(DbError::NotFound {
                entity: "Thread",
                ..
            })
        ));
        assert_eq!(stored_thread(&conn, mid).as_deref(), Some("old"));
    }

    #[test]
    fn update_thread_id_rejects_stale_source_and_missing_destination() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let aid = insert_agent(&conn, pid, "TestAgent");
        let mid = insert_message(&conn, pid, aid, "current");
        insert_message(&conn, pid, aid, "target");
        assert!(update_message_thread_id(&conn, &thread_move(mid, "stale", "target")).is_err());
        assert!(matches!(
            update_message_thread_id(&conn, &thread_move(mid, "current", "gone")),
            Err(DbError::NotFound {
                entity: "Thread",
                ..
            })
        ));
        assert_eq!(stored_thread(&conn, mid).as_deref(), Some("current"));
        let assignments: i64 = conn
            .query_sync("SELECT COUNT(*) AS n FROM message_thread_assignments", &[])
            .unwrap()[0]
            .get_named("n")
            .unwrap();
        assert_eq!(
            assignments, 0,
            "refused moves must not create recovery authority"
        );
    }

    // ── dispatch_root_message tests ──────────────────────────────────

    #[test]
    fn dispatch_root_message_no_project_returns_not_found() {
        let conn = test_conn();
        let err = dispatch_root_message(&conn, "SomeAgent", "Hello", "Body", "normal", None, &[])
            .unwrap_err();
        assert!(
            matches!(
                err,
                DbError::NotFound {
                    entity: "Project",
                    ..
                }
            ),
            "expected Project NotFound, got {err:?}"
        );
    }

    #[test]
    fn dispatch_root_message_auto_registers_sender() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        // NewAgent doesn't exist yet — dispatch should auto-register
        let msg_id = dispatch_root_message(
            &conn,
            "NewAgent",
            "Auto-register test",
            "Should auto-register the sender",
            "normal",
            None,
            &[],
        )
        .unwrap();

        assert!(msg_id > 0);

        // Verify agent was created
        let rows = conn
            .query_sync(
                "SELECT name, program FROM agents WHERE name = 'NewAgent'",
                &[],
            )
            .unwrap();
        let row = rows.into_iter().next().expect("agent should exist");
        assert_eq!(row.get_named::<String>("program").unwrap(), "tui-overseer");
    }

    /// GH#227: the TUI compose dispatch runs inside the server process and
    /// must invalidate the process-wide search cache after committing, like
    /// every other delivery path — otherwise cached pre-delivery result sets
    /// keep answering identical queries with false-negatives for the TTL.
    #[test]
    fn gh227_dispatch_root_message_invalidates_search_cache() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let epoch_before = crate::search_service::global_search_cache_epoch_for_tests();
        let msg_id = dispatch_root_message(
            &conn,
            "ComposeAgent",
            "Cache invalidation test",
            "Body",
            "normal",
            None,
            &[],
        )
        .unwrap();
        assert!(msg_id > 0);
        assert!(
            crate::search_service::global_search_cache_epoch_for_tests() > epoch_before,
            "TUI-composed message must bump the search cache epoch (GH#227)"
        );
    }

    #[test]
    fn dispatch_root_message_uses_existing_sender() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _aid = insert_agent(&conn, pid, "ExistingAgent");

        let msg_id = dispatch_root_message(
            &conn,
            "ExistingAgent",
            "Existing agent test",
            "Body",
            "high",
            Some("thread-123"),
            &[],
        )
        .unwrap();

        assert!(msg_id > 0);

        // Verify only one agent with that name
        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM agents WHERE name = 'ExistingAgent'",
                &[],
            )
            .unwrap();
        let cnt = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap();
        assert_eq!(cnt, 1, "should not create duplicate agent");
    }

    #[test]
    fn dispatch_root_message_with_thread_id() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let msg_id = dispatch_root_message(
            &conn,
            "Agent",
            "Thread test",
            "Body",
            "normal",
            Some("br-42"),
            &[],
        )
        .unwrap();

        let rows = conn
            .query_sync(
                "SELECT thread_id FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let thread_id = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<String>("thread_id").ok())
            .unwrap();
        assert_eq!(thread_id, "br-42");
    }

    #[test]
    fn dispatch_root_message_trims_thread_id() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let msg_id = dispatch_root_message(
            &conn,
            "Agent",
            "Thread trim test",
            "Body",
            "normal",
            Some("  br-100  "),
            &[],
        )
        .unwrap();

        let rows = conn
            .query_sync(
                "SELECT thread_id FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let thread_id = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<String>("thread_id").ok())
            .unwrap();
        assert_eq!(thread_id, "br-100");
    }

    #[test]
    fn dispatch_root_message_without_thread_id() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let msg_id =
            dispatch_root_message(&conn, "Agent", "No thread", "Body", "normal", None, &[])
                .unwrap();

        let rows = conn
            .query_sync(
                "SELECT thread_id FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let row = rows.into_iter().next().expect("message should exist");
        // thread_id should be NULL
        assert!(row.get_named::<String>("thread_id").is_err());
    }

    #[test]
    fn dispatch_root_message_links_recipients() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _sender = insert_agent(&conn, pid, "Sender");
        let _r1 = insert_agent(&conn, pid, "Recipient1");
        let _r2 = insert_agent(&conn, pid, "Recipient2");
        let _r3 = insert_agent(&conn, pid, "Recipient3");

        let msg_id = dispatch_root_message(
            &conn,
            "Sender",
            "Multi-recipient",
            "Body",
            "normal",
            None,
            &[
                ("Recipient1".to_string(), "to".to_string()),
                ("Recipient2".to_string(), "cc".to_string()),
                ("Recipient3".to_string(), "bcc".to_string()),
            ],
        )
        .unwrap();

        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM message_recipients WHERE message_id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let cnt = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap();
        assert_eq!(cnt, 3, "should have 3 recipients");

        let message_rows = conn
            .query_sync(
                "SELECT recipients_json FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let recipients_json = message_rows
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<String>("recipients_json").ok())
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&recipients_json).unwrap(),
            serde_json::json!({
                "to": ["Recipient1"],
                "cc": ["Recipient2"],
                "bcc": ["Recipient3"],
            })
        );
    }

    #[test]
    fn sync_message_recipients_json_keeps_orphaned_recipient_rows_visible() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _sender = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "Recipient1");

        let msg_id = dispatch_root_message(
            &conn,
            "Sender",
            "Orphaned recipient",
            "Body",
            "normal",
            None,
            &[("Recipient1".to_string(), "to".to_string())],
        )
        .unwrap();

        conn.execute_sync(
            "DELETE FROM agents WHERE id = ? AND project_id = ?",
            &[Value::BigInt(recipient_id), Value::BigInt(pid)],
        )
        .unwrap();
        conn.execute_sync(
            "INSERT OR IGNORE INTO message_recipients \
             (message_id, agent_id, kind, read_ts, ack_ts) \
             VALUES (?, ?, 'to', NULL, NULL)",
            &[Value::BigInt(msg_id), Value::BigInt(recipient_id)],
        )
        .unwrap();

        sync_message_recipients_json(&conn, msg_id).expect("sync recipients_json");

        let message_rows = conn
            .query_sync(
                "SELECT recipients_json FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let recipients_json = message_rows
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<String>("recipients_json").ok())
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&recipients_json).unwrap(),
            serde_json::json!({
                "to": [format!("[unknown-agent-{recipient_id}]")],
                "cc": [],
                "bcc": [],
            }),
            "orphaned recipient placeholder must retain its role"
        );
    }

    #[test]
    fn dispatch_root_message_duplicate_recipient_inserted_once() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _sender = insert_agent(&conn, pid, "Sender");
        let _r1 = insert_agent(&conn, pid, "Recipient1");

        let msg_id = dispatch_root_message(
            &conn,
            "Sender",
            "Duplicate recipient",
            "Body",
            "normal",
            None,
            &[
                ("Recipient1".to_string(), "to".to_string()),
                ("Recipient1".to_string(), "cc".to_string()),
            ],
        )
        .unwrap();

        let rows = conn
            .query_sync(
                "SELECT kind FROM message_recipients WHERE message_id = ? ORDER BY kind",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "duplicate recipients should be de-duplicated"
        );
        let kind = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<String>("kind").ok())
            .unwrap();
        assert_eq!(kind, "to", "first occurrence should win");
    }

    #[test]
    fn dispatch_root_message_reuses_sender_case_insensitively() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let sender_id = insert_agent(&conn, pid, "BlueLake");

        let msg_id = dispatch_root_message(
            &conn,
            "bluelake",
            "Sender case fold",
            "Body",
            "normal",
            None,
            &[],
        )
        .unwrap();

        let sender_rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM agents \
                 WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE",
                &[Value::BigInt(pid), Value::Text("BlueLake".to_string())],
            )
            .unwrap();
        let sender_count = sender_rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap();
        assert_eq!(sender_count, 1, "sender lookup should be case-insensitive");

        let msg_rows = conn
            .query_sync(
                "SELECT sender_id FROM messages WHERE id = ?1",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let actual_sender_id = msg_rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("sender_id").ok())
            .unwrap();
        assert_eq!(actual_sender_id, sender_id);
    }

    #[test]
    fn dispatch_root_message_resolves_recipients_case_insensitively() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _sender = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "BlueLake");

        let msg_id = dispatch_root_message(
            &conn,
            "Sender",
            "Recipient case fold",
            "Body",
            "normal",
            None,
            &[("bluelake".to_string(), "to".to_string())],
        )
        .unwrap();

        let rows = conn
            .query_sync(
                "SELECT agent_id, kind FROM message_recipients WHERE message_id = ?1",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let row = rows.into_iter().next().expect("recipient row should exist");
        assert_eq!(row.get_named::<i64>("agent_id").unwrap(), recipient_id);
        assert_eq!(row.get_named::<String>("kind").unwrap(), "to");
    }

    #[test]
    fn dispatch_root_message_rejects_inactive_participants_and_rolls_back() {
        for (retired_at, deregistered_at, expected_field) in [
            (Some(0), None, "agent_retired"),
            (None, Some(0), "agent_deregistered"),
            (Some(10), Some(20), "agent_deregistered"),
        ] {
            for role in ["sender", "to", "cc", "bcc"] {
                let conn = test_conn();
                let project = insert_project(&conn);
                let active = insert_agent(&conn, project, "Active");
                let inactive = insert_agent(&conn, project, "Inactive");
                let historical = insert_message(&conn, project, active, "existing-thread");
                conn.execute_sync(
                    "INSERT INTO message_recipients \
                     (message_id, agent_id, kind, read_ts, ack_ts) VALUES (?, ?, 'to', 7, 9)",
                    &[Value::BigInt(historical), Value::BigInt(inactive)],
                )
                .unwrap();
                if let Some(timestamp) = retired_at {
                    conn.execute_sync(
                        "UPDATE agents SET retired_at = ? WHERE id = ?",
                        &[Value::BigInt(timestamp), Value::BigInt(inactive)],
                    )
                    .unwrap();
                }
                if let Some(timestamp) = deregistered_at {
                    conn.execute_sync(
                        "INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (?, ?)",
                        &[Value::BigInt(inactive), Value::BigInt(timestamp)],
                    )
                    .unwrap();
                }
                let counts = || {
                    [
                        "agents",
                        "messages",
                        "message_recipients",
                        "inbox_delivery_events",
                    ]
                    .map(|table| {
                        conn.query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                            .unwrap()[0]
                            .get_as::<i64>(0)
                            .unwrap()
                    })
                };
                let before = counts();
                let sender = if role == "sender" {
                    " inactive "
                } else {
                    "NewOverseer"
                };
                // The active recipient is inserted first, so recipient rejection
                // must also roll back partial deliveries and the new overseer.
                let mut recipients = vec![("Active".to_string(), "to".to_string())];
                if role != "sender" {
                    recipients.push((" inactive ".to_string(), role.to_string()));
                }
                let dispatch = |subject| {
                    dispatch_root_message(
                        &conn,
                        sender,
                        subject,
                        "Body",
                        "normal",
                        None,
                        &recipients,
                    )
                };
                let error = dispatch("Rejected draft")
                    .expect_err("inactive participants must not authorize new work");
                assert!(
                    matches!(error, DbError::InvalidArgument { field, .. } if field == expected_field),
                    "wrong {role} lifecycle error: {error:?}"
                );
                assert_eq!(
                    counts(),
                    before,
                    "{role} rejection must leave no partial writes"
                );
                let historical_rows = conn
                    .query_sync(
                        "SELECT read_ts, ack_ts FROM message_recipients WHERE message_id = ?",
                        &[Value::BigInt(historical)],
                    )
                    .unwrap();
                assert_eq!(historical_rows[0].get_named::<i64>("read_ts").unwrap(), 7);
                assert_eq!(historical_rows[0].get_named::<i64>("ack_ts").unwrap(), 9);

                if deregistered_at.is_none() {
                    conn.execute_sync(
                        "UPDATE agents SET retired_at = NULL, contact_policy = 'block_all' WHERE id = ?",
                        &[Value::BigInt(inactive)],
                    )
                    .unwrap();
                    dispatch("Unretired draft").expect(
                        "unretirement restores overseer send/receive despite contact policy",
                    );
                }
            }
        }
    }

    #[test]
    fn dispatch_root_message_unknown_recipient_returns_not_found_and_rolls_back() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let err = dispatch_root_message(
            &conn,
            "Sender",
            "Unknown recipient",
            "Body",
            "normal",
            None,
            &[("NonexistentAgent".to_string(), "to".to_string())],
        )
        .expect_err("unknown recipient should fail");

        assert!(
            matches!(
                err,
                DbError::NotFound {
                    entity: "Agent",
                    ..
                }
            ),
            "expected agent not found, got {err:?}"
        );

        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM messages WHERE subject = 'Unknown recipient'",
                &[],
            )
            .unwrap();
        let cnt = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap();
        assert_eq!(
            cnt, 0,
            "message insert should roll back on unknown recipient"
        );
    }

    #[test]
    fn dispatch_root_message_invalid_recipient_kind_rolls_back_message_and_sender() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _recipient = insert_agent(&conn, pid, "Recipient1");

        let error = dispatch_root_message(
            &conn,
            "NewOverseer",
            "Invalid recipient kind",
            "Body",
            "normal",
            Some("thread"),
            &[("Recipient1".to_string(), "observer".to_string())],
        )
        .expect_err("unsupported kinds must not become canonical To recipients");
        assert!(matches!(
            error,
            DbError::InvalidArgument {
                field: "recipients",
                ..
            }
        ));
        assert!(error.to_string().contains("unsupported recipient kind"));

        for table in ["messages", "message_recipients", "inbox_delivery_events"] {
            let rows = conn
                .query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .unwrap();
            assert_eq!(
                rows[0].get_as::<i64>(0).unwrap(),
                0,
                "failed dispatch must roll back {table}"
            );
        }
        let agents = conn.query_sync("SELECT name FROM agents", &[]).unwrap();
        assert_eq!(agents.len(), 1, "auto-created overseer must roll back");
        assert_eq!(agents[0].get_named::<String>("name").unwrap(), "Recipient1");
    }

    #[test]
    fn dispatch_root_message_recipient_insert_error_rolls_back_message() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let _sender = insert_agent(&conn, pid, "Sender");
        let _recipient = insert_agent(&conn, pid, "Recipient1");

        conn.execute_raw(
            "CREATE TRIGGER fail_message_recipient_insert \
             BEFORE INSERT ON message_recipients \
             BEGIN \
                 SELECT RAISE(ABORT, 'forced recipient insert failure'); \
             END;",
        )
        .expect("install failing recipient trigger");

        let err = dispatch_root_message(
            &conn,
            "Sender",
            "Rollback recipient error",
            "Body",
            "normal",
            None,
            &[("Recipient1".to_string(), "to".to_string())],
        )
        .expect_err("recipient insert should fail when table is missing");
        assert!(matches!(err, DbError::Sqlite(_)));

        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS cnt FROM messages WHERE subject = 'Rollback recipient error'",
                &[],
            )
            .unwrap();
        let cnt = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap();
        assert_eq!(
            cnt, 0,
            "message insert should roll back on recipient failure"
        );
    }

    #[test]
    fn dispatch_root_message_stores_importance() {
        let conn = test_conn();
        let _pid = insert_project(&conn);

        let msg_id =
            dispatch_root_message(&conn, "Agent", "Urgent", "Body", "urgent", None, &[]).unwrap();

        let rows = conn
            .query_sync(
                "SELECT importance FROM messages WHERE id = ?",
                &[Value::BigInt(msg_id)],
            )
            .unwrap();
        let importance = rows
            .into_iter()
            .next()
            .and_then(|r| r.get_named::<String>("importance").ok())
            .unwrap();
        assert_eq!(importance, "urgent");
    }

    #[test]
    fn compute_agent_inbox_stats_sync_filters_orphans_and_other_agents() {
        let conn = DbConn::open_memory().expect("open real aggregate fixture");
        // A partial schema permits deliberate orphan recipients. They must
        // neither inflate counts nor contribute a last-message timestamp.
        conn.execute_raw(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, ack_required INTEGER, created_ts INTEGER); \
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER); \
             INSERT INTO messages VALUES (1, 1, 11), (2, 1, 22), (3, 0, 33), (4, 1, 99); \
             INSERT INTO message_recipients VALUES \
                 (1, 10, NULL, NULL), (2, 10, 30, 40), (3, 10, NULL, NULL), \
                 (4, 20, NULL, NULL), (999, 10, NULL, NULL), (999, 30, NULL, NULL);",
        )
        .expect("seed mixed real message and recipient rows");

        let read_stats = |agent_id| {
            compute_agent_inbox_stats_sync(&conn, agent_id)
                .expect("aggregate inbox stats")
                .map(|stats| {
                    (
                        stats.total_count,
                        stats.unread_count,
                        stats.ack_pending_count,
                        stats.last_message_ts,
                    )
                })
        };
        assert_eq!(read_stats(10), Some((3, 2, 1, Some(33))));
        assert_eq!(read_stats(20), Some((1, 1, 1, Some(99))));
        assert_eq!(read_stats(30), None, "only orphan recipients remain empty");
        assert_eq!(read_stats(40), None, "an absent agent remains empty");
    }

    #[test]
    fn compute_agent_inbox_stats_sync_reports_query_errors() {
        let conn = DbConn::open_memory().expect("open schema-less real database");
        let error = compute_agent_inbox_stats_sync(&conn, 10)
            .expect_err("missing tables must not appear to be an empty inbox");
        assert!(matches!(error, DbError::Sqlite(_)), "{error:?}");
    }

    #[test]
    fn mark_messages_read_batch_sync_rolls_back_when_stats_query_fails() {
        let conn = DbConn::open_memory().expect("open real rollback fixture");
        conn.execute_raw(
            "CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER); \
             CREATE TABLE inbox_stats (agent_id INTEGER PRIMARY KEY, total_count INTEGER, unread_count INTEGER, ack_pending_count INTEGER, last_message_ts INTEGER); \
             INSERT INTO message_recipients VALUES (1, 10, NULL, NULL); \
             INSERT INTO inbox_stats VALUES (10, 1, 1, 0, 100);",
        )
        .expect("seed receipt and cached stats without the messages table");

        let error = mark_messages_read_batch_sync_conn(&conn, 10, &[1])
            .expect_err("the actual missing-table query must fail the transaction");
        assert!(matches!(error, DbError::Sqlite(_)), "{error:?}");
        let rows = conn
            .query_sync("SELECT read_ts, ack_ts FROM message_recipients", &[])
            .expect("read rolled-back receipt");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get_named::<i64>("read_ts").is_err());
        assert!(rows[0].get_named::<i64>("ack_ts").is_err());
        let rows = conn
            .query_sync(
                "SELECT total_count, unread_count, ack_pending_count, last_message_ts \
                 FROM inbox_stats WHERE agent_id = 10",
                &[],
            )
            .expect("read restored inbox stats");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("total_count").unwrap(), 1);
        assert_eq!(rows[0].get_named::<i64>("unread_count").unwrap(), 1);
        assert_eq!(rows[0].get_named::<i64>("ack_pending_count").unwrap(), 0);
        assert_eq!(rows[0].get_named::<i64>("last_message_ts").unwrap(), 100);
    }

    #[test]
    fn mark_messages_read_batch_sync_updates_rows_and_inbox_stats() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let sender_id = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "Recipient");

        conn.execute_sync(
            "INSERT INTO messages (project_id, sender_id, subject, body_md, importance, ack_required, thread_id, created_ts, recipients_json, attachments) \
             VALUES (?1, ?2, 'ack', 'body', 'normal', 1, NULL, 1000001, '[]', '[]')",
            &[Value::BigInt(pid), Value::BigInt(sender_id)],
        )
        .unwrap();
        let ack_message_id = conn
            .query_sync("SELECT last_insert_rowid() AS id", &[])
            .unwrap()
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("id").ok())
            .unwrap();
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[Value::BigInt(ack_message_id), Value::BigInt(recipient_id)],
        )
        .unwrap();

        conn.execute_sync(
            "INSERT INTO messages (project_id, sender_id, subject, body_md, importance, ack_required, thread_id, created_ts, recipients_json, attachments) \
             VALUES (?1, ?2, 'plain', 'body', 'normal', 0, NULL, 1000002, '[]', '[]')",
            &[Value::BigInt(pid), Value::BigInt(sender_id)],
        )
        .unwrap();
        let plain_message_id = conn
            .query_sync("SELECT last_insert_rowid() AS id", &[])
            .unwrap()
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("id").ok())
            .unwrap();
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[Value::BigInt(plain_message_id), Value::BigInt(recipient_id)],
        )
        .unwrap();

        let batch = mark_messages_read_batch_sync_conn(
            &conn,
            recipient_id,
            &[plain_message_id, ack_message_id, ack_message_id],
        )
        .unwrap()
        .expect("non-empty batch should return the written rows");
        assert_eq!(
            batch.message_ids,
            vec![ack_message_id, plain_message_id],
            "batch helper should report the message IDs it updated"
        );

        let rows = conn
            .query_sync(
                "SELECT message_id, read_ts, ack_ts FROM message_recipients \
                 WHERE agent_id = ?1 ORDER BY message_id",
                &[Value::BigInt(recipient_id)],
            )
            .unwrap();
        assert_eq!(rows.len(), 2, "expected two recipient rows");

        let first = rows.first().expect("first recipient row");
        let second = rows.get(1).expect("second recipient row");
        let first_message_id = first.get_named::<i64>("message_id").unwrap();
        let second_message_id = second.get_named::<i64>("message_id").unwrap();

        for row in [first, second] {
            let read_ts = row
                .get_named::<i64>("read_ts")
                .expect("read_ts should be populated after sync batch mark-read");
            assert_eq!(
                read_ts, batch.read_ts,
                "batch helper should report the timestamp it wrote"
            );
        }

        let ack_row = if first_message_id == ack_message_id {
            first
        } else {
            second
        };
        let plain_row = if second_message_id == plain_message_id {
            second
        } else {
            first
        };
        assert!(
            ack_row.get_named::<i64>("ack_ts").is_err(),
            "ack_required message should remain pending acknowledgement after mark-read"
        );
        assert!(
            plain_row.get_named::<i64>("ack_ts").is_err(),
            "non-ack-required message should keep ack_ts NULL"
        );

        let stats_row = conn
            .query_sync(
                "SELECT total_count, unread_count, ack_pending_count FROM inbox_stats WHERE agent_id = ?1",
                &[Value::BigInt(recipient_id)],
            )
            .unwrap()
            .into_iter()
            .next()
            .expect("inbox_stats row should exist");
        assert_eq!(stats_row.get_named::<i64>("total_count").unwrap(), 2);
        assert_eq!(stats_row.get_named::<i64>("unread_count").unwrap(), 0);
        assert_eq!(stats_row.get_named::<i64>("ack_pending_count").unwrap(), 1);
    }

    #[test]
    fn mark_messages_read_batch_sync_conn_returns_none_when_no_rows_match() {
        let conn = test_conn();

        let read_ts = mark_messages_read_batch_sync_conn(&conn, 42, &[100, 101])
            .expect("no matching rows should still be a successful no-op");

        assert_eq!(read_ts, None);
    }

    #[test]
    fn mark_messages_read_batch_sync_conn_returns_none_when_rows_already_read() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let sender_id = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "Recipient");
        let message_id = insert_message(&conn, pid, sender_id, "already-read");
        let existing_read_ts = 1_770_354_000_000_000;
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts) \
             VALUES (?1, ?2, 'to', ?3)",
            &[
                Value::BigInt(message_id),
                Value::BigInt(recipient_id),
                Value::BigInt(existing_read_ts),
            ],
        )
        .expect("insert already-read recipient row");
        // Deliberately not what a recount would produce: a no-op batch must
        // leave the counters alone instead of recounting under the write lock.
        conn.execute_sync(
            "INSERT OR REPLACE INTO inbox_stats \
             (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
             VALUES (?1, 7, 7, 7, 7)",
            &[Value::BigInt(recipient_id)],
        )
        .expect("insert sentinel inbox stats");

        let read_ts = mark_messages_read_batch_sync_conn(&conn, recipient_id, &[message_id])
            .expect("already-read rows should remain a successful no-op");

        assert_eq!(read_ts, None);
        let stats = conn
            .query_sync(
                "SELECT total_count, unread_count, ack_pending_count, last_message_ts \
                 FROM inbox_stats WHERE agent_id = ?1",
                &[Value::BigInt(recipient_id)],
            )
            .expect("read inbox stats");
        let stats = stats.first().expect("sentinel inbox stats row");
        for column in [
            "total_count",
            "unread_count",
            "ack_pending_count",
            "last_message_ts",
        ] {
            assert_eq!(
                stats.get_named::<i64>(column).unwrap(),
                7,
                "{column} was recounted by a batch that changed nothing"
            );
        }
        let stored_read_ts = conn
            .query_sync(
                "SELECT read_ts FROM message_recipients WHERE message_id = ?1 AND agent_id = ?2",
                &[Value::BigInt(message_id), Value::BigInt(recipient_id)],
            )
            .expect("select read_ts")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("read_ts").ok())
            .expect("read_ts should remain populated");
        assert_eq!(stored_read_ts, existing_read_ts);
    }

    /// A receipt takes itself off the agent's counts. It recounts the inbox
    /// only when the row is missing or cannot be right, and either way a
    /// trigger from an older import must not count it a second time.
    #[test]
    fn a_receipt_takes_itself_off_the_inbox_counts_without_a_recount() {
        let stored = |conn: &DbConn, agent: i64| {
            let rows = conn
                .query_sync(
                    "SELECT total_count, unread_count, ack_pending_count, last_message_ts \
                     FROM inbox_stats WHERE agent_id = ?",
                    &[Value::BigInt(agent)],
                )
                .unwrap();
            rows.first().map(|row| {
                [
                    "total_count",
                    "unread_count",
                    "ack_pending_count",
                    "last_message_ts",
                ]
                .map(|column| row.get_named::<i64>(column).unwrap())
            })
        };
        let recounted = |conn: &DbConn, agent: i64| {
            compute_agent_inbox_stats_sync(conn, agent)
                .unwrap()
                .map(|stats| {
                    [
                        stats.total_count,
                        stats.unread_count,
                        stats.ack_pending_count,
                        stats.last_message_ts.unwrap(),
                    ]
                })
        };
        for triggers in [false, true] {
            write_failure_fixture(|conn, project, recipient, first, second| {
                let sender = insert_agent(conn, project, "Other");
                let third = insert_message(conn, project, sender, "third");
                conn.execute_raw(&format!(
                    "UPDATE messages SET ack_required = 1 WHERE id IN ({first}, {third}); \
                     INSERT INTO message_recipients(message_id, agent_id, kind) \
                     VALUES ({third}, {recipient}, 'to'); \
                     DROP TRIGGER IF EXISTS trg_inbox_stats_insert; \
                     DROP TRIGGER IF EXISTS trg_inbox_stats_mark_read; \
                     DROP TRIGGER IF EXISTS trg_inbox_stats_ack"
                ))
                .unwrap();
                if triggers {
                    conn.execute_raw(
                        "CREATE TRIGGER trg_inbox_stats_mark_read \
                         AFTER UPDATE OF read_ts ON message_recipients \
                         WHEN OLD.read_ts IS NULL AND NEW.read_ts IS NOT NULL BEGIN \
                         UPDATE inbox_stats SET unread_count = MAX(0, unread_count - 1) \
                         WHERE agent_id = NEW.agent_id; END",
                    )
                    .unwrap();
                }
                let read = |ids: &[i64]| {
                    mark_messages_read_batch_sync_conn(conn, recipient, ids)
                        .unwrap()
                        .map_or(0, |batch| batch.message_ids.len())
                };

                // Twenty more of each than there are: a recount would lose them.
                rebuild_agent_inbox_stats_sync(conn, recipient).unwrap();
                conn.execute_raw(
                    "UPDATE inbox_stats SET total_count = total_count + 20, \
                     unread_count = unread_count + 20, ack_pending_count = ack_pending_count + 20",
                )
                .unwrap();
                assert_eq!(stored(conn, recipient).unwrap()[..3], [23, 23, 22]);
                assert_eq!(read(&[first]), 1);
                assert_eq!(stored(conn, recipient).unwrap()[..3], [23, 22, 22]);
                assert_eq!(read(&[first, second, third]), 2);
                assert_eq!(stored(conn, recipient).unwrap()[..3], [23, 20, 22]);

                // Without a row, or with one that never counted the message,
                // the counts come from the inbox itself.
                for damage in [
                    "DELETE FROM inbox_stats",
                    "UPDATE inbox_stats SET unread_count = 0",
                ] {
                    conn.execute_raw("UPDATE message_recipients SET read_ts = NULL")
                        .unwrap();
                    conn.execute_raw(damage).unwrap();
                    assert_eq!(read(&[second]), 1);
                    assert_eq!(stored(conn, recipient), recounted(conn, recipient));
                    assert_eq!(stored(conn, recipient).unwrap()[..3], [3, 2, 2]);
                }

                // A recipient row whose message is gone was never counted. A
                // delete takes the row along; an older database may keep one.
                conn.execute_raw(&format!(
                    "DELETE FROM messages WHERE id = {third}; \
                     INSERT INTO message_recipients(message_id, agent_id, kind) \
                     VALUES ({third}, {recipient}, 'to')"
                ))
                .unwrap();
                rebuild_agent_inbox_stats_sync(conn, recipient).unwrap();
                assert!(
                    OpenInboxCounts::after_receipt(conn, recipient, third, true).is_none(),
                    "a receipt for a message that is gone has to recount"
                );
            });
        }
    }

    #[test]
    fn mark_messages_read_batch_sync_conn_reports_only_rows_it_updates() {
        let conn = test_conn();
        let pid = insert_project(&conn);
        let sender_id = insert_agent(&conn, pid, "Sender");
        let recipient_id = insert_agent(&conn, pid, "Recipient");
        let updated_message_id = insert_message(&conn, pid, sender_id, "updated");
        let already_read_message_id = insert_message(&conn, pid, sender_id, "already-read");
        let missing_message_id = 99_999;
        let existing_read_ts = 1_770_354_000_000_000;
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[
                Value::BigInt(updated_message_id),
                Value::BigInt(recipient_id),
            ],
        )
        .expect("insert unread recipient row");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts) \
             VALUES (?1, ?2, 'to', ?3)",
            &[
                Value::BigInt(already_read_message_id),
                Value::BigInt(recipient_id),
                Value::BigInt(existing_read_ts),
            ],
        )
        .expect("insert already-read recipient row");

        let batch = mark_messages_read_batch_sync_conn(
            &conn,
            recipient_id,
            &[
                updated_message_id,
                already_read_message_id,
                missing_message_id,
            ],
        )
        .expect("partial update should succeed")
        .expect("one row should be updated");

        assert_eq!(batch.message_ids, vec![updated_message_id]);
    }

    #[test]
    fn sync_read_receipts_cancel_before_commit_without_consuming_mail() {
        for before_admission in [true, false] {
            write_failure_fixture(|conn, _, recipient, first, second| {
                rebuild_agent_inbox_stats_sync(conn, recipient).unwrap();
                let observed_mutation = std::cell::Cell::new(false);
                let cx = asupersync::Cx::for_testing();
                let still_live = || {
                    if before_admission {
                        return false;
                    }
                    let receipts = direct_read_receipts(conn, recipient, &[first, second]).unwrap();
                    let changed = receipts.values().all(|(read, _)| read.is_some());
                    let stats = compute_agent_inbox_stats_sync(conn, recipient)
                        .unwrap()
                        .unwrap();
                    if changed && stats.unread_count == 0 {
                        observed_mutation.set(true);
                        false
                    } else {
                        true
                    }
                };
                let result = mark_messages_read_batch_sync_conn_with_checkpoint(
                    conn,
                    recipient,
                    &[first, second],
                    None,
                    &|| receipt_write_checkpoint(&cx, &still_live),
                );
                assert!(matches!(
                    receipt_write_outcome(result),
                    asupersync::Outcome::Cancelled(_)
                ));
                assert_eq!(observed_mutation.get(), !before_admission);
                assert!(
                    !cx.is_cancel_requested(),
                    "transport refusal is request-local"
                );
                assert_no_fixture_reads(conn, recipient);
                let stats = conn
                    .query_sync(
                        "SELECT unread_count FROM inbox_stats WHERE agent_id = ?",
                        &[Value::BigInt(recipient)],
                    )
                    .unwrap();
                assert_eq!(stats[0].get_named::<i64>("unread_count").unwrap(), 2);

                let committed = mark_messages_read_batch_sync_conn_with_checkpoint(
                    conn,
                    recipient,
                    &[first, second],
                    None,
                    &|| receipt_write_checkpoint(&cx, &|| true),
                )
                .unwrap()
                .unwrap();
                assert_eq!(committed.message_ids, vec![first, second]);
            });
        }
    }

    #[test]
    fn final_receipt_cancellation_preserves_the_completed_archive_witness() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let witness = || crate::recovery_state::read_revision_witness(root.path()).unwrap();
            let before = witness().expect("completed checkpoint");
            let ids = [first, second];
            let publication =
                ReceiptPublication::prepare(conn, root.path(), recipient, &ids).unwrap();
            let cx = asupersync::Cx::for_testing();
            let result = mark_messages_read_batch_sync_conn_with_checkpoint(
                conn,
                recipient,
                &ids,
                Some(&publication),
                &|| receipt_write_checkpoint(&cx, &|| witness().is_some()),
            );
            assert!(matches!(result, Err(ReceiptWriteError::Cancelled(_))));
            assert_no_fixture_reads(conn, recipient);
            assert_eq!(witness(), Some(before));

            let committed = mark_messages_read_batch_sync_conn_with_checkpoint(
                conn,
                recipient,
                &ids,
                Some(&publication),
                &|| Ok(()),
            )
            .unwrap()
            .unwrap();
            assert_eq!(committed.message_ids, ids);
            let mut restored = Vec::new();
            crate::recovery_state::visit_records(root.path(), |record| {
                if let crate::recovery_state::RecoveryRecord::Receipt(receipt) = record {
                    assert_eq!(receipt.read_ts, Some(committed.read_ts));
                    assert_eq!(receipt.ack_ts, None);
                    restored.push(receipt.message_id);
                }
                Ok(())
            })
            .unwrap();
            restored.sort_unstable();
            assert_eq!(restored, ids);
        });
    }

    #[test]
    fn cancelled_receipt_retry_stops_waiting_for_held_archive_lock() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let witness = || crate::recovery_state::read_revision_witness(root.path()).unwrap();
            let before = witness().expect("completed checkpoint");
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.path().join("recovery-state/.state.lock"))
                .unwrap();
            fs2::FileExt::lock_exclusive(&lock).unwrap();

            let ids = [first, second];
            let publication =
                ReceiptPublication::prepare(conn, root.path(), recipient, &ids).unwrap();
            let cx = asupersync::Cx::for_testing();
            let was_staged = std::cell::Cell::new(false);
            let wait_checks = std::cell::Cell::new(0);
            let request_live = || {
                let staged = direct_read_receipts(conn, recipient, &ids)
                    .unwrap()
                    .values()
                    .all(|(read, _)| read.is_some());
                was_staged.set(was_staged.get() || staged);
                // Stay live through the first poll after rollback. Disconnect
                // during the wait, while the archive lock is still held.
                if !staged && was_staged.get() {
                    wait_checks.set(wait_checks.get() + 1);
                    wait_checks.get() < 2
                } else {
                    true
                }
            };
            let checkpoint = || receipt_write_checkpoint(&cx, &request_live);
            let result = retry_receipt_archive_contention(Some(&publication), &checkpoint, || {
                mark_messages_read_batch_sync_conn_with_checkpoint(
                    conn,
                    recipient,
                    &ids,
                    Some(&publication),
                    &checkpoint,
                )
            });
            assert!(was_staged.get(), "the request must reach the receipt write");
            assert!(
                matches!(result, Err(ReceiptWriteError::Cancelled(_))),
                "{result:?}"
            );
            assert_eq!(wait_checks.get(), 2);
            assert_no_fixture_reads(conn, recipient);
            drop(lock);
            assert_eq!(witness(), Some(before));

            let committed = mark_messages_read_batch_sync_conn_with_checkpoint(
                conn,
                recipient,
                &ids,
                Some(&publication),
                &|| Ok(()),
            )
            .unwrap()
            .unwrap();
            assert_eq!(committed.message_ids, ids);
            let mut recovered = Vec::new();
            crate::recovery_state::visit_records(root.path(), |record| {
                if let crate::recovery_state::RecoveryRecord::Receipt(receipt) = record {
                    assert_eq!(receipt.read_ts, Some(committed.read_ts));
                    assert_eq!(receipt.ack_ts, None);
                    recovered.push(receipt.message_id);
                }
                Ok(())
            })
            .unwrap();
            recovered.sort_unstable();
            assert_eq!(recovered, ids);
        });
    }

    /// A receipt that arrives during another publication waits for its turn
    /// first, so its transaction runs once instead of being thrown away at
    /// commit and run again.
    #[test]
    fn contended_receipt_runs_its_transaction_once() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let queue = crate::turn_queue::recovery_state(root.path());
            let turn = queue
                .wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))
                .unwrap()
                .expect("nobody else publishes here");
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root.path().join("recovery-state/.state.lock"))
                .unwrap();
            fs2::FileExt::lock_exclusive(&lock).unwrap();
            let publisher = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
                while queue.waiters() == 0 && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let receipt_queued = queue.waiters() == 1;
                drop(lock);
                drop(turn);
                receipt_queued
            });

            let ids = [first, second];
            let publication =
                ReceiptPublication::prepare(conn, root.path(), recipient, &ids).unwrap();
            let attempts = std::cell::Cell::new(0);
            let publish = || {
                attempts.set(attempts.get() + 1);
                mark_messages_read_batch_sync_conn_with_checkpoint(
                    conn,
                    recipient,
                    &ids,
                    Some(&publication),
                    &|| Ok(()),
                )
            };
            let committed =
                retry_receipt_archive_contention(Some(&publication), &|| Ok(()), publish)
                    .unwrap()
                    .unwrap();
            assert!(
                publisher.join().unwrap(),
                "the receipt must wait in line, not start its transaction"
            );
            assert_eq!(attempts.get(), 1);
            assert_eq!(committed.message_ids, ids);
        });
    }

    /// Add agents that also have both fixture messages unread.
    fn insert_readers(conn: &DbConn, project: i64, ids: [i64; 2], count: usize) -> Vec<i64> {
        (0..count)
            .map(|index| {
                let agent = insert_agent(conn, project, &format!("Reader{index}"));
                for id in ids {
                    conn.execute_sync(
                        "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                        &[Value::BigInt(id), Value::BigInt(agent)],
                    )
                    .unwrap();
                }
                agent
            })
            .collect()
    }

    fn fixture_pool(path: &str, root: &std::path::Path) -> crate::DbPool {
        crate::create_pool(&crate::pool::DbPoolConfig {
            database_url: format!("sqlite:///{path}"),
            storage_root: Some(root.to_path_buf()),
            min_connections: 1,
            max_connections: 1,
            run_migrations: false,
            warmup_connections: 0,
            ..Default::default()
        })
        .unwrap()
    }

    /// Record an inbox read of `ids` for every agent, each on its own thread
    /// as the server does it. All of them queue up behind one publisher before
    /// the first can start. While they wait, the request of the agent in
    /// `cancelled` ends.
    fn read_inboxes_together(
        path: &str,
        root: &std::path::Path,
        agents: &[i64],
        ids: [i64; 2],
        cancelled: Option<i64>,
    ) -> Vec<asupersync::Outcome<Option<MarkMessagesReadBatch>, DbError>> {
        let pool = fixture_pool(path, root);
        let pool = &pool;
        let publishers = crate::turn_queue::recovery_state(pool.storage_root());
        let line = SharedLine::of(&INBOX_READS, pool.sqlite_path(), pool.storage_root());
        let wait_for_waiting = |count: usize| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while publishers.waiters() != count || line.waiters() != count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected {count} waiting inbox reads"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        let turn = publishers
            .wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))
            .unwrap()
            .expect("nobody else publishes here");
        let requests_end = std::sync::atomic::AtomicBool::new(false);
        let requests_end = &requests_end;
        std::thread::scope(|scope| {
            // Start every reader before joining any: they wait together.
            let mut readers = Vec::with_capacity(agents.len());
            for &agent in agents {
                readers.push(scope.spawn(move || {
                    let cx = asupersync::Cx::for_testing();
                    mark_inbox_read_batch_sync_if_live(&cx, pool, agent, &ids, &[], &|| {
                        cancelled != Some(agent)
                            || !requests_end.load(std::sync::atomic::Ordering::Acquire)
                    })
                }));
            }
            wait_for_waiting(agents.len());
            if cancelled.is_some() {
                requests_end.store(true, std::sync::atomic::Ordering::Release);
                wait_for_waiting(agents.len() - 1);
            }
            drop(turn);
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect()
        })
    }

    /// The database and the recovery archive hold exactly `expected`: the
    /// fixture's two messages, read at the given time by the given agents.
    fn assert_recorded_reads(
        conn: &DbConn,
        root: &std::path::Path,
        ids: [i64; 2],
        expected: &[(i64, i64)],
    ) {
        let mut stored = std::collections::BTreeSet::new();
        for row in conn
            .query_sync(
                "SELECT a.name AS name, r.message_id AS message_id, r.read_ts AS read_ts, a.id AS id \
                 FROM message_recipients r JOIN agents a ON a.id = r.agent_id \
                 WHERE r.read_ts IS NOT NULL",
                &[],
            )
            .unwrap()
        {
            let agent = row.get_named::<i64>("id").unwrap();
            let read_ts = row.get_named::<i64>("read_ts").unwrap();
            assert!(expected.contains(&(agent, read_ts)), "{agent}: {read_ts}");
            stored.insert((
                row.get_named::<String>("name").unwrap(),
                row.get_named::<i64>("message_id").unwrap(),
                read_ts,
            ));
        }
        assert_eq!(stored.len(), expected.len() * ids.len());
        let mut archived = std::collections::BTreeSet::new();
        crate::recovery_state::visit_records(root, |record| {
            if let crate::recovery_state::RecoveryRecord::Receipt(receipt) = record {
                archived.insert((
                    receipt.agent.name,
                    receipt.message_id,
                    receipt.read_ts.unwrap(),
                ));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(archived, stored);
    }

    #[test]
    fn the_next_inbox_read_reuses_the_connection_unless_the_last_one_failed() {
        write_failure_fixture(|conn, project, _, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agents = insert_readers(conn, project, ids, 3);
            let pool = fixture_pool(conn.path(), root.path());
            let database_scope = pool.message_id_allocator();
            let cx = asupersync::Cx::for_testing();
            let mut recorded = Vec::new();
            let mut read = |agent: i64| {
                let outcome =
                    mark_inbox_read_batch_sync_if_live(&cx, &pool, agent, &ids, &[], &|| true);
                let asupersync::Outcome::Ok(Some(batch)) = outcome else {
                    panic!("agent {agent}: {outcome:?}");
                };
                recorded.push((agent, batch.read_ts));
                database_scope.receipt_writers().idle_count()
            };
            assert_eq!(read(agents[0]), 1, "the first one leaves its connection");
            assert_eq!(read(agents[1]), 1);

            // This request ends once its connection is in use.
            let ended =
                mark_inbox_read_batch_sync_if_live(&cx, &pool, agents[2], &ids, &[], &|| {
                    database_scope.receipt_writers().idle_count() == 1
                });
            assert!(
                matches!(ended, asupersync::Outcome::Cancelled(_)),
                "{ended:?}"
            );
            assert_eq!(database_scope.receipt_writers().idle_count(), 0);
            assert_no_fixture_reads(conn, agents[2]);
            assert_eq!(read(agents[2]), 1);
            assert_recorded_reads(conn, root.path(), ids, &recorded);
        });
    }

    #[test]
    fn an_inbox_read_outlasts_a_publisher_slower_than_the_lock_timeout() {
        write_failure_fixture(|conn, project, _, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agent = insert_readers(conn, project, ids, 1)[0];
            let pool = fixture_pool(conn.path(), root.path());
            let publishers = crate::turn_queue::recovery_state(pool.storage_root());
            let turn = publishers
                .wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))
                .unwrap()
                .expect("nobody else publishes here");
            let outcome = std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    let cx = asupersync::Cx::for_testing();
                    mark_inbox_read_batch_sync_if_live(&cx, &pool, agent, &ids, &[], &|| true)
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while publishers.waiters() != 1 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the inbox read does not wait"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::thread::sleep(
                    crate::recovery_state::LOCK_TIMEOUT + std::time::Duration::from_secs(1),
                );
                drop(turn);
                reader.join().unwrap()
            });
            let asupersync::Outcome::Ok(Some(batch)) = outcome else {
                panic!("{outcome:?}");
            };
            assert_eq!(batch.message_ids, ids);
            assert_recorded_reads(conn, root.path(), ids, &[(agent, batch.read_ts)]);
        });
    }

    #[test]
    fn waiting_inbox_reads_share_one_transaction() {
        write_failure_fixture(|conn, project, _, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agents = insert_readers(conn, project, ids, 5);
            let outcomes = read_inboxes_together(conn.path(), root.path(), &agents, ids, None);
            let mut recorded = Vec::new();
            for (agent, outcome) in agents.iter().zip(outcomes) {
                let asupersync::Outcome::Ok(Some(batch)) = outcome else {
                    panic!("agent {agent}: {outcome:?}");
                };
                assert_eq!(batch.message_ids, ids);
                recorded.push((*agent, batch.read_ts));
            }
            // The time is taken once per transaction.
            assert!(
                recorded
                    .iter()
                    .all(|(_, read_ts)| *read_ts == recorded[0].1),
                "{recorded:?}"
            );
            assert_recorded_reads(conn, root.path(), ids, &recorded);
        });
    }

    #[test]
    fn a_cancelled_inbox_read_is_not_recorded_by_the_others() {
        write_failure_fixture(|conn, project, recipient, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agents = insert_readers(conn, project, ids, 3);
            let cancelled = agents[1];
            let outcomes =
                read_inboxes_together(conn.path(), root.path(), &agents, ids, Some(cancelled));
            let mut recorded = Vec::new();
            for (agent, outcome) in agents.iter().zip(outcomes) {
                match outcome {
                    asupersync::Outcome::Cancelled(_) => assert_eq!(*agent, cancelled),
                    asupersync::Outcome::Ok(Some(batch)) => recorded.push((*agent, batch.read_ts)),
                    outcome => panic!("agent {agent}: {outcome:?}"),
                }
            }
            assert_eq!(recorded.len(), 2);
            assert_no_fixture_reads(conn, cancelled);
            assert_recorded_reads(conn, root.path(), ids, &recorded);

            // This one ends after another request has taken its receipts along.
            let line = SharedLine::default();
            let place = line.join(InboxReceipts::new(cancelled, &ids, &[]));
            let publishers = crate::turn_queue::recovery_state(root.path());
            let turn = publishers
                .wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))
                .unwrap();
            let taken = line.take(turn.as_ref(), MAX_INBOX_READS_PER_TRANSACTION);
            drop(turn);
            let staged = std::cell::Cell::new(false);
            let batch = record_inbox_reads(
                conn,
                root.path(),
                &InboxReceipts::new(recipient, &ids, &[]),
                taken,
                None,
                std::time::Instant::now() + crate::recovery_state::LOCK_TIMEOUT,
                &|| {
                    if direct_read_receipts(conn, cancelled, &ids)?
                        .values()
                        .all(|(read, _)| read.is_some())
                    {
                        staged.set(true);
                        place.give_up();
                    }
                    Ok(())
                },
            )
            .unwrap()
            .unwrap();
            assert!(staged.get(), "both reads must share a transaction first");
            assert!(place.was_returned());
            assert_no_fixture_reads(conn, cancelled);
            recorded.push((recipient, batch.read_ts));
            assert_recorded_reads(conn, root.path(), ids, &recorded);
        });
    }

    #[test]
    fn a_refused_inbox_read_does_not_fail_the_others() {
        write_failure_fixture(|conn, project, _, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agents = insert_readers(conn, project, ids, 4);
            let refused = agents[2];
            conn.execute_raw(&format!(
                "CREATE TRIGGER ignore_one_reader BEFORE UPDATE ON message_recipients \
                 WHEN NEW.agent_id={refused} BEGIN SELECT RAISE(IGNORE); END"
            ))
            .unwrap();
            let outcomes = read_inboxes_together(conn.path(), root.path(), &agents, ids, None);
            let mut recorded = Vec::new();
            for (agent, outcome) in agents.iter().zip(outcomes) {
                match outcome {
                    asupersync::Outcome::Err(_) => assert_eq!(*agent, refused),
                    asupersync::Outcome::Ok(Some(batch)) => {
                        assert_eq!(batch.message_ids, ids);
                        recorded.push((*agent, batch.read_ts));
                    }
                    outcome => panic!("agent {agent}: {outcome:?}"),
                }
            }
            assert_eq!(recorded.len(), 3);
            assert_no_fixture_reads(conn, refused);
            assert_recorded_reads(conn, root.path(), ids, &recorded);
        });
    }

    /// Which rows a [`RefusingConn`] cannot read.
    #[derive(Clone, Copy)]
    enum Refuse {
        Nothing,
        ReceiptsOf(i64),
        LinkTo(i64),
        Everything,
    }

    struct RefusingConn {
        conn: DbConn,
        refuse: Refuse,
    }

    impl crate::pool::SyncQuery for RefusingConn {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
            let refused = match self.refuse {
                Refuse::Nothing => false,
                Refuse::ReceiptsOf(agent) => {
                    sql.contains("agent_id = ? AND message_id IN (")
                        && params.first() == Some(&Value::BigInt(agent))
                }
                Refuse::LinkTo(agent) => {
                    sql.contains("b_agent_id = ?") && params.last() == Some(&Value::BigInt(agent))
                }
                Refuse::Everything => true,
            };
            if refused {
                return Err(sqlmodel_core::Error::Custom("refused query".into()));
            }
            self.conn.query_sync(sql, params)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            if matches!(self.refuse, Refuse::Everything) {
                return Err(sqlmodel_core::Error::Custom("refused statement".into()));
            }
            self.conn.execute_raw(sql)
        }
    }

    /// Publish something committed for every agent, each from its own thread
    /// and connection. The first one gets the first turn, with the others
    /// already waiting behind it.
    fn publish_together(
        path: &str,
        root: &std::path::Path,
        requests: &[(i64, Refuse)],
        publish: impl Fn(&RefusingConn, i64) -> Result<(), DbError> + Copy + Send,
    ) -> Vec<Result<(), DbError>> {
        let publishers = crate::turn_queue::recovery_state(root);
        let turn = publishers
            .wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))
            .unwrap()
            .expect("nobody else publishes here");
        std::thread::scope(|scope| {
            let mut threads = Vec::with_capacity(requests.len());
            for &(agent, refuse) in requests {
                threads.push(scope.spawn(move || {
                    let conn = open_sync_conn(path).unwrap();
                    let conn = RefusingConn { conn, refuse };
                    let result = publish(&conn, agent);
                    crate::close_db_conn(conn.conn, "shared publication test");
                    result
                }));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
                while publishers.waiters() != threads.len() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "expected {} waiting publications",
                        threads.len()
                    );
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            drop(turn);
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        })
    }

    fn publish_receipts_together(
        path: &str,
        root: &std::path::Path,
        ids: [i64; 2],
        requests: &[(i64, Refuse)],
    ) -> Vec<Result<(), DbError>> {
        publish_together(path, root, requests, |conn, agent| {
            crate::recovery_state::persist_receipts_with_waiting(conn, path, root, agent, &ids)
        })
    }

    #[test]
    fn waiting_receipt_publications_are_done_by_the_first() {
        write_failure_fixture(|conn, project, _, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let agents = insert_readers(conn, project, ids, 4);
            // The archive keeps the earliest time of a read, so every round
            // records an earlier one than the round before.
            let commit_reads = |read_ts: i64| {
                for agent in &agents {
                    conn.execute_raw(&format!(
                        "UPDATE message_recipients SET read_ts={read_ts} WHERE agent_id={agent}"
                    ))
                    .unwrap();
                }
                agents
                    .iter()
                    .map(|agent| (*agent, read_ts))
                    .collect::<Vec<_>>()
            };

            // The others cannot read anything, so their receipts can only come
            // from the first.
            let committed = commit_reads(103);
            let requests: Vec<_> = agents
                .iter()
                .enumerate()
                .map(|(index, agent)| match index {
                    0 => (*agent, Refuse::Nothing),
                    _ => (*agent, Refuse::Everything),
                })
                .collect();
            for result in publish_receipts_together(conn.path(), root.path(), ids, &requests) {
                result.unwrap();
            }
            assert_recorded_reads(conn, root.path(), ids, &committed);

            // When the first fails on one of them, each publishes its own.
            let committed = commit_reads(102);
            let mut requests: Vec<_> = agents
                .iter()
                .map(|agent| (*agent, Refuse::Nothing))
                .collect();
            requests[0].1 = Refuse::ReceiptsOf(agents[1]);
            for result in publish_receipts_together(conn.path(), root.path(), ids, &requests) {
                result.unwrap();
            }
            assert_recorded_reads(conn, root.path(), ids, &committed);

            // An error reaches only the request it belongs to.
            let committed = commit_reads(101);
            requests[1].1 = Refuse::Everything;
            let results = publish_receipts_together(conn.path(), root.path(), ids, &requests);
            for (index, result) in results.iter().enumerate() {
                assert_eq!(result.is_err(), index == 1, "{index}: {result:?}");
            }
            crate::recovery_state::persist_receipts(conn, root.path(), agents[1], &ids).unwrap();
            assert_recorded_reads(conn, root.path(), ids, &committed);
        });
    }

    #[test]
    fn waiting_contact_publications_are_done_by_the_first() {
        write_failure_fixture(|conn, project, from, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let agents = insert_readers(conn, project, [first, second], 4);
            for agent in &agents {
                conn.execute_raw(&format!(
                    "INSERT INTO agent_links (a_project_id, a_agent_id, b_project_id, b_agent_id, \
                     status, reason, created_ts, updated_ts) \
                     VALUES ({project}, {from}, {project}, {agent}, 'pending', 'hello', 100, 100)"
                ))
                .unwrap();
            }
            let decide = |status: &str, updated_ts: i64| {
                conn.execute_raw(&format!(
                    "UPDATE agent_links SET status = '{status}', updated_ts = {updated_ts}"
                ))
                .unwrap();
            };
            let (path, archive) = (conn.path(), root.path());
            let publish = |requests: &[(i64, Refuse)]| {
                publish_together(path, archive, requests, |conn, to| {
                    crate::recovery_state::persist_contacts_with_waiting(
                        conn,
                        path,
                        archive,
                        &[(from, to)],
                    )
                })
            };
            // The latest decision that the archive holds about each agent. Its
            // names and times must be those of the database.
            let assert_archived = |status: &str, updated_ts: i64| {
                let mut archived = std::collections::BTreeMap::new();
                crate::recovery_state::visit_records(root.path(), |record| {
                    if let crate::recovery_state::RecoveryRecord::Contact(contact) = record {
                        archived.insert(contact.to.id, contact);
                    }
                    Ok(())
                })
                .unwrap();
                assert_eq!(archived.keys().copied().collect::<Vec<_>>(), agents);
                for (index, contact) in archived.values().enumerate() {
                    assert_eq!(contact.from.name, "Recipient");
                    assert_eq!(contact.to.name, format!("Reader{index}"));
                    assert_eq!(contact.from.project, contact.to.project);
                    assert_eq!(
                        (contact.status.as_str(), contact.reason.as_str()),
                        (status, "hello")
                    );
                    assert_eq!((contact.created_ts, contact.updated_ts), (100, updated_ts));
                }
                let witness = crate::recovery_state::read_revision_witness(root.path()).unwrap();
                assert!(witness.is_some(), "the publication sealed its revision");
            };

            // The others cannot read anything, so their decisions can only come
            // from the first.
            decide("approved", 101);
            let mut requests: Vec<_> = agents
                .iter()
                .map(|agent| (*agent, Refuse::Everything))
                .collect();
            requests[0].1 = Refuse::Nothing;
            for result in publish(&requests) {
                result.unwrap();
            }
            assert_archived("approved", 101);

            // When the first fails on one of them, each publishes its own.
            decide("blocked", 102);
            for request in &mut requests {
                request.1 = Refuse::Nothing;
            }
            requests[0].1 = Refuse::LinkTo(agents[1]);
            for result in publish(&requests) {
                result.unwrap();
            }
            assert_archived("blocked", 102);

            // An error reaches only the request it belongs to.
            decide("approved", 103);
            requests[1].1 = Refuse::Everything;
            let results = publish(&requests);
            for (index, result) in results.iter().enumerate() {
                assert_eq!(result.is_err(), index == 1, "{index}: {result:?}");
            }
            crate::recovery_state::persist_contact(conn, root.path(), from, agents[1]).unwrap();
            assert_archived("approved", 103);
        });
    }

    #[test]
    fn receipt_publication_failure_keeps_its_class_after_rollback_error() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            let root = tempfile::tempdir().unwrap();
            crate::recovery_state::ensure_checkpoint(conn, root.path()).unwrap();
            let ids = [first, second];
            let publication =
                ReceiptPublication::prepare(conn, root.path(), recipient, &ids).unwrap();
            let witness = || crate::recovery_state::read_revision_witness(root.path()).unwrap();
            let before = witness().expect("completed checkpoint");
            let transaction = SyncWriteTransaction::begin(conn).unwrap();
            conn.execute_raw(&format!(
                "UPDATE message_recipients SET read_ts=999 WHERE agent_id={recipient}"
            ))
            .unwrap();
            // The engine has already rolled back. The guard still owns cleanup
            // because the first rollback reply was lost.
            conn.execute_raw("ROLLBACK").unwrap();
            let result: Result<(), ReceiptWriteError> = transaction.finish_receipts(
                Err(ReceiptWriteError::ArchiveBusy),
                Some(&publication),
                &|| Ok(()),
            );
            let Err(ReceiptWriteError::Database(error)) = result else {
                panic!("expected both the publication and rollback diagnostics");
            };
            let detail = error.to_string();
            assert!(
                detail.contains("archive recovery state lock is busy"),
                "{detail}"
            );
            assert!(detail.contains("rollback failed"), "{detail}");
            assert_no_fixture_reads(conn, recipient);
            assert_eq!(witness(), Some(before));
            assert!(
                crate::recovery_state::is_publication_error(&error),
                "{detail}"
            );
        });
    }

    #[test]
    fn cancelled_receipt_requests_do_not_open_either_database_lane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("must-not-exist.sqlite3");
        let cx = asupersync::Cx::for_testing();
        for ambient in [false, true] {
            cx.set_cancel_requested(ambient);
            let direct = mark_messages_read_batch_sync_if_live(
                &cx,
                path.to_str().unwrap(),
                dir.path(),
                10,
                &[1],
                &|| ambient,
            );
            let shared = crate::project_mailbox::mark_project_mailbox_read_batch_sync_if_live(
                &cx,
                path.to_str().unwrap(),
                dir.path(),
                10,
                &[1],
                &|| ambient,
            );
            assert!(matches!(direct, asupersync::Outcome::Cancelled(_)));
            assert!(matches!(shared, asupersync::Outcome::Cancelled(_)));
            assert!(
                !path.exists(),
                "cancellation must precede database creation"
            );
        }
    }

    #[test]
    fn sync_read_write_failure_refuses_ignored_updates() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            conn.execute_raw(&format!(
                "CREATE TRIGGER ignore_second_read BEFORE UPDATE ON message_recipients \
                 WHEN NEW.message_id={second} BEGIN SELECT RAISE(IGNORE); END"
            ))
            .unwrap();
            let result = mark_messages_read_batch_sync_conn(conn, recipient, &[first, second]);
            assert!(
                result.is_err(),
                "ignored writes cannot count as recorded reads: {result:?}"
            );
            assert_no_fixture_reads(conn, recipient);
        });
    }

    #[test]
    fn sync_read_write_failure_releases_failed_commit() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            add_deferred_write_failure(conn, "UPDATE", "message_recipients");
            assert!(mark_messages_read_batch_sync_conn(conn, recipient, &[first, second]).is_err());
            assert_no_fixture_reads(conn, recipient);
            assert!(
                conn.query_sync("SELECT 1 FROM deferred_write_check", &[])
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn sync_dispatch_write_failure_releases_failed_commit() {
        write_failure_fixture(|conn, _, _, _, _| {
            add_deferred_write_failure(conn, "INSERT", "messages");
            assert!(
                dispatch_root_message(
                    conn,
                    "Sender",
                    "must roll back",
                    "body",
                    "normal",
                    None,
                    &[("Recipient".into(), "to".into())]
                )
                .is_err()
            );
            let rows = conn
                .query_sync(
                    "SELECT id FROM messages WHERE subject='must roll back'",
                    &[],
                )
                .unwrap();
            assert!(
                rows.is_empty(),
                "failed send commit must not remain pending on the connection"
            );
            assert!(
                conn.query_sync("SELECT 1 FROM deferred_write_check", &[])
                    .unwrap()
                    .is_empty()
            );
            conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK")
                .expect("failed send releases writer");
        });
    }

    #[test]
    fn sync_read_write_failure_preserves_existing_receipts_and_peer_state() {
        write_failure_fixture(|conn, project, recipient, first, second| {
            let peer = insert_agent(conn, project, "Peer");
            conn.execute_raw(&format!(
                "UPDATE message_recipients SET ack_ts=77 WHERE message_id={first}; \
                UPDATE message_recipients SET read_ts=55,ack_ts=66 WHERE message_id={second}; \
                INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
                VALUES({first},{peer},'cc',11,22)"
            ))
            .unwrap();
            let batch =
                mark_messages_read_batch_sync_conn(conn, recipient, &[second, first, first, 999])
                    .unwrap()
                    .unwrap();
            assert_eq!(batch.message_ids, vec![first]);
            assert_eq!(
                direct_read_receipts(conn, recipient, &[first, second]).unwrap(),
                std::collections::BTreeMap::from([
                    (first, (Some(batch.read_ts), Some(77))),
                    (second, (Some(55), Some(66)))
                ])
            );
            assert_eq!(
                direct_read_receipts(conn, peer, &[first]).unwrap(),
                std::collections::BTreeMap::from([(first, (Some(11), Some(22)))])
            );
            assert!(
                mark_messages_read_batch_sync_conn(conn, recipient, &[first, second])
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn sync_read_write_failure_refuses_ack_changes_and_stats_side_effects() {
        // The counts are updated, or inserted again when their row is missing.
        for stats_write in [None, Some("UPDATE"), Some("INSERT")] {
            write_failure_fixture(|conn, _, recipient, first, second| {
                rebuild_agent_inbox_stats_sync(conn, recipient).unwrap();
                if stats_write == Some("INSERT") {
                    conn.execute_raw("DELETE FROM inbox_stats").unwrap();
                }
                let before = conn
                    .query_sync(
                        "SELECT * FROM inbox_stats WHERE agent_id=?",
                        &[Value::BigInt(recipient)],
                    )
                    .unwrap();
                let sql = if let Some(write) = stats_write {
                    format!(
                        "CREATE TRIGGER undo_read_from_stats AFTER {write} ON inbox_stats \
                        BEGIN UPDATE message_recipients SET read_ts=NULL WHERE message_id={first}; END"
                    )
                } else {
                    "CREATE TRIGGER alter_ack_from_read AFTER UPDATE OF read_ts ON message_recipients \
                        BEGIN UPDATE message_recipients SET ack_ts=77 WHERE message_id=NEW.message_id AND agent_id=NEW.agent_id; END".into()
                };
                conn.execute_raw(&sql).unwrap();
                let error = mark_messages_read_batch_sync_conn(conn, recipient, &[first, second])
                    .unwrap_err();
                assert!(error.to_string().contains("did not match"));
                assert_no_fixture_reads(conn, recipient);
                let after = conn
                    .query_sync(
                        "SELECT * FROM inbox_stats WHERE agent_id=?",
                        &[Value::BigInt(recipient)],
                    )
                    .unwrap();
                assert_eq!(before.len(), after.len());
                if stats_write == Some("INSERT") {
                    assert!(before.is_empty());
                    return;
                }
                for field in [
                    "total_count",
                    "unread_count",
                    "ack_pending_count",
                    "last_message_ts",
                ] {
                    assert_eq!(
                        before[0].get_named::<Option<i64>>(field).unwrap(),
                        after[0].get_named::<Option<i64>>(field).unwrap()
                    );
                }
            });
        }
    }

    #[test]
    fn sync_read_write_failure_refuses_malformed_receipt_authority() {
        for field in ["read_ts", "ack_ts"] {
            write_failure_fixture(|conn, _, recipient, first, second| {
                conn.execute_raw(&format!(
                    "UPDATE message_recipients SET {field}=X'0102' WHERE message_id={first}"
                ))
                .unwrap();
                let error = mark_messages_read_batch_sync_conn(conn, recipient, &[first, second])
                    .unwrap_err();
                assert!(error.to_string().contains("not an integer"));
                assert_eq!(conn.query_sync(&format!("SELECT typeof({field}) AS kind FROM message_recipients WHERE message_id={first}"),&[]).unwrap()[0]
                    .get_named::<String>("kind").unwrap(),"blob");
                assert_eq!(
                    conn.query_sync(
                        &format!(
                            "SELECT read_ts FROM message_recipients WHERE message_id={second}"
                        ),
                        &[]
                    )
                    .unwrap()[0]
                        .get_named::<Option<i64>>("read_ts")
                        .unwrap(),
                    None
                );
                conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
            });
        }
    }

    #[test]
    fn sync_read_write_failure_checks_the_whole_batch_after_the_last_chunk() {
        for ignore_last in [false, true] {
            write_failure_fixture(|conn, project, recipient, first, second| {
                let sender = lookup_active_agent_id_by_name(conn, project, "Sender")
                    .unwrap()
                    .unwrap();
                conn.execute_raw("BEGIN IMMEDIATE").unwrap();
                let mut ids = vec![first, second];
                for id in 1000..1500 {
                    conn.execute_raw(&format!("INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                        VALUES({id},{project},{sender},'chunk','body',1000); \
                        INSERT INTO message_recipients(message_id,agent_id,kind) VALUES({id},{recipient},'to')")).unwrap();
                    ids.push(id);
                }
                conn.execute_raw("COMMIT").unwrap();
                let body = if ignore_last {
                    "SELECT RAISE(IGNORE);".into()
                } else {
                    format!(
                        "UPDATE message_recipients SET read_ts=NULL WHERE message_id={first} AND agent_id={recipient};"
                    )
                };
                let timing = if ignore_last { "BEFORE" } else { "AFTER" };
                conn.execute_raw(&format!(
                    "CREATE TRIGGER break_last_chunk {timing} UPDATE ON message_recipients \
                    WHEN NEW.message_id=1499 BEGIN {body} END"
                ))
                .unwrap();
                assert!(mark_messages_read_batch_sync_conn(conn, recipient, &ids).is_err());
                let rows = direct_read_receipts(conn, recipient, &ids).unwrap();
                assert_eq!(rows.len(), 502);
                assert!(rows.values().all(|state| *state == (None, None)));
                conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK").unwrap();
            });
        }
    }

    #[test]
    fn sync_read_write_failure_preserves_caller_transactions_and_cleans_up_unwinding() {
        write_failure_fixture(|conn, _, recipient, first, second| {
            conn.execute_raw(&format!(
                "BEGIN IMMEDIATE; UPDATE message_recipients SET read_ts=55 WHERE message_id={first}"
            ))
            .unwrap();
            assert!(mark_messages_read_batch_sync_conn(conn, recipient, &[second]).is_err());
            assert!(
                dispatch_root_message(
                    conn,
                    "Sender",
                    "nested",
                    "body",
                    "normal",
                    None,
                    &[("Recipient".into(), "to".into())]
                )
                .is_err()
            );
            assert_eq!(
                direct_read_receipts(conn, recipient, &[first]).unwrap()[&first].0,
                Some(55)
            );
            conn.execute_raw("ROLLBACK").unwrap();
            assert_no_fixture_reads(conn, recipient);
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _transaction = SyncWriteTransaction::begin(conn).unwrap();
                conn.execute_raw(&format!(
                    "UPDATE message_recipients SET read_ts=88 WHERE message_id={first}"
                ))
                .unwrap();
                panic!("injected synchronous transaction unwind");
            }));
            assert!(unwound.is_err());
            assert_no_fixture_reads(conn, recipient);
        });
    }

    fn add_deferred_write_failure(conn: &DbConn, operation: &str, table: &str) {
        conn.execute_raw("PRAGMA foreign_keys = ON").unwrap();
        assert_eq!(
            conn.query_sync("PRAGMA foreign_keys", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1
        );
        conn.execute_raw("CREATE TABLE deferred_write_parent(id INTEGER PRIMARY KEY); \
            CREATE TABLE deferred_write_check(id INTEGER REFERENCES deferred_write_parent(id) DEFERRABLE INITIALLY DEFERRED)").unwrap();
        // Prove the fixture reaches COMMIT: the statement itself succeeds.
        conn.execute_raw("BEGIN IMMEDIATE; INSERT INTO deferred_write_check VALUES(999)")
            .unwrap();
        assert!(conn.execute_raw("COMMIT").is_err());
        conn.execute_raw("ROLLBACK").unwrap();
        conn.execute_raw(&format!(
            "CREATE TRIGGER fail_write_commit AFTER {operation} ON {table} \
            BEGIN INSERT INTO deferred_write_check VALUES(999); END"
        ))
        .unwrap();
    }

    fn assert_no_fixture_reads(conn: &DbConn, recipient: i64) {
        let rows = conn
            .query_sync(
                "SELECT read_ts,ack_ts FROM message_recipients WHERE agent_id=?",
                &[Value::BigInt(recipient)],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(
                row.get_named::<Option<i64>>("read_ts").unwrap(),
                None,
                "failed batch cannot publish any read"
            );
            assert_eq!(row.get_named::<Option<i64>>("ack_ts").unwrap(), None);
        }
        conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK")
            .expect("writer must be reusable after failed batch");
    }

    fn write_failure_fixture(test: impl FnOnce(&DbConn, i64, i64, i64, i64)) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sync-write-failure.sqlite3");
        let conn = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "sync write failure fixture",
        );
        conn.execute_raw(schema::PRAGMA_DB_INIT_SQL).unwrap();
        block_on({
            let conn = &*conn;
            move |cx| async move {
                schema::migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap();
            }
        });
        let project = insert_project(&conn);
        let sender = insert_agent(&conn, project, "Sender");
        let recipient = insert_agent(&conn, project, "Recipient");
        let first = insert_message(&conn, project, sender, "first");
        let second = insert_message(&conn, project, sender, "second");
        for id in [first, second] {
            conn.execute_sync(
                "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(?,?,'to')",
                &[Value::BigInt(id), Value::BigInt(recipient)],
            )
            .unwrap();
        }
        test(&conn, project, recipient, first, second);
    }

    /// One request's receipts on an open connection, without an archive.
    fn mark_inbox_read_batch_sync_conn(
        conn: &DbConn,
        agent_id: i64,
        direct_ids: &[i64],
        shared_ids: &[i64],
        publication: Option<&ReceiptPublication<'_>>,
        checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
    ) -> Result<Option<MarkMessagesReadBatch>, ReceiptWriteError> {
        let receipts = InboxReceipts::new(agent_id, direct_ids, shared_ids);
        record_inbox_receipts_sync_conn(conn, &[&receipts], publication, checkpoint)
            .map(|batches| batches.into_iter().next().flatten())
    }

    #[test]
    fn mixed_receipts_verify_both_lanes_and_cancel_before_commit() {
        for cancel_after_shared in [false, true] {
            write_failure_fixture(|conn, project, recipient, first, second| {
                let sender = conn
                    .query_sync(
                        "SELECT sender_id FROM messages WHERE id=?",
                        &[Value::BigInt(first)],
                    )
                    .unwrap()[0]
                    .get_named::<i64>("sender_id")
                    .unwrap();
                let shared = insert_message(conn, project, sender, "shared");
                conn.execute_sync(
                    "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES(?,?,'to',1000000)",
                    &[Value::BigInt(shared), Value::BigInt(project)],
                ).unwrap();
                conn.execute_sync(
                    "INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES(?,?,NULL,123)",
                    &[Value::BigInt(shared), Value::BigInt(recipient)],
                ).unwrap();
                conn.execute_raw(&format!(
                    "CREATE TABLE mixed_receipt_fault(enabled INTEGER NOT NULL);
                     INSERT INTO mixed_receipt_fault VALUES({});
                     CREATE TRIGGER corrupt_earlier_shared_ack AFTER UPDATE OF read_ts ON message_recipients
                     WHEN NEW.message_id={first} AND (SELECT enabled FROM mixed_receipt_fault)=1
                     BEGIN UPDATE project_mailbox_receipts SET ack_ts=999 WHERE message_id={shared} AND agent_id={recipient}; END;",
                    i32::from(!cancel_after_shared),
                )).unwrap();
                let shared_state = || {
                    conn.query_sync("SELECT read_ts,ack_ts FROM project_mailbox_receipts WHERE message_id=? AND agent_id=?",
                        &[Value::BigInt(shared), Value::BigInt(recipient)]).unwrap().into_iter().next().unwrap()
                };
                let observed_shared_write = std::cell::Cell::new(false);
                let failed = mark_inbox_read_batch_sync_conn(
                    conn,
                    recipient,
                    &[first, second],
                    &[shared],
                    None,
                    &|| {
                        if cancel_after_shared
                            && shared_state()
                                .get_named::<Option<i64>>("read_ts")
                                .unwrap()
                                .is_some()
                        {
                            observed_shared_write.set(true);
                            return Err(ReceiptWriteError::Cancelled(
                                asupersync::CancelReason::user("request ended after shared update"),
                            ));
                        }
                        Ok(())
                    },
                );
                assert!(
                    failed.is_err(),
                    "a late fault cannot consume an earlier lane"
                );
                assert_eq!(observed_shared_write.get(), cancel_after_shared);
                assert_no_fixture_reads(conn, recipient);
                assert_eq!(
                    shared_state().get_named::<Option<i64>>("read_ts").unwrap(),
                    None
                );
                assert_eq!(
                    shared_state().get_named::<Option<i64>>("ack_ts").unwrap(),
                    Some(123)
                );
                conn.execute_raw("UPDATE mixed_receipt_fault SET enabled=0")
                    .unwrap();
                let committed = mark_inbox_read_batch_sync_conn(
                    conn,
                    recipient,
                    &[first, second],
                    &[shared],
                    None,
                    &|| Ok(()),
                )
                .unwrap()
                .unwrap();
                let mut expected = vec![first, second, shared];
                expected.sort_unstable();
                assert_eq!(committed.message_ids, expected);
                assert_eq!(
                    shared_state().get_named::<Option<i64>>("read_ts").unwrap(),
                    Some(committed.read_ts)
                );
                assert_eq!(
                    shared_state().get_named::<Option<i64>>("ack_ts").unwrap(),
                    Some(123)
                );
                assert_eq!(
                    mark_inbox_read_batch_sync_conn(
                        conn,
                        recipient,
                        &[first, second],
                        &[shared],
                        None,
                        &|| Ok(()),
                    )
                    .unwrap(),
                    None
                );
                assert_eq!(
                    shared_state().get_named::<Option<i64>>("read_ts").unwrap(),
                    Some(committed.read_ts)
                );
            });
        }
    }

    #[test]
    fn mark_messages_read_batch_sync_empty_ids_does_not_create_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sqlite_path = dir.path().join("mailbox.sqlite3");
        let sqlite_path_str = sqlite_path
            .to_str()
            .expect("temporary sqlite path should be valid UTF-8");

        let read_ts = mark_messages_read_batch_sync(sqlite_path_str, dir.path(), 42, &[])
            .expect("empty batch is a no-op");
        assert_eq!(read_ts, None);

        assert!(
            !sqlite_path.exists(),
            "empty mark-read batch should not create or open a live DB"
        );
    }

    #[test]
    fn gh404_sync_receipts_refuse_promotion_before_opening_the_live_database() {
        const CHILD: &str = "AM_TEST_GH404_SYNC_RECEIPT_PROMOTION_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        if std::env::var(CHILD).as_deref() != Ok(name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, name)
                .output()
                .expect("run isolated receipt admission test");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
                "receipt admission failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let direct_path = directory.path().join("direct.sqlite3");
        let shared_path = directory.path().join("shared.sqlite3");
        let archive = directory.path().join("archive");
        let owner = crate::write_barrier::try_acquire_promotion_barrier_if_idle()
            .expect("own recovery promotion");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let paths = (direct_path.clone(), shared_path.clone(), archive.clone());
        let reader = std::thread::spawn(move || {
            let direct =
                mark_messages_read_batch_sync(paths.0.to_str().unwrap(), &paths.2, 42, &[1]);
            let shared = crate::project_mailbox::mark_project_mailbox_read_batch_sync(
                paths.1.to_str().unwrap(),
                &paths.2,
                42,
                &[1],
            );
            done_tx
                .send([direct.map(|_| ()), shared.map(|_| ())])
                .unwrap();
        });
        let results = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        let created_before_release =
            direct_path.exists() || shared_path.exists() || archive.exists();
        let active_writers = crate::write_barrier::active_writer_count();
        drop(owner);
        reader.join().expect("receipt writer exits");

        for result in results.expect("receipt writeback must promptly refuse active promotion") {
            assert!(matches!(result, Err(DbError::ResourceBusy(_))));
        }
        assert!(
            !created_before_release,
            "refusal must not open or create database/archive files"
        );
        assert_eq!(active_writers, 0, "refusal must not leak write activity");
    }
}
