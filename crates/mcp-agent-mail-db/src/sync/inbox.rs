//! Recipient-index-driven inbox reads (br-qctx4).
//!
//! Only one agent's receipt pages enter the read pipeline. Message headers
//! are loaded by primary key before applying filters, avoiding the engine's
//! history-sized join plans. Bodies and sender names are hydrated only for
//! the newest requested window. The caller supplies one read snapshot.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};

use asupersync::{CancelReason, Cx, Outcome};
use sqlmodel_core::{Error as SqlError, Row, Value};

use super::{InboxBodyPolicy, InboxFetchOptions};
use crate::error::DbError;
use crate::models::MessageRow;
use crate::pool::SyncQuery;
use crate::queries::{InboxRow, UNKNOWN_SENDER_DISPLAY};

pub const PAGE_SIZE: usize = 256;
/// Receipt pages carry no ORDER BY: with one, the pinned engine seeks on
/// `agent_id` alone and walks the agent's whole receipt history for every
/// page. [`receipt_page`] sorts the rows and proves a full page is the lowest
/// 256 IDs with an index count, re-reading it ordered when it is not.
pub const RECIPIENT_PAGE_SQL: &str = "SELECT message_id, kind, read_ts, ack_ts \
    FROM message_recipients WHERE agent_id = ? LIMIT 256";
pub const RECIPIENT_NEXT_SQL: &str = "SELECT message_id, kind, read_ts, ack_ts \
    FROM message_recipients WHERE agent_id = ? AND message_id > ? LIMIT 256";
pub const RECIPIENT_PAGE_COUNT_SQL: &str =
    "SELECT COUNT(*) AS n FROM message_recipients WHERE agent_id = ? AND message_id <= ?";
pub const RECIPIENT_NEXT_COUNT_SQL: &str = "SELECT COUNT(*) AS n FROM message_recipients \
    WHERE agent_id = ? AND message_id > ? AND message_id <= ?";
const RECIPIENT_PAGE_ORDERED_SQL: &str = "SELECT message_id, kind, read_ts, ack_ts \
    FROM message_recipients WHERE agent_id = ? ORDER BY message_id ASC LIMIT 256";
const RECIPIENT_NEXT_ORDERED_SQL: &str = "SELECT message_id, kind, read_ts, ack_ts \
    FROM message_recipients WHERE agent_id = ? AND message_id > ? \
    ORDER BY message_id ASC LIMIT 256";
pub const HEADER_COLUMNS: &str =
    "id, project_id, sender_id, created_ts, importance, ack_required, topic";

fn db_error(error: impl std::fmt::Display) -> DbError {
    DbError::Sqlite(error.to_string())
}

/// Cancellation belongs to each request, not to a process-global read gate.
/// Keep cleanup executable after cancellation so no read snapshot is left on
/// a reused connection. Checkpoints run between synchronous SQL statements.
pub struct CancellableRead<'a, C> {
    connection: &'a C,
    cx: &'a Cx,
    request_live: Option<&'a dyn Fn() -> bool>,
    interrupted: Cell<bool>,
}

impl<'a, C: SyncQuery> CancellableRead<'a, C> {
    pub(crate) const fn new(connection: &'a C, cx: &'a Cx) -> Self {
        Self {
            connection,
            cx,
            request_live: None,
            interrupted: Cell::new(false),
        }
    }

    pub(crate) const fn with_request_liveness(
        mut self,
        request_live: &'a dyn Fn() -> bool,
    ) -> Self {
        self.request_live = Some(request_live);
        self
    }

    fn checkpoint(&self) -> Result<(), SqlError> {
        if self.cx.checkpoint().is_err() || self.request_live.is_some_and(|live| !live()) {
            self.interrupted.set(true);
            Err(SqlError::Cancelled)
        } else {
            Ok(())
        }
    }

    // Cursor reads retain their typed expired/ahead errors alongside ordinary
    // database failures; cancellation must not erase those when the request
    // is still live or turn an interrupted read into a database error.
    pub(crate) fn finish<T, E>(&self, result: Result<T, E>) -> Outcome<T, E> {
        if self.interrupted.get() || self.checkpoint().is_err() {
            return Outcome::Cancelled(
                self.cx.cancel_reason().unwrap_or_else(|| {
                    CancelReason::user("mailbox read request is no longer live")
                }),
            );
        }
        match result {
            Ok(value) => Outcome::Ok(value),
            Err(error) => Outcome::Err(error),
        }
    }
}

impl<C: SyncQuery> SyncQuery for CancellableRead<'_, C> {
    fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, SqlError> {
        self.checkpoint()?;
        let started = crate::tracking::query_timer();
        let result = self.connection.query_sync(sql, params);
        crate::tracking::record_query(sql, crate::tracking::elapsed_us(started));
        let rows = result?;
        self.checkpoint()?;
        Ok(rows)
    }

    fn execute_raw(&self, sql: &str) -> Result<(), SqlError> {
        if sql != "RELEASE SAVEPOINT am_inbox_read" {
            self.checkpoint()?;
        }
        self.connection.execute_raw(sql)
    }
}

struct ReadSnapshot<'a, C: SyncQuery> {
    conn: &'a C,
    active: bool,
}

impl<C: SyncQuery> Drop for ReadSnapshot<'_, C> {
    fn drop(&mut self) {
        if self.active {
            // Release only our nested read scope, never the caller's transaction.
            let _ = self.conn.execute_raw("RELEASE SAVEPOINT am_inbox_read");
        }
    }
}

pub fn with_snapshot<C: SyncQuery, T>(
    conn: &C,
    read: impl FnOnce() -> Result<T, DbError>,
) -> Result<T, DbError> {
    conn.execute_raw("SAVEPOINT am_inbox_read")
        .map_err(db_error)?;
    let mut snapshot = ReadSnapshot { conn, active: true };
    let result = read();
    conn.execute_raw("RELEASE SAVEPOINT am_inbox_read")
        .map_err(db_error)?;
    snapshot.active = false;
    result
}

/// Table and projection are internal constants, never user input. Keep these
/// lookups free of secondary-index predicates: a project/topic predicate can
/// make the pinned planner choose an index scan over the entire project.
#[must_use]
pub fn lookup_query(table: &str, columns: &str, ids: &[i64]) -> (String, Vec<Value>) {
    debug_assert!(!ids.is_empty() && ids.len() <= PAGE_SIZE);
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    (
        format!("SELECT {columns} FROM {table} WHERE id IN ({placeholders})"),
        ids.iter().copied().map(Value::BigInt).collect(),
    )
}

#[derive(Clone)]
struct Receipt {
    kind: String,
    read_ts: Option<i64>,
    ack_ts: Option<i64>,
}

/// The newest inbox rows kept so far, ordered by `(created_ts, id)`.
type NewestWindow = BTreeMap<(i64, i64), Receipt>;

fn query(conn: &impl SyncQuery, sql: &str, params: &[Value]) -> Result<Vec<Row>, DbError> {
    conn.query_sync(sql, params).map_err(db_error)
}

pub(super) fn fetch_direct(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_direct_with_policy(conn, project_id, agent_id, since_ts, limit, options, false)
}

pub(super) fn fetch_direct_with_policy(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    candidates_only: bool,
) -> Result<Vec<InboxRow>, DbError> {
    i64::try_from(limit).map_err(|_| DbError::invalid("limit", "limit exceeds i64::MAX"))?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let walked = match newest_first_budget(conn, agent_id, limit, options)? {
        Some(budget) => {
            newest_first_window(conn, project_id, agent_id, since_ts, limit, options, budget)?
        }
        None => None,
    };
    let newest = match walked {
        Some(newest) => newest,
        None => receipt_window(conn, project_id, agent_id, since_ts, limit, options)?,
    };
    hydrate(
        conn,
        project_id,
        newest,
        options.body_policy,
        candidates_only,
    )
}

/// Direct inboxes that span more than one receipt page (`PAGE_SIZE`) may try
/// the newest-first walk (br-kp1in.40).
const NEWEST_FIRST_MIN_INBOX: i64 = 256;
/// Bound speculation independently of the cached receipt count. The increasing
/// page charge in `newest_first_window` permits at most eight 128-header pages
/// with this budget before exact receipt fallback. This leaves room for
/// moderately interleaved mail without letting an inflated hint justify
/// walking the whole project's history.
const NEWEST_FIRST_MAX_WORK: i64 = 4096;
pub const INBOX_STATS_HINT_SQL: &str = "SELECT total_count FROM inbox_stats WHERE agent_id = ?";
const INBOX_RECEIPT_SIZE_PROBE_SQL: &str =
    "SELECT message_id FROM message_recipients WHERE agent_id = ? LIMIT 256";

