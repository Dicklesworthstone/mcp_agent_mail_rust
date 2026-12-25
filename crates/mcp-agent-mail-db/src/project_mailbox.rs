//! Project-addressed shared mailboxes (GH#282).
//!
//! A message addressed to `project:<slug>` (or `project:<human_key>`) is
//! persisted ONCE: one `messages` row plus one `project_mailbox_deliveries`
//! row. Nothing is fanned out per agent — not at send time and not when an
//! agent registers — so this is not the deliberately rejected `broadcast`.
//!
//! # Visibility
//!
//! A project delivery appears in the inbox of an agent (the *viewer*) when:
//!
//! - the viewer is registered in the delivery's project and is neither retired
//!   nor permanently deregistered;
//! - the viewer is not the sender;
//! - the viewer registered at or before the message was sent
//!   (`inception_ts <= created_ts`). A shared mailbox delivers to the agents
//!   present when a message is sent, like a mailing list delivers to its
//!   subscribers; an agent that joins later is not handed the project's whole
//!   backlog as unread mail or overdue acknowledgements. Project-wide history
//!   stays readable through threads, `fetch_topic` and search;
//! - the viewer has not opted out of unsolicited mail (`contact_policy` of
//!   `block_all`); and
//! - the viewer is not also a direct recipient of the same message. The direct
//!   delivery wins, so one message never appears twice in one inbox.
//!
//! # Read and acknowledgement state
//!
//! Per-agent state lives in `project_mailbox_receipts`, created lazily by the
//! write paths (`mark_message_read`, `acknowledge_message`, the read receipt
//! that follows `fetch_inbox`). A plain inbox read never writes, so reading
//! the shared mailbox cannot manufacture another agent's activity.
//!
//! # Delivery cursor
//!
//! Restart-safe monitors page `inbox_delivery_events` by its global `seq`. A
//! project delivery appends ONE event there with no agent recipient
//! (`agent_id IS NULL`), in the send transaction. Each viewer's
//! event page merges its own events with the visible project events, so one
//! cursor covers both without a per-agent row.

use crate::DbConn;
use crate::error::DbError;
#[cfg(test)]
use crate::models::MessageRow;
use crate::queries::InboxRow;
#[cfg(test)]
use crate::queries::UNKNOWN_SENDER_DISPLAY;
use crate::recovery_state::ReceiptPublication;
#[cfg(test)]
use crate::sync::InboxBodyPolicy;
use crate::sync::InboxFetchOptions;
use crate::sync::{
    ReceiptWriteError, SyncWriteTransaction, receipt_write_checkpoint, receipt_write_outcome,
    retry_receipt_archive_contention,
};
use sqlmodel_core::Value;
use std::collections::{HashMap, HashSet};

mod context;
pub use context::{SharedRecipientSummary, shared_recipient_summaries};

/// Recipient `kind` reported for a project mailbox delivery. It never appears
/// in `message_recipients`.
pub const PROJECT_MAILBOX_KIND: &str = "project";

/// Address prefix that names a project's shared mailbox.
pub const PROJECT_MAILBOX_ADDRESS_PREFIX: &str = "project:";

/// Append a project delivery's cursor event. Binds: project id, message id,
/// delivered timestamp. Idempotent for a re-driven insert.
pub const INSERT_PROJECT_MAILBOX_EVENT_SQL: &str = "INSERT OR IGNORE INTO inbox_delivery_events \
     (project_id, agent_id, message_id, kind, delivered_ts) VALUES (?, NULL, ?, 'project', ?)";

const MAX_IN_CLAUSE_ITEMS: usize = 500;

/// Bounded identity lookup shared by the paged inbox and pending-ACK readers.
/// The lifecycle ledger is authoritative even when an imported profile keeps
/// `retired_at = NULL` and an ordinary contact policy. This filters only virtual
/// project deliveries; historical direct recipients remain readable.
pub(crate) const SHARED_VIEWER_SQL: &str = "SELECT project_id, inception_ts, retired_at, contact_policy FROM agents WHERE id = ? \
     AND NOT EXISTS (SELECT 1 FROM agent_deregistrations lifecycle \
                     WHERE lifecycle.agent_id = agents.id)";

/// Every visibility condition except the direct-recipient exclusion, for a
/// query that excludes the message's direct recipients with one join instead.
macro_rules! viewer_membership_sql {
    () => {
        "d.project_id = viewer.project_id \
         AND m.project_id = d.project_id \
         AND m.sender_id <> viewer.id \
         AND viewer.retired_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM agent_deregistrations lifecycle \
                         WHERE lifecycle.agent_id = viewer.id) \
         AND viewer.inception_ts <= m.created_ts \
         AND LOWER(COALESCE(viewer.contact_policy, 'auto')) <> 'block_all'"
    };
}
pub(crate) use viewer_membership_sql;

/// SQL predicate selecting the deliveries (`d`, joined to their message `m`)
/// that the agent `viewer` may see. See the module docs for the rule. A macro
/// so `concat!` can embed it in other `const` SQL (the retention predicate).
/// Its expansion is pinned byte for byte by the frozen v35 trigger predicate
/// in schema.rs (`shared_cursor_lifecycle_keeps_historical_v34_checksums`).
macro_rules! visible_to_viewer_sql {
    () => {
        concat!(
            $crate::project_mailbox::viewer_membership_sql!(),
            " AND NOT EXISTS (SELECT 1 FROM message_recipients direct \
             WHERE direct.message_id = d.message_id AND direct.agent_id = viewer.id)"
        )
    };
}
pub(crate) use visible_to_viewer_sql;

const VISIBLE_TO_VIEWER_SQL: &str = visible_to_viewer_sql!();
const VIEWER_MEMBERSHIP_SQL: &str = viewer_membership_sql!();

/// The project identifier named by a shared-mailbox address, or `None` when
/// `raw` is not one.
///
/// `project:<project>#<Agent>` is the Python-era project-qualified *agent*
/// address (GH#335), so an identifier containing `#` is never a mailbox. The
/// returned identifier may be empty; callers reject that explicitly.
#[must_use]
pub fn parse_project_mailbox_address(raw: &str) -> Option<&str> {
    let rest = raw.trim().strip_prefix(PROJECT_MAILBOX_ADDRESS_PREFIX)?;
    (!rest.contains('#')).then(|| rest.trim())
}

/// The canonical shared-mailbox address of a project.
#[must_use]
pub fn project_mailbox_address(project_slug: &str) -> String {
    format!("{PROJECT_MAILBOX_ADDRESS_PREFIX}{project_slug}")
}

/// Whether an error names the missing shared-delivery table specifically.
///
/// Missing receipts are NOT evidence of an empty mailbox: existing deliveries
/// may still require reads and acknowledgements. This classifier is also used
/// by product-inbox and event readers; never hide a receipt-schema failure.
#[must_use]
pub fn is_missing_project_mailbox_table_error(message: &str) -> bool {
    let lowered = message.to_ascii_lowercase();
    missing_table_name(&lowered) == Some("project_mailbox_deliveries")
}

pub(crate) fn missing_table_name(message: &str) -> Option<&str> {
    let (_, suffix) = message.split_once("no such table:")?;
    let name = suffix.split_whitespace().next()?;
    let name = name.strip_prefix("main.").unwrap_or(name);
    Some(name.trim_matches(['\'', '"', '`', '[', ']']))
}

/// Only a genuinely pre-upgrade shared schema may use the empty-mailbox
/// fallback. Run this catalog check on a missing-table error, not on healthy
/// reads. Surviving project delivery events or durable cursor state prove this
/// is an upgraded mailbox even when both shared tables are gone. An incomplete schema, failed
/// inspection or broken view stays an error; callers must not mistake it for
/// a successfully observed empty inbox.
pub(crate) fn allow_absent_shared_schema(
    conn: &impl crate::pool::SyncQuery,
    error: &str,
) -> Result<(), DbError> {
    let lowered = error.to_ascii_lowercase();
    if !matches!(
        missing_table_name(&lowered),
        Some("project_mailbox_deliveries" | "project_mailbox_receipts")
    ) {
        return Err(DbError::Sqlite(error.to_string()));
    }
    let objects = conn
        .query_sync(
            "SELECT name FROM sqlite_master WHERE name COLLATE NOCASE \
             IN ('project_mailbox_deliveries', 'project_mailbox_receipts', 'inbox_delivery_events', 'inbox_delivery_cursor_state')",
            &[],
        )
        .map_err(|failure| DbError::Sqlite(failure.to_string()))?;
    let mut has_events = false;
    let mut has_cursor_state = false;
    for row in objects {
        let name = row
            .get_named::<String>("name")
            .map_err(|failure| DbError::Sqlite(failure.to_string()))?;
        if name.eq_ignore_ascii_case("inbox_delivery_events") {
            has_events = true;
            continue;
        }
        if name.eq_ignore_ascii_case("inbox_delivery_cursor_state") {
            has_cursor_state = true;
            continue;
        }
        // Do not echo a missing-table signature that an outer legacy reader
        // could catch again and turn into an empty result.
        return Err(DbError::Sqlite(
            "incomplete project mailbox schema; delivery and receipt tables must be repaired"
                .to_string(),
        ));
    }
    if has_events
        && !conn
            .query_sync(
                "SELECT seq FROM inbox_delivery_events WHERE kind = 'project' LIMIT 1",
                &[],
            )
            .map_err(|failure| DbError::Sqlite(failure.to_string()))?
            .is_empty()
    {
        // Schema authority is global: even a delivery in another project
        // rules out the pre-upgrade exception for these missing tables.
        // The explicit kind also recognizes historical agent_id=0 events.
        return Err(DbError::Sqlite(
            "incomplete project mailbox schema; retained project delivery events require delivery and receipt tables to be repaired"
                .to_string(),
        ));
    }
    if has_cursor_state {
        // Retention may remove every shared event. The durable cursor-state
        // catalog entry still proves that shared authority was installed;
        // even an empty or malformed object cannot justify legacy fallback.
        return Err(DbError::Sqlite(
            "incomplete project mailbox schema; durable inbox delivery cursor state requires delivery and receipt tables to be repaired"
                .to_string(),
        ));
    }
    Ok(())
}

/// A join-free absence proof avoids materializing unrelated message history
/// for the common direct-mail-only project. Receipt authority must still be
/// readable: an incomplete schema is never a successfully empty mailbox.
fn has_project_deliveries(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
) -> Result<bool, DbError> {
    let rows = match conn.query_sync(
        "SELECT message_id FROM project_mailbox_deliveries WHERE project_id = ? LIMIT 1",
        &[Value::BigInt(project_id)],
    ) {
        Ok(rows) => rows,
        Err(error) => {
            allow_absent_shared_schema(conn, &error.to_string())?;
            return Ok(false);
        }
    };
    if !rows.is_empty() {
        return Ok(true);
    }
    if let Err(error) = conn.query_sync(
        "SELECT message_id, agent_id, read_ts, ack_ts FROM project_mailbox_receipts LIMIT 0",
        &[],
    ) {
        allow_absent_shared_schema(conn, &error.to_string())?;
    }
    Ok(false)
}

/// Hard work ceilings for one exact roster count. Exhaustion is an explicit
/// refusal, never an apparently complete set of partial or zero counts.
pub const ROSTER_UNREAD_MAX_ROWS: usize = 100_000;
pub const ROSTER_UNREAD_MAX_QUERIES: usize = 10_000;
const ROSTER_UNREAD_PAGE_SIZE: usize = 128;

fn roster_unread_limit_error() -> DbError {
    DbError::invalid(
        "unread",
        "complete roster unread counts exceed the bounded read budget; retry the roster with unread=false or read an individual agent's inbox",
    )
}

fn roster_unread_sql_error(error: sqlmodel_core::Error) -> DbError {
    DbError::Sqlite(error.to_string())
}

struct RosterUnreadBudget {
    rows: usize,
    queries: usize,
}

impl RosterUnreadBudget {
    fn visit_rows(&mut self, rows: usize) -> Result<(), DbError> {
        self.rows = self
            .rows
            .checked_sub(rows)
            .ok_or_else(roster_unread_limit_error)?;
        Ok(())
    }

    fn query(
        &mut self,
        conn: &impl crate::pool::SyncQuery,
        sql: &str,
        params: &[Value],
        maximum_rows: usize,
    ) -> Result<Vec<sqlmodel_core::Row>, DbError> {
        self.queries = self
            .queries
            .checked_sub(1)
            .ok_or_else(roster_unread_limit_error)?;
        let rows = conn
            .query_sync(sql, params)
            .map_err(roster_unread_sql_error)?;
        if rows.len() > maximum_rows {
            return Err(DbError::Internal(
                "roster unread query exceeded its row bound".into(),
            ));
        }
        self.visit_rows(rows.len())?;
        Ok(rows)
    }
}

#[derive(Clone, Copy)]
struct RosterUnreadViewer {
    id: i64,
    inception_ts: i64,
}

/// Table, key and projection are internal constants. These lookups use one
/// integer primary key, not a join or the engine's composite-IN fallback.
fn roster_unread_lookup(
    table: &str,
    key: &str,
    columns: &str,
    ids: &[i64],
) -> (String, Vec<Value>) {
    debug_assert!(!ids.is_empty() && ids.len() <= ROSTER_UNREAD_PAGE_SIZE);
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    (
        format!("SELECT {columns} FROM {table} WHERE {key} IN ({placeholders})"),
        ids.iter().copied().map(Value::BigInt).collect(),
    )
}

fn roster_unread_viewers(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    budget: &mut RosterUnreadBudget,
) -> Result<Vec<RosterUnreadViewer>, DbError> {
    // A wholly retired/blocked or empty roster must still observe lifecycle
    // authority. The former EXISTS query checked this even with no viewers.
    conn.query_sync("SELECT agent_id FROM agent_deregistrations LIMIT 0", &[])
        .map_err(roster_unread_sql_error)?;
    let maximum = crate::queries::AGENT_ROSTER_MAX_ROWS;
    // Only integers cross the driver boundary: neither large task/profile
    // strings nor a lifecycle join can multiply this bounded observation.
    // Guard the policy before LOWER allocates its result. This helper owns a
    // separate snapshot from roster hydration and is also called independently.
    let rows = budget.query(
        conn,
        "SELECT id, \
         CASE WHEN typeof(inception_ts) = 'integer' THEN inception_ts ELSE NULL END AS inception_ts, \
         CASE WHEN retired_at IS NOT NULL THEN 0 \
              WHEN contact_policy IS NULL THEN 1 \
              WHEN typeof(contact_policy) <> 'text' THEN NULL \
              WHEN length(CAST(contact_policy AS BLOB)) > ?3 THEN NULL \
              WHEN LOWER(contact_policy) = 'block_all' THEN 0 \
              ELSE 1 END AS eligible \
         FROM agents WHERE project_id = ?1 LIMIT ?2",
        &[
            Value::BigInt(project_id),
            Value::BigInt(i64::try_from(maximum + 1).unwrap_or(i64::MAX)),
            Value::BigInt(
                i64::try_from(crate::queries::AGENT_ROSTER_MAX_PROFILE_BYTES)
                    .unwrap_or(i64::MAX),
            ),
        ],
        maximum + 1,
    )?;
    if rows.len() > maximum {
        return Err(roster_unread_limit_error());
    }
    let mut viewers = Vec::new();
    for row in rows {
        if row
            .get_named::<i64>("eligible")
            .map_err(|_| roster_unread_limit_error())?
            != 0
        {
            let id = row.get_named("id").map_err(roster_unread_sql_error)?;
            if id <= 0 {
                return Err(DbError::Internal("invalid roster unread viewer id".into()));
            }
            viewers.push(RosterUnreadViewer {
                id,
                inception_ts: row
                    .get_named("inception_ts")
                    .map_err(roster_unread_sql_error)?,
            });
        }
    }
    let mut deregistered = HashSet::new();
    for chunk in viewers.chunks(ROSTER_UNREAD_PAGE_SIZE) {
        let ids: Vec<_> = chunk.iter().map(|viewer| viewer.id).collect();
        let (sql, params) =
            roster_unread_lookup("agent_deregistrations", "agent_id", "agent_id", &ids);
        for row in budget.query(conn, &sql, &params, ids.len())? {
            deregistered.insert(
                row.get_named::<i64>("agent_id")
                    .map_err(roster_unread_sql_error)?,
            );
        }
    }
    viewers.retain(|viewer| !deregistered.contains(&viewer.id));
    viewers.sort_unstable_by_key(|viewer| (viewer.inception_ts, viewer.id));
    Ok(viewers)
}

/// A single message's actual recipients/receipts, never its virtual viewers.
/// A numeric projection and an index-prefix equality avoid history-sized
/// joins and sorting. A sentinel refuses excessive fanout before a larger
/// result is materialized. Duplicate legacy recipient slots still count one
/// unread message if any slot is unread, matching `COUNT(DISTINCT message_id)`.
fn roster_unread_receipts(
    conn: &impl crate::pool::SyncQuery,
    table: &str,
    message_id: i64,
    budget: &mut RosterUnreadBudget,
) -> Result<HashMap<i64, bool>, DbError> {
    let maximum = budget.rows.min(crate::queries::AGENT_ROSTER_MAX_ROWS);
    let sql = format!(
        "SELECT CASE WHEN typeof(agent_id) = 'integer' THEN agent_id ELSE NULL END AS agent_id, \
         read_ts IS NULL AS unread FROM {table} \
         WHERE message_id = ? LIMIT ?"
    );
    let rows = budget.query(
        conn,
        &sql,
        &[
            Value::BigInt(message_id),
            Value::BigInt(i64::try_from(maximum + 1).unwrap_or(i64::MAX)),
        ],
        maximum + 1,
    )?;
    if rows.len() > maximum {
        return Err(roster_unread_limit_error());
    }
    let mut receipts = HashMap::new();
    for row in rows {
        let agent_id = row
            .get_named::<i64>("agent_id")
            .map_err(roster_unread_sql_error)?;
        if agent_id <= 0 {
            return Err(DbError::Internal("invalid roster unread receipt id".into()));
        }
        let unread = row
            .get_named::<i64>("unread")
            .map_err(roster_unread_sql_error)?
            != 0;
        receipts
            .entry(agent_id)
            .and_modify(|existing| *existing |= unread)
            .or_insert(unread);
    }
    Ok(receipts)
}

fn add_roster_unread_count(
    counts: &mut HashMap<i64, i64>,
    agent_id: i64,
    unread: i64,
) -> Result<(), DbError> {
    if unread == 0 {
        return Ok(());
    }
    if unread < 0 || agent_id <= 0 {
        return Err(DbError::Internal("invalid roster unread count".into()));
    }
    if !counts.contains_key(&agent_id) && counts.len() >= crate::queries::AGENT_ROSTER_MAX_ROWS {
        return Err(roster_unread_limit_error());
    }
    let total = counts.entry(agent_id).or_default();
    *total = total
        .checked_add(unread)
        .ok_or_else(|| DbError::Internal("roster unread count overflow".into()))?;
    Ok(())
}

/// Count only while the caller's request and runtime context remain live.
///
/// Cancellation is checked around each bounded statement. Snapshot cleanup
/// remains executable after cancellation and no partial counts are returned.
pub fn project_inbox_unread_counts(
    cx: &asupersync::Cx,
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    request_live: &dyn Fn() -> bool,
) -> asupersync::Outcome<HashMap<i64, i64>, DbError> {
    let read =
        crate::sync::inbox::CancellableRead::new(conn, cx).with_request_liveness(request_live);
    read.finish(project_inbox_unread_counts_from_conn(&read, project_id))
}

/// Exact unread counts with bounded memory and work, in one read snapshot.
///
/// Header pages contain only numeric metadata. Shared deliveries increment
/// the prefix of viewers registered by the send time; sparse sender, direct
/// recipient and read-receipt exceptions are subtracted once. No statement
/// or Rust loop creates the agent-by-delivery Cartesian product. Direct
/// history remains readable for retired and deregistered identities.
pub fn project_inbox_unread_counts_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
) -> Result<HashMap<i64, i64>, DbError> {
    project_inbox_unread_counts_with_budget(
        conn,
        project_id,
        RosterUnreadBudget {
            rows: ROSTER_UNREAD_MAX_ROWS,
            queries: ROSTER_UNREAD_MAX_QUERIES,
        },
    )
}

#[allow(clippy::too_many_lines)]
fn project_inbox_unread_counts_with_budget(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    mut budget: RosterUnreadBudget,
) -> Result<HashMap<i64, i64>, DbError> {
    crate::sync::inbox::with_snapshot(conn, || {
        // Zero messages is meaningful only if direct receipt authority is
        // readable. The former aggregate checked this even on an empty project.
        conn.query_sync(
            "SELECT message_id, agent_id, read_ts FROM message_recipients LIMIT 0",
            &[],
        )
        .map_err(roster_unread_sql_error)?;
        let shared_schema = has_project_deliveries(conn, project_id)?;
        if shared_schema {
            // Even an entirely retired roster must not mask lost receipts.
            conn.query_sync(
                "SELECT message_id, agent_id, read_ts, ack_ts FROM project_mailbox_receipts LIMIT 0",
                &[],
            )
            .map_err(roster_unread_sql_error)?;
        }
        let viewers = if shared_schema {
            roster_unread_viewers(conn, project_id, &mut budget)?
        } else {
            Vec::new()
        };
        let positions: HashMap<_, _> = viewers
            .iter()
            .enumerate()
            .map(|(index, viewer)| (viewer.id, index))
            .collect();
        let mut prefix_changes = vec![0_i64; viewers.len() + 1];
        let mut excluded = vec![0_i64; viewers.len()];
        let mut counts = HashMap::new();
        let mut ceiling = None;
        let mut skip_at_ceiling = 0_i64;
        let mut previous_key = None;
        loop {
            // Match the runtime engine's streaming project/timestamp seek.
            // Explicit range and ID tie-break avoid ORDER BY materialization.
            // Typed projections prevent corrupt legacy TEXT/BLOB metadata
            // from crossing the driver as unbounded strings. ORDER BY names
            // the underlying index columns, not these nullable projections.
            let mut sql = "SELECT id, \
                           CASE WHEN typeof(project_id) = 'integer' THEN project_id ELSE NULL END AS project_id, \
                           CASE WHEN typeof(sender_id) = 'integer' THEN sender_id ELSE NULL END AS sender_id, \
                           CASE WHEN typeof(created_ts) = 'integer' THEN created_ts ELSE NULL END AS created_ts \
                           FROM messages WHERE project_id = ? AND created_ts >= ?"
                .to_string();
            let mut params = vec![Value::BigInt(project_id), Value::BigInt(i64::MIN)];
            if let Some(timestamp) = ceiling {
                sql.push_str(" AND created_ts <= ?");
                params.push(Value::BigInt(timestamp));
            }
            sql.push_str(" ORDER BY messages.created_ts DESC, messages.id DESC LIMIT 128 OFFSET ?");
            params.push(Value::BigInt(skip_at_ceiling));
            // Skipped timestamp ties are visited work too. Charge them before
            // the statement so equal-timestamp runs cannot hide quadratic scans.
            budget.visit_rows(usize::try_from(skip_at_ceiling).map_err(|_| {
                DbError::Internal("invalid roster unread timestamp offset".into())
            })?)?;
            let rows = budget.query(conn, &sql, &params, ROSTER_UNREAD_PAGE_SIZE)?;
            if rows.is_empty() {
                break;
            }
            let finished = rows.len() < ROSTER_UNREAD_PAGE_SIZE;
            let mut headers = Vec::with_capacity(rows.len());
            for row in rows {
                let id = row
                    .get_named::<i64>("id")
                    .map_err(roster_unread_sql_error)?;
                let created = row
                    .get_named::<i64>("created_ts")
                    .map_err(roster_unread_sql_error)?;
                let key = (created, id);
                if id <= 0
                    || previous_key.is_some_and(|previous| key >= previous)
                    || row
                        .get_named::<i64>("project_id")
                        .map_err(roster_unread_sql_error)?
                        != project_id
                {
                    return Err(DbError::Internal(
                        "invalid roster unread header page".into(),
                    ));
                }
                skip_at_ceiling = if ceiling == Some(created) {
                    skip_at_ceiling.checked_add(1).ok_or_else(|| {
                        DbError::Internal("roster unread timestamp offset overflow".into())
                    })?
                } else {
                    1
                };
                ceiling = Some(created);
                previous_key = Some(key);
                headers.push((
                    id,
                    row.get_named::<i64>("sender_id")
                        .map_err(roster_unread_sql_error)?,
                    created,
                ));
            }
            let mut shared_ids = HashSet::new();
            if !viewers.is_empty() {
                let ids: Vec<_> = headers.iter().map(|header| header.0).collect();
                let (sql, params) = roster_unread_lookup(
                    "project_mailbox_deliveries",
                    "message_id",
                    "message_id, CASE WHEN typeof(project_id) = 'integer' THEN project_id ELSE NULL END AS project_id",
                    &ids,
                );
                for row in budget.query(conn, &sql, &params, ids.len())? {
                    if row
                        .get_named::<i64>("project_id")
                        .map_err(roster_unread_sql_error)?
                        == project_id
                    {
                        shared_ids.insert(
                            row.get_named::<i64>("message_id")
                                .map_err(roster_unread_sql_error)?,
                        );
                    }
                }
            }
            for (message_id, sender_id, created) in headers {
                let direct =
                    roster_unread_receipts(conn, "message_recipients", message_id, &mut budget)?;
                for (&agent_id, &unread) in &direct {
                    if unread {
                        add_roster_unread_count(&mut counts, agent_id, 1)?;
                    }
                }
                if !shared_ids.contains(&message_id) {
                    continue;
                }
                let end = viewers.partition_point(|viewer| viewer.inception_ts <= created);
                if end == 0 {
                    continue;
                }
                // The row budget bounds every increment well below i64::MAX.
                prefix_changes[0] += 1;
                prefix_changes[end] -= 1;
                if let Some(&index) = positions.get(&sender_id).filter(|&&index| index < end) {
                    excluded[index] += 1;
                }
                for agent_id in direct.keys().filter(|&&id| id != sender_id) {
                    if let Some(&index) = positions.get(agent_id).filter(|&&index| index < end) {
                        excluded[index] += 1;
                    }
                }
                let shared = roster_unread_receipts(
                    conn,
                    "project_mailbox_receipts",
                    message_id,
                    &mut budget,
                )?;
                for (agent_id, unread) in shared {
                    if !unread
                        && agent_id != sender_id
                        && !direct.contains_key(&agent_id)
                        && let Some(&index) = positions.get(&agent_id).filter(|&&index| index < end)
                    {
                        excluded[index] += 1;
                    }
                }
            }
            if finished {
                break;
            }
        }
        let mut shared_count = 0_i64;
        for (index, viewer) in viewers.iter().enumerate() {
            shared_count += prefix_changes[index];
            add_roster_unread_count(&mut counts, viewer.id, shared_count - excluded[index])?;
        }
        Ok(counts)
    })
}

/// Canonical shared-mailbox addresses and their durable to/cc delivery slots
/// for an outbox page. No agent roster or BCC addresses are returned.
pub fn project_mailbox_recipients_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    message_ids: &[i64],
) -> Result<HashMap<i64, (String, String)>, DbError> {
    if message_ids.len() > MAX_IN_CLAUSE_ITEMS {
        return Err(DbError::invalid(
            "message_ids",
            "outbox page exceeds 500 messages",
        ));
    }
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    crate::sync::inbox::with_snapshot(conn, || {
        let mut recipients = HashMap::new();
        let placeholders = vec!["?"; message_ids.len()].join(", ");
        // Lookups by key: for a join the engine reads every message (br-nk0bk).
        let sql = format!(
            "SELECT d.message_id, d.project_id, d.kind, \
                    (SELECT m.project_id FROM messages m WHERE m.id = d.message_id) \
                        AS message_project_id, \
                    (SELECT p.slug FROM projects p WHERE p.id = d.project_id) AS slug \
             FROM project_mailbox_deliveries d \
             WHERE d.message_id IN ({placeholders})"
        );
        let params: Vec<Value> = message_ids.iter().copied().map(Value::BigInt).collect();
        let rows = match conn.query_sync(&sql, &params) {
            Ok(rows) => rows,
            Err(error) => {
                allow_absent_shared_schema(conn, &error.to_string())?;
                return Ok(recipients);
            }
        };
        conn.query_sync(
            "SELECT message_id, agent_id, read_ts, ack_ts FROM project_mailbox_receipts LIMIT 0",
            &[],
        )
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
        for row in rows {
            let id = row
                .get_named::<i64>("message_id")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let delivery_project = row
                .get_named::<i64>("project_id")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let message_project = row
                .get_named::<i64>("message_project_id")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let kind = row
                .get_named::<String>("kind")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let slug = row
                .get_named::<String>("slug")
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            if delivery_project != project_id || message_project != project_id {
                return Err(DbError::Internal(
                    "project mailbox delivery identity mismatch".to_string(),
                ));
            }
            if !matches!(kind.as_str(), "to" | "cc") || slug.trim().is_empty() {
                return Err(DbError::Internal(
                    "invalid project mailbox recipient".to_string(),
                ));
            }
            let address = project_mailbox_address(&slug);
            if recipients.insert(id, (address, kind)).is_some() {
                return Err(DbError::Internal(
                    "duplicate project mailbox delivery".to_string(),
                ));
            }
        }
        Ok(recipients)
    })
}

/// An agent's shared-mail obligations, excluding messages delivered directly.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProjectMailboxInboxCounts {
    pub unread: usize,
    pub urgent: usize,
    pub ack_required: usize,
    pub ack_overdue: usize,
}

/// Count visible shared mail without loading message bodies.
///
/// All bounded pages share a read snapshot. Read and acknowledgement state
/// are independent, and direct mail has precedence over shared delivery of
/// the same message.
pub fn project_mailbox_inbox_counts_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    overdue_before: i64,
) -> Result<ProjectMailboxInboxCounts, DbError> {
    crate::sync::inbox::with_snapshot(conn, || {
        let mut counts = ProjectMailboxInboxCounts::default();
        if !has_project_deliveries(conn, project_id)? {
            return Ok(counts);
        }
        let mut floor = None;
        let mut skip_at_floor = 0;
        loop {
            let ids =
                project_mailbox_delivery_ids(conn, project_id, &mut floor, &mut skip_at_floor)?;
            // The viewer's project is the page's project: its deliveries are
            // the only ones the rule lets this agent see.
            for delivery in crate::sync::inbox::visible_deliveries(conn, agent_id, &ids)? {
                let unread = delivery.read_ts.is_none();
                let urgent = matches!(delivery.importance.as_str(), "urgent" | "high");
                let unacknowledged = delivery.ack_required && delivery.ack_ts.is_none();
                counts.unread += usize::from(unread);
                counts.urgent += usize::from(unread && urgent);
                counts.ack_required += usize::from(unacknowledged);
                counts.ack_overdue +=
                    usize::from(unacknowledged && delivery.created_ts < overdue_before);
            }
            if ids.len() < 128 {
                return Ok(counts);
            }
        }
    })
}

pub(crate) const DELIVERY_PAGE_SQL: &str = "SELECT message_id, delivered_ts FROM project_mailbox_deliveries \
               WHERE project_id = ? AND delivered_ts >= ? \
               ORDER BY delivered_ts ASC, message_id ASC LIMIT 128 OFFSET ?";

/// Page in the existing project/timestamp index's order. Supply a typed
/// lower timestamp bound even on the first page so the pinned engine can seek
/// directly into this project's composite index instead of starting a history
/// walk. The integer primary key is the deterministic tie break, matching the
/// index's implicit rowid order. The offset counts only rows already consumed
/// at the boundary timestamp.
pub(crate) fn project_mailbox_delivery_ids(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    floor: &mut Option<i64>,
    skip_at_floor: &mut i64,
) -> Result<Vec<i64>, DbError> {
    let params = vec![
        Value::BigInt(project_id),
        Value::BigInt(floor.unwrap_or(i64::MIN)),
        Value::BigInt(*skip_at_floor),
    ];
    let rows = conn
        .query_sync(DELIVERY_PAGE_SQL, &params)
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    if rows.len() > 128 {
        return Err(DbError::Internal(
            "project inbox count page exceeded its bound".to_string(),
        ));
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut last_ts = *floor;
    let mut trailing_count = *skip_at_floor;
    for row in rows {
        let id = row
            .get_named::<i64>("message_id")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let timestamp = row
            .get_named::<i64>("delivered_ts")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        if last_ts.is_some_and(|previous| timestamp < previous) {
            return Err(DbError::Internal(
                "project inbox count timestamp moved backwards".to_string(),
            ));
        }
        trailing_count = if last_ts == Some(timestamp) {
            trailing_count.checked_add(1).ok_or_else(|| {
                DbError::Internal("project inbox count timestamp offset overflow".to_string())
            })?
        } else {
            1
        };
        last_ts = Some(timestamp);
        ids.push(id);
    }
    *floor = last_ts;
    *skip_at_floor = trailing_count;
    Ok(ids)
}

/// Read and acknowledgement state of one visible ACK-required message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxAckStatusRow {
    pub id: i64,
    pub subject: String,
    pub sender_id: i64,
    pub sender_name: String,
    pub created_ts: i64,
    pub read_ts: Option<i64>,
    pub ack_ts: Option<i64>,
}

type AckStatusWindow = std::collections::BTreeMap<(i64, i64), InboxAckStatusRow>;

/// Recent ACK-required mail, including both pending and acknowledged messages.
///
/// Direct and eligible shared delivery use one snapshot, order and limit.
/// Receipt and delivery candidates are paged; only a bounded metadata lookup
/// is performed for each page. No message bodies or per-agent shared receipts
/// are created. Direct receipts take precedence over shared delivery.
pub fn inbox_ack_status_rows_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    limit: usize,
) -> Result<Vec<InboxAckStatusRow>, DbError> {
    i64::try_from(limit).map_err(|_| DbError::invalid("limit", "limit exceeds i64::MAX"))?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    crate::sync::inbox::with_snapshot(conn, || {
        let shared = has_project_deliveries(conn, project_id)?;
        let mut newest = AckStatusWindow::new();
        let mut after = None;
        loop {
            let page = crate::sync::inbox::receipt_page(conn, agent_id, after)?;
            let finished = page.len() < crate::sync::inbox::PAGE_SIZE;
            let mut receipts = Vec::with_capacity(page.len());
            for (id, row) in page {
                if after.is_some_and(|previous| id <= previous) {
                    return Err(DbError::Internal(
                        "acknowledgement status receipt cursor did not advance".into(),
                    ));
                }
                after = Some(id);
                receipts.push((
                    id,
                    receipt_timestamp(&row, "read_ts")?,
                    receipt_timestamp(&row, "ack_ts")?,
                ));
            }
            extend_ack_status_window(conn, project_id, receipts, limit, &mut newest)?;
            if finished {
                break;
            }
        }
        if shared {
            let mut floor = None;
            let mut skip_at_floor = 0;
            loop {
                let ids =
                    project_mailbox_delivery_ids(conn, project_id, &mut floor, &mut skip_at_floor)?;
                let receipts = visible_receipts(conn, agent_id, &ids)?;
                extend_ack_status_window(conn, project_id, receipts, limit, &mut newest)?;
                if ids.len() < 128 {
                    break;
                }
            }
        }
        let mut rows: Vec<_> = newest.into_values().rev().collect();
        for chunk in rows.chunks_mut(crate::sync::inbox::PAGE_SIZE) {
            let mut ids: Vec<_> = chunk.iter().map(|row| row.sender_id).collect();
            ids.sort_unstable();
            ids.dedup();
            let (sql, params) = crate::sync::inbox::lookup_query("agents", "id, name", &ids);
            let sender_rows = conn
                .query_sync(&sql, &params)
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let mut senders = HashMap::new();
            for sender in sender_rows {
                let id = sender
                    .get_named::<i64>("id")
                    .map_err(|error| DbError::Sqlite(error.to_string()))?;
                let name = sender
                    .get_named::<Option<String>>("name")
                    .map_err(|error| DbError::Sqlite(error.to_string()))?;
                if !ids.contains(&id) || senders.insert(id, name).is_some() {
                    return Err(DbError::Internal(
                        "unrequested or duplicate acknowledgement sender".into(),
                    ));
                }
            }
            for row in chunk {
                row.sender_name = senders
                    .get(&row.sender_id)
                    .and_then(Clone::clone)
                    .unwrap_or_else(|| crate::queries::UNKNOWN_SENDER_DISPLAY.to_string());
            }
        }
        Ok(rows)
    })
}

fn extend_ack_status_window(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    receipts: Vec<VisibleReceipt>,
    limit: usize,
    newest: &mut AckStatusWindow,
) -> Result<(), DbError> {
    if receipts.is_empty() {
        return Ok(());
    }
    let mut state = HashMap::new();
    for (id, read_ts, ack_ts) in receipts {
        if state.insert(id, (read_ts, ack_ts)).is_some() {
            return Err(DbError::Internal(
                "duplicate acknowledgement status receipt".into(),
            ));
        }
    }
    let ids: Vec<_> = state.keys().copied().collect();
    let (sql, params) = crate::sync::inbox::lookup_query(
        "messages",
        "id, project_id, sender_id, subject, created_ts, ack_required",
        &ids,
    );
    let rows = conn
        .query_sync(&sql, &params)
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    for row in rows {
        let id = row
            .get_named::<i64>("id")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let (read_ts, ack_ts) = state.remove(&id).ok_or_else(|| {
            DbError::Internal("unrequested or duplicate acknowledgement header".into())
        })?;
        if row
            .get_named::<i64>("project_id")
            .map_err(|error| DbError::Sqlite(error.to_string()))?
            != project_id
            || row
                .get_named::<i64>("ack_required")
                .map_err(|error| DbError::Sqlite(error.to_string()))?
                != 1
        {
            continue;
        }
        let created_ts = row
            .get_named::<i64>("created_ts")
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let key = (created_ts, id);
        if newest.len() == limit && newest.first_key_value().is_some_and(|(old, _)| key <= *old) {
            continue;
        }
        newest.insert(
            key,
            InboxAckStatusRow {
                id,
                subject: row
                    .get_named("subject")
                    .map_err(|error| DbError::Sqlite(error.to_string()))?,
                sender_id: row
                    .get_named("sender_id")
                    .map_err(|error| DbError::Sqlite(error.to_string()))?,
                sender_name: String::new(),
                created_ts,
                read_ts,
                ack_ts,
            },
        );
        if newest.len() > limit {
            newest.pop_first();
        }
    }
    Ok(())
}

/// Shared-mailbox inbox rows for one agent, newest first, with the same
/// filter set as the direct inbox. Each row carries
/// [`PROJECT_MAILBOX_KIND`] and the agent's own lazily-recorded read/ack state.
pub fn fetch_project_mailbox_rows_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_project_mailbox_rows_with_policy(
        conn, project_id, agent_id, since_ts, limit, options, false,
    )
}

pub(crate) fn fetch_project_mailbox_rows_with_policy(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    candidates_only: bool,
) -> Result<Vec<InboxRow>, DbError> {
    crate::sync::inbox::with_snapshot(conn, || {
        i64::try_from(limit).map_err(|_| DbError::invalid("limit", "limit exceeds i64::MAX"))?;
        if !has_project_deliveries(conn, project_id)? {
            return Ok(Vec::new());
        }
        if let Err(error) = conn.query_sync(
            "SELECT message_id, agent_id, read_ts, ack_ts FROM project_mailbox_receipts LIMIT 0",
            &[],
        ) {
            allow_absent_shared_schema(conn, &error.to_string())?;
        }
        if candidates_only {
            crate::sync::inbox::fetch_shared_with_policy(
                conn, project_id, agent_id, since_ts, limit, options, true,
            )
        } else {
            crate::sync::inbox::fetch_shared(conn, project_id, agent_id, since_ts, limit, options)
        }
    })
}