/// Without a read/ACK-state filter the receipt scan reads one receipt and one
/// header per inbox row, so its cost grows with the whole inbox. Walking the
/// project's newest headers costs the same per row read but can stop once
/// the window is complete, which pays when the agent receives a good share
/// of the project's recent mail. `inbox_stats` only chooses the plan and limits
/// the walk to a quarter of its receipt-count hint, subject to an independent
/// work ceiling. Both plans are exact; an overstated count can waste only
/// bounded speculation before the receipt scan. Missing or understated
/// counts must not make an unfiltered five-message read scan a large inbox
/// (GH#374): a bounded receipt probe can establish eligibility without
/// rebuilding the hint or counting history. Read/ACK-state filters keep the
/// receipt scan: it skips their header lookups, while their rows can sit
/// anywhere in history.
fn newest_first_budget(
    conn: &impl SyncQuery,
    agent_id: i64,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Option<usize>, DbError> {
    if options.unread_only || options.ack_required_only || options.ack_overdue_before.is_some() {
        return Ok(None);
    }
    let total = match conn.query_sync(INBOX_STATS_HINT_SQL, &[Value::BigInt(agent_id)]) {
        Ok(rows) => rows
            .first()
            .map(|row| row.get_named::<i64>("total_count"))
            .transpose()
            .map_err(db_error)?,
        Err(error) if super::is_missing_inbox_stats_table_error(&error.to_string()) => None,
        Err(error) => return Err(db_error(error)),
    };
    let wanted = i64::try_from(limit).unwrap_or(i64::MAX);
    if let Some(total) = total.filter(|total| *total >= NEWEST_FIRST_MIN_INBOX) {
        if wanted.saturating_mul(4) > total {
            return Ok(None);
        }
        return Ok(usize::try_from((total / 4).min(NEWEST_FIRST_MAX_WORK)).ok());
    }
    // The probe proves only a lower bound of PAGE_SIZE receipts. Restrict its
    // use to small windows, keeping the existing quarter-inbox work budget.
    // A dense inbox finishes in the first header page; a sparse one falls
    // back after that page rather than trusting its partial selection.
    if limit > PAGE_SIZE / 4 {
        return Ok(None);
    }
    let receipts = query(
        conn,
        INBOX_RECEIPT_SIZE_PROBE_SQL,
        &[Value::BigInt(agent_id)],
    )?;
    if receipts.len() > PAGE_SIZE {
        return Err(DbError::Internal(
            "inbox size probe exceeded its receipt bound".into(),
        ));
    }
    Ok((receipts.len() == PAGE_SIZE).then_some(PAGE_SIZE / 4))
}

/// A page's receipts as one index range read. IDs usually follow creation
/// time, so a header page spans few of the agent's other receipts; IDs that
/// do not (imported or re-elected mail) fill this bound instead. No ORDER BY:
/// with one, the pinned engine seeks on `agent_id` alone and walks the whole
/// inbox. Every row in range is used or the page falls back, so row order and
/// which rows a full read returns do not matter.
pub const RECIPIENT_RANGE_SQL: &str = "SELECT message_id, kind, read_ts, ack_ts \
    FROM message_recipients WHERE agent_id = ? AND message_id >= ? AND message_id <= ? \
    LIMIT 256";
const RECIPIENT_RANGE_LIMIT: usize = 2 * SHARED_PAGE_SIZE;

/// The agent's receipts for one page of candidate headers, and the number of
/// receipt rows read. Rows outside the candidates belong to other pages or
/// were filtered there; each page reads its own range.
fn page_receipts(
    conn: &impl SyncQuery,
    agent_id: i64,
    candidates: &HashMap<i64, i64>,
) -> Result<(Vec<(i64, Receipt)>, usize), DbError> {
    let (Some(low), Some(high)) = (
        candidates.keys().copied().min(),
        candidates.keys().copied().max(),
    ) else {
        return Ok((Vec::new(), 0));
    };
    let mut rows = query(
        conn,
        RECIPIENT_RANGE_SQL,
        &[
            Value::BigInt(agent_id),
            Value::BigInt(low),
            Value::BigInt(high),
        ],
    )?;
    // A full read may have cut off rows of this page: use key batches.
    if rows.len() >= RECIPIENT_RANGE_LIMIT {
        let ids: Vec<i64> = candidates.keys().copied().collect();
        rows = keyed_receipt_rows(
            conn,
            "message_recipients",
            "message_id, kind, read_ts, ack_ts",
            &ids,
            agent_id,
        )?;
    }
    let read = rows.len();
    let mut out = Vec::new();
    for row in rows {
        let id = row.get_named::<i64>("message_id").map_err(db_error)?;
        if !candidates.contains_key(&id) {
            continue;
        }
        out.push((
            id,
            Receipt {
                kind: row.get_named("kind").map_err(db_error)?,
                read_ts: row.get_named("read_ts").map_err(db_error)?,
                ack_ts: row.get_named("ack_ts").map_err(db_error)?,
            },
        ));
    }
    Ok((out, read))
}

/// The newest window from the project's headers, newest first, or `None` once
/// `budget` rows have been read without completing it. Only header filters
/// apply here; [`newest_first_budget`] keeps read/ACK-state filters off it.
/// Keep the conservative increasing page charge: page `k` costs `k` pages.
/// Timestamp-range seeks avoid revisiting newer timestamps, but a long run
/// of equal timestamps still incurs the boundary OFFSET. This retains the
/// existing speculation ceiling and exact fallback policy.
fn newest_first_window(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    budget: usize,
) -> Result<Option<NewestWindow>, DbError> {
    if options.unread_only || options.ack_required_only || options.ack_overdue_before.is_some() {
        return Err(DbError::Internal(
            "read/ACK-state filters need the receipt scan".into(),
        ));
    }
    let mut newest = NewestWindow::new();
    let mut ceiling = None;
    let mut skip_at_ceiling = 0_i64;
    let mut work = 0_usize;
    let mut pages = 0_usize;
    loop {
        let (sql, params) = shared_page_query(project_id, ceiling, skip_at_ceiling);
        let rows = query(conn, &sql, &params)?;
        if rows.len() > SHARED_PAGE_SIZE {
            return Err(DbError::Internal(
                "direct inbox header page exceeded its bound".into(),
            ));
        }
        let finished = rows.len() < SHARED_PAGE_SIZE;
        pages += 1;
        work = work.saturating_add(pages.saturating_mul(SHARED_PAGE_SIZE));
        let mut last_ts = ceiling;
        let mut trailing_count = skip_at_ceiling;
        let mut candidates = HashMap::new();
        let mut lower_bound_reached = false;
        for row in rows {
            let id = row.get_named::<i64>("id").map_err(db_error)?;
            let created = row.get_named::<i64>("created_ts").map_err(db_error)?;
            if last_ts.is_some_and(|previous| created > previous) {
                return Err(DbError::Internal(
                    "direct inbox timestamps are not descending".into(),
                ));
            }
            if last_ts == Some(created) {
                trailing_count = trailing_count.checked_add(1).ok_or_else(|| {
                    DbError::Internal("direct inbox timestamp offset overflow".into())
                })?;
            } else {
                last_ts = Some(created);
                trailing_count = 1;
            }
            if since_ts.is_some_and(|ts| created <= ts) {
                lower_bound_reached = true;
                continue;
            }
            if row.get_named::<i64>("project_id").map_err(db_error)? != project_id {
                return Err(DbError::Internal(
                    "direct inbox returned a foreign project header".into(),
                ));
            }
            let importance = row.get_named::<String>("importance").map_err(db_error)?;
            let topic = row.get_named::<Option<String>>("topic").map_err(db_error)?;
            if (options.urgent_only && !matches!(importance.as_str(), "high" | "urgent"))
                || options.topic.is_some_and(|wanted| {
                    !topic
                        .as_deref()
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
                })
            {
                continue;
            }
            if candidates.insert(id, created).is_some() {
                return Err(DbError::Internal("duplicate direct inbox candidate".into()));
            }
        }
        let (receipts, read) = page_receipts(conn, agent_id, &candidates)?;
        work = work.saturating_add(read);
        for (id, receipt) in receipts {
            let key = (candidates[&id], id);
            if newest.len() < limit || newest.first_key_value().is_some_and(|(old, _)| key > *old) {
                newest.insert(key, receipt);
                if newest.len() > limit {
                    newest.pop_first();
                }
            }
        }
        // Finish the boundary timestamp even after collecting `limit` rows.
        // Retain the conservative complete-timestamp cutoff for this window.
        let window_complete = newest.len() == limit
            && newest
                .first_key_value()
                .is_some_and(|((oldest, _), _)| last_ts.is_some_and(|last| last < *oldest));
        if finished || lower_bound_reached || window_complete {
            return Ok(Some(newest));
        }
        if work >= budget {
            return Ok(None);
        }
        ceiling = last_ts;
        skip_at_ceiling = trailing_count;
    }
}

/// The agent's next receipt page after `after`, ascending by message ID. An
/// unordered page shorter than `PAGE_SIZE` already holds every remaining
/// receipt. A full one is used only when the index count over its ID range
/// equals its size, i.e. it is exactly the lowest remaining IDs; under a plan
/// that returns rows in any other order the page is re-read with ORDER BY.
pub fn receipt_page(
    conn: &impl SyncQuery,
    agent_id: i64,
    after: Option<i64>,
) -> Result<Vec<(i64, Row)>, DbError> {
    let (sql, count_sql, ordered_sql, mut params) = match after {
        None => (
            RECIPIENT_PAGE_SQL,
            RECIPIENT_PAGE_COUNT_SQL,
            RECIPIENT_PAGE_ORDERED_SQL,
            vec![Value::BigInt(agent_id)],
        ),
        Some(id) => (
            RECIPIENT_NEXT_SQL,
            RECIPIENT_NEXT_COUNT_SQL,
            RECIPIENT_NEXT_ORDERED_SQL,
            vec![Value::BigInt(agent_id), Value::BigInt(id)],
        ),
    };
    let page = keyed_by_message_id(query(conn, sql, &params)?)?;
    let Some(&(max, _)) = page.last().filter(|_| page.len() == PAGE_SIZE) else {
        return Ok(page);
    };
    params.push(Value::BigInt(max));
    let counted = query(conn, count_sql, &params)?
        .first()
        .map(|row| row.get_named::<i64>("n"))
        .transpose()
        .map_err(db_error)?;
    if counted.and_then(|n| usize::try_from(n).ok()) == Some(page.len()) {
        return Ok(page);
    }
    params.pop();
    keyed_by_message_id(query(conn, ordered_sql, &params)?)
}

fn keyed_by_message_id(rows: Vec<Row>) -> Result<Vec<(i64, Row)>, DbError> {
    if rows.len() > PAGE_SIZE {
        return Err(DbError::Internal(
            "inbox recipient page exceeded its bound".into(),
        ));
    }
    let mut page = rows
        .into_iter()
        .map(|row| Ok((row.get_named::<i64>("message_id").map_err(db_error)?, row)))
        .collect::<Result<Vec<_>, DbError>>()?;
    page.sort_unstable_by_key(|(id, _)| *id);
    Ok(page)
}

/// The newest window from every one of the agent's receipts.
fn receipt_window(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<NewestWindow, DbError> {
    let mut after = None;
    let mut newest = NewestWindow::new();
    // Receipts that passed the read/ACK filters, awaiting one header lookup
    // of up to PAGE_SIZE IDs: one statement per page costs more than the
    // rows it returns when most receipts are filtered out.
    let mut pending: HashMap<i64, Receipt> = HashMap::new();
    loop {
        let rows = receipt_page(conn, agent_id, after)?;
        let finished = rows.len() < PAGE_SIZE;
        for (id, row) in rows {
            if after.is_some_and(|previous| id <= previous) {
                return Err(DbError::Internal(
                    "inbox recipient cursor did not advance".into(),
                ));
            }
            after = Some(id);
            let receipt = Receipt {
                kind: row.get_named("kind").map_err(db_error)?,
                read_ts: row.get_named("read_ts").map_err(db_error)?,
                ack_ts: row.get_named("ack_ts").map_err(db_error)?,
            };
            if (options.unread_only && receipt.read_ts.is_some())
                || ((options.ack_required_only || options.ack_overdue_before.is_some())
                    && receipt.ack_ts.is_some())
            {
                continue;
            }
            pending.insert(id, receipt);
            if pending.len() == PAGE_SIZE {
                admit_headers(
                    conn,
                    project_id,
                    since_ts,
                    limit,
                    options,
                    &mut pending,
                    &mut newest,
                )?;
            }
        }
        if finished {
            break;
        }
    }
    admit_headers(
        conn,
        project_id,
        since_ts,
        limit,
        options,
        &mut pending,
        &mut newest,
    )?;
    Ok(newest)
}

/// Looks up the headers of the pending receipts, applies the header filters
/// and keeps the newest `limit`. Missing message rows are orphan recipients,
/// excluded by the old inner join too; their receipts are dropped.
fn admit_headers(
    conn: &impl SyncQuery,
    project_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    pending: &mut HashMap<i64, Receipt>,
    newest: &mut NewestWindow,
) -> Result<(), DbError> {
    if pending.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = pending.keys().copied().collect();
    let (sql, params) = lookup_query("messages", HEADER_COLUMNS, &ids);
    for row in query(conn, &sql, &params)? {
        let id = row.get_named::<i64>("id").map_err(db_error)?;
        let receipt = pending.remove(&id).ok_or_else(|| {
            DbError::Internal("message lookup returned an unrequested inbox ID".into())
        })?;
        if row.get_named::<i64>("project_id").map_err(db_error)? != project_id {
            continue;
        }
        let created = row.get_named::<i64>("created_ts").map_err(db_error)?;
        let ack_required = row.get_named::<i64>("ack_required").map_err(db_error)?;
        let importance = row.get_named::<String>("importance").map_err(db_error)?;
        let topic = row.get_named::<Option<String>>("topic").map_err(db_error)?;
        if (options.urgent_only && !matches!(importance.as_str(), "high" | "urgent"))
            || (options.ack_required_only && ack_required != 1)
            || options
                .ack_overdue_before
                .is_some_and(|ts| ack_required != 1 || created >= ts)
            || since_ts.is_some_and(|ts| created <= ts)
            || options.topic.is_some_and(|wanted| {
                !topic
                    .as_deref()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
            })
        {
            continue;
        }
        let key = (created, id);
        if newest.len() < limit || newest.first_key_value().is_some_and(|(old, _)| key > *old) {
            newest.insert(key, receipt);
            if newest.len() > limit {
                newest.pop_first();
            }
        }
    }
    pending.clear();
    Ok(())
}

fn hydrate(
    conn: &impl SyncQuery,
    project_id: i64,
    newest: BTreeMap<(i64, i64), Receipt>,
    body_policy: InboxBodyPolicy,
    candidates_only: bool,
) -> Result<Vec<InboxRow>, DbError> {
    let expected = newest.len();
    let ids: Vec<i64> = newest.keys().rev().map(|(_, id)| *id).collect();
    let mut selected: HashMap<i64, (i64, Receipt)> = newest
        .into_iter()
        .map(|((created, id), receipt)| (id, (created, receipt)))
        .collect();
    let body = match body_policy {
        InboxBodyPolicy::Full => "body_md",
        InboxBodyPolicy::MetadataOnly => "'' AS body_md",
    };
    let columns = if candidates_only {
        "id, project_id, sender_id, NULL AS thread_id, NULL AS topic, '' AS subject, \
         '' AS body_md, importance, ack_required, created_ts, '[]' AS recipients_json, \
         '[]' AS attachments"
            .to_string()
    } else {
        format!(
            "id, project_id, sender_id, thread_id, topic, subject, {body}, \
             importance, ack_required, created_ts, recipients_json, attachments"
        )
    };
    let mut out = Vec::with_capacity(expected);
    for chunk in ids.chunks(PAGE_SIZE) {
        let (sql, params) = lookup_query("messages", &columns, chunk);
        for row in query(conn, &sql, &params)? {
            let id = row.get_named::<i64>("id").map_err(db_error)?;
            let (created, receipt) = selected.remove(&id).ok_or_else(|| {
                DbError::Internal("inbox hydration returned an unselected ID".into())
            })?;
            let message = MessageRow {
                id: Some(id),
                project_id: row.get_named("project_id").map_err(db_error)?,
                sender_id: row.get_named("sender_id").map_err(db_error)?,
                thread_id: row.get_named("thread_id").map_err(db_error)?,
                topic: row.get_named("topic").map_err(db_error)?,
                subject: row.get_named("subject").map_err(db_error)?,
                body_md: row.get_named("body_md").map_err(db_error)?,
                importance: row.get_named("importance").map_err(db_error)?,
                ack_required: row.get_named("ack_required").map_err(db_error)?,
                created_ts: row.get_named("created_ts").map_err(db_error)?,
                recipients_json: row.get_named("recipients_json").map_err(db_error)?,
                attachments: row.get_named("attachments").map_err(db_error)?,
            };
            if message.project_id != project_id || message.created_ts != created {
                return Err(DbError::Internal(
                    "inbox source changed inside its read snapshot".into(),
                ));
            }
            out.push(InboxRow {
                message,
                kind: receipt.kind,
                sender_name: UNKNOWN_SENDER_DISPLAY.to_string(),
                read_ts: receipt.read_ts,
                ack_ts: receipt.ack_ts,
            });
        }
    }
    if out.len() != expected {
        return Err(DbError::Internal(
            "selected inbox message disappeared inside its read snapshot".into(),
        ));
    }
    if candidates_only {
        out.sort_unstable_by_key(|row| std::cmp::Reverse((row.message.created_ts, row.message.id)));
        return Ok(out);
    }
    let mut senders: Vec<i64> = out.iter().map(|row| row.message.sender_id).collect();
    senders.sort_unstable();
    senders.dedup();
    let mut names = HashMap::new();
    for chunk in senders.chunks(PAGE_SIZE) {
        let (sql, params) = lookup_query("agents", "id, name", chunk);
        for row in query(conn, &sql, &params)? {
            names.insert(
                row.get_named::<i64>("id").map_err(db_error)?,
                row.get_named::<String>("name").map_err(db_error)?,
            );
        }
    }
    for row in &mut out {
        if let Some(name) = names.get(&row.message.sender_id) {
            row.sender_name.clone_from(name);
        }
    }
    out.sort_unstable_by_key(|row| std::cmp::Reverse((row.message.created_ts, row.message.id)));
    Ok(out)
}

/// Materialize only the final priority window after its byte preflight.
pub(super) fn hydrate_priority_rows(
    conn: &impl SyncQuery,
    project_id: i64,
    candidates: Vec<InboxRow>,
    body_policy: InboxBodyPolicy,
) -> Result<Vec<InboxRow>, DbError> {
    let mut newest = NewestWindow::new();
    for row in candidates {
        let id = row
            .message
            .id
            .ok_or_else(|| DbError::Internal("priority candidate has no ID".into()))?;
        newest.insert(
            (row.message.created_ts, id),
            Receipt {
                kind: row.kind,
                read_ts: row.read_ts,
                ack_ts: row.ack_ts,
            },
        );
    }
    hydrate(conn, project_id, newest, body_policy, false)
}

#[derive(Clone, Copy)]
enum DeliveryEventRecipient {
    Direct(i64),
    Shared(i64),
}

struct DeliveryEventKey {
    seq: i64,
    project_id: i64,
    agent_id: Option<i64>,
    message_id: i64,
    kind: String,
    delivered_ts: i64,
}

/// One bounded, ordered buffer from a recipient index. Keep raw keys until
/// the merge consumes them: searching ahead for an in-scope or visible key
/// here could walk one lane's whole history before consulting the other.
struct DeliveryEventStream {
    recipient: DeliveryEventRecipient,
    after: i64,
    pending: std::vec::IntoIter<DeliveryEventKey>,
    finished: bool,
}

impl DeliveryEventStream {
    fn new(recipient: DeliveryEventRecipient, after: i64) -> Self {
        Self {
            recipient,
            after,
            pending: Vec::new().into_iter(),
            finished: false,
        }
    }

    fn peek_cursor(
        &mut self,
        conn: &impl SyncQuery,
        project_id: i64,
    ) -> Result<Option<i64>, DbError> {
        if self.pending.len() == 0 && !self.finished {
            let keys = delivery_event_page(
                conn,
                project_id,
                self.recipient,
                Some(self.after),
                None,
                PAGE_SIZE,
            )?;
            if keys.first().is_some_and(|key| key.seq <= self.after) {
                return Err(DbError::Internal(
                    "inbox event cursor left its range".into(),
                ));
            }
            self.finished = keys.len() < PAGE_SIZE;
            if let Some(last) = keys.last() {
                self.after = last.seq;
            }
            // Even a final partial page must drain before the stream ends.
            self.pending = keys.into_iter();
        }
        Ok(self.pending.as_slice().first().map(|key| key.seq))
    }

    fn stop(&mut self) {
        self.pending = Vec::new().into_iter();
        self.finished = true;
    }
}

/// Read an event window without joining unbounded mailbox history. The
/// caller holds one snapshot across cursor metadata and this reader. Select
/// and merge indexed event keys before loading their body-free headers, so
/// a sparse lane cannot delay earlier visible events from the other lane.
/// Missing or invisible candidates never consume the visible page limit.
pub(super) fn fetch_delivery_events(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    cursor: i64,
    limit: usize,
) -> Result<Vec<super::InboxDeliveryEvent>, DbError> {
    if limit == 0 {
        return Err(DbError::invalid(
            "limit",
            "inbox event window must be nonempty",
        ));
    }
    let shared_schema = delivery_event_shared_schema(conn)?;
    let selected = delivery_event_window(conn, project_id, agent_id, cursor, limit, shared_schema)?;

    let mut senders: Vec<i64> = selected.iter().map(|(_, sender)| *sender).collect();
    senders.sort_unstable();
    senders.dedup();
    let mut names = HashMap::new();
    for chunk in senders.chunks(PAGE_SIZE) {
        let (sql, params) = lookup_query("agents", "id, name", chunk);
        for row in query(conn, &sql, &params)? {
            if let Some(name) = row.get_named::<Option<String>>("name").map_err(db_error)? {
                names.insert(row.get_named::<i64>("id").map_err(db_error)?, name);
            }
        }
    }
    Ok(selected
        .into_iter()
        .map(|(mut event, sender)| {
            if let Some(name) = names.get(&sender) {
                event.sender_name.clone_from(name);
            }
            event
        })
        .collect())
}

pub(super) fn delivery_event_shared_schema(conn: &impl SyncQuery) -> Result<bool, DbError> {
    for sql in [
        "SELECT message_id, project_id FROM project_mailbox_deliveries LIMIT 0",
        "SELECT message_id, agent_id, read_ts, ack_ts FROM project_mailbox_receipts LIMIT 0",
    ] {
        if let Err(error) = conn.query_sync(sql, &[]) {
            crate::project_mailbox::allow_absent_shared_schema(conn, &error.to_string())?;
            return Ok(false);
        }
    }
    Ok(true)
}

/// Metadata describes the retained ledger, including orphan messages and
/// shared events currently invisible to the viewer. Seek the first retained
/// key after the supplied cursor, or from the i64 minimum at bootstrap.
pub(super) fn first_retained_delivery_cursor(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    after: Option<i64>,
) -> Result<Option<i64>, DbError> {
    let mut oldest = None;
    for recipient in [
        DeliveryEventRecipient::Direct(agent_id),
        DeliveryEventRecipient::Shared(agent_id),
    ] {
        let mut after = after;
        loop {
            let keys = delivery_event_page(conn, project_id, recipient, after, None, 1)?;
            let Some(key) = keys.into_iter().next() else {
                break;
            };
            if after.is_some_and(|previous| key.seq <= previous) {
                return Err(DbError::Internal(
                    "oldest event cursor did not advance".into(),
                ));
            }
            if delivery_event_in_scope(&key, project_id, recipient) {
                oldest = Some(oldest.map_or(key.seq, |current: i64| current.min(key.seq)));
                break;
            }
            after = Some(key.seq);
        }
    }
    Ok(oldest)
}

/// Refuse to issue an exhausted cursor when retained history contradicts
/// its durable watermark. The caller holds the metadata's read snapshot.
pub(super) fn validate_delivery_cursor_tail(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    tail_cursor: i64,
) -> Result<(), DbError> {
    // Keep this a pair of indexed key probes, without message hydration.
    if let Some(seq) =
        first_retained_delivery_cursor(conn, project_id, agent_id, Some(tail_cursor))?
    {
        return Err(DbError::Internal(format!(
            "retained inbox delivery {seq} exceeds durable tail {tail_cursor}"
        )));
    }
    Ok(())
}

fn delivery_event_in_scope(
    key: &DeliveryEventKey,
    project_id: i64,
    recipient: DeliveryEventRecipient,
) -> bool {
    key.project_id == project_id
        && match recipient {
            DeliveryEventRecipient::Direct(agent_id) => key.agent_id == Some(agent_id),
            DeliveryEventRecipient::Shared(_) => key.agent_id.is_none(),
        }
}

fn delivery_event_range(
    project_id: i64,
    recipient: DeliveryEventRecipient,
    after: Option<i64>,
    ceiling: Option<i64>,
) -> (String, Vec<Value>) {
    // The engine's composite range path admits no residual SQL predicates.
    // Check the direct project and shared NULL recipient on the bounded rows
    // in Rust, preserving their authority without turning a seek into a scan.
    // The generated cursor_seq aliases seq without its rowid classification:
    // the pinned engine cannot combine an IPK range with an index prefix.
    let (mut sql, mut params) = match recipient {
        DeliveryEventRecipient::Direct(agent_id) => (
            "FROM inbox_delivery_events AS e WHERE e.agent_id = ?1".to_string(),
            vec![Value::BigInt(agent_id)],
        ),
        DeliveryEventRecipient::Shared(_) => (
            "FROM inbox_delivery_events AS e WHERE e.project_id = ?1 AND e.kind = 'project'"
                .to_string(),
            vec![Value::BigInt(project_id)],
        ),
    };
    sql.push_str(if after.is_some() {
        " AND e.cursor_seq > ?2"
    } else {
        " AND e.cursor_seq >= ?2"
    });
    params.push(Value::BigInt(after.unwrap_or(i64::MIN)));
    if let Some(ceiling) = ceiling {
        sql.push_str(" AND e.cursor_seq <= ?3");
        params.push(Value::BigInt(ceiling));
    }
    (sql, params)
}

/// The generated range column plus its public rowid is a deterministic
/// order that the engine streams directly from the composite cursor index.
/// LIMIT applies during the seek, including the one-row metadata probe.
fn delivery_event_page(
    conn: &impl SyncQuery,
    project_id: i64,
    recipient: DeliveryEventRecipient,
    after: Option<i64>,
    ceiling: Option<i64>,
    page_size: usize,
) -> Result<Vec<DeliveryEventKey>, DbError> {
    let (range, params) = delivery_event_range(project_id, recipient, after, ceiling);
    delivery_event_keys(
        query(
            conn,
            &format!(
                "SELECT e.seq, e.project_id, e.agent_id, e.message_id, e.kind, e.delivered_ts \
                 {range} ORDER BY e.cursor_seq ASC, e.seq ASC LIMIT {page_size}"
            ),
            &params,
        )?,
        page_size,
    )
}

fn delivery_event_keys(rows: Vec<Row>, page_size: usize) -> Result<Vec<DeliveryEventKey>, DbError> {
    if rows.len() > page_size {
        return Err(DbError::Internal(
            "inbox event page exceeded its bound".into(),
        ));
    }
    let keys = rows
        .into_iter()
        .map(|row| {
            Ok(DeliveryEventKey {
                seq: row.get_named("seq").map_err(db_error)?,
                project_id: row.get_named("project_id").map_err(db_error)?,
                agent_id: row.get_named("agent_id").map_err(db_error)?,
                message_id: row.get_named("message_id").map_err(db_error)?,
                kind: row.get_named("kind").map_err(db_error)?,
                delivered_ts: row.get_named("delivered_ts").map_err(db_error)?,
            })
        })
        .collect::<Result<Vec<_>, DbError>>()?;
    if keys.windows(2).any(|pair| pair[0].seq >= pair[1].seq) {
        return Err(DbError::Internal(
            "inbox delivery sequences are not strictly ordered".into(),
        ));
    }
    Ok(keys)
}

fn delivery_event_window(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    cursor: i64,
    limit: usize,
    shared_schema: bool,
) -> Result<Vec<(super::InboxDeliveryEvent, i64)>, DbError> {
    let mut direct = DeliveryEventStream::new(DeliveryEventRecipient::Direct(agent_id), cursor);
    let mut shared = DeliveryEventStream::new(DeliveryEventRecipient::Shared(agent_id), cursor);
    if !shared_schema {
        shared.stop();
    }
    let mut selected = Vec::with_capacity(limit.min(PAGE_SIZE));
    let mut viewer = None;
    // Dense small pages need only their visible window plus the caller's
    // has_more probe. Sparse prefixes switch to full batches after this first
    // attempt, keeping long invisible runs efficient without per-key queries.
    let mut batch_size = limit.min(PAGE_SIZE);
    loop {
        let mut direct_keys = Vec::new();
        let mut shared_keys = Vec::new();
        let mut consumed = 0;
        for _ in 0..batch_size {
            let direct_head = direct.peek_cursor(conn, project_id)?;
            let shared_head = shared.peek_cursor(conn, project_id)?;
            let stream = match (direct_head, shared_head) {
                (Some(left), Some(right)) if left <= right => &mut direct,
                (Some(_), None) => &mut direct,
                (_, Some(_)) => &mut shared,
                (None, None) => break,
            };
            let key = stream
                .pending
                .next()
                .ok_or_else(|| DbError::Internal("selected inbox event stream is empty".into()))?;
            consumed += 1;
            if !delivery_event_in_scope(&key, project_id, stream.recipient) {
                continue;
            }
            match stream.recipient {
                DeliveryEventRecipient::Direct(_) => direct_keys.push(key),
                DeliveryEventRecipient::Shared(viewer_id) => {
                    // The entire shared lane is invisible for an unavailable
                    // viewer. Resolve it only when a scoped shared key enters
                    // this candidate prefix, then skip that lane if needed.
                    if viewer.is_none() {
                        viewer = shared_viewer(conn, project_id, viewer_id)?;
                        if viewer.is_none() {
                            stream.stop();
                            continue;
                        }
                    }
                    shared_keys.push(key);
                }
            }
        }
        if consumed == 0 {
            break;
        }
        let mut batch = hydrate_delivery_event_page(conn, project_id, None, direct_keys)?;
        if let Some(viewer) = viewer
            && !shared_keys.is_empty()
        {
            batch.extend(hydrate_delivery_event_page(
                conn,
                project_id,
                Some(viewer),
                shared_keys,
            )?);
        }
        // Each batch is a prefix of the remaining combined raw sequence.
        // Sorting its visible subset preserves global order across batches;
        // later keys cannot displace a completed visible window.
        batch.sort_unstable_by_key(|(event, _)| event.seq);
        let remaining = limit - selected.len();
        selected.extend(batch.into_iter().take(remaining));
        if selected.len() == limit {
            break;
        }
        batch_size = PAGE_SIZE;
    }
    Ok(selected)
}

fn hydrate_delivery_event_page(
    conn: &impl SyncQuery,
    project_id: i64,
    viewer: Option<SharedViewer>,
    keys: Vec<DeliveryEventKey>,
) -> Result<Vec<(super::InboxDeliveryEvent, i64)>, DbError> {
    let expected = keys.len();
    let mut candidates: HashMap<i64, DeliveryEventKey> =
        keys.into_iter().map(|key| (key.message_id, key)).collect();
    if candidates.len() != expected {
        return Err(DbError::Internal(
            "duplicate inbox event message key".into(),
        ));
    }
    if let Some(viewer) = viewer {
        let ids: Vec<i64> = candidates.keys().copied().collect();
        let mut deliveries = HashSet::new();
        for chunk in ids.chunks(SHARED_PAGE_SIZE) {
            let (sql, params) = shared_lookup_query(
                "project_mailbox_deliveries",
                "message_id, project_id",
                chunk,
                None,
            );
            for row in query(conn, &sql, &params)? {
                if row.get_named::<i64>("project_id").map_err(db_error)? == project_id {
                    deliveries.insert(row.get_named::<i64>("message_id").map_err(db_error)?);
                }
            }
        }
        candidates.retain(|id, _| deliveries.contains(id));
        let ids: Vec<i64> = candidates.keys().copied().collect();
        for row in shared_receipt_rows(
            conn,
            "message_recipients",
            "message_id",
            &ids,
            viewer.agent_id,
        )? {
            candidates.remove(&row.get_named::<i64>("message_id").map_err(db_error)?);
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = candidates.keys().copied().collect();
    let (sql, params) = lookup_query(
        "messages",
        "id, project_id, sender_id, created_ts, subject, importance, ack_required",
        &ids,
    );
    let mut selected = Vec::with_capacity(candidates.len());
    for row in query(conn, &sql, &params)? {
        let id = row.get_named::<i64>("id").map_err(db_error)?;
        let key = candidates
            .remove(&id)
            .ok_or_else(|| DbError::Internal("unrequested inbox delivery message header".into()))?;
        // A retained event is a cursor coordinate, not authority to expose a
        // different project's message after an inconsistent import or repair.
        // Missing messages remain legitimate orphan candidates, but an extant
        // contradictory row must not become either a foreign header or a
        // successful empty page whose cursor a monitor could persist.
        if viewer.is_none() && row.get_named::<i64>("project_id").map_err(db_error)? != project_id {
            return Err(DbError::Internal(
                "inbox delivery event and message disagree on project scope".into(),
            ));
        }
        let sender = row.get_named::<i64>("sender_id").map_err(db_error)?;
        if let Some(viewer) = viewer
            && (row.get_named::<i64>("project_id").map_err(db_error)? != viewer.project_id
                || sender == viewer.agent_id
                || row.get_named::<i64>("created_ts").map_err(db_error)? < viewer.inception)
        {
            continue;
        }
        selected.push((
            super::InboxDeliveryEvent {
                seq: key.seq,
                message_id: id,
                kind: key.kind,
                delivered_ts: key.delivered_ts,
                subject: row.get_named("subject").map_err(db_error)?,
                sender_name: UNKNOWN_SENDER_DISPLAY.to_string(),
                importance: row.get_named("importance").map_err(db_error)?,
                ack_required: row.get_named::<i64>("ack_required").map_err(db_error)? != 0,
            },
            sender,
        ));
    }
    // Missing messages are orphan events, excluded by the old inner join.
    // The caller continues with later event pages until its visible window
    // is full or the scoped event range is exhausted.
    Ok(selected)
}

const SHARED_PAGE_SIZE: usize = 128;
/// Limit speculative project-header work independently of mailbox history
/// and the requested window. Sparse shared inboxes must eventually switch
/// to their actual deliveries, including reads without receipt-state filters.
const SHARED_HEADER_MAX_PAGES: usize = 8;

#[derive(Clone, Copy)]
struct SharedViewer {
    project_id: i64,
    agent_id: i64,
    inception: i64,
}

fn shared_viewer(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
) -> Result<Option<SharedViewer>, DbError> {
    Ok(viewer_of_shared_mail(conn, agent_id)?.filter(|viewer| viewer.project_id == project_id))
}

/// The agent as a viewer of its own project's shared mail. `None` for an
/// unknown, retired or deregistered agent and for one that has opted out of
/// unsolicited mail.
fn viewer_of_shared_mail(
    conn: &impl SyncQuery,
    agent_id: i64,
) -> Result<Option<SharedViewer>, DbError> {
    let viewer = query(
        conn,
        crate::project_mailbox::SHARED_VIEWER_SQL,
        &[Value::BigInt(agent_id)],
    )?;
    let Some(viewer) = viewer.first() else {
        return Ok(None);
    };
    if viewer
        .get_named::<Option<i64>>("retired_at")
        .map_err(db_error)?
        .is_some()
        || viewer
            .get_named::<Option<String>>("contact_policy")
            .map_err(db_error)?
            .is_some_and(|policy| policy.eq_ignore_ascii_case("block_all"))
    {
        return Ok(None);
    }
    Ok(Some(SharedViewer {
        project_id: viewer.get_named::<i64>("project_id").map_err(db_error)?,
        agent_id,
        inception: viewer.get_named::<i64>("inception_ts").map_err(db_error)?,
    }))
}

/// Page authoritative message timestamps, not the denormalized delivery time.
/// The pinned engine's reverse composite seek needs a timestamp range and
/// the explicit ID tie break. A typed i64 minimum includes the entire valid
/// timestamp domain and enables that seek even on the first page. Within
/// the same read snapshot, skip only the already visited part of the
/// boundary timestamp's index run. Never assume IDs track creation time.
#[must_use]
pub fn shared_page_query(
    project_id: i64,
    ceiling: Option<i64>,
    skip_at_ceiling: i64,
) -> (String, Vec<Value>) {
    let mut sql =
        format!("SELECT {HEADER_COLUMNS} FROM messages WHERE project_id = ? AND created_ts >= ?");
    let mut params = vec![Value::BigInt(project_id), Value::BigInt(i64::MIN)];
    if let Some(ts) = ceiling {
        sql.push_str(" AND created_ts <= ?");
        params.push(Value::BigInt(ts));
    }
    sql.push_str(" ORDER BY created_ts DESC, id DESC LIMIT 128 OFFSET ?");
    params.push(Value::BigInt(skip_at_ceiling));
    (sql, params)
}

fn shared_lookup_query(
    table: &str,
    columns: &str,
    ids: &[i64],
    agent_id: Option<i64>,
) -> (String, Vec<Value>) {
    debug_assert!(!ids.is_empty() && ids.len() <= SHARED_PAGE_SIZE);
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let mut sql = format!("SELECT {columns} FROM {table} WHERE message_id IN ({placeholders})");
    let mut params: Vec<Value> = ids.iter().copied().map(Value::BigInt).collect();
    if let Some(agent_id) = agent_id {
        sql.push_str(" AND agent_id = ?");
        params.push(Value::BigInt(agent_id));
    }
    (sql, params)
}

/// [`RECIPIENT_RANGE_SQL`] for either receipt table: both have an index on
/// `(agent_id, message_id)`.
fn receipt_range_sql(table: &str, columns: &str) -> String {
    format!(
        "SELECT {columns} FROM {table} \
         WHERE agent_id = ? AND message_id >= ? AND message_id <= ? LIMIT {RECIPIENT_RANGE_LIMIT}"
    )
}

/// The agent's rows of a receipt table for one page of messages. Pages hold
/// neighbouring messages, so one range read answers nearly always. A new
/// statement text for every eight keys took seconds to prepare over a long
/// shared history (br-nk0bk). A full range read may have been cut off: it
/// proves nothing, and key batches answer instead.
pub fn shared_receipt_rows(
    conn: &impl SyncQuery,
    table: &str,
    columns: &str,
    ids: &[i64],
    agent_id: i64,
) -> Result<Vec<Row>, DbError> {
    let (Some(&low), Some(&high)) = (ids.iter().min(), ids.iter().max()) else {
        return Ok(Vec::new());
    };
    let rows = query(
        conn,
        &receipt_range_sql(table, columns),
        &[agent_id, low, high].map(Value::BigInt),
    )?;
    if rows.len() >= RECIPIENT_RANGE_LIMIT {
        return keyed_receipt_rows(conn, table, columns, ids, agent_id);
    }
    let requested: HashSet<i64> = ids.iter().copied().collect();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if requested.contains(&row.get_named::<i64>("message_id").map_err(db_error)?) {
            out.push(row);
        }
    }
    if out.len() > requested.len() {
        return Err(DbError::Internal(
            "shared inbox receipt range returned duplicate keys".into(),
        ));
    }
    Ok(out)
}

/// Bound composite IN keys scan the pinned engine's entire receipt table;
/// large literal lists also lose the composite-index path. Small batches of
/// typed i64 keys preserve indexed lookups without interpolating user text.
fn keyed_receipt_rows(
    conn: &impl SyncQuery,
    table: &str,
    columns: &str,
    ids: &[i64],
    agent_id: i64,
) -> Result<Vec<Row>, DbError> {
    let mut out = Vec::new();
    for chunk in ids.chunks(8) {
        let keys = chunk
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let sql =
            format!("SELECT {columns} FROM {table} WHERE message_id IN ({keys}) AND agent_id = ?");
        let rows = query(conn, &sql, &[Value::BigInt(agent_id)])?;
        if rows.len() > chunk.len() {
            return Err(DbError::Internal(
                "shared inbox receipt batch returned duplicate keys".into(),
            ));
        }
        out.extend(rows);
    }
    Ok(out)
}

/// A shared delivery its viewer may see, with what receipts and counts need.
pub struct VisibleDelivery {
    pub id: i64,
    pub created_ts: i64,
    pub importance: String,
    pub ack_required: bool,
    pub read_ts: Option<i64>,
    pub ack_ts: Option<i64>,
}

/// The deliveries among `ids` that `agent_id` may see, in ID order, by the
/// rule in [`crate::project_mailbox`]. As one join of five tables the pinned
/// engine took 56 to 150 ms for a page of 128, also within the write
/// transactions that record receipts; these reads by key take about 3 ms
/// (br-nk0bk). A caller that must not mix states supplies a snapshot
/// or a transaction.
pub fn visible_deliveries(
    conn: &impl SyncQuery,
    agent_id: i64,
    ids: &[i64],
) -> Result<Vec<VisibleDelivery>, DbError> {
    let mut visible = BTreeMap::new();
    for chunk in ids.chunks(SHARED_PAGE_SIZE) {
        // Both shared tables are read before any early answer: when one is
        // missing, the schema is incomplete and the mailbox is not empty.
        let (sql, params) = shared_lookup_query(
            "project_mailbox_deliveries",
            "message_id, project_id",
            chunk,
            None,
        );
        let mut deliveries = HashMap::with_capacity(chunk.len());
        for row in query(conn, &sql, &params)? {
            deliveries.insert(
                row.get_named::<i64>("message_id").map_err(db_error)?,
                row.get_named::<i64>("project_id").map_err(db_error)?,
            );
        }
        let mut receipts = HashMap::new();
        for row in shared_receipt_rows(
            conn,
            "project_mailbox_receipts",
            "message_id, read_ts, ack_ts",
            chunk,
            agent_id,
        )? {
            receipts.insert(row.get_named::<i64>("message_id").map_err(db_error)?, row);
        }
        let Some(viewer) = viewer_of_shared_mail(conn, agent_id)? else {
            return Ok(Vec::new());
        };
        deliveries.retain(|_, project_id| *project_id == viewer.project_id);
        let keys: Vec<i64> = deliveries.keys().copied().collect();
        for row in shared_receipt_rows(conn, "message_recipients", "message_id", &keys, agent_id)? {
            // The direct delivery wins, whatever its own state.
            deliveries.remove(&row.get_named::<i64>("message_id").map_err(db_error)?);
        }
        if deliveries.is_empty() {
            continue;
        }
        let keys: Vec<i64> = deliveries.keys().copied().collect();
        let (sql, params) = lookup_query(
            "messages",
            "id, project_id, sender_id, created_ts, importance, ack_required",
            &keys,
        );
        for row in query(conn, &sql, &params)? {
            let id = row.get_named::<i64>("id").map_err(db_error)?;
            if !deliveries.contains_key(&id) {
                return Err(DbError::Internal(
                    "unrequested shared delivery header".into(),
                ));
            }
            let created_ts = row.get_named::<i64>("created_ts").map_err(db_error)?;
            if row.get_named::<i64>("project_id").map_err(db_error)? != viewer.project_id
                || row.get_named::<i64>("sender_id").map_err(db_error)? == agent_id
                || created_ts < viewer.inception
            {
                continue;
            }
            let (read_ts, ack_ts) = match receipts.remove(&id) {
                Some(receipt) => (
                    crate::project_mailbox::receipt_timestamp(&receipt, "read_ts")?,
                    crate::project_mailbox::receipt_timestamp(&receipt, "ack_ts")?,
                ),
                None => (None, None),
            };
            visible.insert(
                id,
                VisibleDelivery {
                    id,
                    created_ts,
                    importance: row
                        .get_named::<Option<String>>("importance")
                        .map_err(db_error)?
                        .unwrap_or_default(),
                    ack_required: row.get_named::<i64>("ack_required").map_err(db_error)? == 1,
                    read_ts,
                    ack_ts,
                },
            );
        }
    }
    Ok(visible.into_values().collect())
}

/// The public shared-mailbox reader checks schema authority and supplies a
/// read snapshot. All joins here are bounded primary-key probes. Sparse or
/// heavily filtered mail may inspect more candidates; no fixed scan budget
/// is allowed to turn unseen mail into a successful empty inbox.
pub fn fetch_shared(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<Vec<InboxRow>, DbError> {
    fetch_shared_with_policy(conn, project_id, agent_id, since_ts, limit, options, false)
}

pub fn fetch_shared_with_policy(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    candidates_only: bool,
) -> Result<Vec<InboxRow>, DbError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let Some(viewer) = shared_viewer(conn, project_id, agent_id)? else {
        return Ok(Vec::new());
    };
    // Every shared inbox can be sparse, even without read/ACK filters. Bound
    // header speculation, but allow moderately interleaved recent deliveries
    // to fill their window before falling back to delivery history. Keep the
    // GH#399 one-page bound for receipt-state filters, which can reject every
    // recent delivery. Neither budget grows with project history or limit.
    let max_pages =
        if options.unread_only || options.ack_required_only || options.ack_overdue_before.is_some()
        {
            1
        } else {
            SHARED_HEADER_MAX_PAGES
        };
    let newest =
        match shared_header_window(conn, viewer, since_ts, limit, options, Some(max_pages))? {
            Some(newest) => newest,
            None => shared_delivery_window(conn, viewer, since_ts, limit, options)?,
        };
    hydrate(
        conn,
        project_id,
        newest,
        options.body_policy,
        candidates_only,
    )
}

fn shared_header_window(
    conn: &impl SyncQuery,
    viewer: SharedViewer,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
    max_pages: Option<usize>,
) -> Result<Option<NewestWindow>, DbError> {
    let SharedViewer {
        project_id,
        agent_id,
        inception,
    } = viewer;
    let mut pages = 0_usize;
    let mut newest: BTreeMap<(i64, i64), Receipt> = BTreeMap::new();
    let mut ceiling = None;
    let mut skip_at_ceiling = 0_i64;
    loop {
        let (sql, params) = shared_page_query(project_id, ceiling, skip_at_ceiling);
        let rows = query(conn, &sql, &params)?;
        if rows.len() > SHARED_PAGE_SIZE {
            return Err(DbError::Internal(
                "shared inbox page exceeded its bound".into(),
            ));
        }
        pages += 1;
        let finished = rows.len() < SHARED_PAGE_SIZE;
        let mut last_ts = ceiling;
        let mut trailing_count = skip_at_ceiling;
        let mut headers = HashMap::new();
        let mut lower_bound_reached = false;
        for row in rows {
            let id = row.get_named::<i64>("id").map_err(db_error)?;
            let created = row.get_named::<i64>("created_ts").map_err(db_error)?;
            if last_ts.is_some_and(|previous| created > previous) {
                return Err(DbError::Internal(
                    "shared inbox timestamps are not descending".into(),
                ));
            }
            if last_ts == Some(created) {
                trailing_count = trailing_count.checked_add(1).ok_or_else(|| {
                    DbError::Internal("shared inbox timestamp offset overflow".into())
                })?;
            } else {
                last_ts = Some(created);
                trailing_count = 1;
            }
            if created < inception || since_ts.is_some_and(|ts| created <= ts) {
                lower_bound_reached = true;
                continue;
            }
            if row.get_named::<i64>("project_id").map_err(db_error)? != project_id {
                return Err(DbError::Internal(
                    "shared inbox returned a foreign project header".into(),
                ));
            }
            if row.get_named::<i64>("sender_id").map_err(db_error)? == agent_id {
                continue;
            }
            let ack = row.get_named::<i64>("ack_required").map_err(db_error)?;
            let importance = row.get_named::<String>("importance").map_err(db_error)?;
            let topic = row.get_named::<Option<String>>("topic").map_err(db_error)?;
            if (options.urgent_only && !matches!(importance.as_str(), "high" | "urgent"))
                || (options.ack_required_only && ack != 1)
                || options
                    .ack_overdue_before
                    .is_some_and(|ts| ack != 1 || created >= ts)
                || options.topic.is_some_and(|wanted| {
                    !topic
                        .as_deref()
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
                })
            {
                continue;
            }
            if headers.insert(id, created).is_some() {
                return Err(DbError::Internal("duplicate shared inbox candidate".into()));
            }
        }
        if !headers.is_empty() {
            let ids: Vec<i64> = headers.keys().copied().collect();
            let (sql, params) = shared_lookup_query(
                "project_mailbox_deliveries",
                "message_id, project_id",
                &ids,
                None,
            );
            let mut deliveries = HashMap::new();
            for row in query(conn, &sql, &params)? {
                let id = row.get_named::<i64>("message_id").map_err(db_error)?;
                let created = headers
                    .get(&id)
                    .ok_or_else(|| DbError::Internal("unrequested shared inbox delivery".into()))?;
                if row.get_named::<i64>("project_id").map_err(db_error)? == project_id {
                    deliveries.insert(id, *created);
                }
            }
            if !deliveries.is_empty() {
                let ids: Vec<i64> = deliveries.keys().copied().collect();
                for row in
                    shared_receipt_rows(conn, "message_recipients", "message_id", &ids, agent_id)?
                {
                    deliveries.remove(&row.get_named::<i64>("message_id").map_err(db_error)?);
                }
                if !deliveries.is_empty() {
                    let ids: Vec<i64> = deliveries.keys().copied().collect();
                    let mut receipts = HashMap::new();
                    for row in shared_receipt_rows(
                        conn,
                        "project_mailbox_receipts",
                        "message_id, read_ts, ack_ts",
                        &ids,
                        agent_id,
                    )? {
                        let id = row.get_named::<i64>("message_id").map_err(db_error)?;
                        if !deliveries.contains_key(&id) {
                            return Err(DbError::Internal(
                                "unrequested shared inbox receipt".into(),
                            ));
                        }
                        let read_ts = row.get_named::<Option<i64>>("read_ts").map_err(db_error)?;
                        let ack_ts = row.get_named::<Option<i64>>("ack_ts").map_err(db_error)?;
                        receipts.insert(id, (read_ts, ack_ts));
                    }
                    for (id, created) in deliveries {
                        let (read_ts, ack_ts) = receipts.remove(&id).unwrap_or((None, None));
                        if (options.unread_only && read_ts.is_some())
                            || ((options.ack_required_only || options.ack_overdue_before.is_some())
                                && ack_ts.is_some())
                        {
                            continue;
                        }
                        let key = (created, id);
                        if newest.len() < limit
                            || newest.first_key_value().is_some_and(|(old, _)| key > *old)
                        {
                            newest.insert(
                                key,
                                Receipt {
                                    kind: crate::project_mailbox::PROJECT_MAILBOX_KIND.into(),
                                    read_ts,
                                    ack_ts,
                                },
                            );
                            if newest.len() > limit {
                                newest.pop_first();
                            }
                        }
                    }
                }
            }
        }
        // Finish the boundary timestamp even after collecting `limit` rows.
        // Retain the conservative complete-timestamp cutoff for this window.
        let window_complete = newest.len() == limit
            && newest
                .first_key_value()
                .is_some_and(|((oldest, _), _)| last_ts.is_some_and(|last| last < *oldest));
        if finished || lower_bound_reached || window_complete {
            return Ok(Some(newest));
        }
        if max_pages.is_some_and(|maximum| pages >= maximum) {
            return Ok(None);
        }
        ceiling = last_ts;
        skip_at_ceiling = trailing_count;
    }
}

/// Shared mail the viewer has not read, oldest id first, each with the ACK its
/// receipt already holds; optionally only mail created by `older_than`.
///
/// One statement joining deliveries, messages, viewer and receipts makes the
/// pinned engine read every message in the mailbox, even when the project has
/// no shared mail (br-nk0bk). This pages the deliveries by id and resolves
/// each page by key. Both shared tables are read before anything else is
/// decided: a missing one is an error, never an empty mailbox. The caller
/// supplies the transaction or read snapshot.
pub fn oldest_unread_shared(
    conn: &impl SyncQuery,
    project_id: i64,
    agent_id: i64,
    older_than: Option<i64>,
    limit: usize,
) -> Result<Vec<(i64, Option<i64>)>, DbError> {
    let agent = Value::BigInt(agent_id);
    let mut unread = Vec::new();
    let mut viewer = None;
    let mut after = i64::MIN;
    loop {
        let page = query(
            conn,
            "SELECT message_id FROM project_mailbox_deliveries \
             WHERE project_id = ? AND message_id > ? ORDER BY message_id LIMIT 128",
            &[Value::BigInt(project_id), Value::BigInt(after)],
        )?
        .iter()
        .map(|row| row.get_named::<i64>("message_id").map_err(db_error))
        .collect::<Result<Vec<_>, _>>()?;
        let range = [
            agent.clone(),
            Value::BigInt(after),
            Value::BigInt(page.last().copied().unwrap_or(after)),
        ];
        let mut receipts = HashMap::new();
        for row in query(
            conn,
            "SELECT message_id, read_ts, ack_ts FROM project_mailbox_receipts \
             WHERE agent_id = ? AND message_id > ? AND message_id <= ?",
            &range,
        )? {
            receipts.insert(
                row.get_named::<i64>("message_id").map_err(db_error)?,
                (
                    crate::project_mailbox::receipt_timestamp(&row, "read_ts")?,
                    crate::project_mailbox::receipt_timestamp(&row, "ack_ts")?,
                ),
            );
        }
        if viewer.is_none() {
            viewer = shared_viewer(conn, project_id, agent_id)?;
        }
        let Some(viewer) = viewer else {
            return Ok(unread);
        };
        let mut candidates = page.clone();
        candidates.retain(|id| receipts.get(id).is_none_or(|(read, _)| read.is_none()));
        if !candidates.is_empty() {
            // A direct delivery wins over the shared one, whatever its own state.
            let mut direct = HashSet::new();
            for row in query(
                conn,
                "SELECT message_id FROM message_recipients \
                 WHERE agent_id = ? AND message_id > ? AND message_id <= ?",
                &range,
            )? {
                direct.insert(row.get_named::<i64>("message_id").map_err(db_error)?);
            }
            candidates.retain(|id| !direct.contains(id));
        }
        if !candidates.is_empty() {
            let (sql, params) = lookup_query(
                "messages",
                "id, project_id, sender_id, created_ts",
                &candidates,
            );
            let mut visible = HashSet::new();
            for row in query(conn, &sql, &params)? {
                let created = row.get_named::<i64>("created_ts").map_err(db_error)?;
                if row.get_named::<i64>("project_id").map_err(db_error)? == viewer.project_id
                    && row.get_named::<i64>("sender_id").map_err(db_error)? != viewer.agent_id
                    && created >= viewer.inception
                    && older_than.is_none_or(|cutoff| created <= cutoff)
                {
                    visible.insert(row.get_named::<i64>("id").map_err(db_error)?);
                }
            }
            for id in candidates.into_iter().filter(|id| visible.contains(id)) {
                if unread.len() == limit {
                    return Ok(unread);
                }
                unread.push((id, receipts.get(&id).and_then(|(_, ack)| *ack)));
            }
        }
        match page.last() {
            Some(last) if page.len() == SHARED_PAGE_SIZE && unread.len() < limit => after = *last,
            _ => return Ok(unread),
        }
    }
}

/// Read only project delivery pages and bounded primary-key lookups. Delivery
/// timestamps and IDs are traversal keys, never message-time cutoffs: imports
/// may preserve creation times while assigning different delivery timestamps.
/// Exhaust those pages and retain only the newest requested message window.
/// Without a receipt-state filter, read/ACK timestamps are only response data;
/// load them after selection instead of probing the whole delivery history.
fn shared_delivery_window(
    conn: &impl SyncQuery,
    viewer: SharedViewer,
    since_ts: Option<i64>,
    limit: usize,
    options: InboxFetchOptions<'_>,
) -> Result<NewestWindow, DbError> {
    let mut newest = NewestWindow::new();
    let filter_receipts =
        options.unread_only || options.ack_required_only || options.ack_overdue_before.is_some();
    let mut floor = None;
    let mut skip_at_floor = 0_i64;
    loop {
        let ids = crate::project_mailbox::project_mailbox_delivery_ids(
            conn,
            viewer.project_id,
            &mut floor,
            &mut skip_at_floor,
        )?;
        let finished = ids.len() < SHARED_PAGE_SIZE;
        let mut candidates: HashMap<i64, Receipt> = ids
            .iter()
            .copied()
            .map(|id| {
                (
                    id,
                    Receipt {
                        kind: crate::project_mailbox::PROJECT_MAILBOX_KIND.into(),
                        read_ts: None,
                        ack_ts: None,
                    },
                )
            })
            .collect();
        for row in shared_receipt_rows(
            conn,
            "message_recipients",
            "message_id",
            &ids,
            viewer.agent_id,
        )? {
            // Direct delivery wins even when its own read/ACK state would
            // exclude it. A shared receipt must never resurrect that mail.
            candidates.remove(&row.get_named::<i64>("message_id").map_err(db_error)?);
        }
        if filter_receipts {
            let ids: Vec<i64> = candidates.keys().copied().collect();
            for row in shared_receipt_rows(
                conn,
                "project_mailbox_receipts",
                "message_id, read_ts, ack_ts",
                &ids,
                viewer.agent_id,
            )? {
                let id = row.get_named::<i64>("message_id").map_err(db_error)?;
                let receipt = candidates
                    .get_mut(&id)
                    .ok_or_else(|| DbError::Internal("unrequested shared inbox receipt".into()))?;
                receipt.read_ts = row.get_named("read_ts").map_err(db_error)?;
                receipt.ack_ts = row.get_named("ack_ts").map_err(db_error)?;
            }
            candidates.retain(|_, receipt| {
                (!options.unread_only || receipt.read_ts.is_none())
                    && (!(options.ack_required_only || options.ack_overdue_before.is_some())
                        || receipt.ack_ts.is_none())
            });
        }
        if !candidates.is_empty() {
            let ids: Vec<i64> = candidates.keys().copied().collect();
            let (sql, params) = lookup_query("messages", HEADER_COLUMNS, &ids);
            for row in query(conn, &sql, &params)? {
                let id = row.get_named::<i64>("id").map_err(db_error)?;
                let receipt = candidates.remove(&id).ok_or_else(|| {
                    DbError::Internal("unrequested shared inbox message header".into())
                })?;
                let created = row.get_named::<i64>("created_ts").map_err(db_error)?;
                let ack = row.get_named::<i64>("ack_required").map_err(db_error)?;
                let importance = row.get_named::<String>("importance").map_err(db_error)?;
                let topic = row.get_named::<Option<String>>("topic").map_err(db_error)?;
                if row.get_named::<i64>("project_id").map_err(db_error)? != viewer.project_id
                    || row.get_named::<i64>("sender_id").map_err(db_error)? == viewer.agent_id
                    || created < viewer.inception
                    || since_ts.is_some_and(|ts| created <= ts)
                    || (options.urgent_only && !matches!(importance.as_str(), "high" | "urgent"))
                    || (options.ack_required_only && ack != 1)
                    || options
                        .ack_overdue_before
                        .is_some_and(|ts| ack != 1 || created >= ts)
                    || options.topic.is_some_and(|wanted| {
                        !topic
                            .as_deref()
                            .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted))
                    })
                {
                    continue;
                }
                let key = (created, id);
                if newest.len() < limit
                    || newest.first_key_value().is_some_and(|(old, _)| key > *old)
                {
                    newest.insert(key, receipt);
                    if newest.len() > limit {
                        newest.pop_first();
                    }
                }
            }
        }
        if finished {
            if !filter_receipts {
                hydrate_shared_window_receipts(conn, viewer.agent_id, &mut newest)?;
            }
            return Ok(newest);
        }
    }
}

/// Read the selected shared rows' state in the same snapshot as selection.
/// Direct recipients have already been removed, so these lazy receipts must
/// never override a direct delivery's read/ACK state.
fn hydrate_shared_window_receipts(
    conn: &impl SyncQuery,
    agent_id: i64,
    newest: &mut NewestWindow,
) -> Result<(), DbError> {
    let mut keys: HashMap<i64, (i64, i64)> = newest.keys().map(|&key| (key.1, key)).collect();
    let ids: Vec<i64> = keys.keys().copied().collect();
    for row in shared_receipt_rows(
        conn,
        "project_mailbox_receipts",
        "message_id, read_ts, ack_ts",
        &ids,
        agent_id,
    )? {
        let id = row.get_named::<i64>("message_id").map_err(db_error)?;
        let key = keys
            .remove(&id)
            .ok_or_else(|| DbError::Internal("unrequested shared inbox receipt".into()))?;
        let receipt = newest
            .get_mut(&key)
            .ok_or_else(|| DbError::Internal("missing selected shared inbox receipt".into()))?;
        receipt.read_ts = row.get_named("read_ts").map_err(db_error)?;
        receipt.ack_ts = row.get_named("ack_ts").map_err(db_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbConn;
    use crate::sync::{fetch_inbox_rows_from_conn_impl, reference_inbox_rows_from_conn_impl};
    use std::cell::RefCell;

    fn options() -> InboxFetchOptions<'static> {
        InboxFetchOptions {
            urgent_only: false,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::Full,
        }
    }

    fn seed(count: i64) -> DbConn {
        let conn = super::super::tests::test_conn();
        conn.execute_raw("INSERT INTO projects(id,slug,human_key,created_at) VALUES \
            (1,'one','/one',0),(2,'two','/two',0); \
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
            (1,1,'BlueLake','test','test',0,0),(2,1,'GreenStone','test','test',0,0), \
            (3,1,'RedFox','test','test',0,0),(4,2,'GoldFox','test','test',0,0); \
            BEGIN").unwrap();
        for id in 1..=count {
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts, \
                    importance,ack_required,thread_id,topic) VALUES \
                 ({id},1,1,'subject-{id}','body-{id}',{},'{}',{},'thread','{}'); \
                 INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
                 VALUES({id},2,'{}',{},{})",
                1_000_000 + ((id * 17) % (count + 1)) * 1000,
                ["normal", "high", "urgent", "low"][usize::try_from(id % 4).unwrap()],
                i64::from(id % 3 != 0),
                ["Handoffs", "other", "é", "É"][usize::try_from(id % 4).unwrap()],
                ["to", "cc", "bcc"][usize::try_from(id % 3).unwrap()],
                if id % 5 == 0 { "2000000" } else { "NULL" },
                if id % 7 == 0 { "2500000" } else { "NULL" },
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        conn
    }

    fn same_rows(actual: &[InboxRow], expected: &[InboxRow]) {
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }

    #[test]
    fn indexed_inbox_matches_reference_for_all_filters_and_body_policies() {
        let conn = seed(32);
        for flags in 0..8 {
            for since in [None, Some(1_016_000)] {
                for overdue in [None, Some(1_024_000)] {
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
                                let expected = reference_inbox_rows_from_conn_impl(
                                    &conn, 1, 2, since, limit, filters,
                                )
                                .unwrap();
                                let actual = fetch_inbox_rows_from_conn_impl(
                                    &conn, 1, 2, since, limit, filters,
                                )
                                .unwrap();
                                same_rows(&actual, &expected);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn filtered_pages_orphans_and_foreign_messages_do_not_hide_later_mail() {
        let conn = seed(600);
        conn.execute_raw("UPDATE message_recipients SET read_ts = 1 WHERE message_id <= 256; \
            UPDATE messages SET project_id = 2 WHERE id = 590; \
            PRAGMA foreign_keys = OFF; \
            INSERT INTO message_recipients(message_id,agent_id,kind) VALUES (0,2,'to'),(10000,2,'to'); \
            UPDATE messages SET sender_id = 99999 WHERE id = 599").unwrap();
        let filters = InboxFetchOptions {
            unread_only: true,
            ..options()
        };
        let expected =
            reference_inbox_rows_from_conn_impl(&conn, 1, 2, None, 500, filters).unwrap();
        let actual = fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 500, filters).unwrap();
        same_rows(&actual, &expected);
        assert!(actual.len() > PAGE_SIZE);
        assert!(actual.iter().any(|row| row.message.id == Some(599)
            && row.sender_name == UNKNOWN_SENDER_DISPLAY));
        assert!(actual.iter().all(|row| row.message.project_id == 1));
    }

    #[test]
    fn equal_timestamps_use_message_id_for_a_stable_newest_window() {
        let conn = seed(300);
        conn.execute_raw("UPDATE messages SET created_ts = 1000000")
            .unwrap();
        let actual = fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 20, options()).unwrap();
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            (281..=300).rev().collect::<Vec<_>>()
        );
    }

    struct Recording<'a> {
        conn: &'a DbConn,
        calls: RefCell<Vec<(String, usize, usize)>>,
    }

    impl SyncQuery for Recording<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            let rows = self.conn.query_sync(sql, params)?;
            self.calls
                .borrow_mut()
                .push((sql.to_string(), params.len(), rows.len()));
            Ok(rows)
        }
        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.conn.execute_raw(sql)
        }
    }

    #[test]
    fn indexed_pipeline_bounds_each_lookup_and_hydrates_only_selected_bodies() {
        let conn = seed(600);
        // State filters select the receipt scan this test bounds; the
        // newest-first walk's bounds are asserted separately below.
        let filters = InboxFetchOptions {
            unread_only: true,
            ..options()
        };
        let recording = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let result = with_snapshot(&recording, || {
            fetch_direct(&recording, 1, 2, None, 7, filters)
        })
        .unwrap();
        assert_eq!(result.len(), 7);
        let calls = recording.calls.borrow();
        assert!(calls.iter().all(|(sql, binds, rows)| !sql.contains("JOIN")
            && *binds <= PAGE_SIZE
            && *rows <= PAGE_SIZE));
        assert_eq!(
            calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("body_md"))
                .map(|(_, _, rows)| rows)
                .sum::<usize>(),
            7
        );
        // Every receipt read once; the full-page index counts return one row each.
        assert_eq!(
            calls
                .iter()
                .filter(|(sql, _, _)| sql.contains("FROM message_recipients")
                    && !sql.contains("COUNT(*)"))
                .map(|(_, _, rows)| rows)
                .sum::<usize>(),
            600
        );
    }

    #[test]
    fn read_snapshot_preserves_callers_transaction_and_query_only_mode() {
        let conn = seed(5);
        conn.execute_raw("BEGIN; UPDATE messages SET subject = 'uncommitted' WHERE id = 1")
            .unwrap();
        let actual = fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 10, options()).unwrap();
        assert!(
            actual
                .iter()
                .any(|row| row.message.subject == "uncommitted")
        );
        assert!(
            with_snapshot(&conn, || -> Result<(), DbError> {
                Err(DbError::Internal("injected read failure".into()))
            })
            .is_err()
        );
        conn.execute_raw("ROLLBACK").unwrap();
        assert_eq!(
            conn.query_sync("SELECT subject FROM messages WHERE id = 1", &[])
                .unwrap()[0]
                .get_named::<String>("subject")
                .unwrap(),
            "subject-1"
        );
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        assert_eq!(
            fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 10, options())
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1
        );
    }

    #[test]
    fn file_backed_inbox_keeps_one_snapshot_across_a_peer_commit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("inbox-snapshot.sqlite3");
        let reader = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "inbox snapshot reader",
        );
        reader
            .execute_raw(crate::schema::PRAGMA_DB_INIT_SQL)
            .unwrap();
        let cx = asupersync::Cx::for_testing();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            crate::schema::migrate_to_latest_base(&cx, &*reader)
                .await
                .into_result()
                .unwrap();
        });
        reader.execute_raw("INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'one','/one',0); \
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
            (1,1,'BlueLake','test','test',0,0),(2,1,'GreenStone','test','test',0,0); \
            INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
            VALUES(1,1,1,'old subject','old body',1000); \
            INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(1,2,'to')").unwrap();
        let writer = crate::guard_db_conn(
            DbConn::open_file(path.to_str().unwrap()).unwrap(),
            "inbox snapshot peer",
        );
        struct PeerCommit<'a> {
            reader: &'a DbConn,
            writer: &'a DbConn,
            committed: std::cell::Cell<bool>,
        }
        impl SyncQuery for PeerCommit<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                let rows = self.reader.query_sync(sql, params)?;
                if sql == RECIPIENT_PAGE_SQL && !self.committed.replace(true) {
                    self.writer.execute_raw("BEGIN IMMEDIATE; \
                        UPDATE messages SET subject = 'new subject', body_md = 'new body' WHERE id = 1; \
                        UPDATE message_recipients SET read_ts = 2000, ack_ts = 3000 WHERE message_id = 1; \
                        COMMIT")?;
                }
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.reader.execute_raw(sql)
            }
        }
        let racing = PeerCommit {
            reader: &reader,
            writer: &writer,
            committed: std::cell::Cell::new(false),
        };
        let before = fetch_inbox_rows_from_conn_impl(&racing, 1, 2, None, 20, options()).unwrap();
        assert!(
            racing.committed.get(),
            "a real peer transaction must commit between the read stages"
        );
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].message.subject, "old subject");
        assert_eq!(before[0].message.body_md, "old body");
        assert_eq!((before[0].read_ts, before[0].ack_ts), (None, None));
        let after = fetch_inbox_rows_from_conn_impl(&*reader, 1, 2, None, 20, options()).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].message.subject, "new subject");
        assert_eq!(after[0].message.body_md, "new body");
        assert_eq!(
            (after[0].read_ts, after[0].ack_ts),
            (Some(2000), Some(3000))
        );
    }

    /// `(opcode, p2, p3)` of every instruction in the statement's program.
    fn explain_ops(conn: &DbConn, sql: &str, params: &[Value]) -> Vec<(String, i64, i64)> {
        conn.query_sync(&format!("EXPLAIN {sql}"), params)
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.get_as::<String>(1).unwrap(),
                    row.get_as::<i64>(3).unwrap_or(0),
                    row.get_as::<i64>(4).unwrap_or(0),
                )
            })
            .collect()
    }

    /// The program seeks once with a key of at least `fields` columns and
    /// walks a table or index from one end only on the engine's fallback for a
    /// key value that is not an integer, which sits behind an `IsType` check.
    fn assert_bounded_seek(conn: &DbConn, sql: &str, params: &[Value], fields: i64) {
        let ops = explain_ops(conn, sql, params);
        let seeks: Vec<i64> = ops
            .iter()
            .filter(|(op, _, _)| op == "SeekGE")
            .map(|(_, _, key)| *key)
            .collect();
        assert_eq!(seeks.len(), 1, "{sql}: {ops:?}");
        assert!(
            ops.iter()
                .any(|(op, n, out)| op == "MakeRecord" && *out == seeks[0] && *n >= fields),
            "{sql} must seek on {fields} index columns: {ops:?}"
        );
        let guard = ops.iter().position(|(op, _, _)| op == "IsType");
        assert!(
            ops.iter().enumerate().all(|(at, (op, _, _))| {
                !matches!(op.as_str(), "Rewind" | "Last") || guard.is_some_and(|g| g < at)
            }),
            "{sql} must not walk a history on its integer-key path: {ops:?}"
        );
    }

    #[test]
    fn indexed_delivery_event_queries_seek_at_the_cursor() {
        let conn = seed(5);
        // The range key includes the scope, cursor, and rowid sentinel. A
        // scope-only seek with a sentinel would still walk retained history.
        for (recipient, fields) in [
            (DeliveryEventRecipient::Direct(2), 3),
            (DeliveryEventRecipient::Shared(2), 4),
        ] {
            for after in [None, Some(4)] {
                for ceiling in [None, Some(5)] {
                    let (range, params) = delivery_event_range(1, recipient, after, ceiling);
                    for page_size in [1, PAGE_SIZE] {
                        let sql = format!(
                            "SELECT e.seq, e.project_id, e.agent_id, e.message_id, e.kind, e.delivered_ts \
                             {range} ORDER BY e.cursor_seq ASC, e.seq ASC LIMIT {page_size}"
                        );
                        assert_bounded_seek(&conn, &sql, &params, fields);
                        assert!(
                            explain_ops(&conn, &sql, &params).iter().all(|(op, _, _)| {
                                !op.starts_with("Sorter")
                                    && !matches!(op.as_str(), "Sort" | "OpenEphemeral")
                            }),
                            "ordered cursor pages must stream from their scoped index: {sql}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn indexed_queries_use_recipient_range_and_message_primary_keys() {
        let conn = seed(5);
        // Plan labels read SCAN for these unordered seeks; check the programs.
        let (agent, after, max) = (Value::BigInt(2), Value::BigInt(0), Value::BigInt(9));
        assert_bounded_seek(&conn, RECIPIENT_PAGE_SQL, std::slice::from_ref(&agent), 1);
        assert_bounded_seek(
            &conn,
            RECIPIENT_NEXT_SQL,
            &[agent.clone(), after.clone()],
            2,
        );
        assert_bounded_seek(
            &conn,
            RECIPIENT_PAGE_COUNT_SQL,
            &[agent.clone(), max.clone()],
            1,
        );
        assert_bounded_seek(&conn, RECIPIENT_NEXT_COUNT_SQL, &[agent, after, max], 2);
        let (sql, params) = lookup_query("messages", HEADER_COLUMNS, &[1, 2, 3]);
        let rows = conn
            .query_sync(&format!("EXPLAIN QUERY PLAN {sql}"), &params)
            .unwrap();
        let details = rows
            .iter()
            .map(|row| row.get_as::<String>(3).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(details.contains("PRIMARY KEY"), "{details}");
        assert!(!details.contains("SCAN messages"), "{details}");
        assert!(RECIPIENT_RANGE_SQL.ends_with(&format!("LIMIT {RECIPIENT_RANGE_LIMIT}")));
        // The plan label cannot tell a two-column seek from an agent_id-only
        // seek that walks the inbox, and without ORDER BY it even reads SCAN.
        // It still names the index; the program decides the rest: one SeekGE
        // whose key record holds both columns, and no Rewind/Last history walk.
        let plan = conn
            .query_sync(
                &format!("EXPLAIN QUERY PLAN {RECIPIENT_RANGE_SQL}"),
                &[2_i64.into(), 1_i64.into(), 5_i64.into()],
            )
            .unwrap()
            .iter()
            .map(|row| row.get_as::<String>(3).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("USING INDEX idx_message_recipients_agent_message"),
            "{plan}"
        );
        assert_bounded_seek(
            &conn,
            RECIPIENT_RANGE_SQL,
            &[2_i64.into(), 1_i64.into(), 5_i64.into()],
            2,
        );
        for table in ["message_recipients", "project_mailbox_receipts"] {
            assert_bounded_seek(
                &conn,
                &receipt_range_sql(table, "message_id, read_ts, ack_ts"),
                &[2_i64.into(), 1_i64.into(), 5_i64.into()],
                2,
            );
        }
        let hint = conn
            .query_sync(
                &format!("EXPLAIN QUERY PLAN {INBOX_STATS_HINT_SQL}"),
                &[2_i64.into()],
            )
            .unwrap()
            .iter()
            .map(|row| row.get_as::<String>(3).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            hint.contains("SEARCH inbox_stats USING INTEGER PRIMARY KEY"),
            "{hint}"
        );
    }

    #[test]
    fn receipts_of_a_shared_page_take_one_read_unless_the_range_is_full() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 300), i64::MAX, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',id FROM messages; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT id,2,id,NULL FROM messages",
        )
        .unwrap();
        for (ids, statements) in [
            (Vec::new(), 0),
            ((1..=128).collect::<Vec<i64>>(), 1),
            (vec![200, 7, 90], 1),
            // 300 receipts lie between these keys: more than one read returns.
            (vec![300, 1], 2),
        ] {
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let columns = "message_id, read_ts, ack_ts";
            let table = "project_mailbox_receipts";
            let mut found: Vec<i64> = shared_receipt_rows(&recording, table, columns, &ids, 2)
                .unwrap()
                .iter()
                .map(|row| row.get_named("message_id").unwrap())
                .collect();
            found.sort_unstable();
            let mut expected = ids.clone();
            expected.sort_unstable();
            assert_eq!(found, expected);
            assert_eq!(recording.calls.borrow().len(), statements, "{ids:?}");
            if statements == 2 {
                // Without the range, every key must seek the index itself.
                let calls = recording.calls.borrow();
                let (sql, _, rows) = &calls[1];
                assert!(sql.contains("message_id IN (300,1)"), "{sql}");
                assert_eq!(*rows, ids.len());
                let ops = explain_ops(&conn, sql, &[2_i64.into()]);
                assert_eq!(ops.iter().filter(|(op, _, _)| op == "SeekGE").count(), 2);
                assert!(!ops.iter().any(|(op, _, _)| op == "Rewind" || op == "Last"));
            }
        }

        let recording = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let ids: Vec<i64> = (1..=300).collect();
        let visible = visible_deliveries(&recording, 2, &ids).unwrap();
        assert!(visible.iter().map(|delivery| delivery.id).eq(1..=300));
        assert!(visible.iter().all(|one| one.read_ts == Some(one.id)));
        let calls = recording.calls.borrow();
        assert_eq!(calls.len(), 15, "five reads for each of three pages");
        assert!(calls.iter().all(|(sql, binds, rows)| !sql.contains("JOIN")
            && *binds <= SHARED_PAGE_SIZE
            && *rows <= SHARED_PAGE_SIZE));
    }

    pub(super) fn walk_conn() -> DbConn {
        let conn = super::super::tests::test_conn();
        conn.execute_raw("INSERT INTO projects(id,slug,human_key,created_at) VALUES \
            (1,'one','/one',0),(2,'two','/two',0); \
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
            (1,1,'BlueLake','test','test',0,0),(2,1,'GreenStone','test','test',0,0), \
            (3,1,'RedFox','test','test',0,0),(4,2,'GoldFox','test','test',0,0)").unwrap();
        conn
    }

    /// Messages `first..=last` in project 1 from BlueLake. Every `every`-th is
    /// GreenStone's (agent 2) and the rest RedFox's, so other mail interleaves
    /// the inbox. Receipt state varies like [`seed`]; agent 2's `inbox_stats`
    /// row is rebuilt afterwards.
    pub(super) fn seed_walk(
        conn: &DbConn,
        (first, last): (i64, i64),
        every: i64,
        created: fn(i64) -> i64,
        importance: fn(i64) -> &'static str,
    ) {
        conn.execute_raw("BEGIN").unwrap();
        for start in (first..=last).step_by(128) {
            let end = (start + 127).min(last);
            let messages = (start..=end)
                .map(|id| {
                    format!(
                        "({id},1,1,'subject-{id}','body-{id}',{},'{}',{},'thread','{}')",
                        created(id),
                        importance(id),
                        i64::from(id % 3 != 0),
                        ["Handoffs", "other", "é", "É"][usize::try_from(id % 4).unwrap()],
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let receipts = (start..=end)
                .map(|id| {
                    format!(
                        "({id},{},'{}',{},{})",
                        if id % every == 0 { 2 } else { 3 },
                        ["to", "cc", "bcc"][usize::try_from(id % 3).unwrap()],
                        if id % 5 == 0 { "2000000" } else { "NULL" },
                        if id % 7 == 0 { "2500000" } else { "NULL" },
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts, \
                    importance,ack_required,thread_id,topic) VALUES {messages}; \
                 INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
                    VALUES {receipts}"
            ))
            .unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        super::super::rebuild_agent_inbox_stats_sync(conn, 2).unwrap();
    }

    /// A fixture's `created_ts` for a message ID.
    type Created = fn(i64) -> i64;

    fn mixed_importance(id: i64) -> &'static str {
        ["normal", "high", "urgent", "low"][usize::try_from((id / 2) % 4).unwrap()]
    }

    /// The reference query orders by `created_ts` alone, so the engine breaks
    /// timestamp ties in any order. The defined window is newest
    /// `(created_ts, id)` first: take the whole filtered inbox and cut it.
    fn newest_reference(
        conn: &DbConn,
        since: Option<i64>,
        limit: usize,
        filters: InboxFetchOptions<'_>,
    ) -> Vec<InboxRow> {
        let mut rows =
            reference_inbox_rows_from_conn_impl(conn, 1, 2, since, 1_000_000, filters).unwrap();
        rows.sort_by_key(|row| std::cmp::Reverse((row.message.created_ts, row.message.id)));
        rows.truncate(limit);
        rows
    }

    fn query_counts(calls: &[(String, usize, usize)]) -> (usize, usize, usize) {
        let count =
            |wanted: &dyn Fn(&str) -> bool| calls.iter().filter(|(sql, _, _)| wanted(sql)).count();
        (
            count(&|sql| sql.contains("ORDER BY created_ts DESC, id DESC LIMIT 128")),
            count(&|sql| sql == RECIPIENT_PAGE_SQL || sql == RECIPIENT_NEXT_SQL),
            count(&|sql| sql.contains("FROM message_recipients WHERE message_id IN (")),
        )
    }

    #[test]
    fn gh374_header_pages_seek_with_timestamp_extremes_and_ties() {
        fn timestamp(id: i64) -> i64 {
            match id % 4 {
                0 => i64::MIN,
                1 => -1,
                2 => 0,
                _ => i64::MAX,
            }
        }

        // Freeze the incumbent query for a complete-walk comparison. Its
        // timestamp-only ordering does not define the ID order inside a tie.
        fn incumbent_page_query(
            ceiling: Option<i64>,
            skip_at_ceiling: i64,
        ) -> (String, Vec<Value>) {
            let mut sql = format!("SELECT {HEADER_COLUMNS} FROM messages WHERE project_id = ?");
            let mut params = vec![Value::BigInt(1)];
            if let Some(ts) = ceiling {
                sql.push_str(" AND created_ts <= ?");
                params.push(Value::BigInt(ts));
            }
            sql.push_str(" ORDER BY created_ts DESC LIMIT 128 OFFSET ?");
            params.push(Value::BigInt(skip_at_ceiling));
            (sql, params)
        }

        let conn = walk_conn();
        seed_walk(&conn, (1, 520), 1, timestamp, |_| "normal");
        // Leave 129 rows at each timestamp in project 1, plus a foreign
        // project witness at each timestamp. Every tie exceeds one page.
        conn.execute_raw(
            "UPDATE messages SET project_id = 2 WHERE id > 516; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let mut expected = (1_i64..=516)
            .map(|id| (timestamp(id), id))
            .collect::<Vec<_>>();
        expected.sort_unstable_by(|left, right| right.cmp(left));

        with_snapshot(&conn, || {
            for (ceiling, skip) in [
                (None, 0),
                (Some(i64::MAX), 0),
                (Some(i64::MAX), 128),
                (Some(0), 127),
                (Some(-1), 126),
                (Some(i64::MIN), 125),
                (Some(i64::MIN), 129),
            ] {
                let (sql, params) = shared_page_query(1, ceiling, skip);
                let actual = query(&conn, &sql, &params)?
                    .into_iter()
                    .map(|row| {
                        (
                            row.get_named::<i64>("created_ts").unwrap(),
                            row.get_named::<i64>("id").unwrap(),
                        )
                    })
                    .collect::<Vec<_>>();
                let expected_page = expected
                    .iter()
                    .copied()
                    .filter(|(created, _)| ceiling.is_none_or(|upper| *created <= upper))
                    .skip(usize::try_from(skip).unwrap())
                    .take(SHARED_PAGE_SIZE)
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected_page, "ceiling={ceiling:?}, skip={skip}");

                // Relate the seek key to its producing record; do not pin
                // cursor IDs, register numbers, or the number of seek ops.
                // Continuations must anchor on both project and timestamp.
                let ops = explain_ops(&conn, &sql, &params);
                let required_fields = if ceiling.is_some() { 2 } else { 1 };
                let reverse_seek = ops.iter().any(|(op, _, key)| {
                    op == "SeekLE"
                        && ops.iter().any(|(producer, fields, output)| {
                            producer == "MakeRecord" && output == key && *fields >= required_fields
                        })
                });
                assert!(
                    reverse_seek && ops.iter().any(|(op, _, _)| op == "Prev"),
                    "{sql} must use a bounded reverse index seek: {ops:?}",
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
                    "{sql} must not sort or start a history walk: {ops:?}",
                );
            }

            let mut incumbent = Vec::new();
            let mut ceiling = None;
            let mut skip_at_ceiling = 0_i64;
            // Bound the test loop so a broken cursor cannot hang the suite.
            for _ in 0..=expected.len().div_ceil(SHARED_PAGE_SIZE) {
                let (sql, params) = incumbent_page_query(ceiling, skip_at_ceiling);
                let rows = query(&conn, &sql, &params)?;
                assert!(rows.len() <= SHARED_PAGE_SIZE);
                let finished = rows.len() < SHARED_PAGE_SIZE;
                for row in rows {
                    let created = row.get_named::<i64>("created_ts").unwrap();
                    let id = row.get_named::<i64>("id").unwrap();
                    if ceiling == Some(created) {
                        skip_at_ceiling += 1;
                    } else {
                        ceiling = Some(created);
                        skip_at_ceiling = 1;
                    }
                    incumbent.push((created, id));
                }
                if finished {
                    break;
                }
            }
            incumbent.sort_unstable_by(|left, right| right.cmp(left));
            assert_eq!(
                incumbent, expected,
                "incumbent walk changed the message set"
            );
            Ok(())
        })
        .unwrap();

        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1,
        );
    }

    #[test]
    fn newest_first_walk_matches_reference_on_dense_scrambled_and_tied_inboxes() {
        let fixtures: [(&str, Created); 3] = [
            ("monotone", |id| 1_000_000 + id * 1000),
            // Message IDs that do not follow creation time.
            ("scrambled", |id| 1_000_000 + ((id * 17) % 1025) * 1000),
            // Equal-timestamp runs longer than a header page.
            ("tied", |id| 1_000_000 + (id / 300) * 1000),
        ];
        for (name, created) in fixtures {
            let conn = walk_conn();
            seed_walk(&conn, (1, 1024), 2, created, mixed_importance);
            conn.execute_raw(
                "UPDATE messages SET project_id = 2 WHERE id = 1000; \
                PRAGMA foreign_keys = OFF; \
                INSERT INTO message_recipients(message_id,agent_id,kind) VALUES (50000,2,'to')",
            )
            .unwrap();
            for urgent_only in [false, true] {
                for since in [None, Some(created(700))] {
                    for topic in [None, Some("HANDOFFS")] {
                        for limit in [1, 20, 100] {
                            let filters = InboxFetchOptions {
                                urgent_only,
                                topic,
                                ..options()
                            };
                            let expected = newest_reference(&conn, since, limit, filters);
                            let actual =
                                fetch_inbox_rows_from_conn_impl(&conn, 1, 2, since, limit, filters)
                                    .unwrap();
                            same_rows(&actual, &expected);
                        }
                    }
                }
            }
            // The walk, not the receipt scan, served the default window.
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let rows = with_snapshot(&recording, || {
                fetch_direct(&recording, 1, 2, None, 20, options())
            })
            .unwrap();
            assert_eq!(rows.len(), 20, "{name}");
            same_rows(&rows, &newest_reference(&conn, None, 20, options()));
            assert!(
                recording
                    .calls
                    .borrow()
                    .iter()
                    .all(|(sql, binds, rows)| !sql.contains("JOIN")
                        && *binds <= PAGE_SIZE
                        && *rows <= PAGE_SIZE),
                "{name}: every walk lookup stays bounded"
            );
            let (pages, receipt_pages, batches) = query_counts(&recording.calls.borrow());
            assert!(pages >= 1, "{name}: no header page was read");
            assert_eq!(receipt_pages, 0, "{name}: the receipt scan ran");
            if name == "scrambled" {
                assert!(batches > 0, "{name}: wide ID ranges must use key batches");
            } else {
                assert_eq!(batches, 0, "{name}: one range read covers a page");
            }
        }
    }

    #[test]
    fn walk_cap_stale_or_missing_counts_and_state_filters_keep_exact_rows() {
        let conn = walk_conn();
        // GreenStone receives 1 in 40: a 20-row window needs ~800 headers.
        seed_walk(
            &conn,
            (1, 4096),
            40,
            |id| 1_000_000 + id * 1000,
            mixed_importance,
        );
        let run = |limit, filters: InboxFetchOptions<'_>| {
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let actual = with_snapshot(&recording, || {
                fetch_direct(&recording, 1, 2, None, limit, filters)
            })
            .unwrap();
            let expected = newest_reference(&conn, None, limit, filters);
            same_rows(&actual, &expected);
            (expected.len(), query_counts(&recording.calls.borrow()))
        };
        // An understated count caps the walk at 64 rows: one header page, then
        // the exact receipt scan. Returning the walk's partial window would
        // come back short of the reference.
        conn.execute_raw("UPDATE inbox_stats SET total_count = 256 WHERE agent_id = 2")
            .unwrap();
        for limit in [20, 60] {
            let (len, (pages, receipt_pages, _)) = run(limit, options());
            assert_eq!(len, limit);
            assert_eq!((pages, receipt_pages > 0), (1, true), "limit {limit}");
        }
        // An overstated count still allows this moderately interleaved window
        // to finish within the independent speculation ceiling.
        conn.execute_raw("UPDATE inbox_stats SET total_count = 100000 WHERE agent_id = 2")
            .unwrap();
        let (len, (pages, receipt_pages, _)) = run(20, options());
        assert_eq!((len, pages, receipt_pages), (20, 7, 0));
        // Read/ACK-state filters keep the receipt scan whatever the count says.
        for filters in [
            InboxFetchOptions {
                unread_only: true,
                ..options()
            },
            InboxFetchOptions {
                ack_required_only: true,
                ..options()
            },
            InboxFetchOptions {
                ack_overdue_before: Some(3_000_000),
                ..options()
            },
        ] {
            let (_, (pages, receipt_pages, _)) = run(20, filters);
            assert_eq!((pages, receipt_pages > 0), (0, true));
        }
        // No count row, then no table: the receipt scan, without an error.
        conn.execute_raw("DELETE FROM inbox_stats WHERE agent_id = 2")
            .unwrap();
        let (_, (pages, _, _)) = run(20, options());
        assert_eq!(pages, 0);
        conn.execute_raw("DROP TABLE inbox_stats").unwrap();
        let (_, (pages, _, _)) = run(20, options());
        assert_eq!(pages, 0);
    }

    #[test]
    fn inflated_stats_bound_speculation_without_truncating_the_inbox() {
        let conn = walk_conn();
        // Only five receipts belong to GreenStone; the other project mail
        // must not become its scan budget merely because the hint is inflated.
        seed_walk(
            &conn,
            (1, 4096),
            4096,
            |id| 1_000_000 + id * 1000,
            mixed_importance,
        );
        conn.execute_raw(
            "UPDATE message_recipients SET agent_id = 2 WHERE message_id IN (1,2,3,4); \
             UPDATE inbox_stats SET total_count = 9223372036854775807 WHERE agent_id = 2; \
             PRAGMA query_only = ON",
        )
        .unwrap();

        let run = |case: &str, since, limit, filters, expected_ids: &[i64]| {
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let rows =
                fetch_inbox_rows_from_conn_impl(&recording, 1, 2, since, limit, filters).unwrap();
            same_rows(&rows, &newest_reference(&conn, since, limit, filters));
            assert_eq!(
                rows.iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                expected_ids,
                "{case}",
            );
            let calls = recording.calls.borrow();
            let (header_pages, receipt_pages, _) = query_counts(&calls);
            assert!(
                (1..=8).contains(&header_pages),
                "{case}: inflated stats caused {header_pages} speculative header pages",
            );
            assert_eq!(
                receipt_pages, 1,
                "{case}: the exact fallback must read the five-receipt inbox",
            );
        };

        // The speculative window contains only the newest receipt. The
        // fallback must recover the older messages rather than return it.
        run("unfiltered", None, 5, options(), &[4096, 4, 3, 2, 1]);
        run("cutoff", Some(1_003_000), 5, options(), &[4096, 4]);
        run(
            "urgent",
            None,
            5,
            InboxFetchOptions {
                urgent_only: true,
                ..options()
            },
            &[4, 3, 2],
        );
        run(
            "topic",
            None,
            5,
            InboxFetchOptions {
                topic: Some("HANDOFFS"),
                ..options()
            },
            &[4096, 4],
        );

        // A filled window is still provisional while its boundary timestamp
        // continues across pages. Exhausting the budget must use the exact
        // fallback to preserve the message-ID tie break.
        conn.execute_raw(
            "PRAGMA query_only = OFF; \
             UPDATE messages SET created_ts = 1000000; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        run("timestamp boundary", None, 1, options(), &[4096]);
        assert_eq!(
            conn.query_sync(INBOX_STATS_HINT_SQL, &[Value::BigInt(2)])
                .unwrap()[0]
                .get_named::<i64>("total_count")
                .unwrap(),
            i64::MAX,
            "a read must not repair or otherwise mutate the cached hint",
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn gh374_missing_hint_probe_keeps_small_and_sparse_inboxes_exact() {
        for (every, expected_header_pages) in [(40, 0), (8, 1)] {
            let conn = walk_conn();
            seed_walk(
                &conn,
                (1, 4096),
                every,
                |id| 1_000_000 + id * 1000,
                mixed_importance,
            );
            conn.execute_raw("DELETE FROM inbox_stats WHERE agent_id = 2; PRAGMA query_only = ON")
                .unwrap();
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let rows =
                fetch_inbox_rows_from_conn_impl(&recording, 1, 2, None, 20, options()).unwrap();
            same_rows(&rows, &newest_reference(&conn, None, 20, options()));
            assert_eq!(rows.len(), 20);
            let calls = recording.calls.borrow();
            let (header_pages, receipt_pages, _) = query_counts(&calls);
            assert_eq!(header_pages, expected_header_pages, "every {every}");
            assert!(
                receipt_pages > 0,
                "every {every}: exact fallback did not run"
            );
            let probe_rows = calls
                .iter()
                .filter(|(sql, _, _)| sql == INBOX_RECEIPT_SIZE_PROBE_SQL)
                .map(|(_, _, rows)| *rows)
                .collect::<Vec<_>>();
            assert_eq!(
                probe_rows,
                [usize::try_from(4096 / every).unwrap().min(PAGE_SIZE)],
            );
            // The sparse case finds only 16 of the requested 20 receipts in
            // its first header page. It must discard that partial window.
            if every == 8 {
                assert_eq!(
                    rows.iter()
                        .map(|row| row.message.id.unwrap())
                        .collect::<Vec<_>>(),
                    (0..20).map(|offset| 4096 - offset * 8).collect::<Vec<_>>(),
                );
            }
            conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        }
    }

    /// The pre-GH#399 shared plan, run live on the same connection for work
    /// and result comparisons. These fixtures all have a visible viewer;
    /// read its actual inception so timestamp-extreme cases stay faithful.
    fn original_shared_rows(
        conn: &impl SyncQuery,
        since: Option<i64>,
        limit: usize,
        filters: InboxFetchOptions<'_>,
    ) -> Result<Vec<InboxRow>, DbError> {
        let viewer = query(
            conn,
            crate::project_mailbox::SHARED_VIEWER_SQL,
            &[2_i64.into()],
        )?;
        let viewer = SharedViewer {
            project_id: 1,
            agent_id: 2,
            inception: viewer[0].get_named("inception_ts").map_err(db_error)?,
        };
        let newest = shared_header_window(conn, viewer, since, limit, filters, None)?
            .expect("unbounded reference must finish its shared window");
        hydrate(conn, 1, newest, filters.body_policy, false)
    }

    #[test]
    fn gh399_unread_shared_work_is_independent_of_unrelated_message_history() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 257), i64::MAX, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',CASE WHEN id <= 200 THEN -9223372036854775808 \
             ELSE 9223372036854775807 END FROM messages; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT id,2,CASE WHEN id <= 252 THEN 1 ELSE NULL END,NULL FROM messages; \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts) \
             VALUES(257,2,'to',1); \
             UPDATE messages SET created_ts = 1000 WHERE id <= 257",
        )
        .unwrap();
        let mut previous_last = 257;
        let mut work_by_state = HashMap::new();
        for message_count in [2_000, 10_000] {
            seed_walk(
                &conn,
                (previous_last + 1, message_count),
                i64::MAX,
                |id| id * 1000,
                |_| "normal",
            );
            previous_last = message_count;
            for all_read in [false, true] {
                conn.execute_raw(if all_read {
                    "UPDATE project_mailbox_receipts SET read_ts = 1 WHERE agent_id = 2"
                } else {
                    "UPDATE project_mailbox_receipts SET read_ts = NULL \
                     WHERE agent_id = 2 AND message_id > 252"
                })
                .unwrap();
                conn.execute_raw("PRAGMA query_only = ON").unwrap();
                let filters = InboxFetchOptions {
                    unread_only: true,
                    body_policy: InboxBodyPolicy::MetadataOnly,
                    ..options()
                };
                let old = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let started = std::time::Instant::now();
                let expected =
                    with_snapshot(&old, || original_shared_rows(&old, None, 20, filters)).unwrap();
                let original_us = started.elapsed().as_micros();
                let observed = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let started = std::time::Instant::now();
                let actual = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
                    &observed, 1, 2, None, 20, filters,
                )
                .unwrap();
                let candidate_us = started.elapsed().as_micros();
                same_rows(&actual, &expected);
                let expected_ids: Vec<i64> = if all_read {
                    Vec::new()
                } else {
                    vec![256, 255, 254, 253]
                };
                assert_eq!(
                    actual
                        .iter()
                        .map(|row| row.message.id.unwrap())
                        .collect::<Vec<_>>(),
                    expected_ids,
                    "direct read receipt must suppress the shared copy; creation-time ties use ID"
                );
                let calls = observed.calls.borrow();
                assert_eq!(
                    query_counts(&calls).0,
                    1,
                    "sparse filtered reads must stop speculative project-header work"
                );
                let delivery_pages: Vec<_> = calls
                    .iter()
                    .filter(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL)
                    .collect();
                assert_eq!(delivery_pages.len(), 3);
                assert_eq!(
                    delivery_pages
                        .iter()
                        .map(|(_, _, rows)| *rows)
                        .sum::<usize>(),
                    257
                );
                let header_rows = calls
                    .iter()
                    .filter(|(sql, _, _)| {
                        sql.starts_with(&format!(
                            "SELECT {HEADER_COLUMNS} FROM messages WHERE id IN"
                        ))
                    })
                    .map(|(_, _, rows)| *rows)
                    .sum::<usize>();
                assert_eq!(
                    header_rows,
                    expected_ids.len(),
                    "read receipts must be filtered before headers"
                );
                assert!(calls.iter().all(|(sql, binds, rows)| !sql.contains("JOIN")
                    && *binds <= SHARED_PAGE_SIZE
                    && *rows <= SHARED_PAGE_SIZE));
                assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
                let work = (calls.len(), delivery_pages.len(), header_rows);
                if let Some(previous) = work_by_state.insert(all_read, work) {
                    assert_eq!(
                        work, previous,
                        "unrelated messages changed shared inbox work"
                    );
                }
                assert!(
                    query_counts(&old.calls.borrow()).0
                        >= usize::try_from(message_count).unwrap() / SHARED_PAGE_SIZE,
                    "live incumbent must still exercise the project-history scan"
                );
                let original_pages = query_counts(&old.calls.borrow()).0;
                let candidate_pages = query_counts(&calls).0;
                println!(
                    "{{\"case\":\"gh399_sparse_shared\",\"messages\":{message_count},\"shared_deliveries\":257,\"all_read\":{all_read},\"limit\":20,\"original_header_pages\":{original_pages},\"candidate_header_pages\":{candidate_pages},\"delivery_pages\":3,\"candidate_header_probes\":{header_rows},\"original_us\":{original_us},\"candidate_us\":{candidate_us}}}"
                );
                conn.execute_raw("PRAGMA query_only = OFF").unwrap();
            }
        }
        // The cursor must seek on both project and timestamp, including signed
        // extremes and the second page of a long timestamp tie. Verify the
        // actual pinned engine's program, not only its optimistic plan label.
        for (floor, skip) in [(i64::MIN, 0_i64), (i64::MIN, 128), (i64::MAX, 56)] {
            let sql = crate::project_mailbox::DELIVERY_PAGE_SQL;
            let params = [1_i64.into(), floor.into(), skip.into()];
            assert_bounded_seek(&conn, sql, &params, 2);
            let ops = explain_ops(&conn, sql, &params);
            assert!(
                ops.iter().all(|(op, _, _)| !matches!(
                    op.as_str(),
                    "Rewind"
                        | "Last"
                        | "OpenEphemeral"
                        | "SorterOpen"
                        | "SorterInsert"
                        | "SorterSort"
                        | "Sort"
                )),
                "delivery cursor must seek without sorting or walking another project's history: {ops:?}"
            );
        }
    }

    #[test]
    fn gh399_sparse_shared_header_speculation_falls_back_without_losing_old_mail() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 2_000), i64::MAX, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(1,1,'to',9223372036854775807),(2,1,'to',-9223372036854775808); \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let observed = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let filters = InboxFetchOptions {
            unread_only: true,
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        let actual = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
            &observed, 1, 2, None, 20, filters,
        )
        .unwrap();
        let expected =
            with_snapshot(&conn, || original_shared_rows(&conn, None, 20, filters)).unwrap();
        same_rows(&actual, &expected);
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(query_counts(&observed.calls.borrow()).0, 1);
        assert_eq!(
            observed
                .calls
                .borrow()
                .iter()
                .filter(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL)
                .count(),
            1
        );
    }

    #[test]
    fn shared_delivery_receipts_are_read_once_across_the_selected_rows() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 257), i64::MAX, |id| id * 1000, mixed_importance);
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',-id FROM messages; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT id,2,2000000,2500000 FROM messages; \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
             VALUES(256,2,'bcc',2000000,2500000)",
        )
        .unwrap();
        let metadata = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        let cases = [
            ("default", metadata),
            (
                "urgent",
                InboxFetchOptions {
                    urgent_only: true,
                    ..metadata
                },
            ),
            (
                "topic",
                InboxFetchOptions {
                    topic: Some("HANDOFFS"),
                    ..metadata
                },
            ),
            (
                "empty_topic",
                InboxFetchOptions {
                    topic: Some("absent"),
                    ..metadata
                },
            ),
        ];
        let mut previous_last = 257;
        let mut work_by_case = HashMap::new();
        for message_count in [2_000, 10_000] {
            seed_walk(
                &conn,
                (previous_last + 1, message_count),
                i64::MAX,
                |id| id * 1000,
                mixed_importance,
            );
            previous_last = message_count;
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            for (case, filters) in cases {
                let expected = unbounded_shared_merge(&conn, None, 20, filters);
                let candidate = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let actual =
                    fetch_inbox_rows_from_conn_impl(&candidate, 1, 2, None, 20, filters).unwrap();
                same_rows(&actual, &expected);
                if case == "empty_topic" {
                    assert!(actual.is_empty());
                } else {
                    assert_eq!(actual.len(), 20, "{case}");
                    assert!(actual.iter().all(|row| row.read_ts == Some(2_000_000)));
                    assert!(actual.iter().all(|row| row.ack_ts == Some(2_500_000)));
                }
                assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
                if matches!(case, "default" | "topic") {
                    assert_eq!(
                        actual
                            .iter()
                            .find(|row| row.message.id == Some(256))
                            .map(|row| row.kind.as_str()),
                        Some("bcc"),
                        "direct delivery must remain present and override the shared copy"
                    );
                }
                let calls = candidate.calls.borrow();
                let header_pages = query_counts(&calls).0;
                assert_eq!(header_pages, 8, "{case}: bounded header speculation");
                let delivery_rows: usize = calls
                    .iter()
                    .filter(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL)
                    .map(|(_, _, rows)| *rows)
                    .sum();
                assert_eq!(delivery_rows, 257, "{case}: exhaust actual deliveries");
                let receipt_calls: Vec<_> = calls
                    .iter()
                    .filter(|(sql, _, _)| {
                        sql.starts_with(
                            "SELECT message_id, read_ts, ack_ts FROM project_mailbox_receipts",
                        )
                    })
                    .collect();
                let receipt_rows: usize = receipt_calls.iter().map(|(_, _, rows)| *rows).sum();
                // The shared lane retains its own top twenty before merging
                // with the one direct row, 256. Every planted shared receipt
                // exists, so one read returns all from the oldest retained
                // message to the newest: 237 to 257, 218 to 253 (four of every
                // eight are urgent) and 176 to 252 (every fourth has the topic).
                let expected_receipts: usize = match case {
                    "default" => 21,
                    "urgent" => 36,
                    "topic" => 77,
                    _ => 0,
                };
                assert_eq!(receipt_rows, expected_receipts, "{case}");
                assert_eq!(receipt_calls.len(), usize::from(expected_receipts > 0));
                assert!(calls.iter().all(|(_, _, rows)| *rows <= PAGE_SIZE));
                let work = (calls.len(), header_pages, delivery_rows, receipt_rows);
                if let Some(previous) = work_by_case.insert(case, work) {
                    assert_eq!(work, previous, "{case}: unrelated history changed work");
                }
            }
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        }
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn shared_default_fallback_completes_partial_windows_across_timestamp_ties() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 1400), i64::MAX, |_| 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(1,1,'to',9223372036854775807),(40,1,'to',0), \
                   (1399,1,'to',-9223372036854775808),(1400,1,'to',1); \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
             VALUES(1400,2,'cc',2000,3000); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             VALUES(40,2,2000,3000); \
             UPDATE agents SET inception_ts=1000 WHERE id=2; PRAGMA query_only = ON",
        )
        .unwrap();
        for since in [None, Some(999), Some(1000)] {
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let actual =
                fetch_inbox_rows_from_conn_impl(&recording, 1, 2, since, 20, options()).unwrap();
            same_rows(
                &actual,
                &unbounded_shared_merge(&conn, since, 20, options()),
            );
            if since == Some(1000) {
                assert!(actual.is_empty(), "since_ts is exclusive");
                assert_eq!(query_counts(&recording.calls.borrow()).0, 1);
                continue;
            }
            assert_eq!(
                actual
                    .iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                [1400, 1399, 40, 1],
                "retain both the speculative match and older shared deliveries"
            );
            assert_eq!(actual[0].kind, "cc");
            assert_eq!(actual[2].read_ts, Some(2000));
            assert_eq!(actual[2].ack_ts, Some(3000));
            assert!(
                actual
                    .iter()
                    .all(|row| row.message.body_md.starts_with("body-"))
            );
            let calls = recording.calls.borrow();
            assert_eq!(query_counts(&calls).0, 8);
            assert_eq!(
                calls
                    .iter()
                    .filter(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL)
                    .map(|(_, _, rows)| *rows)
                    .sum::<usize>(),
                4
            );
        }
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn shared_candidate_only_fallback_retains_read_and_ack_state() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 1600), i64::MAX, |id| id * 1000, |_| "high");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',-id FROM messages WHERE id <= 17; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT message_id,2,2000000,2500000 FROM project_mailbox_deliveries; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let recording = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let actual = crate::project_mailbox::fetch_project_mailbox_rows_with_policy(
            &recording,
            1,
            2,
            None,
            10,
            InboxFetchOptions {
                body_policy: InboxBodyPolicy::MetadataOnly,
                ..options()
            },
            true,
        )
        .unwrap();
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            (8..=17).rev().collect::<Vec<_>>()
        );
        assert!(actual.iter().all(|row| row.read_ts == Some(2_000_000)));
        assert!(actual.iter().all(|row| row.ack_ts == Some(2_500_000)));
        assert!(
            actual
                .iter()
                .all(|row| row.kind == crate::project_mailbox::PROJECT_MAILBOX_KIND)
        );
        assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
        assert_eq!(query_counts(&recording.calls.borrow()).0, 8);
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn gh399_sparse_shared_header_filters_bound_unrelated_history() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 2_000), i64::MAX, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(2,1,'to',9223372036854775807),(4,1,'to',0), \
             (8,1,'to',-9223372036854775808),(2000,1,'to',-1); \
             UPDATE messages SET importance='urgent' WHERE id IN (4,8,2000); \
             UPDATE messages SET created_ts=8000 WHERE id=4",
        )
        .unwrap();
        let metadata = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        let mut previous_last = 2_000;
        for message_count in [2_000, 10_000] {
            if message_count > previous_last {
                seed_walk(
                    &conn,
                    (previous_last + 1, message_count),
                    i64::MAX,
                    |id| id * 1000,
                    |_| "normal",
                );
                previous_last = message_count;
            }
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            for (case, filters, expected_ids) in [
                ("unfiltered", metadata, vec![2000, 8, 4, 2]),
                (
                    "urgent",
                    InboxFetchOptions {
                        urgent_only: true,
                        ..metadata
                    },
                    vec![2000, 8, 4],
                ),
                (
                    "topic",
                    InboxFetchOptions {
                        topic: Some("HANDOFFS"),
                        ..metadata
                    },
                    vec![2000, 8, 4],
                ),
                (
                    "absent_topic",
                    InboxFetchOptions {
                        topic: Some("absent"),
                        ..metadata
                    },
                    vec![],
                ),
            ] {
                let original = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let expected = unbounded_shared_merge(&original, None, 20, filters);
                let candidate = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let actual =
                    fetch_inbox_rows_from_conn_impl(&candidate, 1, 2, None, 20, filters).unwrap();
                same_rows(&actual, &expected);
                assert_eq!(
                    actual
                        .iter()
                        .map(|row| row.message.id.unwrap())
                        .collect::<Vec<_>>(),
                    expected_ids,
                    "{case}: preserve old mail, timestamp ties and a speculative partial window"
                );
                let original_pages = query_counts(&original.calls.borrow()).0;
                assert!(
                    original_pages >= usize::try_from(message_count).unwrap() / SHARED_PAGE_SIZE,
                    "{case}: the incumbent must exercise the project-history scan"
                );
                let calls = candidate.calls.borrow();
                let header_pages = query_counts(&calls).0;
                assert_eq!(
                    header_pages, 8,
                    "{case}: project history must not set the budget"
                );
                let delivery_rows: usize = calls
                    .iter()
                    .filter(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL)
                    .map(|(_, _, rows)| *rows)
                    .sum();
                assert_eq!(
                    delivery_rows, 4,
                    "{case}: fallback visits actual deliveries"
                );
                assert!(calls.iter().all(|(sql, binds, rows)| !sql.contains("JOIN")
                    && *binds <= PAGE_SIZE
                    && *rows <= PAGE_SIZE));
                assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
                println!(
                    "{{\"case\":\"gh399_header_{case}\",\"messages\":{message_count},\"shared_deliveries\":4,\"original_header_pages\":{original_pages},\"candidate_header_pages\":{header_pages},\"delivery_rows\":{delivery_rows}}}"
                );
            }
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        }
    }

    #[test]
    fn gh399_interleaved_shared_windows_keep_the_short_header_path() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 4_096), i64::MAX, |id| id * 1000, |_| "high");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',-id FROM messages WHERE id % 16 = 0; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        for filters in [
            options(),
            InboxFetchOptions {
                urgent_only: true,
                ..options()
            },
            InboxFetchOptions {
                topic: Some("HANDOFFS"),
                ..options()
            },
        ] {
            let observed = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let actual =
                fetch_inbox_rows_from_conn_impl(&observed, 1, 2, None, 20, filters).unwrap();
            same_rows(&actual, &unbounded_shared_merge(&conn, None, 20, filters));
            assert_eq!(
                actual
                    .iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                (0..20).map(|offset| 4096 - offset * 16).collect::<Vec<_>>()
            );
            assert_eq!(query_counts(&observed.calls.borrow()).0, 3);
            assert!(
                observed
                    .calls
                    .borrow()
                    .iter()
                    .all(|(sql, _, _)| sql != crate::project_mailbox::DELIVERY_PAGE_SQL),
                "moderately interleaved recent mail must not scan delivery history"
            );
            assert!(
                actual
                    .iter()
                    .all(|row| row.message.body_md.starts_with("body-"))
            );
        }
    }

    #[test]
    fn gh399_shared_header_budget_preserves_large_windows_and_timestamp_boundaries() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 1_400), i64::MAX, |id| id * 1000, |_| "high");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',-id FROM messages; PRAGMA query_only = ON",
        )
        .unwrap();
        let filters = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        for (limit, expected_pages, fallback) in [
            (20, 1, false),
            (128, 2, false),
            (129, 2, false),
            (256, 3, false),
            (897, 8, false),
            (1024, 8, true),
            (2000, 8, true),
        ] {
            let observed = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let actual =
                fetch_inbox_rows_from_conn_impl(&observed, 1, 2, None, limit, filters).unwrap();
            same_rows(
                &actual,
                &unbounded_shared_merge(&conn, None, limit, filters),
            );
            assert_eq!(
                actual
                    .iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                (1..=1400).rev().take(limit).collect::<Vec<_>>()
            );
            let calls = observed.calls.borrow();
            assert_eq!(query_counts(&calls).0, expected_pages, "limit={limit}");
            assert_eq!(
                calls
                    .iter()
                    .any(|(sql, _, _)| sql == crate::project_mailbox::DELIVERY_PAGE_SQL),
                fallback,
                "limit={limit}: exhaust speculation without publishing a partial window"
            );
        }
    }

    #[test]
    fn gh399_dense_and_time_bounded_unread_reads_keep_the_short_header_path() {
        let conn = walk_conn();
        seed_walk(&conn, (1, 600), i64::MAX, |id| id * 1000, |_| "high");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,project_id,'to',-id FROM messages; PRAGMA query_only = ON",
        )
        .unwrap();
        for filters in [
            options(),
            InboxFetchOptions {
                unread_only: true,
                ..options()
            },
            InboxFetchOptions {
                ack_required_only: true,
                ..options()
            },
        ] {
            for since in [None, Some(599_000), Some(600_000)] {
                let observed = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let actual = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
                    &observed, 1, 2, since, 20, filters,
                )
                .unwrap();
                let expected =
                    with_snapshot(&conn, || original_shared_rows(&conn, since, 20, filters))
                        .unwrap();
                same_rows(&actual, &expected);
                assert_eq!(query_counts(&observed.calls.borrow()).0, 1);
                assert!(
                    observed
                        .calls
                        .borrow()
                        .iter()
                        .all(|(sql, _, _)| sql != crate::project_mailbox::DELIVERY_PAGE_SQL),
                    "a complete recent window must not scan delivery history"
                );
            }
        }
    }

    #[test]
    fn gh399_cancelled_delivery_fallback_releases_its_snapshot() {
        struct Interrupt<'a> {
            conn: &'a DbConn,
            cx: &'a Cx,
            target: &'a str,
            interrupted: Cell<bool>,
            queries_after_cancel: Cell<usize>,
            releases_after_cancel: Cell<usize>,
        }
        impl SyncQuery for Interrupt<'_> {
            fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, SqlError> {
                if self.cx.is_cancel_requested() {
                    self.queries_after_cancel
                        .set(self.queries_after_cancel.get() + 1);
                }
                let rows = self.conn.query_sync(sql, params)?;
                if sql.starts_with(self.target) {
                    self.interrupted.set(true);
                    self.cx.set_cancel_requested(true);
                }
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), SqlError> {
                if self.cx.is_cancel_requested() && sql == "RELEASE SAVEPOINT am_inbox_read" {
                    self.releases_after_cancel
                        .set(self.releases_after_cancel.get() + 1);
                }
                self.conn.execute_raw(sql)
            }
        }
        let conn = walk_conn();
        seed_walk(&conn, (1, 600), i64::MAX, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(1,1,'to',0),(2,1,'to',0),(3,1,'to',0); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts) VALUES(1,2,1); \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let filters = InboxFetchOptions {
            unread_only: true,
            ..options()
        };
        let control = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let expected = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
            &control, 1, 2, None, 20, filters,
        )
        .unwrap();
        assert_eq!(expected.len(), 2);
        let header_prefix = format!("SELECT {HEADER_COLUMNS} FROM messages WHERE id IN");
        let receipts = receipt_range_sql("project_mailbox_receipts", "message_id, read_ts, ack_ts");
        for prefix in [
            crate::project_mailbox::DELIVERY_PAGE_SQL,
            receipts.as_str(),
            header_prefix.as_str(),
        ] {
            assert!(
                control
                    .calls
                    .borrow()
                    .iter()
                    .any(|(sql, _, _)| sql.starts_with(prefix)),
                "delivery cancellation stage did not execute: {prefix}"
            );
            let cx = Cx::for_testing();
            let interrupt = Interrupt {
                conn: &conn,
                cx: &cx,
                target: prefix,
                interrupted: Cell::new(false),
                queries_after_cancel: Cell::new(0),
                releases_after_cancel: Cell::new(0),
            };
            let cancellable = CancellableRead::new(&interrupt, &cx);
            let result = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
                &cancellable,
                1,
                2,
                None,
                20,
                filters,
            );
            assert!(
                matches!(cancellable.finish(result), Outcome::Cancelled(_)),
                "{prefix}"
            );
            assert!(interrupt.interrupted.get(), "{prefix}");
            assert_eq!(interrupt.queries_after_cancel.get(), 0, "{prefix}");
            assert_eq!(interrupt.releases_after_cancel.get(), 1, "{prefix}");
            assert!(
                conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err(),
                "{prefix}"
            );
            let reused = crate::project_mailbox::fetch_project_mailbox_rows_from_conn(
                &conn, 1, 2, None, 20, filters,
            )
            .unwrap();
            same_rows(&reused, &expected);
        }
    }

    /// The pre-GH#374 merge, retained as an independent exact-result/work
    /// comparison: each lane reads its complete top-N before merging. Keep
    /// the original shared header plan even as production changes its plan.
    fn unbounded_shared_merge(
        conn: &impl SyncQuery,
        since: Option<i64>,
        limit: usize,
        filters: InboxFetchOptions<'_>,
    ) -> Vec<InboxRow> {
        with_snapshot(conn, || {
            let direct = fetch_direct(conn, 1, 2, since, limit, filters)?;
            let shared = original_shared_rows(conn, since, limit, filters)?;
            Ok(crate::project_mailbox::merge_inbox_rows(
                direct, shared, limit,
            ))
        })
        .unwrap()
    }

    #[test]
    fn gh399_unread_and_ack_windows_skip_unrelated_project_history() {
        let conn = walk_conn();
        seed_walk(
            &conn,
            (1, 8192),
            i64::MAX,
            |id| 1_000_000 + id * 1000,
            |_| "normal",
        );
        let deliveries = (128..=8192)
            .step_by(128)
            .map(|id| format!("({id},1,'to',{})", 100_000 - id))
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_raw(&format!(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES {deliveries}; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT message_id,2,1,1 FROM project_mailbox_deliveries; \
             UPDATE project_mailbox_receipts SET read_ts=NULL \
             WHERE message_id IN (128,1024,4096,8064); \
             UPDATE project_mailbox_receipts SET ack_ts=NULL \
             WHERE message_id IN (256,1024,4096,8192); \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
             VALUES(1024,2,'to',1,1); PRAGMA query_only = ON"
        ))
        .unwrap();
        let viewer = SharedViewer {
            project_id: 1,
            agent_id: 2,
            inception: 0,
        };
        let metadata = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        let cases = [
            (
                "unread",
                InboxFetchOptions {
                    unread_only: true,
                    ..metadata
                },
                vec![8064, 4096, 128],
            ),
            (
                "pending_ack",
                InboxFetchOptions {
                    ack_required_only: true,
                    ..metadata
                },
                vec![8192, 4096, 256],
            ),
            (
                "overdue_ack",
                InboxFetchOptions {
                    ack_overdue_before: Some(8_000_000),
                    ..metadata
                },
                vec![4096, 256],
            ),
            (
                "unread_pending_ack",
                InboxFetchOptions {
                    unread_only: true,
                    ack_required_only: true,
                    ..metadata
                },
                vec![4096],
            ),
            (
                "unread_urgent",
                InboxFetchOptions {
                    unread_only: true,
                    urgent_only: true,
                    ..metadata
                },
                vec![],
            ),
            (
                "unread_missing_topic",
                InboxFetchOptions {
                    unread_only: true,
                    topic: Some("missing-topic"),
                    ..metadata
                },
                vec![],
            ),
        ];
        for (case, filters, expected_ids) in cases {
            let original = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let candidate = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            // The unchanged, uncapped header reader is the incumbent in the
            // same invocation, rather than a self-comparison of the new route.
            let start = std::time::Instant::now();
            let expected = with_snapshot(&original, || {
                let window = shared_header_window(&original, viewer, None, 20, filters, None)?
                    .expect("uncapped reader completes");
                hydrate(&original, 1, window, filters.body_policy, false)
            })
            .unwrap();
            let original_us = start.elapsed().as_micros();
            let start = std::time::Instant::now();
            let actual =
                fetch_inbox_rows_from_conn_impl(&candidate, 1, 2, None, 20, filters).unwrap();
            let candidate_us = start.elapsed().as_micros();
            same_rows(&actual, &expected);
            assert_eq!(
                actual
                    .iter()
                    .map(|row| row.message.id.unwrap())
                    .collect::<Vec<_>>(),
                expected_ids,
                "{case}: planted recipients, read state and ACK state must agree"
            );
            let (original_pages, _, _) = query_counts(&original.calls.borrow());
            let calls = candidate.calls.borrow();
            let (candidate_pages, _, _) = query_counts(&calls);
            assert!(
                original_pages >= 64,
                "{case}: incumbent must walk project history"
            );
            assert_eq!(candidate_pages, 1, "{case}: bounded newest-first attempt");
            let delivery_rows: usize = calls
                .iter()
                .filter(|(sql, _, _)| {
                    sql.starts_with(
                        "SELECT message_id, delivered_ts FROM project_mailbox_deliveries",
                    )
                })
                .map(|(_, _, rows)| *rows)
                .sum();
            assert_eq!(delivery_rows, 64, "{case}: only actual shared deliveries");
            assert!(calls.iter().all(|(_, _, rows)| *rows <= PAGE_SIZE));
            assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
            println!(
                "{{\"case\":\"gh399_{case}\",\"messages\":8192,\"shared_deliveries\":64,\"original_header_pages\":{original_pages},\"candidate_header_pages\":{candidate_pages},\"delivery_rows\":{delivery_rows},\"original_us\":{original_us},\"candidate_us\":{candidate_us}}}"
            );
        }
        // Reads did not create receipts or leave their nested snapshot open.
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            64
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn gh399_delivery_pages_preserve_imported_times_visibility_and_dense_reads() {
        let conn = walk_conn();
        seed_walk(
            &conn,
            (1, 520),
            i64::MAX,
            |id| ((id * 373) % 521) * 1000,
            |_| "normal",
        );
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             SELECT id,1,'to',-9223372036854775808 FROM messages; \
             UPDATE project_mailbox_deliveries SET delivered_ts=9223372036854775807 \
             WHERE message_id>260; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             SELECT id,2,1,NULL FROM messages; \
             UPDATE project_mailbox_receipts SET read_ts=NULL WHERE message_id<=16; \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
             VALUES(7,2,'bcc',1,1); \
             UPDATE messages SET sender_id=2 WHERE id=10; \
             UPDATE messages SET project_id=2 WHERE id=12; \
             UPDATE project_mailbox_deliveries SET project_id=2 WHERE message_id=13; \
             UPDATE agents SET inception_ts=20000 WHERE id=2; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let filters = InboxFetchOptions {
            unread_only: true,
            ..options()
        };
        let recording = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let actual =
            fetch_inbox_rows_from_conn_impl(&recording, 1, 2, Some(50_000), 20, filters).unwrap();
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [11, 4, 15, 8, 1, 5, 16, 9, 2, 6, 3],
            "rank by message time; exclude sender, foreign projects and direct delivery"
        );
        assert!(
            actual
                .iter()
                .all(|row| row.message.body_md.starts_with("body-"))
        );
        let delivery_pages = recording
            .calls
            .borrow()
            .iter()
            .filter(|(sql, _, _)| {
                sql.starts_with("SELECT message_id, delivered_ts FROM project_mailbox_deliveries")
            })
            .count();
        assert_eq!(
            delivery_pages, 5,
            "finish ties larger than a page at both i64 extremes"
        );

        // When unread mail fills a recent window, keep the existing one-page
        // early stop rather than reading the whole shared-delivery history.
        conn.execute_raw(
            "PRAGMA query_only = OFF; \
             UPDATE project_mailbox_receipts SET read_ts=NULL; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let dense = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let actual = fetch_inbox_rows_from_conn_impl(&dense, 1, 2, None, 20, filters).unwrap();
        assert_eq!(actual.len(), 20);
        assert_eq!(query_counts(&dense.calls.borrow()).0, 1);
        assert!(
            dense.calls.borrow().iter().all(|(sql, _, _)| {
                !sql.starts_with("SELECT message_id, delivered_ts FROM project_mailbox_deliveries")
            }),
            "dense reads must not fall back to historical deliveries"
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn gh374_large_inbox_bounds_direct_and_sparse_shared_history() {
        let conn = walk_conn();
        seed_walk(
            &conn,
            (1, 25_100),
            2,
            |id| 1_000_000 + id * 1000,
            |_| "normal",
        );
        let filters = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        // A real direct-only inbox can lose its stats row during a failed
        // rebuild. Compare against the exact whole-receipt plan before any
        // shared deliveries exist, rather than relying on the shared fix.
        let original_direct = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let started = std::time::Instant::now();
        let expected_direct = with_snapshot(&original_direct, || {
            let newest = receipt_window(&original_direct, 1, 2, None, 5, filters)?;
            hydrate(&original_direct, 1, newest, filters.body_policy, false)
        })
        .unwrap();
        let original_direct_us = started.elapsed().as_micros();
        let (_, original_receipt_pages, _) = query_counts(&original_direct.calls.borrow());
        assert!(original_receipt_pages > 45);
        assert_eq!(
            expected_direct
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [25100, 25098, 25096, 25094, 25092],
        );
        for (hint, update) in [
            (
                "understated",
                "UPDATE inbox_stats SET total_count = 64 WHERE agent_id = 2",
            ),
            ("missing", "DELETE FROM inbox_stats WHERE agent_id = 2"),
        ] {
            conn.execute_raw(update).unwrap();
            conn.execute_raw("PRAGMA query_only = ON").unwrap();
            let candidate = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let started = std::time::Instant::now();
            let actual =
                fetch_inbox_rows_from_conn_impl(&candidate, 1, 2, None, 5, filters).unwrap();
            let candidate_us = started.elapsed().as_micros();
            same_rows(&actual, &expected_direct);
            let calls = candidate.calls.borrow();
            let (header_pages, receipt_pages, _) = query_counts(&calls);
            assert_eq!((header_pages, receipt_pages), (1, 0), "{hint}");
            assert_eq!(
                calls
                    .iter()
                    .filter(|(sql, _, _)| sql == INBOX_RECEIPT_SIZE_PROBE_SQL)
                    .map(|(_, _, rows)| *rows)
                    .collect::<Vec<_>>(),
                [PAGE_SIZE],
                "{hint}: eligibility reads only one bounded receipt probe",
            );
            assert!(calls.iter().all(|(sql, _, _)| !sql.contains("COUNT(*)")));
            println!(
                "{{\"case\":\"gh374_direct_{hint}_hint\",\"messages\":25100,\"limit\":5,\"original_receipt_pages\":{original_receipt_pages},\"candidate_header_pages\":{header_pages},\"candidate_receipt_pages\":{receipt_pages},\"probe_rows\":256,\"original_us\":{original_direct_us},\"candidate_us\":{candidate_us}}}"
            );
            conn.execute_raw("PRAGMA query_only = OFF").unwrap();
        }
        super::super::rebuild_agent_inbox_stats_sync(&conn, 2).unwrap();
        // One old shared delivery made every inbox page traverse the full
        // project's history. Include recent shared mail and a direct/shared
        // duplicate to prove the bound preserves both ranking and precedence.
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(1,1,'to',90000000),(25099,1,'to',0),(25100,1,'to',0); \
             PRAGMA query_only = ON",
        )
        .unwrap();
        let original = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let candidate = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let started = std::time::Instant::now();
        let expected = unbounded_shared_merge(&original, None, 5, filters);
        let original_us = started.elapsed().as_micros();
        let started = std::time::Instant::now();
        let actual = fetch_inbox_rows_from_conn_impl(&candidate, 1, 2, None, 5, filters).unwrap();
        let candidate_us = started.elapsed().as_micros();
        same_rows(&actual, &expected);
        assert_eq!(
            actual
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [25100, 25099, 25098, 25096, 25094]
        );
        assert_eq!(
            actual[0].kind, "bcc",
            "direct receipt wins over shared delivery"
        );
        assert_eq!(actual[1].kind, crate::project_mailbox::PROJECT_MAILBOX_KIND);
        let (original_pages, _, _) = query_counts(&original.calls.borrow());
        let (candidate_pages, _, _) = query_counts(&candidate.calls.borrow());
        assert!(
            original_pages > 190,
            "fixture must exercise the full-history scan"
        );
        assert!(
            candidate_pages <= 2,
            "a small inbox window rescanned history"
        );
        assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            25_100
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        println!(
            "{{\"case\":\"gh374_sparse_shared\",\"messages\":25100,\"limit\":5,\"original_header_pages\":{original_pages},\"candidate_header_pages\":{candidate_pages},\"original_us\":{original_us},\"candidate_us\":{candidate_us}}}"
        );
    }

    #[test]
    fn gh374_recently_inactive_large_inbox_uses_exact_fallback() {
        let conn = walk_conn();
        // A large but recently inactive inbox is different from the dense
        // newest-page fixtures: none of the next 1,024 project messages is
        // addressed to GreenStone. Bounded speculation must not hide its
        // older mail or imply that the complete read has constant work.
        seed_walk(
            &conn,
            (1, 25_100),
            1,
            |id| 1_000_000 + id * 1000,
            |_| "normal",
        );
        seed_walk(
            &conn,
            (25_101, 26_124),
            i64::MAX,
            |id| 1_000_000 + id * 1000,
            |_| "normal",
        );
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        let filters = InboxFetchOptions {
            body_policy: InboxBodyPolicy::MetadataOnly,
            ..options()
        };
        let reference = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        let started = std::time::Instant::now();
        let expected = with_snapshot(&reference, || {
            let newest = receipt_window(&reference, 1, 2, None, 5, filters)?;
            hydrate(&reference, 1, newest, filters.body_policy, false)
        })
        .unwrap();
        let reference_us = started.elapsed().as_micros();
        let (_, reference_receipt_pages, _) = query_counts(&reference.calls.borrow());
        assert_eq!(reference_receipt_pages, 25_100_usize.div_ceil(PAGE_SIZE));
        assert_eq!(
            expected
                .iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [25100, 25099, 25098, 25097, 25096],
        );
        for (hint, update, expected_header_pages) in [
            ("accurate", None, 8),
            (
                "understated",
                Some("UPDATE inbox_stats SET total_count = 64 WHERE agent_id = 2"),
                1,
            ),
            (
                "missing",
                Some("DELETE FROM inbox_stats WHERE agent_id = 2"),
                1,
            ),
        ] {
            if let Some(update) = update {
                conn.execute_raw("PRAGMA query_only = OFF").unwrap();
                conn.execute_raw(update).unwrap();
                conn.execute_raw("PRAGMA query_only = ON").unwrap();
            }
            let recording = Recording {
                conn: &conn,
                calls: RefCell::new(Vec::new()),
            };
            let started = std::time::Instant::now();
            let actual =
                fetch_inbox_rows_from_conn_impl(&recording, 1, 2, None, 5, filters).unwrap();
            let candidate_us = started.elapsed().as_micros();
            same_rows(&actual, &expected);
            assert!(actual.iter().all(|row| row.message.body_md.is_empty()));
            let calls = recording.calls.borrow();
            let (header_pages, receipt_pages, _) = query_counts(&calls);
            let receipt_rows: usize = calls
                .iter()
                .filter(|(sql, _, _)| sql == RECIPIENT_PAGE_SQL || sql == RECIPIENT_NEXT_SQL)
                .map(|(_, _, rows)| *rows)
                .sum();
            assert_eq!(header_pages, expected_header_pages, "{hint}");
            assert_eq!(receipt_pages, reference_receipt_pages, "{hint}");
            assert_eq!(receipt_rows, 25_100, "{hint}: exact history fallback");
            assert!(
                calls
                    .iter()
                    .all(|(_, binds, rows)| { *binds <= PAGE_SIZE && *rows <= PAGE_SIZE })
            );
            conn.execute_raw("BEGIN; ROLLBACK").unwrap();
            println!(
                "{}",
                serde_json::json!({"case":"gh374_recently_inactive_large_inbox",
                    "hint":hint, "project_messages":26_124, "recipient_messages":25_100,
                    "recent_other_recipient_messages":1024, "limit":5, "include_bodies":false,
                    "speculative_header_pages":header_pages, "fallback_receipt_pages":receipt_pages,
                    "fallback_receipt_rows":receipt_rows, "reference_receipt_pages":reference_receipt_pages,
                    "candidate_sql_queries":calls.len(), "reference_us":reference_us,
                    "candidate_us":candidate_us}),
            );
        }

        // Cancellation during the exact fallback still releases the read
        // scope and publishes no partial window, even on this larger history.
        struct InterruptFallback<'a> {
            conn: &'a DbConn,
            cx: &'a Cx,
            interrupted: Cell<bool>,
            queries_after_cancel: Cell<usize>,
        }
        impl SyncQuery for InterruptFallback<'_> {
            fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, SqlError> {
                if self.cx.is_cancel_requested() {
                    self.queries_after_cancel
                        .set(self.queries_after_cancel.get() + 1);
                }
                let rows = self.conn.query_sync(sql, params)?;
                if sql == RECIPIENT_NEXT_SQL {
                    self.interrupted.set(true);
                    self.cx.set_cancel_requested(true);
                }
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), SqlError> {
                self.conn.execute_raw(sql)
            }
        }
        let cx = Cx::for_testing();
        let interrupted = InterruptFallback {
            conn: &conn,
            cx: &cx,
            interrupted: Cell::new(false),
            queries_after_cancel: Cell::new(0),
        };
        assert!(matches!(
            crate::sync::fetch_inbox_filtered_rows_with_cx(
                &cx,
                &interrupted,
                1,
                2,
                None,
                5,
                filters,
            ),
            Outcome::Cancelled(_)
        ));
        assert!(interrupted.interrupted.get());
        assert_eq!(interrupted.queries_after_cancel.get(), 0);
        assert!(conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err());
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        let fresh_cx = Cx::for_testing();
        let Outcome::Ok(reused) = crate::sync::fetch_inbox_filtered_rows_with_cx(
            &fresh_cx, &conn, 1, 2, None, 5, filters,
        ) else {
            panic!("recently inactive inbox could not be read after cancellation");
        };
        same_rows(&reused, &expected);
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            1,
        );
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            26_124,
        );
        conn.execute_raw("BEGIN; ROLLBACK").unwrap();
    }

    #[test]
    fn gh374_shared_merge_bound_preserves_ties_filters_and_partial_windows() {
        let conn = walk_conn();
        conn.execute_raw(
            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts,importance,ack_required,topic) VALUES \
             (1,1,1,'one','body-one',100,'high',1,'Handoffs'), \
             (2,1,1,'two','body-two',100,'normal',1,'other'), \
             (3,1,1,'three','body-three',120,'urgent',1,'Handoffs'), \
             (4,1,1,'four','body-four',100,'high',1,'Handoffs'), \
             (5,1,1,'five','body-five',90,'normal',1,'other'), \
             (6,1,1,'six','body-six',150,'low',1,'Handoffs'); \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) VALUES \
             (1,2,'to',NULL,NULL),(2,2,'cc',5,7),(3,2,'bcc',NULL,NULL); \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES \
             (4,1,'to',1000),(5,1,'to',2000),(6,1,'to',0); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES \
             (4,2,1,NULL),(5,2,NULL,1); PRAGMA query_only = ON",
        ).unwrap();
        for flags in 0..8 {
            for since in [None, Some(99), Some(100)] {
                for limit in [0, 1, 2, 3, 4, 6, 10] {
                    for body_policy in [InboxBodyPolicy::Full, InboxBodyPolicy::MetadataOnly] {
                        let filters = InboxFetchOptions {
                            urgent_only: flags & 1 != 0,
                            unread_only: flags & 2 != 0,
                            ack_required_only: flags & 4 != 0,
                            body_policy,
                            ..options()
                        };
                        let expected = unbounded_shared_merge(&conn, since, limit, filters);
                        let actual =
                            fetch_inbox_rows_from_conn_impl(&conn, 1, 2, since, limit, filters)
                                .unwrap();
                        same_rows(&actual, &expected);
                    }
                }
            }
        }
        for topic in [Some("HANDOFFS"), Some("other"), Some("absent")] {
            for ack_overdue_before in [None, Some(100), Some(121)] {
                let filters = InboxFetchOptions {
                    ack_overdue_before,
                    topic,
                    ..options()
                };
                for limit in [1, 3, 6] {
                    same_rows(
                        &fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, limit, filters)
                            .unwrap(),
                        &unbounded_shared_merge(&conn, None, limit, filters),
                    );
                }
            }
        }
        let tied = fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 3, options()).unwrap();
        assert_eq!(
            tied.iter()
                .map(|row| row.message.id.unwrap())
                .collect::<Vec<_>>(),
            [6, 3, 4],
            "same-time higher shared ID must displace the direct boundary"
        );
        let partial = fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 6, options()).unwrap();
        assert_eq!(
            partial.len(),
            6,
            "partial direct windows must admit older shared mail"
        );
        conn.execute_raw(
            "PRAGMA query_only = OFF; \
             UPDATE messages SET created_ts = -9223372036854775808; \
             UPDATE agents SET inception_ts = -9223372036854775808 WHERE id = 2; \
             PRAGMA query_only = ON",
        )
        .unwrap();
        same_rows(
            &fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 3, options()).unwrap(),
            &unbounded_shared_merge(&conn, None, 3, options()),
        );
    }

    #[test]
    fn gh374_cancelled_inbox_pages_release_snapshot_without_publishing_partial_mail() {
        struct Interrupt<'a> {
            conn: &'a DbConn,
            cx: &'a Cx,
            sql: &'a str,
            matches: Cell<usize>,
            queries_after_cancel: Cell<usize>,
            releases_after_cancel: Cell<usize>,
        }
        impl SyncQuery for Interrupt<'_> {
            fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, SqlError> {
                if self.cx.is_cancel_requested() {
                    self.queries_after_cancel
                        .set(self.queries_after_cancel.get() + 1);
                }
                let rows = self.conn.query_sync(sql, params)?;
                if sql == self.sql {
                    self.matches.set(self.matches.get() + 1);
                    self.cx.set_cancel_requested(true);
                }
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), SqlError> {
                if self.cx.is_cancel_requested() && sql == "RELEASE SAVEPOINT am_inbox_read" {
                    self.releases_after_cancel
                        .set(self.releases_after_cancel.get() + 1);
                }
                self.conn.execute_raw(sql)
            }
        }
        let conn = walk_conn();
        seed_walk(&conn, (1, 600), 2, |id| id * 1000, |_| "normal");
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(1,1,'to',0),(599,1,'to',0)",
        )
        .unwrap();
        let (first_header_sql, _) = shared_page_query(1, None, 0);
        let hydration_prefix = "SELECT id, project_id, sender_id, thread_id, topic, subject,";
        // Keep the receipt-scan cases, then interrupt the newest-first lane at
        // each read stage, including both reasons to probe eligibility. The
        // successful control identifies the complete SQL to interrupt, so a
        // similar query from another stage cannot satisfy the injection.
        for (needle, unread_only, hint_update) in [
            (RECIPIENT_NEXT_SQL, true, None),
            (
                "SELECT message_id, project_id FROM project_mailbox_deliveries WHERE message_id IN (",
                true,
                None,
            ),
            (hydration_prefix, true, None),
            (INBOX_STATS_HINT_SQL, false, None),
            (
                INBOX_RECEIPT_SIZE_PROBE_SQL,
                false,
                Some("DELETE FROM inbox_stats WHERE agent_id = 2"),
            ),
            (
                INBOX_RECEIPT_SIZE_PROBE_SQL,
                false,
                Some("UPDATE inbox_stats SET total_count = 64 WHERE agent_id = 2"),
            ),
            (first_header_sql.as_str(), false, None),
            (RECIPIENT_RANGE_SQL, false, None),
            (hydration_prefix, false, None),
            (
                "SELECT message_id, delivered_ts FROM project_mailbox_deliveries",
                true,
                Some("UPDATE message_recipients SET read_ts=1 WHERE agent_id=2"),
            ),
        ] {
            for (body_policy, caller_transaction) in [
                (InboxBodyPolicy::Full, false),
                (InboxBodyPolicy::Full, true),
                (InboxBodyPolicy::MetadataOnly, false),
                (InboxBodyPolicy::MetadataOnly, true),
            ] {
                super::super::rebuild_agent_inbox_stats_sync(&conn, 2).unwrap();
                if let Some(update) = hint_update {
                    conn.execute_raw(update).unwrap();
                }
                if caller_transaction {
                    conn.execute_raw(
                        "BEGIN; UPDATE messages SET subject='caller write' WHERE id=1",
                    )
                    .unwrap();
                } else {
                    conn.execute_raw("PRAGMA query_only = ON").unwrap();
                }
                let filters = InboxFetchOptions {
                    unread_only,
                    body_policy,
                    ..options()
                };
                let control = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let expected =
                    fetch_inbox_rows_from_conn_impl(&control, 1, 2, None, 5, filters).unwrap();
                let expected_len = if needle
                    == "SELECT message_id, delivered_ts FROM project_mailbox_deliveries"
                {
                    2
                } else {
                    5
                };
                assert_eq!(expected.len(), expected_len, "{needle}");
                let target_sql = control
                    .calls
                    .borrow()
                    .iter()
                    .find(|(sql, _, _)| sql.starts_with(needle))
                    .unwrap_or_else(|| panic!("cancellation stage did not execute: {needle}"))
                    .0
                    .clone();
                let cx = Cx::for_testing();
                let interrupted = Interrupt {
                    conn: &conn,
                    cx: &cx,
                    sql: &target_sql,
                    matches: Cell::new(0),
                    queries_after_cancel: Cell::new(0),
                    releases_after_cancel: Cell::new(0),
                };
                assert!(
                    matches!(
                        crate::sync::fetch_inbox_filtered_rows_with_cx(
                            &cx,
                            &interrupted,
                            1,
                            2,
                            None,
                            5,
                            filters,
                        ),
                        Outcome::Cancelled(_)
                    ),
                    "{needle}"
                );
                assert_eq!(interrupted.matches.get(), 1, "{needle}");
                assert_eq!(interrupted.queries_after_cancel.get(), 0, "{needle}");
                // A shared-lane stage runs inside two nested read scopes and each
                // releases its savepoint; the next check proves none stays active.
                assert!(interrupted.releases_after_cancel.get() >= 1, "{needle}");
                assert!(
                    conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err(),
                    "cancelled read left its savepoint active: {needle}"
                );
                let fresh_cx = Cx::for_testing();
                let Outcome::Ok(reused) = crate::sync::fetch_inbox_filtered_rows_with_cx(
                    &fresh_cx, &conn, 1, 2, None, 5, filters,
                ) else {
                    panic!("connection could not serve a fresh inbox after cancellation: {needle}");
                };
                same_rows(&reused, &expected);
                if caller_transaction {
                    assert_eq!(
                        conn.query_sync("SELECT subject FROM messages WHERE id=1", &[])
                            .unwrap()[0]
                            .get_named::<String>("subject")
                            .unwrap(),
                        "caller write"
                    );
                    conn.execute_raw("ROLLBACK").unwrap();
                } else {
                    assert_eq!(
                        conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                            .get_as::<i64>(0)
                            .unwrap(),
                        1
                    );
                    conn.execute_raw("BEGIN; ROLLBACK; PRAGMA query_only = OFF")
                        .unwrap();
                }
            }
        }
        let cx = Cx::for_testing();
        cx.set_cancel_requested(true);
        let recording = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        assert!(matches!(
            crate::sync::fetch_inbox_filtered_rows_with_cx(
                &cx,
                &recording,
                1,
                2,
                None,
                5,
                options(),
            ),
            Outcome::Cancelled(_)
        ));
        assert!(
            recording.calls.borrow().is_empty(),
            "pre-cancelled request did SQL work"
        );
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            600
        );
    }

    /// Stands in for a plan that ignores index order: unordered receipt pages
    /// come back as the highest 256 IDs after the cursor, newest first.
    struct HighestFirst<'a> {
        conn: &'a DbConn,
        ordered_rereads: std::cell::Cell<usize>,
    }

    impl SyncQuery for HighestFirst<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            if sql == RECIPIENT_PAGE_SQL || sql == RECIPIENT_NEXT_SQL {
                let highest = sql.replace(" LIMIT 256", " ORDER BY message_id DESC LIMIT 256");
                return self.conn.query_sync(&highest, params);
            }
            if sql == RECIPIENT_PAGE_ORDERED_SQL || sql == RECIPIENT_NEXT_ORDERED_SQL {
                self.ordered_rereads.set(self.ordered_rereads.get() + 1);
            }
            self.conn.query_sync(sql, params)
        }
        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.conn.execute_raw(sql)
        }
    }

    #[test]
    fn ordered_delivery_event_pages_cover_every_candidate() {
        let conn = seed(600);
        let oldest =
            with_snapshot(&conn, || first_retained_delivery_cursor(&conn, 1, 2, None)).unwrap();
        assert_eq!(oldest, Some(1));
        let mut cursor = 0;
        for (first, last) in [(1, 257), (258, 514), (515, 600)] {
            let events =
                with_snapshot(&conn, || fetch_delivery_events(&conn, 1, 2, cursor, 257)).unwrap();
            assert_eq!(
                events.iter().map(|event| event.seq).collect::<Vec<_>>(),
                (first..=last).collect::<Vec<_>>()
            );
            assert_eq!(
                events
                    .iter()
                    .map(|event| event.message_id)
                    .collect::<Vec<_>>(),
                (first..=last).collect::<Vec<_>>()
            );
            cursor = last;
        }
    }

    #[test]
    fn direct_delivery_scope_conflict_refuses_the_page_and_retries_from_the_same_cursor() {
        use crate::sync::{InboxDeliveryEventError, inbox_delivery_events_from_conn};

        let conn = seed(3);
        let first = inbox_delivery_events_from_conn(&conn, 1, 2, Some(0), 1).unwrap();
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.events[0].message_id, 1);
        assert!(first.has_more);

        // Reproduce a contradictory imported/repaired link with valid foreign
        // keys: the durable event still belongs to project one, while its
        // message ID now names a message in project two. A cursor read must
        // never expose that project's subject or author, even alongside valid
        // events in the same requested page.
        conn.execute_raw(
            "UPDATE messages SET project_id=2, sender_id=4, \
             subject='foreign-private-subject', body_md='foreign-private-body' WHERE id=2; \
             PRAGMA query_only=ON",
        )
        .unwrap();
        let observed = Recording {
            conn: &conn,
            calls: RefCell::new(Vec::new()),
        };
        for after in [None, Some(first.next_cursor)] {
            let error = inbox_delivery_events_from_conn(&observed, 1, 2, after, 1)
                .expect_err("contradictory authority must not return a page or advance its cursor");
            assert!(matches!(
                &error,
                InboxDeliveryEventError::Database(DbError::Internal(detail))
                    if detail == "inbox delivery event and message disagree on project scope"
            ));
            let detail = error.to_string();
            for private in ["foreign-private-subject", "foreign-private-body", "GoldFox"] {
                assert!(
                    !detail.contains(private),
                    "error must not disclose foreign mail"
                );
            }
            // A refused read must release only its own snapshot. It neither
            // leaves a transaction open nor needs to disable query-only mode.
            conn.execute_raw("BEGIN; ROLLBACK").unwrap();
        }
        assert!(
            observed.calls.borrow().iter().all(|(sql, params, rows)| {
                !sql.contains("body_md") && *params <= PAGE_SIZE && *rows <= PAGE_SIZE
            }),
            "scope validation stays body-free and uses bounded existing header reads"
        );

        conn.execute_raw(
            "PRAGMA query_only=OFF; \
             UPDATE messages SET project_id=1, sender_id=1, subject='subject-2', \
             body_md='body-2' WHERE id=2; PRAGMA query_only=ON",
        )
        .unwrap();
        let resumed = inbox_delivery_events_from_conn(&conn, 1, 2, Some(first.next_cursor), 1)
            .expect("the same cursor remains usable once the authority is repaired");
        assert_eq!(resumed.events.len(), 1);
        assert_eq!(resumed.events[0].message_id, 2);
        assert_eq!(resumed.events[0].subject, "subject-2");
        assert_eq!(resumed.events[0].sender_name, "BlueLake");
        assert_eq!(resumed.next_cursor, resumed.events[0].seq);
        assert_eq!(resumed.tail_cursor, first.tail_cursor);
        assert_eq!(
            resumed.oldest_available_cursor,
            first.oldest_available_cursor
        );
        assert!(resumed.has_more);

        let last = inbox_delivery_events_from_conn(&conn, 1, 2, Some(resumed.next_cursor), 1)
            .expect("refusal and retry must not lose the following event");
        assert_eq!(last.events.len(), 1);
        assert_eq!(last.events[0].message_id, 3);
        assert_eq!(last.next_cursor, first.tail_cursor);
        assert!(!last.has_more);
    }

    #[test]
    fn direct_delivery_events_preserve_cross_project_authors_and_historical_receipts() {
        let conn = seed(3);
        // Qualified sends legitimately keep a foreign sender while storing
        // the message in the recipient's project. Delivery events are also
        // durable historical facts: removing a mutable recipient row does
        // not revoke or rewrite the earlier delivered event.
        conn.execute_raw(
            "UPDATE messages SET sender_id=4 WHERE id=2; \
             DELETE FROM message_recipients WHERE message_id=2 AND agent_id=2; \
             PRAGMA query_only=ON",
        )
        .unwrap();
        let page = crate::sync::inbox_delivery_events_from_conn(&conn, 1, 2, None, 3).expect(
            "message project, rather than current sender or receipt membership, owns scope",
        );
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.message_id)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(page.events[1].sender_name, "GoldFox");
        assert_eq!(page.events[1].kind, "bcc");
        assert_eq!(page.next_cursor, page.tail_cursor);
        assert!(!page.has_more);
    }

    #[test]
    fn oldest_delivery_cursor_preserves_minimum_sequence_and_scope() {
        let conn = seed(0);
        let minimum = i64::MIN;
        // Foreign project and unrelated recipients may precede the
        // viewer's first key. Orphan messages still belong to retained bounds.
        // Reproduce retained legacy keys without the modern nonnegative
        // cursor-state insert trigger rejecting their signed sequence values.
        conn.execute_raw("PRAGMA foreign_keys=OFF; DROP TRIGGER trg_inbox_delivery_cursor_insert")
            .unwrap();
        for (seq, project, agent, message, kind) in [
            (minimum, 2, Some(2), 10_000, "to"),
            (minimum + 1, 1, Some(3), 10_001, "to"),
            (minimum + 2, 1, None, 10_002, "project"),
            (minimum + 3, 1, Some(2), 10_003, "to"),
        ] {
            conn.execute_sync(
                "INSERT INTO inbox_delivery_events(seq,project_id,agent_id,message_id,kind,delivered_ts) \
                 VALUES(?,?,?,?,?,0)",
                &[
                    Value::BigInt(seq),
                    Value::BigInt(project),
                    agent.map_or(Value::Null, Value::BigInt),
                    Value::BigInt(message),
                    Value::Text(kind.to_string()),
                ],
            )
            .unwrap();
        }
        assert_eq!(
            with_snapshot(&conn, || first_retained_delivery_cursor(&conn, 2, 2, None)).unwrap(),
            Some(minimum)
        );
        assert_eq!(
            with_snapshot(&conn, || first_retained_delivery_cursor(&conn, 1, 2, None)).unwrap(),
            Some(minimum + 2)
        );
    }

    #[test]
    fn receipt_pages_out_of_index_order_are_reread_in_order() {
        let conn = walk_conn();
        // 1,024 receipts: four full pages, then an empty one.
        seed_walk(
            &conn,
            (1, 2048),
            2,
            |id| 1_000_000 + id * 1000,
            mixed_importance,
        );
        for filters in [
            InboxFetchOptions {
                unread_only: true,
                ..options()
            },
            InboxFetchOptions {
                ack_required_only: true,
                ..options()
            },
            InboxFetchOptions {
                ack_overdue_before: Some(1_900_000),
                ..options()
            },
            InboxFetchOptions {
                unread_only: true,
                urgent_only: true,
                topic: Some("HANDOFFS"),
                ..options()
            },
        ] {
            for since in [None, Some(1_700_000)] {
                let expected = newest_reference(&conn, since, 1000, filters);
                // Trusting a full unordered page would stop after the highest
                // 256 receipts and come back short of the reference.
                let perturbed = HighestFirst {
                    conn: &conn,
                    ordered_rereads: std::cell::Cell::new(0),
                };
                let actual = with_snapshot(&perturbed, || {
                    fetch_direct(&perturbed, 1, 2, since, 1000, filters)
                })
                .unwrap();
                same_rows(&actual, &expected);
                assert_eq!(perturbed.ordered_rereads.get(), 3, "pages 1-3 are re-read");
                // An index-ordered plan never needs the ordered re-read.
                let recording = Recording {
                    conn: &conn,
                    calls: RefCell::new(Vec::new()),
                };
                let honest = with_snapshot(&recording, || {
                    fetch_direct(&recording, 1, 2, since, 1000, filters)
                })
                .unwrap();
                same_rows(&honest, &expected);
                assert!(recording.calls.borrow().iter().all(|(sql, _, _)| {
                    sql != RECIPIENT_PAGE_ORDERED_SQL && sql != RECIPIENT_NEXT_ORDERED_SQL
                }));
            }
        }
    }
}