#[cfg(test)]
fn reference_project_mailbox_rows_from_conn(
    conn: &impl crate::pool::SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    if !has_project_deliveries(conn, project_id)? {
        // Retain the public limit contract even when no delivery is present.
        i64::try_from(limit).map_err(|_| DbError::invalid("limit", "limit exceeds i64::MAX"))?;
        return Ok(Vec::new());
    }
    let body_select = match options.body_policy {
        InboxBodyPolicy::Full => "m.body_md",
        InboxBodyPolicy::MetadataOnly => "'' AS body_md",
    };
    let mut sql = format!(
        "SELECT m.id, m.project_id, m.sender_id, m.thread_id, m.topic, m.subject, {body_select}, \
                m.importance, m.ack_required, m.created_ts, m.recipients_json, m.attachments, \
                COALESCE(s.name, '{UNKNOWN_SENDER_DISPLAY}') AS sender_name, \
                pr.read_ts AS read_ts, pr.ack_ts AS ack_ts \
         FROM project_mailbox_deliveries d \
         JOIN messages m ON m.id = d.message_id \
         JOIN agents viewer ON viewer.id = ? \
         LEFT JOIN agents s ON s.id = m.sender_id \
         LEFT JOIN project_mailbox_receipts pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         WHERE d.project_id = ? AND {VISIBLE_TO_VIEWER_SQL}"
    );
    let mut params = vec![Value::BigInt(agent_id), Value::BigInt(project_id)];
    if options.urgent_only {
        sql.push_str(" AND m.importance IN ('high', 'urgent')");
    }
    if options.unread_only {
        sql.push_str(" AND pr.read_ts IS NULL");
    }
    if options.ack_required_only {
        sql.push_str(" AND m.ack_required = 1 AND pr.ack_ts IS NULL");
    }
    if let Some(threshold) = options.ack_overdue_before {
        sql.push_str(" AND m.ack_required = 1 AND pr.ack_ts IS NULL AND m.created_ts < ?");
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
    sql.push_str(" ORDER BY m.created_ts DESC, m.id DESC LIMIT ?");
    params.push(Value::BigInt(limit_i64));

    let rows = match conn.query_sync(&sql, &params) {
        Ok(rows) => rows,
        Err(error) => {
            allow_absent_shared_schema(conn, &error.to_string())?;
            return Ok(Vec::new());
        }
    };

    let column = |row: &sqlmodel_core::Row, index: usize| -> Result<Value, DbError> {
        row.get(index).cloned().ok_or_else(|| {
            DbError::Sqlite(format!("project mailbox row is missing column {index}"))
        })
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let text = |index: usize| -> Result<String, DbError> {
            match column(&row, index)? {
                Value::Text(text) => Ok(text),
                Value::Null => Ok(String::new()),
                other => Err(DbError::Sqlite(format!(
                    "project mailbox column {index} is not text: {other:?}"
                ))),
            }
        };
        let optional_text = |index: usize| -> Result<Option<String>, DbError> {
            match column(&row, index)? {
                Value::Null => Ok(None),
                Value::Text(text) => Ok(Some(text)),
                other => Err(DbError::Sqlite(format!(
                    "project mailbox column {index} is not text: {other:?}"
                ))),
            }
        };
        let integer = |index: usize| -> Result<Option<i64>, DbError> {
            match column(&row, index)? {
                Value::Null => Ok(None),
                Value::BigInt(value) => Ok(Some(value)),
                Value::Int(value) => Ok(Some(i64::from(value))),
                other => Err(DbError::Sqlite(format!(
                    "project mailbox column {index} is not an integer: {other:?}"
                ))),
            }
        };
        let required = |index: usize| -> Result<i64, DbError> {
            integer(index)?
                .ok_or_else(|| DbError::Sqlite(format!("project mailbox column {index} is NULL")))
        };
        out.push(InboxRow {
            message: MessageRow {
                id: Some(required(0)?),
                project_id: required(1)?,
                sender_id: required(2)?,
                thread_id: optional_text(3)?,
                topic: optional_text(4)?,
                subject: text(5)?,
                body_md: text(6)?,
                importance: text(7)?,
                ack_required: required(8)?,
                created_ts: required(9)?,
                recipients_json: text(10)?,
                attachments: text(11)?,
            },
            kind: PROJECT_MAILBOX_KIND.to_string(),
            sender_name: text(12)?,
            read_ts: integer(13)?,
            ack_ts: integer(14)?,
        });
    }
    Ok(out)
}

/// Shared-mailbox rows for the product-bus inbox.
///
/// Covers every project linked to a product, for the agents named
/// `agent_name` there. Columns match the product inbox's indexed decoding:
/// message columns, then kind, sender name, read and ack timestamps. Binds:
/// unknown-sender display, agent name, product id; the caller appends
/// filters, ordering and the limit.
#[must_use]
pub fn product_inbox_select_sql(body_select: &str) -> String {
    format!(
        "SELECT m.id, m.project_id, m.sender_id, m.thread_id, m.topic, m.subject, {body_select}, \
                m.importance, m.ack_required, m.created_ts, m.recipients_json, m.attachments, \
                '{PROJECT_MAILBOX_KIND}' AS kind, COALESCE(s.name, ?) AS sender_name, \
                pr.read_ts, pr.ack_ts \
         FROM product_project_links ppl \
         JOIN agents viewer ON viewer.project_id = ppl.project_id AND viewer.name = ? COLLATE NOCASE \
         JOIN project_mailbox_deliveries d ON d.project_id = ppl.project_id \
         JOIN messages m ON m.id = d.message_id \
         LEFT JOIN agents s ON s.id = m.sender_id \
         LEFT JOIN project_mailbox_receipts pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         WHERE ppl.product_id = ? AND {VISIBLE_TO_VIEWER_SQL}"
    )
}

/// Project cursor events visible to a viewer, oldest first.
///
/// These are the `inbox_delivery_events` rows with no recipient agent,
/// in the column shape of the recipient
/// event page. Binds: unknown-sender display, viewer agent id, project id,
/// cursor (`seq >`), limit.
#[must_use]
pub fn visible_events_sql() -> String {
    format!(
        "SELECT e.seq, e.message_id, e.kind, e.delivered_ts, m.subject, \
                COALESCE(sender.name, ?) AS sender_name, m.importance, m.ack_required \
         FROM inbox_delivery_events AS e \
         JOIN project_mailbox_deliveries AS d ON d.message_id = e.message_id \
         JOIN messages AS m ON m.id = e.message_id \
         JOIN agents AS viewer ON viewer.id = ? \
         LEFT JOIN agents AS sender ON sender.id = m.sender_id \
         WHERE e.project_id = ? AND e.agent_id IS NULL AND e.kind = 'project' \
           AND e.seq > ? AND {VISIBLE_TO_VIEWER_SQL} \
         ORDER BY e.seq ASC LIMIT ?"
    )
}

/// Pending shared-mailbox obligations, grouped by delivery for a bounded
/// overview page. Counts represent eligible agents, not stored message copies.
///
/// Uses the inbox visibility predicate so direct recipients take precedence,
/// late joiners and retired agents are excluded, and each agent's own receipt
/// settles only that agent's obligation. The caller pages delivery ids within
/// one read snapshot before this lookup, bounding the joined input even when
/// most historical messages are already settled.
pub fn overview_counts_query(
    message_ids: &[i64],
    overdue_before: i64,
) -> Result<(String, Vec<Value>), DbError> {
    if message_ids.is_empty() || message_ids.len() > MAX_IN_CLAUSE_ITEMS {
        return Err(DbError::invalid(
            "message_ids",
            "overview requires between 1 and 500 delivery ids",
        ));
    }
    let placeholders = std::iter::repeat_n("?", message_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT d.message_id AS id, d.project_id AS project_id, \
                SUM(CASE WHEN pr.read_ts IS NULL THEN 1 ELSE 0 END) AS unread, \
                SUM(CASE WHEN pr.read_ts IS NULL AND m.importance IN ('urgent', 'high') \
                         THEN 1 ELSE 0 END) AS urgent, \
                SUM(CASE WHEN pr.ack_ts IS NULL AND m.ack_required = 1 AND m.created_ts < ? \
                         THEN 1 ELSE 0 END) AS ack_overdue \
         FROM project_mailbox_deliveries d \
         JOIN messages m ON m.id = d.message_id \
         JOIN agents viewer ON viewer.project_id = d.project_id \
         LEFT JOIN project_mailbox_receipts pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         WHERE d.message_id IN ({placeholders}) AND {VISIBLE_TO_VIEWER_SQL} \
           AND (pr.read_ts IS NULL OR \
                (pr.ack_ts IS NULL AND m.ack_required = 1 AND m.created_ts < ?)) \
         GROUP BY d.message_id, d.project_id ORDER BY d.message_id ASC"
    );
    let mut params = Vec::with_capacity(message_ids.len() + 2);
    params.push(Value::BigInt(overdue_before));
    params.extend(message_ids.iter().copied().map(Value::BigInt));
    params.push(Value::BigInt(overdue_before));
    Ok((sql, params))
}

/// Merge direct and shared-mailbox inbox rows into one newest-first window of
/// at most `limit` rows.
#[must_use]
pub fn merge_inbox_rows(
    mut direct: Vec<InboxRow>,
    shared: Vec<InboxRow>,
    limit: usize,
) -> Vec<InboxRow> {
    if shared.is_empty() {
        return direct;
    }
    direct.extend(shared);
    direct.sort_by(|left, right| {
        right
            .message
            .created_ts
            .cmp(&left.message.created_ts)
            .then_with(|| right.message.id.cmp(&left.message.id))
    });
    direct.truncate(limit);
    direct
}

/// A visible project delivery: `(message_id, read_ts, ack_ts)` of the viewer.
pub(crate) type VisibleReceipt = (i64, Option<i64>, Option<i64>);

/// Receipt state is authority, not best-effort display data. A malformed
/// timestamp must never become an apparently unread/unacknowledged delivery.
pub(crate) fn receipt_timestamp(
    row: &sqlmodel_core::Row,
    column: &str,
) -> Result<Option<i64>, DbError> {
    match row.get_by_name(column) {
        Some(Value::Null) => Ok(None),
        Some(Value::BigInt(value)) => Ok(Some(*value)),
        Some(Value::Int(value)) => Ok(Some(i64::from(*value))),
        _ => Err(DbError::Sqlite(format!(
            "receipt column {column} is missing or not an integer"
        ))),
    }
}

/// Message ids among `message_ids` that are project deliveries visible to
/// `agent_id`, together with the agent's stored receipt.
pub(crate) fn visible_receipts(
    conn: &impl crate::pool::SyncQuery,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<Vec<VisibleReceipt>, DbError> {
    match crate::sync::inbox::visible_deliveries(conn, agent_id, message_ids) {
        Ok(deliveries) => Ok(deliveries
            .into_iter()
            .map(|delivery| (delivery.id, delivery.read_ts, delivery.ack_ts))
            .collect()),
        Err(DbError::Sqlite(error)) => {
            allow_absent_shared_schema(conn, &error)?;
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

/// Which receipt field a write records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptUpdate {
    /// Set `read_ts` if unset.
    Read,
    /// Set `read_ts` and `ack_ts` if unset (an acknowledgement implies read).
    Acknowledge,
}

/// SQL statements that record a receipt for one `(message_id, agent_id)`.
///
/// They create the lazy row, then fill the requested timestamps without
/// overwriting existing ones. Exposed so the async pooled write paths run
/// exactly the same statements inside their own transactions.
#[must_use]
pub fn receipt_write_statements(
    update: ReceiptUpdate,
    message_id: i64,
    agent_id: i64,
    now: i64,
) -> [(&'static str, Vec<Value>); 2] {
    let insert = (
        "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts) \
         VALUES (?, ?, NULL, NULL) ON CONFLICT DO NOTHING",
        vec![Value::BigInt(message_id), Value::BigInt(agent_id)],
    );
    let update = match update {
        ReceiptUpdate::Read => (
            "UPDATE project_mailbox_receipts SET read_ts = COALESCE(read_ts, ?) \
             WHERE message_id = ? AND agent_id = ?",
            vec![
                Value::BigInt(now),
                Value::BigInt(message_id),
                Value::BigInt(agent_id),
            ],
        ),
        ReceiptUpdate::Acknowledge => (
            "UPDATE project_mailbox_receipts \
             SET read_ts = COALESCE(read_ts, ?), ack_ts = COALESCE(ack_ts, ?) \
             WHERE message_id = ? AND agent_id = ?",
            vec![
                Value::BigInt(now),
                Value::BigInt(now),
                Value::BigInt(message_id),
                Value::BigInt(agent_id),
            ],
        ),
    };
    [insert, update]
}

/// One statement that creates read receipts of `agent_id` for `message_ids`.
///
/// It reports how many it created: a message that has a receipt already keeps
/// it unchanged and still needs [`receipt_write_statements`]. The placeholders
/// are numbered because the engine refuses anonymous ones in a multi-row insert
/// into a table with triggers.
pub(crate) fn read_receipts_insert(
    message_ids: &[i64],
    agent_id: i64,
    now: i64,
) -> (String, Vec<Value>) {
    let rows: Vec<_> = (3..message_ids.len() + 3)
        .map(|message| format!("(?{message}, ?1, ?2)"))
        .collect();
    let mut params = vec![Value::BigInt(agent_id), Value::BigInt(now)];
    params.extend(message_ids.iter().copied().map(Value::BigInt));
    let sql = format!(
        "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts) \
         VALUES {} ON CONFLICT DO NOTHING",
        rows.join(", ")
    );
    (sql, params)
}

/// The visibility check and stored receipt of one project delivery.
///
/// Decides whether `message_id` is a project delivery visible to `agent_id`
/// and reads the agent's receipt, for use inside a write transaction.
/// Returns `(sql, params)`; the result row (if any) has `read_ts` and
/// `ack_ts` columns.
#[must_use]
pub fn visible_receipt_query(agent_id: i64, message_id: i64) -> (String, Vec<Value>) {
    (
        visible_receipt_sql(),
        vec![Value::BigInt(agent_id), Value::BigInt(message_id)],
    )
}

// #436: FrankenSQLite answered these one-delivery queries by scanning far
// more than the one delivery. Each table is narrowed to its relevant rows in
// a derived table before the join. Receipt and recipient keys compared with
// a parameter are cast, keeping the integer comparison the column-to-column
// joins applied. (Binding each key in its join condition instead was correct
// but far slower: a receipt lookup took 6.4 s at 127 viewers.)

/// One viewer's receipt for one visible delivery; params `[viewer, message]`.
fn visible_receipt_sql() -> String {
    format!(
        "SELECT pr.read_ts AS read_ts, pr.ack_ts AS ack_ts \
         FROM (SELECT message_id, project_id FROM project_mailbox_deliveries \
               WHERE message_id = ?2) d \
         JOIN (SELECT id, project_id, sender_id, created_ts FROM messages \
               WHERE id = ?2) m ON m.id = d.message_id \
         JOIN (SELECT id, project_id, inception_ts, retired_at, contact_policy \
               FROM agents WHERE id = ?1) viewer ON viewer.project_id = d.project_id \
         LEFT JOIN (SELECT message_id, agent_id, read_ts, ack_ts \
                    FROM project_mailbox_receipts \
                    WHERE message_id = CAST(?2 AS INTEGER) \
                      AND agent_id = CAST(?1 AS INTEGER)) pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         WHERE {VISIBLE_TO_VIEWER_SQL}"
    )
}

/// Every viewer of one delivery with its receipt, by name; params
/// `[message]`. The message's direct recipients are excluded by one join
/// rather than a lookup per viewer.
fn delivery_receipt_report_sql() -> String {
    format!(
        "SELECT viewer.id AS agent_id, viewer.name AS agent_name, \
                pr.read_ts AS read_ts, pr.ack_ts AS ack_ts \
         FROM (SELECT message_id, project_id FROM project_mailbox_deliveries \
               WHERE message_id = ?1) d \
         JOIN (SELECT id, project_id, sender_id, created_ts FROM messages \
               WHERE id = ?1) m ON m.id = d.message_id \
         JOIN agents viewer ON viewer.project_id = d.project_id \
         LEFT JOIN (SELECT message_id, agent_id, read_ts, ack_ts \
                    FROM project_mailbox_receipts \
                    WHERE message_id = CAST(?1 AS INTEGER)) pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         LEFT JOIN (SELECT DISTINCT agent_id FROM message_recipients \
                    WHERE message_id = CAST(?1 AS INTEGER)) direct \
                ON direct.agent_id = viewer.id \
         WHERE {VIEWER_MEMBERSHIP_SQL} AND direct.agent_id IS NULL \
         ORDER BY viewer.name COLLATE NOCASE, viewer.id"
    )
}

/// The visibility rule as one statement, the reference for
/// `sync::inbox::oldest_unread_shared`.
#[cfg(test)]
fn reference_unread_visible_query(
    agent_id: i64,
    project_id: i64,
    older_than: Option<i64>,
    limit: i64,
) -> (String, Vec<Value>) {
    let mut sql = format!(
        "SELECT d.message_id AS message_id, pr.ack_ts AS ack_ts \
         FROM project_mailbox_deliveries d \
         JOIN messages m ON m.id = d.message_id \
         JOIN agents viewer ON viewer.id = ? \
         LEFT JOIN project_mailbox_receipts pr \
                ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
         WHERE d.project_id = ? AND pr.read_ts IS NULL AND {VISIBLE_TO_VIEWER_SQL}"
    );
    let mut params = vec![Value::BigInt(agent_id), Value::BigInt(project_id)];
    if let Some(cutoff) = older_than {
        sql.push_str(" AND m.created_ts <= ?");
        params.push(Value::BigInt(cutoff));
    }
    sql.push_str(" ORDER BY d.message_id LIMIT ?");
    params.push(Value::BigInt(limit));
    (sql, params)
}

/// Result of a batch read receipt over project mailbox deliveries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMailboxReadBatch {
    pub read_ts: i64,
    pub message_ids: Vec<i64>,
}

/// Recheck every observed receipt after the writes, within the same transaction.
/// Do not trust affected-row counts: an ignored insert/update is not a receipt.
/// Checking the complete observation also catches a trigger changing a receipt
/// that was already read, or changing an ACK while recording another read.
pub(crate) fn verify_read_receipts(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
    expected: &mut [VisibleReceipt],
) -> Result<(), DbError> {
    let mut actual = visible_receipts(conn, agent_id, message_ids)?;
    actual.sort_unstable_by_key(|receipt| receipt.0);
    expected.sort_unstable_by_key(|receipt| receipt.0);
    if actual.as_slice() != &*expected {
        return Err(DbError::Sqlite(
            "project mailbox read receipts did not match the requested state".to_string(),
        ));
    }
    Ok(())
}

/// Record read receipts for the visible, still-unread project deliveries
/// among `message_ids`.
///
/// Ids that are not project deliveries visible to the
/// agent are ignored. Runs in one write transaction on `conn`, verifies the
/// resulting receipts before commit, and rolls back failures. A caller-owned
/// transaction is never committed or rolled back by this function.
pub fn mark_project_mailbox_read_batch_sync_conn(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<Option<ProjectMailboxReadBatch>, DbError> {
    mark_project_mailbox_read_batch_sync_conn_with_checkpoint(
        conn,
        agent_id,
        message_ids,
        None,
        &|| Ok(()),
    )
    .map_err(ReceiptWriteError::into_database_error)
}

fn mark_project_mailbox_read_batch_sync_conn_with_checkpoint(
    conn: &DbConn,
    agent_id: i64,
    message_ids: &[i64],
    publication: Option<&ReceiptPublication<'_>>,
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<ProjectMailboxReadBatch>, ReceiptWriteError> {
    checkpoint()?;
    if message_ids.is_empty() {
        return Ok(None);
    }
    let mut unique = message_ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let read_ts = crate::now_micros();

    let transaction =
        SyncWriteTransaction::begin_receipts(conn, "project mailbox receipt transaction")?;
    let result = (|| -> Result<Vec<i64>, ReceiptWriteError> {
        // Admission may have waited behind a peer after transport cancellation.
        checkpoint()?;
        let mut expected = visible_receipts(conn, agent_id, &unique)?;
        let updated = apply_read_receipts(conn, agent_id, read_ts, &mut expected, checkpoint)?;
        if !updated.is_empty() {
            verify_read_receipts(conn, agent_id, &unique, &mut expected)?;
        }
        checkpoint()?;
        Ok(updated)
    })();
    let updated = transaction.finish_receipts(result, publication, checkpoint)?;
    Ok((!updated.is_empty()).then_some(ProjectMailboxReadBatch {
        read_ts,
        message_ids: updated,
    }))
}

/// Apply an observed shared batch inside the caller's receipt transaction.
/// The caller must verify it again after all other lanes and stats writes.
pub(crate) fn apply_read_receipts(
    conn: &DbConn,
    agent_id: i64,
    read_ts: i64,
    expected: &mut [VisibleReceipt],
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Vec<i64>, ReceiptWriteError> {
    let unread = expected
        .iter()
        .filter(|(_, read_ts, ack_ts)| read_ts.is_none() && ack_ts.is_none())
        .map(|(message_id, ..)| *message_id)
        .collect::<Vec<_>>();
    crate::recovery_state::record_reads_ahead(conn, true, agent_id, read_ts, &unread)
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let mut updated = Vec::new();
    for (message_id, existing_read, _) in expected {
        if existing_read.is_some() {
            continue;
        }
        for (sql, params) in
            receipt_write_statements(ReceiptUpdate::Read, *message_id, agent_id, read_ts)
        {
            checkpoint()?;
            conn.execute_sync(sql, &params)
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
        }
        *existing_read = Some(read_ts);
        updated.push(*message_id);
    }
    Ok(updated)
}

/// Open `sqlite_path` and run [`mark_project_mailbox_read_batch_sync_conn`].
pub fn mark_project_mailbox_read_batch_sync(
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
) -> Result<Option<ProjectMailboxReadBatch>, DbError> {
    mark_project_mailbox_read_batch_sync_with_checkpoint(
        sqlite_path,
        storage_root,
        agent_id,
        message_ids,
        &|| Ok(()),
    )
    .map_err(ReceiptWriteError::into_database_error)
}

/// Publish shared-mailbox read receipts while the consuming request is live.
///
/// Checks transport liveness and the ambient context before opening the
/// database, after writer admission, between mutations and before commit.
/// Observed cancellation rolls back; a committed receipt still completes its
/// recovery publication. The predicate must not acquire database connections.
pub fn mark_project_mailbox_read_batch_sync_if_live(
    cx: &asupersync::Cx,
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
    request_live: &dyn Fn() -> bool,
) -> asupersync::Outcome<Option<ProjectMailboxReadBatch>, DbError> {
    receipt_write_outcome(mark_project_mailbox_read_batch_sync_with_checkpoint(
        sqlite_path,
        storage_root,
        agent_id,
        message_ids,
        &|| receipt_write_checkpoint(cx, request_live),
    ))
}

fn mark_project_mailbox_read_batch_sync_with_checkpoint(
    sqlite_path: &str,
    storage_root: &std::path::Path,
    agent_id: i64,
    message_ids: &[i64],
    checkpoint: &dyn Fn() -> Result<(), ReceiptWriteError>,
) -> Result<Option<ProjectMailboxReadBatch>, ReceiptWriteError> {
    checkpoint()?;
    if message_ids.is_empty() {
        return Ok(None);
    }
    // The direct SQLite path has no pooled writer lease. Exclude recovery
    // before opening the file, and retain admission through archive publication.
    let _write_activity = if sqlite_path == ":memory:" {
        None
    } else {
        Some(
            crate::write_barrier::try_begin_write_activity().ok_or_else(|| {
                DbError::ResourceBusy(
                    "shared inbox read receipt is blocked by recovery admission; retry".to_string(),
                )
            })?,
        )
    };
    let conn = DbConn::open_file(sqlite_path.to_string())
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let _ = conn.execute_raw(&format!(
        "PRAGMA busy_timeout = {}",
        mcp_agent_mail_core::config::DB_RUNTIME_BUSY_TIMEOUT_MS
    ));
    let result = (|| {
        let publication = (sqlite_path != ":memory:")
            .then(|| ReceiptPublication::prepare(&conn, storage_root, agent_id, message_ids))
            .transpose()?;
        retry_receipt_archive_contention(publication.as_ref(), checkpoint, || {
            mark_project_mailbox_read_batch_sync_conn_with_checkpoint(
                &conn,
                agent_id,
                message_ids,
                publication.as_ref(),
                checkpoint,
            )
        })
    })();
    crate::close_db_conn(conn, "mark_project_mailbox_read_batch_sync connection");
    result
}

/// Per-agent state of one project mailbox delivery, for delivery receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMailboxReceiptRow {
    pub agent_id: i64,
    pub agent_name: String,
    pub read_ts: Option<i64>,
    pub ack_ts: Option<i64>,
}

/// One project delivery and every agent that can see it, with its receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMailboxDeliveryReceipt {
    pub project_id: i64,
    /// `to` or `cc`.
    pub kind: String,
    pub delivered_ts: i64,
    pub agents: Vec<ProjectMailboxReceiptRow>,
}

/// The project delivery of `message_id`, if any, with every agent that can
/// see it and that agent's receipt state.
pub fn project_mailbox_delivery_from_conn(
    conn: &impl crate::pool::SyncQuery,
    message_id: i64,
) -> Result<Option<ProjectMailboxDeliveryReceipt>, DbError> {
    let delivery = match conn.query_sync(
        "SELECT project_id, kind, delivered_ts FROM project_mailbox_deliveries WHERE message_id = ?",
        &[Value::BigInt(message_id)],
    ) {
        Ok(rows) => rows,
        Err(error) => {
            allow_absent_shared_schema(conn, &error.to_string())?;
            return Ok(None);
        }
    };
    let Some(row) = delivery.into_iter().next() else {
        return Ok(None);
    };
    let project_id = row
        .get_named::<i64>("project_id")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let kind = row
        .get_named::<String>("kind")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let delivered_ts = row
        .get_named::<i64>("delivered_ts")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;

    let rows = conn
        .query_sync(&delivery_receipt_report_sql(), &[Value::BigInt(message_id)])
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let mut agents = Vec::with_capacity(rows.len());
    for row in rows {
        agents.push(ProjectMailboxReceiptRow {
            agent_id: row
                .get_named::<i64>("agent_id")
                .map_err(|error| DbError::Sqlite(error.to_string()))?,
            agent_name: row
                .get_named::<String>("agent_name")
                .map_err(|error| DbError::Sqlite(error.to_string()))?,
            read_ts: receipt_timestamp(&row, "read_ts")?,
            ack_ts: receipt_timestamp(&row, "ack_ts")?,
        });
    }
    Ok(Some(ProjectMailboxDeliveryReceipt {
        project_id,
        kind,
        delivered_ts,
        agents,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;

    #[test]
    fn project_mailbox_inbox_counts_cross_pages_without_mutating_receipts() {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at)
             VALUES (1, 'counts', '/tmp/counts', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, 1, 'Sender', 'test', 'test', 0, 0),
                    (2, 1, 'Reader', 'test', 'test', 0, 0);
             BEGIN;",
        )
        .unwrap();
        for message_id in 1_i64..=257 {
            let importance = if message_id % 2 == 0 {
                "high"
            } else {
                "normal"
            };
            let ack_required = i64::from(message_id % 3 == 0);
            let created_ts = message_id * 1_000;
            // A timestamp tie spans the 128-row page boundary.
            let delivered_ts = message_id / 200;
            conn.execute_raw(&format!(
                "INSERT INTO messages
                 (id, project_id, sender_id, subject, body_md, created_ts, importance, ack_required)
                 VALUES ({message_id}, 1, 1, 'shared', '', {created_ts}, '{importance}', {ack_required});
                 INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts)
                 VALUES ({message_id}, 1, 'to', {delivered_ts});"
            ))
            .unwrap();
        }
        conn.execute_raw(
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts)
             VALUES (129, 2, 'to', 300000, 300000);
             INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts)
             VALUES (130, 2, 300000, 300000),
                    (132, 2, 300000, NULL),
                    (135, 2, NULL, 300000);
             COMMIT;
             PRAGMA query_only = ON;",
        )
        .unwrap();
        struct Observed<'a> {
            conn: &'a DbConn,
            pages: std::cell::Cell<usize>,
        }
        impl crate::pool::SyncQuery for Observed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if sql
                    .starts_with("SELECT message_id, delivered_ts FROM project_mailbox_deliveries")
                {
                    self.pages.set(self.pages.get() + 1);
                    let program = self.conn.query_sync(&format!("EXPLAIN {sql}"), params)?;
                    let ops = program
                        .iter()
                        .map(|row| {
                            (
                                row.get_as::<String>(1).unwrap(),
                                row.get_as::<i64>(3).unwrap_or(0),
                                row.get_as::<i64>(4).unwrap_or(0),
                            )
                        })
                        .collect::<Vec<_>>();
                    let bounded_seek = ops.iter().any(|(op, _, key)| {
                        op == "SeekGE"
                            && ops.iter().any(|(producer, fields, output)| {
                                producer == "MakeRecord" && output == key && *fields >= 2
                            })
                    });
                    assert!(
                        bounded_seek,
                        "{sql} must seek by project/timestamp: {ops:?}"
                    );
                    assert!(
                        ops.iter().all(|(op, _, _)| {
                            !matches!(
                                op.as_str(),
                                "Rewind"
                                    | "Last"
                                    | "OpenEphemeral"
                                    | "SorterOpen"
                                    | "SorterInsert"
                                    | "SorterSort"
                                    | "Sort"
                            )
                        }),
                        "{sql} must not walk history or sort: {ops:?}"
                    );
                }
                self.conn.query_sync(sql, params)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let observed = Observed {
            conn: &conn,
            pages: std::cell::Cell::new(0),
        };
        let counts = project_mailbox_inbox_counts_from_conn(&observed, 1, 2, 150_000).unwrap();
        assert_eq!(
            observed.pages.get(),
            3,
            "257 deliveries require three bounded pages"
        );
        assert_eq!(
            counts,
            ProjectMailboxInboxCounts {
                unread: 254,
                urgent: 126,
                ack_required: 83,
                ack_overdue: 47,
            }
        );
        assert_eq!(
            project_mailbox_inbox_counts_from_conn(&conn, 1, 99, 150_000).unwrap(),
            ProjectMailboxInboxCounts::default()
        );
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 254)])
        );
        let receipts = conn
            .query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
            .unwrap();
        assert_eq!(receipts[0].get_named::<i64>("n").unwrap(), 3);
        let activity = conn
            .query_sync("SELECT SUM(last_active_ts) AS n FROM agents", &[])
            .unwrap();
        assert_eq!(activity[0].get_named::<i64>("n").unwrap(), 0);
    }

    fn resource_delivery_fixture() -> DbConn {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at)
             VALUES (1, 'backend', '/backend', 0), (2, 'other', '/other', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, 1, 'Sender', 'test', 'test', 0, 0),
                    (2, 1, 'Reader', 'test', 'test', 0, 0),
                    (3, 1, 'Peer', 'test', 'test', 0, 0),
                    (4, 1, 'Blocked', 'test', 'test', 0, 0),
                    (5, 1, 'Retired', 'test', 'test', 0, 0),
                    (6, 1, 'Late', 'test', 'test', 2000, 0),
                    (7, 2, 'Foreign', 'test', 'test', 0, 0),
                    (8, 1, 'Hidden', 'test', 'test', 0, 0);
             UPDATE agents SET contact_policy = 'BLOCK_ALL' WHERE id = 4;
             UPDATE agents SET retired_at = 2000 WHERE id = 5;
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts, importance)
             VALUES (100, 1, 1, 'Shared ordinary', '', 100, 'normal'),
                    (101, 1, 1, 'Mixed urgent', '', 200, 'urgent'),
                    (102, 1, 1, 'Direct ordinary', '', 300, 'normal');
             INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts)
             VALUES (100, 1, 'to', 100), (101, 1, 'cc', 200);
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts)
             VALUES (101, 2, 'to', 400), (101, 8, 'bcc', NULL), (102, 2, 'to', NULL);
             INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts)
             VALUES (100, 2, 400);",
        )
        .unwrap();
        conn
    }

    struct RosterReadObservation<'a> {
        conn: &'a DbConn,
        queries: std::cell::RefCell<Vec<String>>,
        checked_plans: std::cell::RefCell<HashSet<&'static str>>,
    }

    impl crate::pool::SyncQuery for RosterReadObservation<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
            assert!(
                !sql.contains(" JOIN "),
                "roster counts must not join: {sql}"
            );
            assert!(
                !sql.contains("GROUP BY") && !sql.contains("body_md"),
                "roster counts must not aggregate history or hydrate bodies: {sql}"
            );
            self.queries.borrow_mut().push(sql.to_string());
            let family = if sql.starts_with("SELECT id, CASE WHEN typeof(project_id)") {
                Some("headers")
            } else if sql.contains("read_ts IS NULL AS unread FROM message_recipients") {
                Some("direct")
            } else if sql.contains("read_ts IS NULL AS unread FROM project_mailbox_receipts") {
                Some("shared")
            } else {
                None
            };
            if let Some(family) = family
                && self.checked_plans.borrow_mut().insert(family)
            {
                let program = self.conn.query_sync(&format!("EXPLAIN {sql}"), params)?;
                let ops: Vec<String> = program
                    .iter()
                    .map(|row| row.get_as::<String>(1).unwrap())
                    .collect();
                assert!(
                    ops.iter().any(|op| matches!(
                        op.as_str(),
                        "SeekGE" | "SeekGT" | "SeekLE" | "SeekLT" | "SeekRowid"
                    )),
                    "{family} must seek its bounded range: {ops:?}"
                );
                assert!(
                    ops.iter().all(|op| !matches!(
                        op.as_str(),
                        "OpenEphemeral" | "SorterOpen" | "SorterInsert" | "SorterSort" | "Sort"
                    )),
                    "{family} must not materialize or sort history: {ops:?}"
                );
            }
            let rows = self.conn.query_sync(sql, params)?;
            assert!(rows.len() <= crate::queries::AGENT_ROSTER_MAX_ROWS + 1);
            Ok(rows)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.conn.execute_raw(sql)
        }
    }

    #[test]
    fn roster_unread_counts_use_bounded_seeks_without_agent_delivery_pairs() {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'roster', '/roster', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, 1, 'Sender', 'test', 'test', 0, 0);
             BEGIN;",
        )
        .unwrap();
        let mut expected = HashMap::new();
        for id in 2..=130 {
            let inception = if id % 3 == 0 { 101 } else { 100 };
            conn.execute_raw(&format!(
                "INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
                 VALUES ({id}, 1, 'Reader{id}', 'test', 'test', {inception}, 0)"
            ))
            .unwrap();
            if inception == 100 {
                expected.insert(id, 129);
            }
        }
        for id in 1..=129 {
            // Message-time ties cross a header page; delivery timestamps are
            // intentionally unrelated to visibility's authoritative send time.
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
                 VALUES ({id}, 1, 1, 'shared', '', 100);
                 INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts)
                 VALUES ({id}, 1, 'to', {id})"
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT; PRAGMA query_only = ON").unwrap();
        let observed = RosterReadObservation {
            conn: &conn,
            queries: std::cell::RefCell::new(Vec::new()),
            checked_plans: std::cell::RefCell::new(HashSet::new()),
        };
        assert_eq!(
            project_inbox_unread_counts_from_conn(&observed, 1).unwrap(),
            expected
        );
        assert_eq!(observed.checked_plans.borrow().len(), 3);
        assert!(
            observed.queries.borrow().len() < 300,
            "query work must follow headers and actual receipts, not viewer/message pairs"
        );
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            0,
            "counting must not fan out virtual receipts"
        );
    }

    #[test]
    fn roster_unread_counts_deduplicate_legacy_slots_and_shared_exceptions() {
        let conn = resource_delivery_fixture();
        conn.execute_raw(
            "ALTER TABLE message_recipients RENAME TO retained_recipients;
             CREATE TABLE message_recipients (
                 message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL,
                 kind TEXT NOT NULL, read_ts INTEGER, ack_ts INTEGER,
                 PRIMARY KEY(message_id, agent_id, kind));
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts)
                 SELECT message_id, agent_id, kind, read_ts, ack_ts FROM retained_recipients;
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts) VALUES
                 (102, 2, 'cc', NULL), (101, 8, 'cc', 600),
                 (101, 3, 'to', 600), (101, 1, 'to', 600),
                 (100, 5, 'to', NULL), (102, 7, 'to', NULL);
             INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts) VALUES
                 (100, 3, NULL, 600), (101, 3, 600, 600), (101, 1, 600, 600);
             INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (8, 700);
             PRAGMA query_only = ON;",
        )
        .unwrap();
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 1), (3, 1), (5, 1), (7, 1), (8, 1)]),
            "direct mail survives lifecycle changes; overlapping exclusions subtract only once; ACK-only receipts stay unread"
        );
    }

    #[test]
    fn roster_unread_budget_boundaries_refuse_partial_counts_and_release_snapshot() {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'direct', '/direct', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, 1, 'Sender', 'test', 'test', 0, 0), (2, 1, 'Reader', 'test', 'test', 0, 0);
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
             VALUES (1, 1, 1, 'one', '', 100), (2, 1, 1, 'two', '', 100);
             INSERT INTO message_recipients (message_id, agent_id, kind, read_ts)
             VALUES (1, 2, 'to', NULL), (2, 2, 'to', NULL);
             PRAGMA query_only = ON;",
        )
        .unwrap();
        assert_eq!(
            project_inbox_unread_counts_with_budget(
                &conn,
                1,
                RosterUnreadBudget {
                    rows: 4,
                    queries: 3
                },
            )
            .unwrap(),
            HashMap::from([(2, 2)])
        );
        for budget in [
            RosterUnreadBudget {
                rows: 3,
                queries: 3,
            },
            RosterUnreadBudget {
                rows: 4,
                queries: 2,
            },
            RosterUnreadBudget {
                rows: 0,
                queries: 0,
            },
        ] {
            let error = project_inbox_unread_counts_with_budget(&conn, 1, budget)
                .expect_err("a work cap must not return a partial successful roster");
            assert!(matches!(
                error,
                DbError::InvalidArgument {
                    field: "unread",
                    ..
                }
            ));
            assert!(error.to_string().contains("unread=false"));
            conn.execute_raw("BEGIN; ROLLBACK")
                .expect("a refused count must release its snapshot");
        }
    }

    #[test]
    fn roster_unread_budget_charges_timestamp_ties_before_rescanning() {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'ties', '/ties', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (1, 1, 'Sender', 'test', 'test', 0, 0);
             BEGIN;",
        )
        .unwrap();
        for id in 1..=129 {
            conn.execute_raw(&format!(
                "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
                 VALUES ({id}, 1, 1, 'same timestamp', '', 100)"
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT; PRAGMA query_only = ON").unwrap();
        // 129 headers plus the 128 rows skipped at the boundary timestamp.
        assert!(
            project_inbox_unread_counts_with_budget(
                &conn,
                1,
                RosterUnreadBudget {
                    rows: 257,
                    queries: 131
                },
            )
            .unwrap()
            .is_empty()
        );
        let observed = RosterReadObservation {
            conn: &conn,
            queries: std::cell::RefCell::new(Vec::new()),
            checked_plans: std::cell::RefCell::new(HashSet::new()),
        };
        assert!(
            project_inbox_unread_counts_with_budget(
                &observed,
                1,
                RosterUnreadBudget {
                    rows: 128,
                    queries: 131
                },
            )
            .is_err()
        );
        assert_eq!(
            observed
                .queries
                .borrow()
                .iter()
                .filter(|sql| { sql.starts_with("SELECT id, CASE WHEN typeof(project_id)") })
                .count(),
            1,
            "charge the offset before starting the next history scan"
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn roster_unread_rejects_noninteger_metadata_without_hydrating_it() {
        for mutation in [
            "UPDATE agents SET inception_ts = zeroblob(1048576) WHERE id = 2",
            "UPDATE messages SET sender_id = zeroblob(1048576) WHERE id = 102",
            "UPDATE message_recipients SET agent_id = zeroblob(1048576) WHERE message_id = 102",
        ] {
            let conn = resource_delivery_fixture();
            conn.execute_raw("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute_raw(mutation).unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            assert!(
                project_inbox_unread_counts_from_conn(&conn, 1).is_err(),
                "invalid metadata must be a refusal: {mutation}"
            );
        }
    }

    #[test]
    fn roster_unread_count_cancellation_stops_queries_but_releases_snapshot() {
        struct Interrupt<'a> {
            conn: &'a DbConn,
            cx: &'a asupersync::Cx,
            live: &'a std::cell::Cell<bool>,
            cancel_cx: bool,
            target: &'a str,
            interrupted: std::cell::Cell<bool>,
            queries_after_cancel: std::cell::Cell<usize>,
            releases_after_cancel: std::cell::Cell<usize>,
        }
        impl crate::pool::SyncQuery for Interrupt<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                if self.cx.is_cancel_requested() || !self.live.get() {
                    self.queries_after_cancel
                        .set(self.queries_after_cancel.get() + 1);
                }
                let rows = self.conn.query_sync(sql, params)?;
                if sql.contains(self.target) {
                    self.interrupted.set(true);
                    if self.cancel_cx {
                        self.cx.set_cancel_requested(true);
                    } else {
                        self.live.set(false);
                    }
                }
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                if (self.cx.is_cancel_requested() || !self.live.get())
                    && sql == "RELEASE SAVEPOINT am_inbox_read"
                {
                    self.releases_after_cancel
                        .set(self.releases_after_cancel.get() + 1);
                }
                self.conn.execute_raw(sql)
            }
        }
        let conn = resource_delivery_fixture();
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        let expected = HashMap::from([(2, 1), (3, 2), (8, 2)]);
        for cancel_cx in [false, true] {
            for target in [
                "SELECT id, CASE WHEN typeof(inception_ts)",
                "SELECT id, CASE WHEN typeof(project_id)",
                "read_ts IS NULL AS unread FROM message_recipients",
                "read_ts IS NULL AS unread FROM project_mailbox_receipts",
            ] {
                let cx = asupersync::Cx::for_testing();
                let live = std::cell::Cell::new(true);
                let interrupted = Interrupt {
                    conn: &conn,
                    cx: &cx,
                    live: &live,
                    cancel_cx,
                    target,
                    interrupted: std::cell::Cell::new(false),
                    queries_after_cancel: std::cell::Cell::new(0),
                    releases_after_cancel: std::cell::Cell::new(0),
                };
                assert!(matches!(
                    project_inbox_unread_counts(&cx, &interrupted, 1, &|| live.get()),
                    asupersync::Outcome::Cancelled(_)
                ));
                assert!(interrupted.interrupted.get(), "{target}");
                assert_eq!(interrupted.queries_after_cancel.get(), 0, "{target}");
                assert_eq!(interrupted.releases_after_cancel.get(), 1, "{target}");
                conn.execute_raw("BEGIN; ROLLBACK").unwrap();
                assert_eq!(
                    project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
                    expected,
                    "cancelled reads leave the connection reusable and receipts unchanged"
                );
            }
        }
    }

    #[test]
    fn roster_unread_retired_viewers_do_not_hide_missing_receipts() {
        let conn = resource_delivery_fixture();
        conn.execute_raw(
            "UPDATE agents SET retired_at = 1000;
             ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts;
             PRAGMA query_only = ON;",
        )
        .unwrap();
        assert!(project_inbox_unread_counts_from_conn(&conn, 1).is_err());
    }

    #[test]
    fn roster_unread_empty_project_does_not_hide_unreadable_direct_receipts() {
        for replacement in [
            "",
            "CREATE VIEW message_recipients AS SELECT * FROM missing_direct_receipts",
            "CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER)",
        ] {
            let conn = test_conn();
            conn.execute_raw(
                "INSERT INTO projects (id, slug, human_key, created_at)
                 VALUES (1, 'empty', '/empty', 0);
                 ALTER TABLE message_recipients RENAME TO retained_direct_receipts;",
            )
            .unwrap();
            if !replacement.is_empty() {
                conn.execute_raw(replacement).unwrap();
            }
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            assert!(
                project_inbox_unread_counts_from_conn(&conn, 1).is_err(),
                "unreadable direct receipt authority must not become zero counts: {replacement}"
            );
        }
    }

    #[test]
    fn roster_unread_ineligible_viewers_still_require_lifecycle_authority() {
        for (mutation, replacement) in [
            ("UPDATE agents SET retired_at = 1000", ""),
            (
                "UPDATE agents SET contact_policy = 'BLOCK_ALL'",
                "CREATE VIEW agent_deregistrations AS SELECT * FROM missing_lifecycle",
            ),
            (
                "UPDATE agents SET project_id = 2 WHERE project_id = 1",
                "CREATE TABLE agent_deregistrations (lost_agent_id INTEGER)",
            ),
        ] {
            let conn = resource_delivery_fixture();
            conn.execute_raw(mutation).unwrap();
            assert_eq!(
                project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
                HashMap::from([(2, 1), (8, 1)]),
                "healthy lifecycle authority preserves direct history"
            );
            conn.execute_raw("ALTER TABLE agent_deregistrations RENAME TO retained_lifecycle")
                .unwrap();
            if !replacement.is_empty() {
                conn.execute_raw(replacement).unwrap();
            }
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            assert!(
                project_inbox_unread_counts_from_conn(&conn, 1).is_err(),
                "empty/retired/blocked viewers cannot mask unreadable lifecycle authority: {mutation}"
            );
            conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        }
    }

    #[test]
    fn roster_unread_policies_are_bounded_before_case_folding() {
        // Legacy profiles can have a nullable policy. Keep that historical
        // auto-policy behavior while refusing malformed active profile data.
        let conn = DbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER, inception_ts INTEGER,
                                  retired_at INTEGER, contact_policy TEXT);
             CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, created_ts INTEGER);
             CREATE INDEX idx_roster_message_time ON messages(project_id, created_ts);
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER,
                                             PRIMARY KEY(message_id, agent_id));
             CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY, project_id INTEGER);
             CREATE TABLE project_mailbox_receipts (message_id INTEGER, agent_id INTEGER, read_ts INTEGER,
                                                   ack_ts INTEGER, PRIMARY KEY(message_id, agent_id));
             INSERT INTO agents VALUES (1, 1, 0, NULL, 'auto'), (2, 1, 0, NULL, NULL),
                                       (3, 1, 0, NULL, 'BLOCK_ALL'), (4, 1, 101, NULL, 'auto');
             INSERT INTO messages VALUES (10, 1, 1, 100);
             INSERT INTO project_mailbox_deliveries VALUES (10, 1);",
        )
        .unwrap();
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 1)]),
            "NULL contact policy retains the auto default"
        );
        conn.execute_sync(
            "UPDATE agents SET contact_policy = ? WHERE id = 2",
            &[Value::Text(
                "x".repeat(crate::queries::AGENT_ROSTER_MAX_PROFILE_BYTES),
            )],
        )
        .unwrap();
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 1)]),
            "the policy byte ceiling is inclusive"
        );
        conn.execute_sync(
            "UPDATE agents SET contact_policy = ? WHERE id = 2",
            &[Value::Text("x".repeat(
                crate::queries::AGENT_ROSTER_MAX_PROFILE_BYTES + 1,
            ))],
        )
        .unwrap();
        let error = project_inbox_unread_counts_from_conn(&conn, 1)
            .expect_err("oversized active policy must refuse the complete count");
        assert!(matches!(
            error,
            DbError::InvalidArgument {
                field: "unread",
                ..
            }
        ));
        conn.execute_raw("UPDATE agents SET contact_policy = zeroblob(8) WHERE id = 2")
            .unwrap();
        assert!(
            project_inbox_unread_counts_from_conn(&conn, 1).is_err(),
            "a small malformed BLOB policy is not a successfully observed auto policy"
        );
        conn.execute_raw(
            "UPDATE agents SET retired_at = 200, contact_policy = zeroblob(1048576) WHERE id = 2;
             INSERT INTO message_recipients VALUES (10, 2, NULL);
             PRAGMA query_only = ON;",
        )
        .unwrap();
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 1)]),
            "retired policies are not evaluated and historical direct delivery still counts"
        );
    }

    #[test]
    fn resource_delivery_helpers_preserve_visibility_receipts_and_slots() {
        let conn = resource_delivery_fixture();
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 1), (3, 2), (8, 2)])
        );
        assert!(
            project_inbox_unread_counts_from_conn(&conn, 2)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            project_mailbox_recipients_from_conn(&conn, 1, &[100, 101, 102]).unwrap(),
            HashMap::from([
                (100, ("project:backend".to_string(), "to".to_string())),
                (101, ("project:backend".to_string(), "cc".to_string())),
            ])
        );
        assert!(project_mailbox_recipients_from_conn(&conn, 2, &[100]).is_err());
        assert!(project_mailbox_recipients_from_conn(&conn, 1, &[100; 501]).is_err());
        let receipts = conn
            .query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
            .unwrap();
        assert_eq!(receipts[0].get_named::<i64>("n").unwrap(), 1);
        let direct = conn
            .query_sync("SELECT COUNT(*) AS n FROM message_recipients", &[])
            .unwrap();
        assert_eq!(direct[0].get_named::<i64>("n").unwrap(), 3);
        let activity = conn
            .query_sync("SELECT SUM(last_active_ts) AS n FROM agents", &[])
            .unwrap();
        assert_eq!(activity[0].get_named::<i64>("n").unwrap(), 0);
    }

    #[test]
    fn outbox_project_delivery_rejects_invalid_kind_and_identity() {
        for mutation in [
            "UPDATE project_mailbox_deliveries SET kind = 'bcc' WHERE message_id = 100",
            "UPDATE project_mailbox_deliveries SET project_id = 2 WHERE message_id = 100",
            "PRAGMA foreign_keys = OFF; UPDATE project_mailbox_deliveries SET project_id = 999 WHERE message_id = 100",
            "PRAGMA foreign_keys = OFF; UPDATE project_mailbox_deliveries SET message_id = 999 WHERE message_id = 100",
            "UPDATE projects SET slug = '' WHERE id = 1",
        ] {
            let conn = resource_delivery_fixture();
            conn.execute_raw(mutation).unwrap();
            assert!(
                project_mailbox_recipients_from_conn(&conn, 1, &[100, 999]).is_err(),
                "{mutation}"
            );
        }
    }

    #[test]
    fn resource_delivery_helpers_reject_incomplete_or_broken_shared_schema() {
        for mutation in [
            "ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts",
            "ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries",
            "ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts;
             ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries",
            "ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries;
             CREATE VIEW project_mailbox_deliveries AS SELECT * FROM missing_delivery_source",
        ] {
            let conn = resource_delivery_fixture();
            conn.execute_raw(mutation).unwrap();
            assert!(
                project_inbox_unread_counts_from_conn(&conn, 1).is_err(),
                "{mutation}"
            );
            assert!(
                project_mailbox_recipients_from_conn(&conn, 1, &[100]).is_err(),
                "{mutation}"
            );
        }
    }

    fn receipt_fixture(test: impl FnOnce(&DbConn)) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("receipts.sqlite3");
        let conn = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "project mailbox receipt fixture",
        );
        for sql in [
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE projects (id INTEGER PRIMARY KEY)",
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), inception_ts INTEGER NOT NULL, retired_at INTEGER, contact_policy TEXT)",
            "CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY REFERENCES agents(id), deregistered_at INTEGER NOT NULL)",
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), sender_id INTEGER NOT NULL REFERENCES agents(id), created_ts INTEGER NOT NULL, importance TEXT NOT NULL DEFAULT 'normal', ack_required INTEGER NOT NULL DEFAULT 0)",
            "CREATE TABLE message_recipients (message_id INTEGER REFERENCES messages(id), agent_id INTEGER REFERENCES agents(id), PRIMARY KEY(message_id, agent_id))",
            "CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY REFERENCES messages(id), project_id INTEGER NOT NULL REFERENCES projects(id))",
            "CREATE TABLE project_mailbox_receipts (message_id INTEGER REFERENCES messages(id), agent_id INTEGER REFERENCES agents(id), read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id))",
            "INSERT INTO projects VALUES (1)",
            "INSERT INTO agents VALUES (10, 1, 1, NULL, 'auto'), (20, 1, 1, NULL, 'auto'), (30, 1, 1, NULL, 'auto')",
            "INSERT INTO messages (id, project_id, sender_id, created_ts) VALUES (100, 1, 10, 1000), (200, 1, 10, 2000)",
            "INSERT INTO project_mailbox_deliveries VALUES (100, 1), (200, 1)",
        ] {
            conn.execute_raw(sql).unwrap();
        }
        test(&conn);
    }

    fn assert_receipt_writer_released(conn: &DbConn) {
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        conn.execute_raw("ROLLBACK").unwrap();
    }

    #[test]
    fn shared_read_receipts_cancel_before_commit_without_consuming_mail() {
        for before_admission in [true, false] {
            receipt_fixture(|conn| {
                conn.execute_raw(
                    "INSERT INTO project_mailbox_receipts VALUES (100, 20, NULL, 77), (100, 30, 11, 22)",
                )
                .unwrap();
                let observed_mutation = std::cell::Cell::new(false);
                let cx = asupersync::Cx::for_testing();
                let still_live = || {
                    if before_admission {
                        return false;
                    }
                    let rows = conn
                        .query_sync(
                            "SELECT message_id FROM project_mailbox_receipts \
                             WHERE agent_id = 20 AND read_ts IS NOT NULL ORDER BY message_id",
                            &[],
                        )
                        .unwrap();
                    if rows.len() == 2 {
                        observed_mutation.set(true);
                        false
                    } else {
                        true
                    }
                };
                let result = mark_project_mailbox_read_batch_sync_conn_with_checkpoint(
                    conn,
                    20,
                    &[100, 200],
                    None,
                    &|| receipt_write_checkpoint(&cx, &still_live),
                );
                assert!(matches!(
                    receipt_write_outcome(result),
                    asupersync::Outcome::Cancelled(_)
                ));
                assert_eq!(observed_mutation.get(), !before_admission);
                let rows = conn
                    .query_sync(
                        "SELECT agent_id, read_ts, ack_ts FROM project_mailbox_receipts ORDER BY agent_id",
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows.len(), 2, "the new lazy receipt must roll back");
                assert_eq!(rows[0].get_named::<Option<i64>>("read_ts").unwrap(), None);
                assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 77);
                assert_eq!(rows[1].get_named::<i64>("read_ts").unwrap(), 11);
                assert_eq!(rows[1].get_named::<i64>("ack_ts").unwrap(), 22);
                assert_receipt_writer_released(conn);

                let committed = mark_project_mailbox_read_batch_sync_conn_with_checkpoint(
                    conn,
                    20,
                    &[100, 200],
                    None,
                    &|| receipt_write_checkpoint(&cx, &|| true),
                )
                .unwrap()
                .unwrap();
                assert_eq!(committed.message_ids, vec![100, 200]);
            });
        }
    }

    #[test]
    fn read_batch_verifies_receipts_and_preserves_existing_ack_and_peer_state() {
        receipt_fixture(|conn| {
            conn.execute_raw(
                "INSERT INTO project_mailbox_receipts VALUES (100, 20, NULL, 77), (200, 20, 55, 66), (100, 30, 11, 22)",
            )
            .unwrap();
            let first = mark_project_mailbox_read_batch_sync_conn(conn, 20, &[200, 100, 100, 999])
                .unwrap()
                .unwrap();
            assert_eq!(first.message_ids, vec![100]);
            let mut receipts = visible_receipts(conn, 20, &[100, 200]).unwrap();
            receipts.sort_unstable_by_key(|receipt| receipt.0);
            assert_eq!(
                receipts,
                vec![
                    (100, Some(first.read_ts), Some(77)),
                    (200, Some(55), Some(66))
                ]
            );
            assert_eq!(
                visible_receipts(conn, 30, &[100]).unwrap(),
                vec![(100, Some(11), Some(22))]
            );
            assert_eq!(
                mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200]).unwrap(),
                None
            );
            assert!(
                conn.query_sync("SELECT 1 FROM message_recipients", &[])
                    .unwrap()
                    .is_empty()
            );
            assert_receipt_writer_released(conn);
        });
    }

    #[test]
    fn ignored_receipt_insert_or_update_refuses_success_and_rolls_back_the_batch() {
        for operation in ["INSERT", "UPDATE"] {
            receipt_fixture(|conn| {
                conn.execute_raw(&format!(
                    "CREATE TRIGGER ignore_receipt BEFORE {operation} ON project_mailbox_receipts \
                     WHEN NEW.message_id = 200 BEGIN SELECT RAISE(IGNORE); END"
                ))
                .unwrap();
                let error = mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200])
                    .expect_err("an ignored write is not a read receipt");
                assert!(error.to_string().contains("did not match"));
                assert!(
                    conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                        .unwrap()
                        .is_empty()
                );
                assert_receipt_writer_released(conn);
            });
        }
    }

    #[test]
    fn trigger_changed_ack_is_not_committed_as_a_read_receipt() {
        receipt_fixture(|conn| {
            conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, NULL, 77)")
                .unwrap();
            conn.execute_raw(
                "CREATE TRIGGER change_ack AFTER UPDATE OF read_ts ON project_mailbox_receipts \
                 BEGIN UPDATE project_mailbox_receipts SET ack_ts = 99 \
                       WHERE message_id = NEW.message_id AND agent_id = NEW.agent_id; END",
            )
            .unwrap();
            assert!(mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100]).is_err());
            assert_eq!(
                visible_receipts(conn, 20, &[100]).unwrap(),
                vec![(100, None, Some(77))]
            );
            assert_receipt_writer_released(conn);
        });
    }

    #[test]
    fn malformed_receipt_state_is_not_treated_as_an_unread_delivery() {
        for column in ["read_ts", "ack_ts"] {
            receipt_fixture(|conn| {
                conn.execute_raw(&format!(
                    "INSERT INTO project_mailbox_receipts (message_id, agent_id, {column}) VALUES (100, 20, X'01')"
                ))
                .unwrap();
                let error = mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200])
                    .expect_err("malformed receipt must be refused");
                assert!(error.to_string().contains("not an integer"));
                let rows = conn
                    .query_sync("SELECT message_id FROM project_mailbox_receipts", &[])
                    .unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].get_named::<i64>("message_id").unwrap(), 100);
                assert_receipt_writer_released(conn);
            });
        }
    }

    #[test]
    fn receipt_transaction_rolls_back_body_errors_and_unwinding() {
        receipt_fixture(|conn| {
            let transaction = SyncWriteTransaction::begin_with_context(
                conn,
                "project mailbox receipt transaction",
            )
            .unwrap();
            conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, 42, NULL)")
                .unwrap();
            let result = conn
                .execute_raw("INSERT INTO missing_receipt_table VALUES (1)")
                .map_err(|error| DbError::Sqlite(error.to_string()));
            assert!(transaction.finish(result).is_err());
            assert!(
                conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                    .unwrap()
                    .is_empty()
            );
            assert_receipt_writer_released(conn);

            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _transaction = SyncWriteTransaction::begin_with_context(
                    conn,
                    "project mailbox receipt transaction",
                )
                .unwrap();
                conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, 42, NULL)")
                    .unwrap();
                panic!("receipt transaction unwind");
            }));
            assert!(panicked.is_err());
            assert!(
                conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                    .unwrap()
                    .is_empty()
            );
            assert_receipt_writer_released(conn);
        });
    }

    #[test]
    fn failed_receipt_commit_releases_transaction_without_publishing_reads() {
        receipt_fixture(|conn| {
            conn.execute_raw(
                "CREATE TABLE deferred_receipt_check (agent_id INTEGER REFERENCES agents(id) DEFERRABLE INITIALLY DEFERRED)",
            )
            .unwrap();
            // This is a real COMMIT failure, not an early statement error.
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            conn.execute_raw("INSERT INTO deferred_receipt_check VALUES (999)")
                .unwrap();
            assert!(conn.execute_raw("COMMIT").is_err());
            conn.execute_raw("ROLLBACK").unwrap();

            conn.execute_raw(
                "CREATE TRIGGER fail_receipt_commit AFTER INSERT ON project_mailbox_receipts \
                 BEGIN INSERT INTO deferred_receipt_check VALUES (999); END",
            )
            .unwrap();
            assert!(mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200]).is_err());
            assert!(
                conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                    .unwrap()
                    .is_empty()
            );
            assert!(
                conn.query_sync("SELECT 1 FROM deferred_receipt_check", &[])
                    .unwrap()
                    .is_empty()
            );
            assert_receipt_writer_released(conn);
        });
    }

    #[test]
    fn nested_receipt_call_preserves_the_callers_transaction() {
        receipt_fixture(|conn| {
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 30, 11, 22)")
                .unwrap();
            assert!(mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100]).is_err());
            assert_eq!(
                visible_receipts(conn, 30, &[100]).unwrap(),
                vec![(100, Some(11), Some(22))]
            );
            conn.execute_raw("ROLLBACK").unwrap();
            assert!(
                conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                    .unwrap()
                    .is_empty()
            );
            assert_receipt_writer_released(conn);
        });
    }

    fn add_reader_columns(conn: &DbConn) {
        for addition in [
            "agents ADD COLUMN name TEXT NOT NULL DEFAULT 'Viewer'",
            "messages ADD COLUMN thread_id TEXT",
            "messages ADD COLUMN topic TEXT",
            "messages ADD COLUMN subject TEXT NOT NULL DEFAULT 'shared'",
            "messages ADD COLUMN body_md TEXT NOT NULL DEFAULT 'body'",
            "messages ADD COLUMN importance TEXT NOT NULL DEFAULT 'normal'",
            "messages ADD COLUMN ack_required INTEGER NOT NULL DEFAULT 1",
            "messages ADD COLUMN recipients_json TEXT NOT NULL DEFAULT '{}'",
            "messages ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]'",
            "project_mailbox_deliveries ADD COLUMN kind TEXT NOT NULL DEFAULT 'to'",
            "project_mailbox_deliveries ADD COLUMN delivered_ts INTEGER NOT NULL DEFAULT 1000",
        ] {
            conn.execute_raw(&format!("ALTER TABLE {addition}"))
                .unwrap();
        }
    }

    #[test]
    fn missing_receipt_errors_are_not_classified_as_empty_shared_deliveries() {
        for error in [
            "no such table: project_mailbox_receipts",
            "Query error: no such table: main.project_mailbox_receipts",
            "no such table: project_mailbox_deliveries_backup",
            "no such table: messages; SELECT * FROM project_mailbox_deliveries",
            "database is busy: project_mailbox_deliveries",
        ] {
            assert!(!is_missing_project_mailbox_table_error(error), "{error}");
        }
        for error in [
            "no such table: project_mailbox_deliveries",
            "Query error: no such table: main.project_mailbox_deliveries",
            "no such table: \"PROJECT_MAILBOX_DELIVERIES\"",
        ] {
            assert!(is_missing_project_mailbox_table_error(error), "{error}");
        }
    }

    #[test]
    fn missing_receipt_table_refuses_reads_and_writeback_until_schema_is_restored() {
        receipt_fixture(|conn| {
            add_reader_columns(conn);
            conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, 42, 77)")
                .unwrap();
            assert_eq!(visible_ids(conn, 1, 20), vec![200, 100]);
            conn.execute_raw("ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts")
                .unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            let error = fetch_project_mailbox_rows_from_conn(conn, 1, 20, None, 10, options())
                .expect_err("missing receipts cannot erase an existing shared inbox");
            assert!(
                error
                    .to_string()
                    .contains("incomplete project mailbox schema")
            );
            assert!(!is_missing_project_mailbox_table_error(&error.to_string()));
            assert!(project_mailbox_delivery_from_conn(conn, 100).is_err());
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
            assert!(mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200]).is_err());
            assert_receipt_writer_released(conn);

            conn.execute_raw("ALTER TABLE retained_receipts RENAME TO project_mailbox_receipts")
                .unwrap();
            assert_eq!(visible_ids(conn, 1, 20), vec![200, 100]);
            assert_eq!(
                visible_receipts(conn, 20, &[100]).unwrap(),
                vec![(100, Some(42), Some(77))]
            );
            assert_eq!(
                mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100, 200])
                    .unwrap()
                    .unwrap()
                    .message_ids,
                vec![200]
            );
        });
    }

    #[test]
    fn missing_delivery_table_with_retained_receipts_is_not_a_legacy_empty_schema() {
        receipt_fixture(|conn| {
            add_reader_columns(conn);
            conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, 42, 77)")
                .unwrap();
            conn.execute_raw(
                "ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries",
            )
            .unwrap();
            for error in [
                fetch_project_mailbox_rows_from_conn(conn, 1, 20, None, 10, options())
                    .expect_err("missing delivery authority"),
                project_mailbox_delivery_from_conn(conn, 100)
                    .expect_err("orphan receipts are not a pre-upgrade schema"),
                mark_project_mailbox_read_batch_sync_conn(conn, 20, &[100])
                    .expect_err("must not acknowledge missing delivery authority"),
            ] {
                assert!(
                    error
                        .to_string()
                        .contains("incomplete project mailbox schema")
                );
                assert!(!is_missing_project_mailbox_table_error(&error.to_string()));
            }
            assert_receipt_writer_released(conn);
            assert_eq!(
                conn.query_sync("SELECT ack_ts FROM project_mailbox_receipts", &[])
                    .unwrap()[0]
                    .get_named::<i64>("ack_ts")
                    .unwrap(),
                77
            );
        });
    }

    #[test]
    fn surviving_shared_events_refuse_missing_tables_across_read_and_receipt_surfaces() {
        let conn = crate::guard_db_conn(test_conn(), "shared schema loss regression");
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at)
             VALUES (1, 'direct', '/direct', 0), (2, 'shared', '/shared', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (10, 1, 'DirectSender', 'test', 'test', 0, 0),
                    (20, 1, 'DirectReader', 'test', 'test', 0, 0),
                    (30, 2, 'SharedSender', 'test', 'test', 0, 0),
                    (40, 2, 'SharedReader', 'test', 'test', 0, 0);
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
             VALUES (100, 1, 10, 'Direct message', 'direct body', 100),
                    (200, 2, 30, 'Shared message', 'shared body', 200);
             INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (100, 20, 'to');
             INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts)
             VALUES (200, 2, 'to', 200);
             INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts)
             VALUES (200, 40, 300, 400);",
        )
        .unwrap();
        conn.execute_sync(
            INSERT_PROJECT_MAILBOX_EVENT_SQL,
            &[Value::BigInt(2), Value::BigInt(200), Value::BigInt(200)],
        )
        .unwrap();
        assert_eq!(visible_ids(&conn, 2, 40), vec![200]);
        conn.execute_raw(
            "ALTER TABLE project_mailbox_receipts RENAME TO retained_receipts;
             ALTER TABLE project_mailbox_deliveries RENAME TO retained_deliveries;
             PRAGMA query_only = ON;",
        )
        .unwrap();

        // A project event anywhere proves these global tables were installed.
        // Even a direct-only project must not receive a partial-success claim.
        let error =
            crate::sync::fetch_inbox_filtered_rows_from_conn(&conn, 1, 20, None, 10, options())
                .expect_err("direct rows do not authorize a partial inbox");
        assert!(
            error
                .to_string()
                .contains("retained project delivery events")
        );
        let error = fetch_project_mailbox_rows_from_conn(&*conn, 2, 40, None, 10, options())
            .expect_err("shared messages must not disappear as an empty inbox");
        assert!(
            error
                .to_string()
                .contains("retained project delivery events")
        );
        let error = project_mailbox_delivery_from_conn(&*conn, 200)
            .expect_err("delivery reports must not erase the shared address");
        assert!(
            error
                .to_string()
                .contains("retained project delivery events")
        );
        assert!(!is_missing_project_mailbox_table_error(&error.to_string()));
        let error = crate::sync::inbox_delivery_events_from_conn(&*conn, 1, 20, None, 10)
            .expect_err("the global schema witness also protects delivery cursors");
        assert!(
            error
                .to_string()
                .contains("retained project delivery events")
        );
        conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        let error = mark_project_mailbox_read_batch_sync_conn(&conn, 40, &[200])
            .expect_err("a missing authority cannot become a successful no-op receipt");
        assert!(
            error
                .to_string()
                .contains("retained project delivery events")
        );
        assert_receipt_writer_released(&conn);

        conn.execute_raw(
            "ALTER TABLE retained_deliveries RENAME TO project_mailbox_deliveries;
             ALTER TABLE retained_receipts RENAME TO project_mailbox_receipts;",
        )
        .unwrap();
        assert_eq!(visible_ids(&conn, 2, 40), vec![200]);
        assert_eq!(
            visible_receipts(&*conn, 40, &[200]).unwrap(),
            vec![(200, Some(300), Some(400))],
            "failed reads and receipt attempts retain the original state"
        );
        let direct =
            crate::sync::fetch_inbox_filtered_rows_from_conn(&conn, 1, 20, None, 10, options())
                .unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].message.id, Some(100));
    }

    #[test]
    fn direct_only_event_history_still_allows_a_legacy_shared_schema() {
        let conn = crate::guard_db_conn(test_conn(), "legacy shared schema regression");
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'legacy', '/legacy', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (10, 1, 'Sender', 'test', 'test', 0, 0), (20, 1, 'Reader', 'test', 'test', 0, 0);
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts)
             VALUES (100, 1, 10, 'Direct legacy message', 'body', 100);
             INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (100, 20, 'to');
             INSERT OR IGNORE INTO inbox_delivery_events (project_id, agent_id, message_id, kind, delivered_ts)
             VALUES (1, 20, 100, 'to', 100);
             ALTER TABLE project_mailbox_receipts RENAME TO retained_empty_receipts;
             ALTER TABLE project_mailbox_deliveries RENAME TO retained_empty_deliveries;
             ALTER TABLE inbox_delivery_cursor_state RENAME TO retained_cursor_state;
             PRAGMA query_only = ON;",
        )
        .unwrap();
        let rows =
            crate::sync::fetch_inbox_filtered_rows_from_conn(&conn, 1, 20, None, 10, options())
                .expect("direct-only event history is not evidence of shared mail");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message.id, Some(100));
        assert!(
            fetch_project_mailbox_rows_from_conn(&*conn, 1, 20, None, 10, options())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            project_mailbox_delivery_from_conn(&*conn, 100).unwrap(),
            None
        );
        assert_eq!(
            project_inbox_unread_counts_from_conn(&*conn, 1).unwrap(),
            HashMap::from([(20, 1)])
        );
        assert!(
            project_mailbox_recipients_from_conn(&*conn, 1, &[100])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn durable_cursor_schema_refuses_legacy_fallback_after_all_events_are_pruned() {
        for object in [
            "CREATE TABLE inbox_delivery_cursor_state (tail_seq INTEGER)",
            "CREATE VIEW inbox_delivery_cursor_state AS SELECT 0 AS tail_seq",
        ] {
            let conn = crate::guard_db_conn(
                DbConn::open_memory().unwrap(),
                "durable cursor schema authority regression",
            );
            let missing = "no such table: project_mailbox_deliveries";
            allow_absent_shared_schema(&*conn, missing)
                .expect("a genuinely pre-upgrade catalog can use the legacy fallback");
            conn.execute_raw(object).unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            let error = allow_absent_shared_schema(&*conn, missing)
                .expect_err("cursor authority survives even completely pruned event history");
            assert!(
                error
                    .to_string()
                    .contains("durable inbox delivery cursor state")
            );
            assert!(!is_missing_project_mailbox_table_error(&error.to_string()));
        }
    }

    #[test]
    fn legacy_schema_fallback_requires_a_readable_ledger_and_explicit_project_marker() {
        let conn = crate::guard_db_conn(
            DbConn::open_memory().unwrap(),
            "legacy delivery marker regression",
        );
        conn.execute_raw(
            "CREATE TABLE inbox_delivery_events (seq INTEGER PRIMARY KEY, agent_id INTEGER, kind TEXT);
             INSERT INTO inbox_delivery_events VALUES (1, NULL, 'to');",
        )
        .unwrap();
        assert!(
            fetch_project_mailbox_rows_from_conn(&*conn, 1, 1, None, 10, options())
                .unwrap()
                .is_empty()
        );
        for agent_id in [Some(0_i64), None] {
            conn.execute_sync(
                "UPDATE inbox_delivery_events SET agent_id = ?, kind = 'project'",
                &[agent_id.map_or(Value::Null, Value::BigInt)],
            )
            .unwrap();
            assert!(
                fetch_project_mailbox_rows_from_conn(&*conn, 1, 1, None, 10, options())
                    .unwrap_err()
                    .to_string()
                    .contains("retained project delivery events")
            );
        }
        // The event catalog entry is present but its contents cannot be
        // inspected. This is unavailable evidence, never an empty mailbox.
        conn.execute_raw(
            "ALTER TABLE inbox_delivery_events RENAME TO retained_events;
             CREATE TABLE inbox_delivery_events (seq INTEGER PRIMARY KEY);",
        )
        .unwrap();
        assert!(fetch_project_mailbox_rows_from_conn(&*conn, 1, 1, None, 10, options()).is_err());
    }

    #[test]
    fn delivery_receipt_report_refuses_malformed_state_without_overwriting_it() {
        for column in ["read_ts", "ack_ts"] {
            receipt_fixture(|conn| {
                add_reader_columns(conn);
                conn.execute_raw("INSERT INTO project_mailbox_receipts VALUES (100, 20, 42, 77)")
                    .unwrap();
                let receipt = project_mailbox_delivery_from_conn(conn, 100)
                    .unwrap()
                    .unwrap();
                let reader = receipt
                    .agents
                    .iter()
                    .find(|agent| agent.agent_id == 20)
                    .unwrap();
                assert_eq!((reader.read_ts, reader.ack_ts), (Some(42), Some(77)));
                conn.execute_raw(&format!(
                    "UPDATE project_mailbox_receipts SET {column} = X'0102' WHERE agent_id = 20"
                ))
                .unwrap();
                let error = project_mailbox_delivery_from_conn(conn, 100)
                    .expect_err("malformed state must not be reported as NULL");
                assert!(error.to_string().contains("not an integer"));
                let rows = conn
                    .query_sync(
                        &format!(
                            "SELECT typeof({column}) AS storage_type FROM project_mailbox_receipts"
                        ),
                        &[],
                    )
                    .unwrap();
                assert_eq!(rows[0].get_named::<String>("storage_type").unwrap(), "blob");
            });
        }
    }

    #[test]
    fn receipt_verification_covers_the_last_sql_chunk_and_preserves_atomicity() {
        for ignore_last in [false, true] {
            receipt_fixture(|conn| {
                let last = 1000 + i64::try_from(MAX_IN_CLAUSE_ITEMS).unwrap();
                conn.execute_raw("BEGIN IMMEDIATE").unwrap();
                for message in 1000..=last {
                    conn.execute_sync(
                        "INSERT INTO messages (id, project_id, sender_id, created_ts) VALUES (?, 1, 10, 3000)",
                        &[Value::BigInt(message)],
                    )
                    .unwrap();
                    conn.execute_sync(
                        "INSERT INTO project_mailbox_deliveries VALUES (?, 1)",
                        &[Value::BigInt(message)],
                    )
                    .unwrap();
                }
                conn.execute_raw("COMMIT").unwrap();
                if ignore_last {
                    conn.execute_raw(&format!(
                        "CREATE TRIGGER ignore_last BEFORE UPDATE ON project_mailbox_receipts \
                         WHEN NEW.message_id = {last} BEGIN SELECT RAISE(IGNORE); END"
                    ))
                    .unwrap();
                }
                let ids: Vec<i64> = (1000..=last).collect();
                let result = mark_project_mailbox_read_batch_sync_conn(conn, 20, &ids);
                if ignore_last {
                    assert!(result.is_err());
                    assert!(
                        conn.query_sync("SELECT 1 FROM project_mailbox_receipts", &[])
                            .unwrap()
                            .is_empty()
                    );
                } else {
                    assert_eq!(result.unwrap().unwrap().message_ids.len(), ids.len());
                    assert!(
                        mark_project_mailbox_read_batch_sync_conn(conn, 20, &ids)
                            .unwrap()
                            .is_none()
                    );
                }
                assert_receipt_writer_released(conn);
            });
        }
    }

    fn test_conn() -> DbConn {
        let conn = DbConn::open_memory().expect("open in-memory db");
        conn.execute_raw(schema::PRAGMA_DB_INIT_SQL)
            .expect("apply PRAGMAs");
        let cx = asupersync::Cx::for_testing();
        let rt = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            schema::migrate_to_latest_base(&cx, &conn)
                .await
                .into_result()
                .expect("init schema migrations");
        });
        conn
    }

    fn insert(conn: &DbConn, sql: &str, params: &[Value]) -> i64 {
        conn.execute_sync(sql, params).expect("insert");
        conn.query_sync("SELECT last_insert_rowid() AS id", &[])
            .expect("last id")
            .into_iter()
            .next()
            .and_then(|row| row.get_named::<i64>("id").ok())
            .expect("row id")
    }

    fn agent(conn: &DbConn, project_id: i64, name: &str, inception_ts: i64) -> i64 {
        insert(
            conn,
            "INSERT INTO agents (project_id, name, program, model, task_description, \
             inception_ts, last_active_ts) VALUES (?, ?, 'test', 'test', '', ?, ?)",
            &[
                Value::BigInt(project_id),
                Value::Text(name.to_string()),
                Value::BigInt(inception_ts),
                Value::BigInt(inception_ts),
            ],
        )
    }

    fn project_message(conn: &DbConn, project_id: i64, sender_id: i64, created_ts: i64) -> i64 {
        let message_id = insert(
            conn,
            "INSERT INTO messages (project_id, sender_id, subject, body_md, importance, \
             ack_required, created_ts, recipients_json) \
             VALUES (?, ?, 'shared', 'body', 'normal', 1, ?, '{\"to\":[\"project:demo\"]}')",
            &[
                Value::BigInt(project_id),
                Value::BigInt(sender_id),
                Value::BigInt(created_ts),
            ],
        );
        conn.execute_sync(
            "INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts) \
             VALUES (?, ?, 'to', ?)",
            &[
                Value::BigInt(message_id),
                Value::BigInt(project_id),
                Value::BigInt(created_ts),
            ],
        )
        .expect("insert delivery");
        message_id
    }

    fn options() -> InboxFetchOptions<'static> {
        InboxFetchOptions {
            urgent_only: false,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::MetadataOnly,
        }
    }

    fn visible_ids(conn: &DbConn, project_id: i64, agent_id: i64) -> Vec<i64> {
        fetch_project_mailbox_rows_from_conn(conn, project_id, agent_id, None, 50, options())
            .expect("project mailbox rows")
            .into_iter()
            .map(|row| {
                assert_eq!(row.kind, PROJECT_MAILBOX_KIND);
                row.message.id.expect("message id")
            })
            .collect()
    }

    #[test]
    fn parses_only_mailbox_addresses() {
        assert_eq!(
            parse_project_mailbox_address("project:backend"),
            Some("backend")
        );
        assert_eq!(
            parse_project_mailbox_address("  project: /data/app "),
            Some("/data/app")
        );
        assert_eq!(parse_project_mailbox_address("project:"), Some(""));
        assert_eq!(
            parse_project_mailbox_address("project:backend#BlueLake"),
            None
        );
        assert_eq!(parse_project_mailbox_address("BlueLake"), None);
        assert_eq!(parse_project_mailbox_address("BlueLake@backend"), None);
        assert_eq!(project_mailbox_address("backend"), "project:backend");
    }

    #[test]
    fn visibility_follows_membership_registration_policy_and_direct_delivery() {
        let conn = test_conn();
        let project = insert(
            &conn,
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('demo', '/demo', 1)",
            &[],
        );
        let other_project = insert(
            &conn,
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('other', '/other', 1)",
            &[],
        );
        let sender = agent(&conn, project, "GreenCastle", 100);
        let reader = agent(&conn, project, "BlueLake", 100);
        let blocked = agent(&conn, project, "OrangeCreek", 100);
        let retired = agent(&conn, project, "RedStone", 100);
        let direct = agent(&conn, project, "PinkPond", 100);
        let late = agent(&conn, project, "PurpleHill", 5_000);
        let outsider = agent(&conn, other_project, "BlackRiver", 100);
        conn.execute_sync(
            "UPDATE agents SET contact_policy = 'block_all' WHERE id = ?",
            &[Value::BigInt(blocked)],
        )
        .expect("block_all");
        conn.execute_sync(
            "UPDATE agents SET retired_at = 900 WHERE id = ?",
            &[Value::BigInt(retired)],
        )
        .expect("retire");

        let message = project_message(&conn, project, sender, 1_000);
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?, ?, 'to')",
            &[Value::BigInt(message), Value::BigInt(direct)],
        )
        .expect("direct recipient");

        assert_eq!(visible_ids(&conn, project, reader), vec![message]);
        for hidden in [sender, blocked, retired, direct, late] {
            assert!(
                visible_ids(&conn, project, hidden).is_empty(),
                "agent {hidden} must not see the project delivery"
            );
        }
        assert!(
            visible_ids(&conn, other_project, outsider).is_empty(),
            "the other project has no delivery"
        );
        assert!(
            visible_ids(&conn, project, outsider).is_empty(),
            "naming the wrong project cannot widen visibility"
        );

        let delivery = project_mailbox_delivery_from_conn(&conn, message)
            .expect("delivery receipt")
            .expect("message has a project delivery");
        assert_eq!(delivery.kind, "to");
        assert_eq!(
            delivery
                .agents
                .iter()
                .map(|agent| agent.agent_id)
                .collect::<Vec<_>>(),
            vec![reader]
        );
    }

    #[test]
    fn deregistration_ledger_excludes_shared_mail_without_erasing_direct_history() {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'lifecycle','/lifecycle',0);
             INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES
             (1,1,'Sender','test','test',0,0),(2,1,'Active','test','test',0,0),
             (3,1,'Ended','test','test',0,0),(4,1,'Retired','test','test',0,0);
             INSERT INTO agent_deregistrations(agent_id,deregistered_at) VALUES(3,50);
             UPDATE agents SET retired_at=50 WHERE id=4;
             INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts,importance,ack_required) VALUES
             (100,1,1,'shared','shared body',100,'urgent',1),
             (101,1,1,'mixed','retained body',200,'high',1);
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES
             (100,1,'to',100),(101,1,'to',200);
             INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(101,3,'bcc');
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES(100,3,500,NULL);
             INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) VALUES
             (1,NULL,100,'project',100),(1,NULL,101,'project',200);",
        )
        .unwrap();
        let ended = conn
            .query_sync(
                "SELECT retired_at, contact_policy FROM agents WHERE id=3",
                &[],
            )
            .unwrap();
        assert_eq!(
            ended[0].get_named::<Option<i64>>("retired_at").unwrap(),
            None
        );
        assert_eq!(
            ended[0].get_named::<String>("contact_policy").unwrap(),
            "auto"
        );
        assert_eq!(visible_ids(&conn, 1, 2), [101, 100]);
        for inactive in [3, 4] {
            assert_eq!(visible_ids(&conn, 1, inactive), Vec::<i64>::new());
            assert!(
                reference_project_mailbox_rows_from_conn(&conn, 1, inactive, None, 50, options())
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                project_mailbox_inbox_counts_from_conn(&conn, 1, inactive, 1_000).unwrap(),
                ProjectMailboxInboxCounts::default()
            );
            let (sql, params) = visible_receipt_query(inactive, 100);
            assert!(conn.query_sync(&sql, &params).unwrap().is_empty());
            assert_eq!(
                crate::sync::inbox::oldest_unread_shared(&conn, 1, inactive, None, 50).unwrap(),
                Vec::<(i64, Option<i64>)>::new()
            );
            assert_eq!(
                mark_project_mailbox_read_batch_sync_conn(&conn, inactive, &[100, 101]).unwrap(),
                None
            );
        }
        assert_eq!(
            project_inbox_unread_counts_from_conn(&conn, 1).unwrap(),
            HashMap::from([(2, 2), (3, 1)]),
            "only the retained explicit delivery contributes to the ended agent's unread count"
        );
        assert_eq!(
            project_mailbox_inbox_counts_from_conn(&conn, 1, 2, 1_000).unwrap(),
            ProjectMailboxInboxCounts {
                unread: 2,
                urgent: 2,
                ack_required: 2,
                ack_overdue: 2,
            }
        );
        for message in [100, 101] {
            let delivery = project_mailbox_delivery_from_conn(&conn, message)
                .unwrap()
                .unwrap();
            assert_eq!(
                delivery
                    .agents
                    .iter()
                    .map(|agent| agent.agent_id)
                    .collect::<Vec<_>>(),
                [2]
            );
        }
        let ended_inbox =
            crate::sync::fetch_inbox_rows_from_conn(&conn, 1, 3, false, false, false, None, 50)
                .unwrap();
        assert_eq!(ended_inbox.len(), 1);
        assert_eq!(ended_inbox[0].message.id, Some(101));
        assert_eq!(ended_inbox[0].message.body_md, "retained body");
        assert_eq!(ended_inbox[0].kind, "bcc");
        let ended_events =
            crate::sync::inbox_delivery_events_from_conn(&conn, 1, 3, None, 50).unwrap();
        assert_eq!(ended_events.events.len(), 1);
        assert_eq!(ended_events.events[0].message_id, 101);
        assert_eq!(ended_events.events[0].kind, "bcc");
        let active_events =
            crate::sync::inbox_delivery_events_from_conn(&conn, 1, 2, None, 50).unwrap();
        assert_eq!(active_events.events.len(), 2);
        assert!(
            active_events
                .events
                .iter()
                .all(|event| event.kind == PROJECT_MAILBOX_KIND)
        );

        // Unretirement restores an ordinary identity; it cannot remove the
        // separate permanent tombstone or manufacture receipts for that agent.
        conn.execute_raw("UPDATE agents SET retired_at=NULL WHERE id IN (3,4)")
            .unwrap();
        assert_eq!(visible_ids(&conn, 1, 4), [101, 100]);
        assert_eq!(visible_ids(&conn, 1, 3), Vec::<i64>::new());
        let receipts = conn
            .query_sync(
                "SELECT agent_id, read_ts, ack_ts FROM project_mailbox_receipts",
                &[],
            )
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].get_named::<i64>("agent_id").unwrap(), 3);
        assert_eq!(receipts[0].get_named::<i64>("read_ts").unwrap(), 500);
        assert_eq!(
            receipts[0].get_named::<Option<i64>>("ack_ts").unwrap(),
            None
        );
    }

    #[test]
    fn read_batch_records_only_visible_unread_receipts() {
        let conn = test_conn();
        let project = insert(
            &conn,
            "INSERT INTO projects (slug, human_key, created_at) VALUES ('demo', '/demo', 1)",
            &[],
        );
        let sender = agent(&conn, project, "GreenCastle", 100);
        let reader = agent(&conn, project, "BlueLake", 100);
        let first = project_message(&conn, project, sender, 1_000);
        let second = project_message(&conn, project, sender, 2_000);

        assert_eq!(
            mark_project_mailbox_read_batch_sync_conn(&conn, sender, &[first, second])
                .expect("sender batch"),
            None,
            "the sender has no receipt to record"
        );
        let batch = mark_project_mailbox_read_batch_sync_conn(&conn, reader, &[first, 99_999])
            .expect("reader batch")
            .expect("one receipt recorded");
        assert_eq!(batch.message_ids, vec![first]);
        assert_eq!(
            mark_project_mailbox_read_batch_sync_conn(&conn, reader, &[first])
                .expect("repeat batch"),
            None,
            "a second read is a no-op"
        );

        let mut unread = options();
        unread.unread_only = true;
        let rows = fetch_project_mailbox_rows_from_conn(&conn, project, reader, None, 50, unread)
            .expect("unread rows");
        assert_eq!(
            rows.iter()
                .map(|row| row.message.id.expect("id"))
                .collect::<Vec<_>>(),
            vec![second]
        );
        let rows =
            fetch_project_mailbox_rows_from_conn(&conn, project, reader, None, 50, options())
                .expect("all rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].message.id, Some(second), "newest first");
        assert_eq!(rows[1].read_ts, Some(batch.read_ts));
        assert_eq!(rows[1].ack_ts, None);
    }

    #[test]
    fn merge_keeps_one_newest_first_window() {
        let row = |id: i64, created_ts: i64, kind: &str| InboxRow {
            message: MessageRow {
                id: Some(id),
                created_ts,
                ..MessageRow::default()
            },
            kind: kind.to_string(),
            sender_name: String::new(),
            read_ts: None,
            ack_ts: None,
        };
        let merged = merge_inbox_rows(
            vec![row(4, 40, "to"), row(1, 10, "to")],
            vec![
                row(3, 30, PROJECT_MAILBOX_KIND),
                row(2, 20, PROJECT_MAILBOX_KIND),
            ],
            3,
        );
        assert_eq!(
            merged
                .iter()
                .map(|row| row.message.id.expect("id"))
                .collect::<Vec<_>>(),
            vec![4, 3, 2]
        );
        let direct_only = merge_inbox_rows(vec![row(1, 10, "to")], Vec::new(), 3);
        assert_eq!(direct_only.len(), 1);
    }

    #[test]
    fn empty_shared_project_uses_only_bounded_delivery_and_receipt_probes() {
        struct Observed<'a> {
            conn: &'a DbConn,
            statements: std::cell::RefCell<Vec<String>>,
        }
        impl crate::pool::SyncQuery for Observed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                self.statements.borrow_mut().push(sql.to_string());
                self.conn.query_sync(sql, params)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let conn = test_conn();
        let observed = Observed {
            conn: &conn,
            statements: std::cell::RefCell::new(Vec::new()),
        };
        assert!(
            fetch_project_mailbox_rows_from_conn(&observed, 1, 2, None, 20, options())
                .unwrap()
                .is_empty()
        );
        let statements = observed.statements.borrow();
        assert_eq!(statements.len(), 2);
        assert!(statements[0].contains("WHERE project_id = ? LIMIT 1"));
        assert!(statements[1].contains("project_mailbox_receipts LIMIT 0"));
        assert!(statements.iter().all(|sql| !sql.contains("JOIN")));
        drop(statements);
        #[cfg(target_pointer_width = "64")]
        assert!(
            fetch_project_mailbox_rows_from_conn(&observed, 1, 2, None, usize::MAX, options())
                .is_err()
        );
    }

    #[test]
    fn empty_delivery_probe_still_refuses_missing_receipt_authority() {
        let conn = test_conn();
        conn.execute_raw(
            "ALTER TABLE project_mailbox_receipts RENAME TO retained_project_receipts",
        )
        .unwrap();
        let error =
            fetch_project_mailbox_rows_from_conn(&conn, 1, 2, None, 20, options()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("incomplete project mailbox schema")
        );
        assert_eq!(
            conn.query_sync(
                "SELECT name FROM sqlite_master WHERE name = 'retained_project_receipts'",
                &[]
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn paged_shared_inbox_matches_join_for_every_filter_and_body_policy() {
        let conn = shared_reader_fixture(32);
        for flags in 0..8 {
            for since in [None, Some(16_000)] {
                for overdue in [None, Some(24_000)] {
                    for topic in [None, Some("HANDOFFS"), Some("É"), Some("missing")] {
                        for limit in [0, 1, 7, 100] {
                            for body_policy in
                                [InboxBodyPolicy::Full, InboxBodyPolicy::MetadataOnly]
                            {
                                let filters = InboxFetchOptions {
                                    urgent_only: flags & 1 != 0,
                                    unread_only: flags & 2 != 0,
                                    ack_required_only: flags & 4 != 0,
                                    ack_overdue_before: overdue,
                                    topic,
                                    body_policy,
                                };
                                let expected = reference_project_mailbox_rows_from_conn(
                                    &conn, 1, 2, since, limit, filters,
                                )
                                .unwrap();
                                let actual = fetch_project_mailbox_rows_from_conn(
                                    &conn, 1, 2, since, limit, filters,
                                )
                                .unwrap();
                                assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                            }
                        }
                    }
                }
            }
        }
    }

    fn shared_reader_fixture(count: i64) -> DbConn {
        let conn = test_conn();
        conn.execute_raw(
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES
            (1,'shared-one','/shared-one',0),(2,'shared-two','/shared-two',0);
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES
            (1,1,'BlueLake','test','test',0,0),(2,1,'GreenStone','test','test',0,0),
            (3,1,'RedFox','test','test',0,0)",
        )
        .unwrap();
        seed_shared_reader(&conn, 1, count);
        conn
    }

    fn seed_shared_reader(conn: &DbConn, first: i64, last: i64) {
        conn.execute_raw("BEGIN").unwrap();
        for start in (first..=last).step_by(128) {
            let end = (start + 127).min(last);
            let messages = (start..=end)
                .map(|id| {
                    format!(
                        "({id},1,{},'subject-{id}','body-{id}',{},'{}',{},'{}')",
                        if id % 5 == 0 { 2 } else { 1 },
                        id * 1000,
                        ["normal", "high", "urgent", "low"][usize::try_from(id % 4).unwrap()],
                        i64::from(id % 3 != 0),
                        ["Handoffs", "other", "é", "É"][usize::try_from(id % 4).unwrap()]
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,
                created_ts,importance,ack_required,topic) VALUES {messages}"
            ))
            .unwrap();
            // Deliberately different delivery timestamps: message creation is
            // the inbox ordering authority, including reconstructed mailboxes.
            let deliveries = (start..=end)
                .map(|id| format!("({id},1,'to',{})", 1_000_000 - id))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO project_mailbox_deliveries
                (message_id,project_id,kind,delivered_ts) VALUES {deliveries}"
            ))
            .unwrap();
            let receipts = (start..=end)
                .map(|id| {
                    format!(
                        "({id},2,{},{})",
                        if id % 3 == 0 { "2000" } else { "NULL" },
                        if id % 4 == 0 { "3000" } else { "NULL" }
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO project_mailbox_receipts
                (message_id,agent_id,read_ts,ack_ts) VALUES {receipts}"
            ))
            .unwrap();
            let direct = (start..=end)
                .filter(|id| id % 7 == 0)
                .map(|id| format!("({id},2,'bcc')"))
                .collect::<Vec<_>>()
                .join(",");
            if !direct.is_empty() {
                conn.execute_raw(&format!(
                    "INSERT INTO message_recipients(message_id,agent_id,kind)
                    VALUES {direct}"
                ))
                .unwrap();
            }
        }
        conn.execute_raw("COMMIT").unwrap();
    }

    #[test]
    fn shared_inbox_finishes_large_timestamp_ties_and_skips_invisible_pages() {
        let conn = shared_reader_fixture(600);
        // Receipts are written while every delivery is still valid: since
        // 8f8ae34f a shared receipt write RAISEs unless its message has a
        // delivery in the message's own project. Then 599's delivery and 598's
        // message move to project 2, leaving two invisible candidates.
        conn.execute_raw(
            "UPDATE messages SET created_ts=1000;
            UPDATE project_mailbox_receipts SET read_ts=1 WHERE message_id>300;
            UPDATE project_mailbox_deliveries SET project_id=2 WHERE message_id=599;
            UPDATE messages SET project_id=2 WHERE id=598;
            UPDATE agents SET inception_ts=1000 WHERE id=2",
        )
        .unwrap();
        for filters in [
            options(),
            InboxFetchOptions {
                unread_only: true,
                ..options()
            },
        ] {
            let expected =
                reference_project_mailbox_rows_from_conn(&conn, 1, 2, None, 50, filters).unwrap();
            let actual =
                fetch_project_mailbox_rows_from_conn(&conn, 1, 2, None, 50, filters).unwrap();
            assert_eq!(actual.len(), 50);
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        }
    }

    #[test]
    fn shared_inbox_pages_ten_thousand_deliveries_without_materializing_history() {
        struct Observed<'a> {
            conn: &'a DbConn,
            calls: std::cell::RefCell<Vec<(String, Vec<Value>, usize)>>,
        }
        impl crate::pool::SyncQuery for Observed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                let rows = self.conn.query_sync(sql, params)?;
                if sql.contains("FROM project_mailbox_receipts WHERE agent_id = ?")
                    || sql.contains("FROM message_recipients WHERE agent_id = ?")
                {
                    let plans = self
                        .conn
                        .query_sync(&format!("EXPLAIN QUERY PLAN {sql}"), params)?;
                    let details = plans
                        .iter()
                        .map(|row| row.get_as::<String>(3).unwrap())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        details.contains("INDEX") && details.contains("agent"),
                        "{details}: {sql}"
                    );
                    // The plan calls a two-column range a SCAN of its index.
                    // Check the actual program: one index seek, and a walk
                    // only on the engine's path for a key that is no integer,
                    // which sits behind a type check.
                    let program = self.conn.query_sync(&format!("EXPLAIN {sql}"), params)?;
                    let opcodes = program
                        .iter()
                        .map(|row| row.get_as::<String>(1).unwrap())
                        .collect::<Vec<_>>();
                    assert_eq!(
                        opcodes
                            .iter()
                            .filter(|opcode| opcode.as_str() == "SeekGE")
                            .count(),
                        1,
                        "one index seek must find the page's receipts: {opcodes:?}"
                    );
                    let guard = opcodes.iter().position(|opcode| opcode == "IsType");
                    assert!(
                        opcodes.iter().enumerate().all(|(at, opcode)| {
                            !matches!(opcode.as_str(), "Rewind" | "Last")
                                || guard.is_some_and(|guard| guard < at)
                        }),
                        "receipt lookup must not start a table/index history walk: {opcodes:?}"
                    );
                }
                self.calls
                    .borrow_mut()
                    .push((sql.into(), params.to_vec(), rows.len()));
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let conn = shared_reader_fixture(10_000);
        let observed = Observed {
            conn: &conn,
            calls: std::cell::RefCell::new(Vec::new()),
        };
        let actual =
            fetch_project_mailbox_rows_from_conn(&observed, 1, 2, None, 50, options()).unwrap();
        let expected =
            reference_project_mailbox_rows_from_conn(&conn, 1, 2, None, 50, options()).unwrap();
        assert_eq!(actual.len(), 50);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        let calls = observed.calls.borrow();
        for table in ["project_mailbox_receipts", "message_recipients"] {
            let lookup = format!("FROM {table} WHERE agent_id = ?");
            assert!(
                calls.iter().any(|(sql, _, _)| sql.contains(&lookup)),
                "the plan check never saw a lookup in {table}"
            );
        }
        assert!(calls.iter().all(|(sql, params, rows)| !sql.contains("JOIN")
            && params.len() <= 129
            && *rows <= 128));
        let pages: Vec<_> = calls
            .iter()
            .filter(|(sql, _, _)| sql.contains("ORDER BY created_ts DESC, id DESC LIMIT 128"))
            .collect();
        assert_eq!(
            pages.len(),
            1,
            "a dense newest window must not walk historical deliveries"
        );
        for (sql, params, _) in pages {
            let plans = conn
                .query_sync(&format!("EXPLAIN QUERY PLAN {sql}"), params)
                .unwrap();
            let details = plans
                .iter()
                .map(|row| row.get_as::<String>(3).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                details.contains("SEARCH messages USING INDEX idx_messages_project_created"),
                "{details}"
            );
            assert!(!details.contains("TEMP B-TREE"), "{details}");
        }
    }

    #[test]
    fn mixed_direct_and_shared_inbox_preserves_one_ranked_window() {
        let conn = shared_reader_fixture(100);
        conn.execute_raw("UPDATE messages SET created_ts=((id * 17) % 101)*1000")
            .unwrap();
        let actual =
            crate::sync::fetch_inbox_rows_from_conn(&conn, 1, 2, false, false, false, None, 20)
                .unwrap();
        let mut expected: Vec<i64> = (1..=100).filter(|id| id % 5 != 0 || id % 7 == 0).collect();
        expected.sort_by_key(|id| std::cmp::Reverse(((id * 17) % 101, *id)));
        expected.truncate(20);
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        for row in actual {
            assert_eq!(
                row.kind,
                if row.message.id.unwrap() % 7 == 0 {
                    "bcc"
                } else {
                    PROJECT_MAILBOX_KIND
                }
            );
            assert_eq!(
                row.message.body_md,
                format!("body-{}", row.message.id.unwrap())
            );
        }
    }

    #[test]
    fn shared_inbox_snapshot_keeps_membership_body_and_receipts_consistent() {
        assert_shared_inbox_snapshot_race(false);
        assert_shared_inbox_snapshot_race(true);
    }

    fn assert_shared_inbox_snapshot_race(use_delivery_index: bool) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("shared-snapshot.sqlite3");
        let reader = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "shared reader",
        );
        reader.execute_raw(schema::PRAGMA_DB_INIT_SQL).unwrap();
        let cx = asupersync::Cx::for_testing();
        let rt = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            schema::migrate_to_latest_base(&cx, &*reader)
                .await
                .into_result()
                .unwrap();
        });
        reader
            .execute_raw(
                "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'one','/one',0);
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES
            (1,1,'BlueLake','test','test',0,0),(2,1,'GreenStone','test','test',0,0)",
            )
            .unwrap();
        seed_shared_reader(&reader, 1, 1);
        if use_delivery_index {
            // The one old shared message lies beyond the speculative header
            // page, so the unread read must reach the indexed fallback.
            reader.execute_raw("BEGIN IMMEDIATE").unwrap();
            for first in (2..=301).step_by(100) {
                let last = (first + 99).min(301);
                let rows = (first..=last)
                    .map(|id| format!("({id},1,1,'unrelated-{id}','unrelated body',{})", id * 1000))
                    .collect::<Vec<_>>()
                    .join(",");
                reader
                    .execute_raw(&format!(
                        "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                         VALUES {rows}"
                    ))
                    .unwrap();
            }
            reader.execute_raw("COMMIT").unwrap();
        }
        let writer = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "shared peer",
        );
        struct Racing<'a> {
            reader: &'a DbConn,
            writer: &'a DbConn,
            use_delivery_index: bool,
            committed: std::cell::Cell<bool>,
            header_pages: std::cell::Cell<usize>,
            delivery_pages: std::cell::Cell<usize>,
        }
        impl crate::pool::SyncQuery for Racing<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
                let rows = self.reader.query_sync(sql, params)?;
                let is_header = sql.contains("ORDER BY created_ts DESC, id DESC LIMIT 128");
                let is_delivery = sql == DELIVERY_PAGE_SQL;
                if is_header {
                    self.header_pages.set(self.header_pages.get() + 1);
                }
                if is_delivery {
                    self.delivery_pages.set(self.delivery_pages.get() + 1);
                }
                let inject = if self.use_delivery_index {
                    is_delivery
                } else {
                    is_header
                };
                if inject && !self.committed.replace(true) {
                    self.writer.execute_raw("BEGIN IMMEDIATE;
                        UPDATE agents SET retired_at=99 WHERE id=2;
                        UPDATE messages SET body_md='changed body' WHERE id=1;
                        UPDATE project_mailbox_receipts SET read_ts=100,ack_ts=101 WHERE message_id=1;
                        COMMIT")?;
                }
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.reader.execute_raw(sql)
            }
        }
        let race = Racing {
            reader: &reader,
            writer: &writer,
            use_delivery_index,
            committed: std::cell::Cell::new(false),
            header_pages: std::cell::Cell::new(0),
            delivery_pages: std::cell::Cell::new(0),
        };
        let filters = InboxFetchOptions {
            unread_only: use_delivery_index,
            body_policy: InboxBodyPolicy::Full,
            ..options()
        };
        let old = fetch_project_mailbox_rows_from_conn(&race, 1, 2, None, 20, filters).unwrap();
        assert!(race.committed.get());
        assert_eq!(
            (race.header_pages.get(), race.delivery_pages.get()),
            if use_delivery_index { (1, 1) } else { (1, 0) },
            "the peer commit must occur on the intended reader path"
        );
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].message.id, Some(1));
        assert_eq!(old[0].message.body_md, "body-1");
        assert_eq!((old[0].read_ts, old[0].ack_ts), (None, None));
        assert!(
            fetch_project_mailbox_rows_from_conn(&*reader, 1, 2, None, 20, filters)
                .unwrap()
                .is_empty()
        );
        writer
            .execute_raw("UPDATE agents SET retired_at=NULL WHERE id=2")
            .unwrap();
        if use_delivery_index {
            assert!(
                fetch_project_mailbox_rows_from_conn(&*reader, 1, 2, None, 20, filters)
                    .unwrap()
                    .is_empty(),
                "the next unread snapshot observes the committed read receipt"
            );
        }
        let current = fetch_project_mailbox_rows_from_conn(
            &*reader,
            1,
            2,
            None,
            20,
            InboxFetchOptions {
                unread_only: false,
                ..filters
            },
        )
        .unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].message.body_md, "changed body");
        assert_eq!(
            (current[0].read_ts, current[0].ack_ts),
            (Some(100), Some(101))
        );
    }

    #[test]
    #[ignore = "explicit same-invocation shared inbox 1k/10k scaling measurement"]
    fn shared_inbox_scaling_compares_live_join_at_both_history_sizes() {
        let conn = shared_reader_fixture(1_000);
        let mut medians = Vec::new();
        for count in [1_000, 10_000] {
            if count > 1_000 {
                seed_shared_reader(&conn, 1_001, count);
            }
            let mut candidate = Vec::new();
            let mut reference = Vec::new();
            for round in 0..5 {
                let new = || {
                    let start = std::time::Instant::now();
                    let rows =
                        fetch_project_mailbox_rows_from_conn(&conn, 1, 2, None, 50, options())
                            .unwrap();
                    (rows, start.elapsed().as_micros())
                };
                let old = || {
                    let start = std::time::Instant::now();
                    let rows =
                        reference_project_mailbox_rows_from_conn(&conn, 1, 2, None, 50, options())
                            .unwrap();
                    (rows, start.elapsed().as_micros())
                };
                let (actual, expected) = if round % 2 == 0 {
                    let a = new();
                    (a, old())
                } else {
                    let e = old();
                    (new(), e)
                };
                assert_eq!(format!("{:?}", actual.0), format!("{:?}", expected.0));
                candidate.push(actual.1);
                reference.push(expected.1);
            }
            candidate.sort_unstable();
            reference.sort_unstable();
            println!(
                "shared_deliveries={count} candidate_us={candidate:?} reference_us={reference:?}"
            );
            assert!(
                candidate[2] < reference[2],
                "new reader must beat the live join"
            );
            medians.push(candidate[2]);
        }
        assert!(
            medians[1] <= 2 * medians[0],
            "shared history still dominates page cost: {medians:?}"
        );
    }

    #[test]
    fn missing_tables_read_as_an_empty_mailbox() {
        let conn = DbConn::open_memory().expect("open in-memory db");
        assert!(
            fetch_project_mailbox_rows_from_conn(&conn, 1, 1, None, 10, options())
                .expect("missing tables are empty")
                .is_empty()
        );
        assert_eq!(
            project_mailbox_delivery_from_conn(&conn, 1).expect("missing tables"),
            None
        );
    }

    // ── One-delivery receipt queries: incumbent SQL and candidates (#436) ──

    /// The receipt lookup as it stood before #436; params `[viewer, message]`.
    fn incumbent_receipt_sql() -> String {
        format!(
            "SELECT pr.read_ts AS read_ts, pr.ack_ts AS ack_ts \
             FROM project_mailbox_deliveries d \
             JOIN messages m ON m.id = d.message_id \
             JOIN agents viewer ON viewer.id = ? \
             LEFT JOIN project_mailbox_receipts pr \
                    ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
             WHERE d.message_id = ? AND {VISIBLE_TO_VIEWER_SQL}"
        )
    }

    /// The per-message receipt report before #436; params `[message]`.
    fn incumbent_report_sql() -> String {
        format!(
            "SELECT viewer.id AS agent_id, viewer.name AS agent_name, \
                    pr.read_ts AS read_ts, pr.ack_ts AS ack_ts \
             FROM project_mailbox_deliveries d \
             JOIN messages m ON m.id = d.message_id \
             JOIN agents viewer ON viewer.project_id = d.project_id \
             LEFT JOIN project_mailbox_receipts pr \
                    ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
             WHERE d.message_id = ? AND {VISIBLE_TO_VIEWER_SQL} \
             ORDER BY viewer.name COLLATE NOCASE, viewer.id"
        )
    }

    type ReceiptRows = Vec<(Option<i64>, Option<i64>)>;
    type ReportRows = Vec<(i64, String, Option<i64>, Option<i64>)>;

    fn receipt_rows(conn: &DbConn, sql: &str, viewer: i64, message: i64) -> ReceiptRows {
        conn.query_sync(sql, &[Value::BigInt(viewer), Value::BigInt(message)])
            .unwrap()
            .iter()
            .map(|row| {
                (
                    receipt_timestamp(row, "read_ts").unwrap(),
                    receipt_timestamp(row, "ack_ts").unwrap(),
                )
            })
            .collect()
    }

    fn report_rows(conn: &DbConn, sql: &str, message: i64) -> ReportRows {
        conn.query_sync(sql, &[Value::BigInt(message)])
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.get_named::<i64>("agent_id").unwrap(),
                    row.get_named::<String>("agent_name").unwrap(),
                    receipt_timestamp(row, "read_ts").unwrap(),
                    receipt_timestamp(row, "ack_ts").unwrap(),
                )
            })
            .collect()
    }

    /// `viewers` agents (ids 2..) in project 1, where agent 1 sends
    /// `deliveries` project deliveries; viewer 2 holds a receipt on each, and
    /// every seventh message is also a BCC to the last viewer.
    fn scaled_mailbox(viewers: i64, deliveries: i64) -> DbConn {
        use std::fmt::Write as _;
        let conn = test_conn();
        let mut sql = String::from(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'p', '/p', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) VALUES ",
        );
        for id in 1..=viewers + 1 {
            let separator = if id == 1 { "" } else { ", " };
            let _ = write!(sql, "{separator}({id}, 1, 'Agent{id}', 't', 't', 0, 0)");
        }
        let rows = |sql: &mut String, table: &str, row: &dyn Fn(i64) -> Option<String>| {
            let mut first = true;
            for id in 1..=deliveries {
                if let Some(values) = row(id) {
                    let _ = write!(sql, "{}{values}", if first { table } else { ", " });
                    first = false;
                }
            }
            if !first {
                sql.push(';');
            }
        };
        sql.push(';');
        rows(
            &mut sql,
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts, importance) VALUES ",
            &|id| Some(format!("({id}, 1, 1, 's', '', {id}, 'normal')")),
        );
        rows(
            &mut sql,
            "INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts) VALUES ",
            &|id| Some(format!("({id}, 1, 'to', {id})")),
        );
        rows(
            &mut sql,
            "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts) VALUES ",
            &|id| Some(format!("({id}, 2, {}, NULL)", id + 1)),
        );
        let last = viewers + 1;
        rows(
            &mut sql,
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts) VALUES ",
            &|id| (id % 7 == 0).then(|| format!("({id}, {last}, 'bcc', NULL)")),
        );
        conn.execute_raw(&sql).unwrap();
        conn
    }

    /// Three pages of deliveries, with every reason to skip one: read, sent by
    /// the viewer, direct as well, older than the viewer, another project's.
    fn mixed_mailbox() -> DbConn {
        let conn = scaled_mailbox(6, 300);
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (2, 'q', '/q', 0);
             INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts)
             VALUES (20, 2, 'Other', 't', 't', 0, 0);
             INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts, importance)
             VALUES (400, 2, 20, 's', '', 400, 'normal'), (401, 1, 20, 's', '', 1, 'normal');
             INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts)
             VALUES (400, 2, 'to', 400), (401, 1, 'to', 401);
             UPDATE project_mailbox_receipts SET read_ts = NULL, ack_ts = message_id
             WHERE message_id % 40 = 0;
             INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts)
             SELECT id, 3, id, NULL FROM messages WHERE id <= 260;
             UPDATE messages SET sender_id = 4 WHERE id % 3 = 0 AND id <= 300;
             UPDATE agents SET inception_ts = 150 WHERE id = 5;
             UPDATE agents SET contact_policy = 'Block_All' WHERE id = 6;",
        )
        .unwrap();
        conn
    }

    #[test]
    fn visible_shared_mail_and_its_counts_match_the_join_they_replaced() {
        let conn = mixed_mailbox();
        conn.execute_raw(
            "UPDATE messages SET importance = 'urgent' WHERE id % 5 = 0;
             UPDATE messages SET importance = 'high' WHERE id % 11 = 0;
             UPDATE messages SET ack_required = 1 WHERE id % 4 < 2;
             INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (7, 5);",
        )
        .unwrap();
        let ids: Vec<i64> = (0..=402).collect();
        let marks = vec!["?"; ids.len()].join(",");
        let joined = format!(
            "FROM project_mailbox_deliveries d \
             JOIN messages m ON m.id = d.message_id \
             JOIN agents viewer ON viewer.id = ? \
             LEFT JOIN project_mailbox_receipts pr \
                    ON pr.message_id = d.message_id AND pr.agent_id = viewer.id \
             WHERE d.message_id IN ({marks}) AND {VISIBLE_TO_VIEWER_SQL}"
        );
        let mut seen = 0;
        for viewer in [0, 1, 2, 3, 4, 5, 6, 7, 20] {
            let mut params = vec![Value::BigInt(viewer)];
            params.extend(ids.iter().copied().map(Value::BigInt));
            let expected: Vec<VisibleReceipt> = conn
                .query_sync(
                    &format!("SELECT d.message_id, pr.read_ts, pr.ack_ts {joined} ORDER BY 1"),
                    &params,
                )
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.get_as(0).unwrap(),
                        row.get_as(1).unwrap(),
                        row.get_as(2).unwrap(),
                    )
                })
                .collect();
            seen += expected.len();
            assert_eq!(visible_receipts(&conn, viewer, &ids).unwrap(), expected);

            for project in [1, 2] {
                let totals = format!(
                    "SELECT SUM(pr.read_ts IS NULL), \
                            SUM(pr.read_ts IS NULL AND m.importance IN ('urgent', 'high')), \
                            SUM(m.ack_required = 1 AND pr.ack_ts IS NULL), \
                            SUM(m.ack_required = 1 AND pr.ack_ts IS NULL AND m.created_ts < 90) \
                     {joined} AND d.project_id = {project}"
                );
                let totals = conn.query_sync(&totals, &params).unwrap();
                let total = |column: usize| -> usize {
                    let sum: Option<i64> = totals[0].get_as(column).unwrap();
                    usize::try_from(sum.unwrap_or(0)).unwrap()
                };
                assert_eq!(
                    project_mailbox_inbox_counts_from_conn(&conn, project, viewer, 90).unwrap(),
                    ProjectMailboxInboxCounts {
                        unread: total(0),
                        urgent: total(1),
                        ack_required: total(2),
                        ack_overdue: total(3),
                    },
                    "viewer {viewer}, project {project}"
                );
            }
        }
        assert!(seen > 500, "the fixture must show mail to viewers: {seen}");
    }

    #[test]
    fn oldest_unread_shared_mail_matches_the_visibility_rule_across_pages() {
        let conn = mixed_mailbox();
        let mut longest = 0;
        for viewer in [0, 1, 2, 3, 4, 5, 6, 7, 20] {
            for project in [1, 2] {
                for older_than in [None, Some(129), Some(0)] {
                    for limit in [0_usize, 1, 127, 128, 129, 1_000] {
                        let (sql, params) = reference_unread_visible_query(
                            viewer,
                            project,
                            older_than,
                            i64::try_from(limit).unwrap(),
                        );
                        let expected: Vec<(i64, Option<i64>)> = conn
                            .query_sync(&sql, &params)
                            .unwrap()
                            .iter()
                            .map(|row| {
                                (
                                    row.get_named("message_id").unwrap(),
                                    receipt_timestamp(row, "ack_ts").unwrap(),
                                )
                            })
                            .collect();
                        longest = longest.max(expected.len());
                        assert_eq!(
                            crate::sync::inbox::oldest_unread_shared(
                                &conn, project, viewer, older_than, limit,
                            )
                            .unwrap(),
                            expected,
                            "viewer {viewer}, project {project}, {older_than:?}, limit {limit}"
                        );
                    }
                }
            }
        }
        assert!(
            longest > 128,
            "the fixture must need a second page: {longest}"
        );
    }

    #[test]
    fn one_delivery_receipt_queries_match_the_incumbent() {
        let rich = resource_delivery_fixture();
        // A stale project receipt for a direct (BCC) recipient, and a receipt
        // with both timestamps.
        rich.execute_raw(
            "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts)
             VALUES (101, 8, 700, 800), (101, 3, 500, 600);",
        )
        .unwrap();
        let scaled = scaled_mailbox(6, 30);
        for (conn, messages, viewers) in [(&rich, 99..=103, 0..=9), (&scaled, 0..=31, 0..=8)] {
            for message in messages.clone() {
                assert_eq!(
                    report_rows(conn, &delivery_receipt_report_sql(), message),
                    report_rows(conn, &incumbent_report_sql(), message),
                    "message {message}"
                );
                for viewer in viewers.clone() {
                    let (sql, params) = visible_receipt_query(viewer, message);
                    assert_eq!(params, [Value::BigInt(viewer), Value::BigInt(message)]);
                    assert_eq!(
                        receipt_rows(conn, &sql, viewer, message),
                        receipt_rows(conn, &incumbent_receipt_sql(), viewer, message),
                        "viewer {viewer}, message {message}"
                    );
                }
            }
        }
    }

    /// Measurement for #436; run with `--ignored --nocapture`. The incumbent
    /// and the production queries run in the same process, alternating order.
    #[test]
    #[ignore = "measurement"]
    fn measure_one_delivery_receipt_queries() {
        use std::time::{Duration, Instant};
        fn median(samples: &mut [Duration]) -> f64 {
            samples.sort();
            samples[samples.len() / 2].as_secs_f64() * 1e3
        }
        for (viewers, deliveries) in [(2, 32), (127, 32), (2, 512), (127, 512), (127, 2048)] {
            let conn = scaled_mailbox(viewers, deliveries);
            let message = deliveries / 2;
            let receipts = [
                ("receipt incumbent", incumbent_receipt_sql()),
                ("receipt production", visible_receipt_sql()),
            ];
            let reports = [
                ("report incumbent", incumbent_report_sql()),
                ("report production", delivery_receipt_report_sql()),
            ];
            let mut samples: Vec<(&str, Vec<Duration>)> = receipts
                .iter()
                .chain(reports.iter())
                .map(|(name, _)| (*name, Vec::new()))
                .collect();
            for round in 0..15 {
                let mut order: Vec<usize> = (0..samples.len()).collect();
                if round % 2 == 1 {
                    order.reverse();
                }
                for index in order {
                    let start = Instant::now();
                    if index < receipts.len() {
                        // Viewer 3 has no receipt; viewer 2 has one.
                        receipt_rows(&conn, &receipts[index].1, 3, message);
                        receipt_rows(&conn, &receipts[index].1, 2, message);
                    } else {
                        report_rows(&conn, &reports[index - receipts.len()].1, message);
                    }
                    samples[index].1.push(start.elapsed());
                }
            }
            for (name, durations) in &mut samples {
                eprintln!(
                    "gh436 viewers={viewers} deliveries={deliveries} {name}: median {:.3} ms",
                    median(durations)
                );
            }
        }
    }
}