#[cfg(test)]
mod scaling_tests {
    use super::*;
    use crate::DbConn;
    use crate::sync::{fetch_inbox_rows_from_conn_impl, reference_inbox_rows_from_conn_impl};
    use std::time::Instant;

    #[test]
    #[ignore = "explicit same-invocation 2k/40k other-recipient scaling measurement"]
    fn inbox500_other2k_and40k_match_reference_with_bounded_scaling() {
        let conn = super::super::tests::test_conn();
        conn.execute_raw("INSERT INTO projects(id,slug,human_key,created_at) VALUES (1,'bench','/bench',0); \
            INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
            (1,1,'BlueLake','bench','bench',0,0),(2,1,'GreenStone','bench','bench',0,0), \
            (3,1,'RedFox','bench','bench',0,0)").unwrap();
        let filters = InboxFetchOptions {
            urgent_only: false,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::Full,
        };
        let mut previous = 0;
        let mut candidate_medians = Vec::new();
        for total in [2500, 40500] {
            conn.execute_raw("BEGIN").unwrap();
            for id in previous + 1..=total {
                conn.execute_raw(&format!(
                    "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                    VALUES({id},1,1,'message-{id}','body-{id}',{id}); \
                    INSERT INTO message_recipients(message_id,agent_id,kind) VALUES({id},{},'to')",
                    if id <= 500 { 2 } else { 3 }
                ))
                .unwrap();
            }
            conn.execute_raw("COMMIT").unwrap();
            previous = total;
            let mut candidate_times = Vec::new();
            let mut reference_times = Vec::new();
            for round in 0..5 {
                let candidate = || {
                    let start = Instant::now();
                    let rows =
                        fetch_inbox_rows_from_conn_impl(&conn, 1, 2, None, 20, filters).unwrap();
                    (rows, start.elapsed().as_micros())
                };
                let reference = || {
                    let start = Instant::now();
                    let rows = reference_inbox_rows_from_conn_impl(&conn, 1, 2, None, 20, filters)
                        .unwrap();
                    (rows, start.elapsed().as_micros())
                };
                let (actual, expected) = if round % 2 == 0 {
                    let actual = candidate();
                    (actual, reference())
                } else {
                    let expected = reference();
                    (candidate(), expected)
                };
                assert_eq!(format!("{:?}", actual.0), format!("{:?}", expected.0));
                candidate_times.push(actual.1);
                reference_times.push(expected.1);
            }
            candidate_times.sort_unstable();
            reference_times.sort_unstable();
            println!(
                "{{\"own_inbox\":500,\"other_messages\":{},\"candidate_median_us\":{},\"reference_median_us\":{},\"candidate_samples_us\":{:?},\"reference_samples_us\":{:?}}}",
                total - 500,
                candidate_times[2],
                reference_times[2],
                candidate_times,
                reference_times
            );
            candidate_medians.push(candidate_times[2]);
        }
        assert!(
            candidate_medians[1] <= 2 * candidate_medians[0],
            "unrelated delivery history still grows inbox cost: {candidate_medians:?}"
        );
    }

    /// Median microseconds of the newest-first plan and of the receipt scan
    /// alone, five alternating rounds, asserting identical rows every round.
    fn direct_plans_us(
        conn: &DbConn,
        limit: usize,
        filters: InboxFetchOptions<'_>,
    ) -> (u128, u128) {
        let mut candidate = Vec::new();
        let mut reference = Vec::new();
        for round in 0..5 {
            let new = || {
                let start = Instant::now();
                let rows =
                    with_snapshot(conn, || fetch_direct(conn, 1, 2, None, limit, filters)).unwrap();
                (rows, start.elapsed().as_micros())
            };
            let old = || {
                let start = Instant::now();
                let rows = with_snapshot(conn, || {
                    let window = receipt_window(conn, 1, 2, None, limit, filters)?;
                    hydrate(conn, 1, window, filters.body_policy, false)
                })
                .unwrap();
                (rows, start.elapsed().as_micros())
            };
            let (actual, expected) = if round % 2 == 0 {
                let actual = new();
                (actual, old())
            } else {
                let expected = old();
                (new(), expected)
            };
            assert_eq!(format!("{:?}", actual.0), format!("{:?}", expected.0));
            candidate.push(actual.1);
            reference.push(expected.1);
        }
        candidate.sort_unstable();
        reference.sort_unstable();
        (candidate[2], reference[2])
    }

    #[test]
    #[ignore = "explicit same-invocation direct inbox newest-first vs receipt-scan measurement (br-kp1in.40)"]
    fn direct_inbox_newest_first_vs_receipt_scan_dense_sparse_and_filtered() {
        use super::tests::{seed_walk, walk_conn};
        let filters = InboxFetchOptions {
            urgent_only: false,
            unread_only: false,
            ack_required_only: false,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::MetadataOnly,
        };
        let created: fn(i64) -> i64 = |id| 1_000_000 + id * 1000;
        let report = |case: &str, own: i64, (new, old): (u128, u128)| {
            let ratio = new as f64 / old.max(1) as f64;
            println!(
                "{{\"case\":\"{case}\",\"own_inbox\":{own},\"newest_first_median_us\":{new},\"receipt_scan_median_us\":{old},\"ratio\":{ratio:.3}}}"
            );
            ratio
        };
        // M1/M2: GreenStone receives 1 in 4 of the project's mail.
        let conn = walk_conn();
        seed_walk(&conn, (1, 4_000), 4, created, |_| "normal");
        let small = direct_plans_us(&conn, 20, filters);
        report("dense", 1_000, small);
        seed_walk(&conn, (4_001, 40_000), 4, created, |_| "normal");
        let large = direct_plans_us(&conn, 20, filters);
        let m1 = report("dense", 10_000, large);
        // G1: 1 in 100, so a 20-row window needs ~2,000 headers; the cap is 250.
        let conn = walk_conn();
        seed_walk(&conn, (1, 100_000), 100, created, |_| "normal");
        let g1 = report("sparse", 1_000, direct_plans_us(&conn, 20, filters));
        // G2': 1 in 50 of GreenStone's mail is urgent; urgent_only exhausts the cap.
        let conn = walk_conn();
        seed_walk(&conn, (1, 8_000), 4, created, |id| {
            if (id / 4) % 50 == 0 {
                "urgent"
            } else {
                "normal"
            }
        });
        let urgent = InboxFetchOptions {
            urgent_only: true,
            ..filters
        };
        let g2 = report("urgent_rare", 2_000, direct_plans_us(&conn, 20, urgent));
        assert!(
            m1 <= 0.50,
            "M1 dense 10k newest-first/receipt-scan {m1:.3} > 0.50"
        );
        // Pre-registered M2. It failed both recorded runs (2.04x, 3.19x): each
        // new-plan sample pays the cleanup left by the preceding 10k receipt
        // scan, while back-to-back new-plan reads were flat. Landed on the
        // owner's override; see the 2026-10-19 br-kp1in.40 evidence file.
        assert!(
            large.0 <= 2 * small.0,
            "M2 newest-first grows with the inbox: {small:?} -> {large:?}"
        );
        assert!(g1 <= 1.35, "G1 sparse {g1:.3} > 1.35");
        assert!(g2 <= 1.35, "G2' rare urgent {g2:.3} > 1.35");
    }

    /// The receipt scan before this change, statement for statement: ordered
    /// pages, which the pinned engine serves by walking the agent's receipts
    /// from the start each time, and one header lookup per page.
    fn original_receipt_window(
        conn: &DbConn,
        filters: InboxFetchOptions<'_>,
    ) -> Result<NewestWindow, DbError> {
        let mut after = None;
        let mut newest = NewestWindow::new();
        loop {
            let (sql, params) = match after {
                None => (RECIPIENT_PAGE_ORDERED_SQL, vec![Value::BigInt(2)]),
                Some(id) => (
                    RECIPIENT_NEXT_ORDERED_SQL,
                    vec![Value::BigInt(2), Value::BigInt(id)],
                ),
            };
            let rows = query(conn, sql, &params)?;
            let finished = rows.len() < PAGE_SIZE;
            let mut page = HashMap::new();
            for row in rows {
                let id = row.get_named::<i64>("message_id").map_err(db_error)?;
                after = Some(id);
                let receipt = Receipt {
                    kind: row.get_named("kind").map_err(db_error)?,
                    read_ts: row.get_named("read_ts").map_err(db_error)?,
                    ack_ts: row.get_named("ack_ts").map_err(db_error)?,
                };
                if (filters.unread_only && receipt.read_ts.is_some())
                    || ((filters.ack_required_only || filters.ack_overdue_before.is_some())
                        && receipt.ack_ts.is_some())
                {
                    continue;
                }
                page.insert(id, receipt);
            }
            admit_headers(conn, 1, None, 20, filters, &mut page, &mut newest)?;
            if finished {
                return Ok(newest);
            }
        }
    }

    /// Median microseconds of the unordered and the ordered receipt scan, five
    /// alternating rounds, asserting identical rows every round.
    fn receipt_scans_us(conn: &DbConn, filters: InboxFetchOptions<'_>) -> (u128, u128) {
        let mut candidate = Vec::new();
        let mut reference = Vec::new();
        for round in 0..5 {
            let new = || {
                let start = Instant::now();
                let rows = with_snapshot(conn, || {
                    let window = receipt_window(conn, 1, 2, None, 20, filters)?;
                    hydrate(conn, 1, window, filters.body_policy, false)
                })
                .unwrap();
                (rows, start.elapsed().as_micros())
            };
            let old = || {
                let start = Instant::now();
                let rows = with_snapshot(conn, || {
                    let window = original_receipt_window(conn, filters)?;
                    hydrate(conn, 1, window, filters.body_policy, false)
                })
                .unwrap();
                (rows, start.elapsed().as_micros())
            };
            let (actual, expected) = if round % 2 == 0 {
                let actual = new();
                (actual, old())
            } else {
                let expected = old();
                (new(), expected)
            };
            assert_eq!(format!("{:?}", actual.0), format!("{:?}", expected.0));
            candidate.push(actual.1);
            reference.push(expected.1);
        }
        candidate.sort_unstable();
        reference.sort_unstable();
        (candidate[2], reference[2])
    }

    #[test]
    #[ignore = "explicit same-invocation unordered vs ordered receipt scan measurement (rscan_rule)"]
    fn receipt_scan_unordered_vs_ordered_pages() {
        use super::tests::{seed_walk, walk_conn};
        let filters = InboxFetchOptions {
            urgent_only: false,
            unread_only: true,
            ack_required_only: false,
            ack_overdue_before: None,
            topic: None,
            body_policy: InboxBodyPolicy::MetadataOnly,
        };
        let created: fn(i64) -> i64 = |id| 1_000_000 + id * 1000;
        // GreenStone receives 1 in 4 of the project's mail; 1 in 10 of hers is unread.
        let measure = |messages: i64| {
            let conn = walk_conn();
            seed_walk(&conn, (1, messages), 4, created, |_| "normal");
            conn.execute_raw(
                "UPDATE message_recipients SET read_ts = 1 WHERE agent_id = 2 AND message_id % 40 != 0; \
                 UPDATE message_recipients SET read_ts = NULL WHERE agent_id = 2 AND message_id % 40 = 0",
            )
            .unwrap();
            let (new, old) = receipt_scans_us(&conn, filters);
            let ratio = new as f64 / old.max(1) as f64;
            println!(
                "{{\"own_inbox\":{},\"unordered_median_us\":{new},\"ordered_median_us\":{old},\"ratio\":{ratio:.3}}}",
                messages / 4
            );
            (new, ratio)
        };
        let (_, two_page_ratio) = measure(1_200);
        let (small, _) = measure(4_000);
        let (large, large_ratio) = measure(40_000);
        assert!(
            large_ratio <= 0.25,
            "R1 own 10k unordered/ordered {large_ratio:.3} > 0.25"
        );
        assert!(
            large <= 15 * small,
            "R2 unordered scan grows faster than linear: {small} -> {large} us"
        );
        assert!(
            two_page_ratio <= 1.25,
            "R3 own 300 unordered/ordered {two_page_ratio:.3} > 1.25"
        );
    }
}
