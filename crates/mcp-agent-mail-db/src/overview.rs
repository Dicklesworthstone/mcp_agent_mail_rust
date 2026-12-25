//! Shared, bounded overview collection for daemon and cold CLI reads (GH#274).
//!
//! Keyset pages bound the Rust row buffers independently of mailbox size.
//! Separate unread recipients from overdue acknowledgement candidates when
//! the schema supports indexed counts, and consult the release ledger only
//! for the current active-reservation page.
//! Inventory seeks past already-discovered project groups through a suitable
//! index, rather than returning every historical message and agent row.
//! Shared-mailbox counts use a capped viewer population and sparse corrections,
//! with the canonical visibility query as the dense/schema fallback. No
//! recipient rows or read receipts are created by this observation.
//! The returned project list necessarily remains proportional to projects.

use std::collections::{HashMap, HashSet};

#[cfg(test)]
use crate::DbConn;
use crate::error::DbError;
use crate::pool::SyncQuery;
use serde::{Deserialize, Serialize};
use sqlmodel_core::{Row, Value};

mod counts_reservations;
mod shared_mailboxes;
mod sparse_recipients;

const ACK_OVERDUE_THRESHOLD_US: i64 = 30 * 60 * 1_000_000;
// Below the conservative SQLite limit of 999 bindings, including the time
// parameter in a message lookup. Never build an unbounded IN parameter list.
const OVERVIEW_PAGE_ROWS: usize = 256;

fn micros_ago(now: i64, delta: i64) -> i64 {
    now.saturating_sub(delta)
}

fn has_column(conn: &impl SyncQuery, sql: &str, column: Option<&str>) -> Result<bool, DbError> {
    let rows = conn
        .query_sync(sql, &[])
        .map_err(|error| DbError::Sqlite(format!("overview schema probe failed: {error}")))?;
    Ok(match column {
        None => !rows.is_empty(),
        Some(column) => rows
            .iter()
            .any(|row| row.get_named::<String>("name").ok().as_deref() == Some(column)),
    })
}

fn has_file_reservation_release_ledger(conn: &impl SyncQuery) -> Result<bool, DbError> {
    has_column(conn, "PRAGMA table_info(file_reservation_releases)", None)
}

fn has_file_reservations_released_ts_column(conn: &impl SyncQuery) -> Result<bool, DbError> {
    has_column(
        conn,
        "PRAGMA table_info(file_reservations)",
        Some("released_ts"),
    )
}

// Used only by the frozen pre-batching reference implementation in tests.
#[cfg(test)]
fn release_ledger_index(conn: &DbConn, present: bool) -> Result<HashSet<i64>, DbError> {
    if !present {
        return Ok(HashSet::new());
    }
    conn.query_sync("SELECT reservation_id FROM file_reservation_releases", &[])
        .map_err(|error| DbError::Sqlite(format!("overview release ledger query failed: {error}")))?
        .iter()
        .map(|row| integer(row, "reservation_id"))
        .collect()
}

fn active_reservation_candidate_sql(legacy: bool, alias: &str) -> String {
    if legacy {
        crate::queries::active_reservation_candidate_predicate_for(alias)
    } else {
        "1 = 1".to_string()
    }
}

/// Complete overview counts, including shared deliveries and orphan projects.
pub const OVERVIEW_COUNTS_CAPABILITY: &str = "counts_v1";
/// Complete per-project summaries with explicit project identities.
pub const OVERVIEW_SNAPSHOT_CAPABILITY: &str = "overview_v1";
/// Maximum registered and orphan projects in a complete full snapshot.
pub const OVERVIEW_SNAPSHOT_MAX_PROJECTS: usize = 10_000;
/// Maximum materialized registered-slug bytes and serialized snapshot bytes.
pub const OVERVIEW_SNAPSHOT_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Per-project summary used by the full overview renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewProject {
    pub slug: String,
    pub unread: usize,
    pub urgent: usize,
    pub ack_overdue: usize,
    pub reservations: usize,
}

/// The four fields exposed by robot overview --counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewCounts {
    pub project_count: usize,
    pub unread: usize,
    pub urgent: usize,
    pub ack_overdue: usize,
}

impl From<&[OverviewProject]> for OverviewCounts {
    fn from(projects: &[OverviewProject]) -> Self {
        projects.iter().fold(
            Self {
                project_count: projects.len(),
                unread: 0,
                urgent: 0,
                ack_overdue: 0,
            },
            |mut totals, project| {
                totals.unread = totals.unread.saturating_add(project.unread);
                totals.urgent = totals.urgent.saturating_add(project.urgent);
                totals.ack_overdue = totals.ack_overdue.saturating_add(project.ack_overdue);
                totals
            },
        )
    }
}

/// A single complete mailbox observation; all counting lanes share one read
/// snapshot and one timestamp, including time-based acknowledgement expiry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewCountsSnapshot {
    pub schema_version: u32,
    pub complete: bool,
    pub captured_ts: i64,
    pub counts: OverviewCounts,
}

/// A display label is not an identity: an orphan label can equal a stored slug.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewSnapshotProject {
    pub project_id: i64,
    pub summary: OverviewProject,
}

/// A complete, ordered project overview from one read-only mailbox snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewSnapshot {
    pub schema_version: u32,
    pub complete: bool,
    pub captured_ts: i64,
    pub project_count: usize,
    pub projects: Vec<OverviewSnapshotProject>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverviewBounds {
    projects: usize,
    bytes: usize,
}

impl OverviewBounds {
    const SNAPSHOT: Self = Self {
        projects: OVERVIEW_SNAPSHOT_MAX_PROJECTS,
        bytes: OVERVIEW_SNAPSHOT_MAX_BYTES,
    };
}

fn snapshot_limit(message: impl Into<String>) -> DbError {
    DbError::InvalidArgument {
        field: "overview_snapshot",
        message: message.into(),
    }
}

/// Count encoded bytes without allocating an escaped copy of every slug.
struct SnapshotJsonSize {
    used: usize,
    limit: usize,
    overflow: bool,
}

impl std::io::Write for SnapshotJsonSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.used.saturating_add(bytes.len()) > self.limit {
            self.overflow = true;
            return Err(std::io::Error::other("overview JSON limit exceeded"));
        }
        self.used += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl OverviewSnapshot {
    /// Validate the complete transport contract, including escaped JSON bytes.
    pub fn validate(&self) -> Result<(), DbError> {
        self.validate_with_bounds(OverviewBounds::SNAPSHOT)
    }

    fn validate_with_bounds(&self, bounds: OverviewBounds) -> Result<(), DbError> {
        if self.schema_version != 1
            || !self.complete
            || self.captured_ts <= 0
            || self.project_count != self.projects.len()
        {
            return Err(snapshot_limit(
                "invalid or incomplete full overview snapshot",
            ));
        }
        if self.projects.len() > bounds.projects {
            return Err(snapshot_limit(format!(
                "complete overview exceeds {} projects; use robot overview --counts",
                bounds.projects,
            )));
        }
        let mut ids = HashSet::with_capacity(self.projects.len());
        let mut previous = None;
        for row in &self.projects {
            let key = (row.summary.slug.as_str(), row.project_id);
            if !ids.insert(row.project_id)
                || previous.is_some_and(|previous| key <= previous)
                || row.summary.urgent > row.summary.unread
            {
                return Err(snapshot_limit(
                    "invalid full overview project identity, order, or counts",
                ));
            }
            previous = Some(key);
        }
        let mut size = SnapshotJsonSize {
            used: 0,
            limit: bounds.bytes,
            overflow: false,
        };
        serde_json::to_writer(&mut size, self).map_err(|error| {
            if size.overflow {
                snapshot_limit(format!(
                    "complete overview exceeds {} JSON bytes; use robot overview --counts",
                    bounds.bytes,
                ))
            } else {
                DbError::Internal(format!("overview serialization failed: {error}"))
            }
        })
    }
}

const PROJECTS_SQL: &str = "SELECT id, slug FROM projects";
const PROJECT_SIZES_SQL: &str = "SELECT id, length(CAST(slug AS BLOB)) AS slug_bytes FROM projects";
const AGENTS_SQL: &str = "SELECT id, project_id FROM agents";
const MESSAGE_INVENTORY_SQL: &str = "SELECT id, project_id FROM messages";
const PROJECT_INVENTORY_SQL: &str = "SELECT project_id FROM";
const MESSAGES_SQL: &str = "SELECT id, project_id,
    CASE WHEN importance IN ('urgent', 'high') THEN 1 ELSE 0 END AS urgent,
    CASE WHEN ack_required = 1 AND created_ts < ? THEN 1 ELSE 0 END AS overdue
    FROM messages";
// The mailbox schema defines message_recipients as a rowid table.
// A recipient has no single-column public ID. Use its hidden rowid only as a
// cursor INSIDE this read snapshot, never as a persisted identity. Row order
// need not agree with message_id/agent_id and may contain negative keys/gaps.
const RECIPIENTS_SQL: &str = "SELECT _rowid_ AS id, message_id,
    CASE WHEN read_ts IS NULL THEN 1 ELSE 0 END AS unread,
    CASE WHEN ack_ts IS NULL THEN 1 ELSE 0 END AS unacked
    FROM message_recipients";
const RECIPIENT_FILTER: &str = "read_ts IS NULL OR ack_ts IS NULL";
const RESERVATIONS_SQL: &str =
    "SELECT fr.id, fr.project_id, fr.expires_ts FROM file_reservations fr";
const RELEASE_LOOKUP_SQL: &str = "SELECT reservation_id FROM file_reservation_releases";

#[derive(Clone, Copy)]
struct Message {
    project_id: i64,
    urgent: bool,
    overdue: bool,
}

/// Actual data statements and returned rows, excluding schema/savepoint probes.
/// `rows` covers inventory/recipient/reservation scans; indexed message and
/// release lookups are counted separately. Peaks measure Rust result buffers,
/// not the embedded engine's internal memory or VM work.
/// Inventory slots count returned keys, not the history skipped by index seeks.
/// `ack_message_rows` and `ack_count_rows` cover the separate indexed ack pass;
/// the latter counts grouped result rows, not the recipients represented by them.
#[derive(Debug, Default, PartialEq, Eq)]
struct ScanWork {
    bounds: Option<OverviewBounds>,
    queries: usize,
    rows: [usize; 5],
    message_lookup_rows: usize,
    release_lookup_rows: usize,
    reservation_project_rows: usize,
    recipient_sample_rows: usize,
    ack_message_rows: usize,
    ack_count_rows: usize,
    project_mailbox_message_rows: usize,
    peak_query_rows: usize,
    peak_message_keys: usize,
    peak_release_keys: usize,
}

fn integer(row: &Row, column: &str) -> Result<i64, DbError> {
    row.get_by_name(column)
        .and_then(Value::as_i64)
        .ok_or_else(|| DbError::Internal(format!("overview {column} returned a non-integer")))
}

fn bounded_query(
    conn: &impl SyncQuery,
    sql: &str,
    params: &[Value],
    work: &mut ScanWork,
) -> Result<Vec<Row>, DbError> {
    let rows = conn
        .query_sync(sql, params)
        .map_err(|error| DbError::Sqlite(format!("overview query failed: {error}")))?;
    work.queries += 1;
    work.peak_query_rows = work.peak_query_rows.max(rows.len());
    if rows.len() > OVERVIEW_PAGE_ROWS {
        return Err(DbError::Internal(
            "overview query exceeded its row budget".to_string(),
        ));
    }
    Ok(rows)
}

struct Scan<'a> {
    select: &'a str,
    predicate: &'a str,
    key: &'a str,
    params: &'a [Value],
    slot: usize,
}

impl Scan<'_> {
    /// The page that follows row `after`, and the values it binds.
    ///
    /// The cursor stands in the text as a number. Beside a filter the engine
    /// jumps only to a number it can read there. It walks to a bound one from
    /// the first row, which makes every page slower than the page before it.
    /// Negative keys, which only a damaged or foreign mailbox has, stay bound.
    fn page(&self, after: Option<i64>) -> (String, Vec<Value>) {
        let mut params = self.params.to_vec();
        let continuation = match after {
            None => String::new(),
            Some(id) if id >= 0 => format!(" AND {} > {id}", self.key),
            Some(id) => {
                params.push(Value::BigInt(id));
                format!(" AND {} > ?", self.key)
            }
        };
        let sql = format!(
            "{} WHERE ({}){continuation} ORDER BY {} LIMIT {OVERVIEW_PAGE_ROWS}",
            self.select, self.predicate, self.key,
        );
        (sql, params)
    }
}

fn scan_pages<F>(
    conn: &impl SyncQuery,
    work: &mut ScanWork,
    scan: Scan<'_>,
    mut visit: F,
) -> Result<(), DbError>
where
    F: FnMut(&[Row], &mut ScanWork) -> Result<(), DbError>,
{
    let mut after = None;
    loop {
        let (sql, params) = scan.page(after);
        let rows = bounded_query(conn, &sql, &params, work)?;
        work.rows[scan.slot] += rows.len();
        // Reject an invalid/non-progressing cursor instead of looping forever
        // or silently counting duplicate rows. None includes i64::MIN on the
        // first page; no arithmetic is needed even when the last key is MAX.
        for row in &rows {
            let id = integer(row, "id")?;
            if after.is_some_and(|previous| id <= previous) {
                return Err(DbError::Internal(
                    "overview cursor did not advance".to_string(),
                ));
            }
            after = Some(id);
        }
        if !rows.is_empty() {
            visit(&rows, work)?;
        }
        if rows.len() < OVERVIEW_PAGE_ROWS {
            return Ok(());
        }
    }
}

fn quoted_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A project-leading, non-partial index is necessary for cheap group seeks.
/// Do not depend on a particular migration's index name: archive/read-only
/// fallback schemas may lack it. Missing or inconclusive index metadata uses
/// the original ID scan; an actual database read failure still propagates.
fn project_inventory_index(conn: &impl SyncQuery, table: &str) -> Result<Option<String>, DbError> {
    full_index_with_prefix(conn, table, &["project_id"])
}

fn full_index_with_prefix(
    conn: &impl SyncQuery,
    table: &str,
    prefix: &[&str],
) -> Result<Option<String>, DbError> {
    let indexes = conn
        .query_sync(
            &format!("PRAGMA index_list({})", quoted_identifier(table)),
            &[],
        )
        .map_err(|error| DbError::Sqlite(format!("overview index inventory failed: {error}")))?;
    for index in indexes {
        if index.get_by_name("partial").and_then(Value::as_i64) != Some(0) {
            continue;
        }
        let Ok(name) = index.get_named::<String>("name") else {
            continue;
        };
        let columns = conn
            .query_sync(
                &format!("PRAGMA index_info({})", quoted_identifier(&name)),
                &[],
            )
            .map_err(|error| DbError::Sqlite(format!("overview index columns failed: {error}")))?;
        if prefix.iter().enumerate().all(|(position, expected)| {
            let Ok(position) = i64::try_from(position) else {
                return false;
            };
            columns.iter().any(|column| {
                column.get_by_name("seqno").and_then(Value::as_i64) == Some(position)
                    && column.get_named::<String>("name").ok().as_deref() == Some(*expected)
            })
        }) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Inventory needs presence, not multiplicity. A page may end partway through
/// a project's history: the next project_id > cursor seek skips that tail.
/// Every project appears in at most one page; every nonempty page discovers a
/// new project. With an index, at most min(history rows, PAGE * projects) keys
/// and no more data statements than the old ID scan are needed. A dense set of
/// one-row projects still uses full pages instead of one query per project.
fn scan_project_inventory(
    conn: &impl SyncQuery,
    work: &mut ScanWork,
    table: &str,
    fallback_select: &str,
    slot: usize,
    projects: &mut HashMap<i64, OverviewProject>,
) -> Result<(), DbError> {
    let Some(index) = project_inventory_index(conn, table)? else {
        return scan_pages(
            conn,
            work,
            Scan {
                select: fallback_select,
                predicate: "1 = 1",
                key: "id",
                params: &[],
                slot,
            },
            |rows, work| {
                for row in rows {
                    project(projects, integer(row, "project_id")?, work.bounds)?;
                }
                Ok(())
            },
        );
    };
    let mut after = None;
    loop {
        let (predicate, params) = match after {
            Some(id) => ("WHERE project_id > ?", vec![Value::BigInt(id)]),
            None => ("", Vec::new()),
        };
        // Explicitly use the verified index so the engine cannot silently
        // substitute repeated history scans/sorts. The schema is held stable
        // by build_at's existing read snapshot; a refused hint is an error.
        let sql = format!(
            "{PROJECT_INVENTORY_SQL} {} INDEXED BY {} {predicate} \
             ORDER BY project_id LIMIT {OVERVIEW_PAGE_ROWS}",
            quoted_identifier(table),
            quoted_identifier(&index),
        );
        let rows = bounded_query(conn, &sql, &params, work)?;
        work.rows[slot] += rows.len();
        let mut previous = after;
        for row in &rows {
            let id = integer(row, "project_id")?;
            // Equal keys within a page are intentional; replaying an earlier
            // page or receiving unsorted/malformed results is not.
            if after.is_some_and(|cursor| id <= cursor)
                || previous.is_some_and(|cursor| id < cursor)
            {
                return Err(DbError::Internal(format!(
                    "overview project cursor did not advance: {table} INDEXED BY {index}, \
                     cursor {after:?}, previous {previous:?}, returned {id}"
                )));
            }
            project(projects, id, work.bounds)?;
            previous = Some(id);
        }
        if rows.len() < OVERVIEW_PAGE_ROWS {
            return Ok(());
        }
        after = previous;
    }
}

/// Walk the expiry index, not the entire reservation history in ID order.
/// Separate the equal-expiry tail from the next expiry range so a large group
/// sharing one expiry can seek by ID rather than repeatedly skipping its prefix.
fn scan_reservation_pages<F>(
    conn: &impl SyncQuery,
    work: &mut ScanWork,
    predicate: &str,
    now_us: i64,
    mut visit: F,
) -> Result<(), DbError>
where
    F: FnMut(&[Row], &mut ScanWork) -> Result<(), DbError>,
{
    scan_reservation_pages_while(conn, work, predicate, now_us, |rows, work| {
        visit(rows, work)?;
        Ok(true)
    })
    .map(|_| ())
}

/// Return true only when the cursor is exhausted, false when the visitor stops.
/// Counts-only discovery can stop after proving existence, while the full view
/// still consumes every candidate through the same checked expiry cursor.
fn scan_reservation_pages_while<F>(
    conn: &impl SyncQuery,
    work: &mut ScanWork,
    predicate: &str,
    now_us: i64,
    mut visit: F,
) -> Result<bool, DbError>
where
    F: FnMut(&[Row], &mut ScanWork) -> Result<bool, DbError>,
{
    let mut expiry = now_us;
    let mut last_id = None;
    loop {
        let (condition, order, params) = if let Some(id) = last_id {
            (
                "fr.expires_ts = ? AND fr.id > ?",
                "fr.id",
                vec![Value::BigInt(expiry), Value::BigInt(id)],
            )
        } else {
            (
                "fr.expires_ts > ?",
                "fr.expires_ts, fr.id",
                vec![Value::BigInt(expiry)],
            )
        };
        let sql = format!(
            "{RESERVATIONS_SQL} WHERE ({predicate}) AND {condition} \
            ORDER BY {order} LIMIT {OVERVIEW_PAGE_ROWS}"
        );
        let rows = bounded_query(conn, &sql, &params, work)?;
        work.rows[4] += rows.len();
        let mut previous = last_id.map(|id| (expiry, id));
        for row in &rows {
            let next = (integer(row, "expires_ts")?, integer(row, "id")?);
            let valid_expiry = if last_id.is_some() {
                next.0 == expiry
            } else {
                next.0 > expiry
            };
            if !valid_expiry || previous.is_some_and(|value| next <= value) {
                return Err(DbError::Internal(
                    "overview reservation cursor did not advance".to_string(),
                ));
            }
            previous = Some(next);
        }
        if !rows.is_empty() && !visit(&rows, work)? {
            return Ok(false);
        }
        if rows.len() < OVERVIEW_PAGE_ROWS {
            if last_id.is_none() {
                return Ok(true);
            }
            // The equal-expiry group is exhausted; seek the next group.
            last_id = None;
        } else if let Some((next_expiry, next_id)) = previous {
            expiry = next_expiry;
            last_id = Some(next_id);
        }
    }
}

fn lookup_ids(
    conn: &impl SyncQuery,
    select: &str,
    key: &str,
    leading_params: &[Value],
    ids: &[i64],
    work: &mut ScanWork,
) -> Result<Vec<Row>, DbError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    if ids.len() > OVERVIEW_PAGE_ROWS {
        return Err(DbError::Internal(
            "overview lookup exceeded its key budget".to_string(),
        ));
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    // No LIMIT: with one, the engine reads the whole table for an `IN` list
    // instead of seeking each key. `bounded_query` checks the row count.
    let sql = format!("{select} WHERE {key} IN ({placeholders})");
    let mut params = leading_params.to_vec();
    params.extend(ids.iter().copied().map(Value::BigInt));
    bounded_query(conn, &sql, &params, work)
}

fn project(
    projects: &mut HashMap<i64, OverviewProject>,
    id: i64,
    bounds: Option<OverviewBounds>,
) -> Result<&mut OverviewProject, DbError> {
    if let Some(bounds) = bounds
        && !projects.contains_key(&id)
        && projects.len() >= bounds.projects
    {
        return Err(snapshot_limit(format!(
            "complete overview exceeds {} projects; use robot overview --counts",
            bounds.projects,
        )));
    }
    Ok(projects.entry(id).or_insert_with(|| OverviewProject {
        slug: format!("[unknown-project-{id}]"),
        unread: 0,
        urgent: 0,
        ack_overdue: 0,
        reservations: 0,
    }))
}

pub fn build(conn: &impl SyncQuery) -> Result<Vec<OverviewProject>, DbError> {
    build_at(conn, crate::now_micros()).map(|(projects, _)| projects)
}

/// Keep partial reservation fields private: this entry point exposes only counts.
pub fn counts_snapshot_from_conn(conn: &impl SyncQuery) -> Result<OverviewCountsSnapshot, DbError> {
    let captured_ts = crate::now_micros();
    let (projects, _) = build_at_mode(conn, captured_ts, true)?;
    Ok(OverviewCountsSnapshot {
        schema_version: 1,
        complete: true,
        captured_ts,
        counts: OverviewCounts::from(projects.as_slice()),
    })
}

/// Use the daemon's live connection, checking request cancellation between queries.
pub fn counts_snapshot(
    cx: &asupersync::Cx,
    conn: &impl SyncQuery,
) -> asupersync::Outcome<OverviewCountsSnapshot, DbError> {
    let read = crate::sync::inbox::CancellableRead::new(conn, cx);
    read.finish(counts_snapshot_from_conn(&read))
}

/// Read every full summary within explicit row and JSON byte limits.
pub fn full_snapshot_from_conn(conn: &impl SyncQuery) -> Result<OverviewSnapshot, DbError> {
    full_snapshot_with_bounds(conn, crate::now_micros(), OverviewBounds::SNAPSHOT)
}

/// Use the serving connection and stop between queries when its request ends.
pub fn full_snapshot(
    cx: &asupersync::Cx,
    conn: &impl SyncQuery,
) -> asupersync::Outcome<OverviewSnapshot, DbError> {
    let read = crate::sync::inbox::CancellableRead::new(conn, cx);
    read.finish(full_snapshot_from_conn(&read))
}

fn full_snapshot_with_bounds(
    conn: &impl SyncQuery,
    captured_ts: i64,
    bounds: OverviewBounds,
) -> Result<OverviewSnapshot, DbError> {
    let (projects, _) = crate::sync::with_read_snapshot(conn, || {
        collect_at(conn, captured_ts, false, Some(bounds))
    })?;
    let snapshot = OverviewSnapshot {
        schema_version: 1,
        complete: true,
        captured_ts,
        project_count: projects.len(),
        projects,
    };
    snapshot.validate_with_bounds(bounds)?;
    Ok(snapshot)
}

fn build_at(
    conn: &impl SyncQuery,
    now_us: i64,
) -> Result<(Vec<OverviewProject>, ScanWork), DbError> {
    build_at_mode(conn, now_us, false)
}

fn build_at_mode(
    conn: &impl SyncQuery,
    now_us: i64,
    counts_only: bool,
) -> Result<(Vec<OverviewProject>, ScanWork), DbError> {
    // One snapshot covers EVERY page and lookup, not one snapshot per batch.
    // This nests inside a caller's transaction without committing it.
    crate::sync::with_read_snapshot(conn, || {
        let (projects, work) = collect_at(conn, now_us, counts_only, None)?;
        Ok((projects.into_iter().map(|row| row.summary).collect(), work))
    })
}

fn collect_at(
    conn: &impl SyncQuery,
    now_us: i64,
    counts_only: bool,
    bounds: Option<OverviewBounds>,
) -> Result<(Vec<OverviewSnapshotProject>, ScanWork), DbError> {
    let mut work = ScanWork {
        bounds,
        ..ScanWork::default()
    };
    let mut projects = HashMap::new();
    collect_registered_projects(conn, &mut projects, &mut work)?;

    // Inventory must still include agent-only/message-only orphan projects,
    // even if they have no pending recipients. Skip repeated history keys
    // when an appropriate full index is available; never create an index in
    // this read-only command or suppress an orphan to avoid scanning it.
    for (table, select, slot) in [
        ("agents", AGENTS_SQL, 1),
        ("messages", MESSAGE_INVENTORY_SQL, 2),
    ] {
        scan_project_inventory(conn, &mut work, table, select, slot, &mut projects)?;
    }

    if !sparse_recipients::try_collect(conn, now_us, &mut projects, &mut work)? {
        collect_recipients_scan(conn, now_us, &mut projects, &mut work)?;
    }
    collect_project_mailboxes(conn, now_us, &mut projects, &mut work)?;

    if counts_only {
        counts_reservations::collect(conn, now_us, &mut projects, &mut work)?;
    } else {
        collect_reservations(conn, now_us, &mut projects, &mut work)?;
    }

    let mut projects: Vec<_> = projects
        .into_iter()
        .map(|(project_id, summary)| OverviewSnapshotProject {
            project_id,
            summary,
        })
        .collect();
    projects.sort_by(|left, right| {
        left.summary
            .slug
            .cmp(&right.summary.slug)
            .then(left.project_id.cmp(&right.project_id))
    });
    Ok((projects, work))
}

fn collect_registered_projects(
    conn: &impl SyncQuery,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<(), DbError> {
    let select = if work.bounds.is_some() {
        PROJECT_SIZES_SQL
    } else {
        PROJECTS_SQL
    };
    let mut slug_bytes = 0_usize;
    scan_pages(
        conn,
        work,
        Scan {
            select,
            predicate: "1 = 1",
            key: "id",
            params: &[],
            slot: 0,
        },
        |rows, work| {
            // Preflight bytes before materializing any slug in this page. BLOB
            // length counts embedded NULs and UTF-8 bytes, not SQL characters.
            let fetched = if let Some(bounds) = work.bounds {
                if projects.len().saturating_add(rows.len()) > bounds.projects {
                    return Err(snapshot_limit(format!(
                        "complete overview exceeds {} projects; use robot overview --counts",
                        bounds.projects,
                    )));
                }
                let mut ids = Vec::with_capacity(rows.len());
                for row in rows {
                    let bytes = usize::try_from(integer(row, "slug_bytes")?).map_err(|_| {
                        DbError::Internal("invalid overview slug byte length".into())
                    })?;
                    slug_bytes = slug_bytes.saturating_add(bytes);
                    if slug_bytes > bounds.bytes {
                        return Err(snapshot_limit(format!(
                            "complete overview exceeds {} slug bytes; use robot overview --counts",
                            bounds.bytes,
                        )));
                    }
                    ids.push(integer(row, "id")?);
                }
                let fetched = lookup_ids(conn, PROJECTS_SQL, "id", &[], &ids, work)?;
                let fetched_ids: HashSet<_> = fetched
                    .iter()
                    .map(|row| integer(row, "id"))
                    .collect::<Result<_, _>>()?;
                if fetched.len() != ids.len() || fetched_ids != ids.into_iter().collect() {
                    return Err(DbError::Internal(
                        "overview slug lookup changed project identities".into(),
                    ));
                }
                Some(fetched)
            } else {
                None
            };
            for row in fetched.as_deref().unwrap_or(rows) {
                let id = integer(row, "id")?;
                let slug = row.get_named::<String>("slug").map_err(|error| {
                    DbError::Internal(format!("overview project slug decode failed: {error}"))
                })?;
                project(projects, id, work.bounds)?.slug = slug;
            }
            Ok(())
        },
    )
}

fn collect_project_mailboxes(
    conn: &impl SyncQuery,
    now_us: i64,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<(), DbError> {
    // Only a wholly absent pre-v32 schema means there are no shared deliveries.
    // A missing half must fail even when the remaining delivery table is empty.
    let has_deliveries = has_column(conn, "PRAGMA table_info(project_mailbox_deliveries)", None)?;
    let has_receipts = has_column(conn, "PRAGMA table_info(project_mailbox_receipts)", None)?;
    match (has_deliveries, has_receipts) {
        (false, false) => return Ok(()),
        (true, true) => {}
        _ => {
            return Err(DbError::Internal(
                "overview has an incomplete project mailbox schema".to_string(),
            ));
        }
    }
    let mut population = shared_mailboxes::Collector::default();
    let threshold = micros_ago(now_us, ACK_OVERDUE_THRESHOLD_US);
    let mut after = None;
    loop {
        // Page stored deliveries first: a fully settled or invisible page
        // must not end the scan, and the aggregation must not join unbounded
        // history again for every returned page.
        let (predicate, params) = after.map_or_else(
            || (String::new(), Vec::new()),
            |id| ("WHERE message_id > ?".to_string(), vec![Value::BigInt(id)]),
        );
        let rows = bounded_query(
            conn,
            &format!(
                "SELECT message_id AS id, project_id FROM project_mailbox_deliveries \
                 {predicate} ORDER BY message_id ASC LIMIT {OVERVIEW_PAGE_ROWS}"
            ),
            &params,
            work,
        )?;
        work.project_mailbox_message_rows += rows.len();
        let mut ids = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = integer(row, "id")?;
            if after.is_some_and(|previous| id <= previous) {
                return Err(DbError::Internal(
                    "overview project mailbox cursor did not advance".to_string(),
                ));
            }
            after = Some(id);
            ids.push(id);
        }
        if ids.is_empty() {
            return Ok(());
        }
        if !population.try_page(conn, &rows, threshold, projects, work)? {
            let (sql, params) = crate::project_mailbox::overview_counts_query(&ids, threshold)
                .map_err(|error| {
                    DbError::Internal(format!("overview mailbox lookup failed: {error}"))
                })?;
            for row in &bounded_query(conn, &sql, &params, work)? {
                let counts = project(projects, integer(row, "project_id")?, work.bounds)?;
                for (column, total) in [
                    ("unread", &mut counts.unread),
                    ("urgent", &mut counts.urgent),
                    ("ack_overdue", &mut counts.ack_overdue),
                ] {
                    let count = usize::try_from(integer(row, column)?).map_err(|_| {
                        DbError::Internal(format!("overview {column} count is out of range"))
                    })?;
                    *total = total.checked_add(count).ok_or_else(|| {
                        DbError::Internal(format!("overview {column} count overflowed"))
                    })?;
                }
            }
        }
        if rows.len() < OVERVIEW_PAGE_ROWS {
            return Ok(());
        }
    }
}

fn collect_reservations(
    conn: &impl SyncQuery,
    now_us: i64,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<(), DbError> {
    let has_ledger = has_file_reservation_release_ledger(conn)?;
    let legacy = has_file_reservations_released_ts_column(conn)?;
    let predicate = active_reservation_candidate_sql(legacy, "fr");
    scan_reservation_pages(conn, work, &predicate, now_us, |rows, work| {
        let ids: Vec<_> = rows
            .iter()
            .map(|row| integer(row, "id"))
            .collect::<Result<_, _>>()?;
        let mut released = HashSet::new();
        if has_ledger {
            let ledger_rows =
                lookup_ids(conn, RELEASE_LOOKUP_SQL, "reservation_id", &[], &ids, work)?;
            work.release_lookup_rows += ledger_rows.len();
            for row in ledger_rows {
                released.insert(integer(&row, "reservation_id")?);
            }
        }
        work.peak_release_keys = work.peak_release_keys.max(released.len());
        for row in rows {
            // Membership releases even with a NULL/zero ledger timestamp.
            if !released.contains(&integer(row, "id")?) {
                project(projects, integer(row, "project_id")?, work.bounds)?.reservations += 1;
            }
        }
        Ok(())
    })
}

/// Read-only fallback for schemas without the acknowledgement indexes.
/// Kept separately so native benchmarks can compare the actual implementations.
fn collect_recipients_scan(
    conn: &impl SyncQuery,
    now_us: i64,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<(), DbError> {
    scan_pages(
        conn,
        work,
        Scan {
            select: RECIPIENTS_SQL,
            predicate: RECIPIENT_FILTER,
            key: "_rowid_",
            params: &[],
            slot: 3,
        },
        |rows, work| {
            let mut ids: Vec<_> = rows
                .iter()
                .filter_map(|row| row.get_by_name("message_id").and_then(Value::as_i64))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            let message_rows = lookup_ids(
                conn,
                MESSAGES_SQL,
                "id",
                &[Value::BigInt(micros_ago(now_us, ACK_OVERDUE_THRESHOLD_US))],
                &ids,
                work,
            )?;
            work.message_lookup_rows += message_rows.len();
            let mut messages = HashMap::with_capacity(message_rows.len());
            for row in message_rows {
                messages.insert(
                    integer(&row, "id")?,
                    Message {
                        project_id: integer(&row, "project_id")?,
                        urgent: integer(&row, "urgent")? != 0,
                        overdue: integer(&row, "overdue")? != 0,
                    },
                );
            }
            work.peak_message_keys = work.peak_message_keys.max(messages.len());
            for row in rows {
                // Match the original INNER JOIN: dangling recipients contribute
                // nothing. Read-but-unacknowledged mail still counts as overdue.
                let Some(message) = row
                    .get_by_name("message_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| messages.get(&id))
                else {
                    continue;
                };
                let counts = project(projects, message.project_id, work.bounds)?;
                if integer(row, "unread")? != 0 {
                    counts.unread += 1;
                    counts.urgent += usize::from(message.urgent);
                }
                if message.overdue && integer(row, "unacked")? != 0 {
                    counts.ack_overdue += 1;
                }
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use std::time::Instant;

    fn execute(conn: &DbConn, sql: &str) {
        conn.execute_sync(sql, &[]).expect(sql);
    }

    fn fixture() -> (tempfile::TempDir, DbConn) {
        let dir = tempfile::tempdir().expect("inventory fixture directory");
        let conn = DbConn::open_file(dir.path().join("inventory.sqlite3").to_str().unwrap())
            .expect("native inventory database");
        for sql in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL)",
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL)",
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, importance TEXT, ack_required INTEGER, created_ts INTEGER)",
            "CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER)",
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, expires_ts INTEGER)",
        ] {
            execute(&conn, sql);
        }
        (dir, conn)
    }
    fn seed(conn: &DbConn, groups: &[(i64, usize)]) {
        let mut values = Vec::new();
        let mut id = 0;
        // Deliberately interleave project IDs in rowid order. The optimization
        // must follow project keys, not assume monotonically allocated IDs.
        for ordinal in 0..groups.iter().map(|(_, count)| *count).max().unwrap_or(0) {
            for &(project, count) in groups {
                if ordinal < count {
                    id += 1;
                    values.push(format!("({id}, {project}, 'high', 1, 0)"));
                }
            }
        }
        execute(conn, "BEGIN");
        for chunk in values.chunks(OVERVIEW_PAGE_ROWS) {
            execute(
                conn,
                &format!("INSERT INTO messages VALUES {}", chunk.join(",")),
            );
        }
        execute(conn, "COMMIT");
    }

    fn inventory(conn: &DbConn, indexed: bool) -> (Vec<i64>, ScanWork) {
        let mut projects = HashMap::new();
        let mut work = ScanWork::default();
        if indexed {
            scan_project_inventory(
                conn,
                &mut work,
                "messages",
                MESSAGE_INVENTORY_SQL,
                2,
                &mut projects,
            )
            .expect("project-key inventory");
        } else {
            scan_pages(
                conn,
                &mut work,
                Scan {
                    select: MESSAGE_INVENTORY_SQL,
                    predicate: "1 = 1",
                    key: "id",
                    params: &[],
                    slot: 2,
                },
                |rows, _| {
                    for row in rows {
                        project(&mut projects, integer(row, "project_id")?, None)?;
                    }
                    Ok(())
                },
            )
            .expect("previous ID inventory");
        }
        let mut ids: Vec<_> = projects.into_keys().collect();
        ids.sort_unstable();
        (ids, work)
    }

    #[test]
    fn a_later_page_jumps_to_its_cursor_and_no_row_is_missed() {
        let (_dir, conn) = fixture();
        execute(&conn, "BEGIN");
        for id in -300..=600 {
            let importance = if id % 3 == 0 { "low" } else { "high" };
            execute(
                &conn,
                &format!("INSERT INTO messages VALUES ({id}, 1, '{importance}', 1, 0)"),
            );
        }
        execute(&conn, "COMMIT");
        let high = [Value::Text("high".to_string())];
        let scan = || Scan {
            select: MESSAGE_INVENTORY_SQL,
            predicate: "importance = ?",
            key: "id",
            params: &high,
            slot: 2,
        };
        let mut seen = Vec::new();
        scan_pages(&conn, &mut ScanWork::default(), scan(), |rows, _| {
            for row in rows {
                seen.push(integer(row, "id")?);
            }
            Ok(())
        })
        .expect("filtered pages");
        let expected: Vec<i64> = (-300..=600).filter(|id| id % 3 != 0).collect();
        assert_eq!(seen, expected);

        let (sql, params) = scan().page(Some(256));
        let program: Vec<String> = conn
            .query_sync(&format!("EXPLAIN {sql}"), &params)
            .expect("program of a later page")
            .iter()
            .map(|row| row.get_as::<String>(1).expect("opcode"))
            .collect();
        assert!(program.iter().any(|op| op == "SeekGT"), "{program:?}");
        assert!(!program.iter().any(|op| op == "Rewind"), "{program:?}");
    }

    #[test]
    fn inventory_pages_through_the_mailbox_nocase_agent_index() {
        // The live mailbox schema: agents carries a (project_id, name COLLATE
        // NOCASE) index, listed first. `am robot overview` failed with
        // "overview project cursor did not advance" on a mailbox of 846
        // agents (more than one page).
        let (_dir, conn) = fixture();
        execute(&conn, "DROP TABLE agents");
        execute(
            &conn,
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, \
             name TEXT NOT NULL)",
        );
        execute(
            &conn,
            "CREATE UNIQUE INDEX idx_agents_project_name_nocase \
             ON agents(project_id, name COLLATE NOCASE)",
        );
        let rows: Vec<String> = (1..=OVERVIEW_PAGE_ROWS * 3)
            .map(|id| {
                let case = if id % 2 == 0 { "Blue" } else { "blue" };
                format!("({id}, {}, '{case}Lake{id}')", id % 29 + 1)
            })
            .collect();
        execute(&conn, "BEGIN");
        for chunk in rows.chunks(OVERVIEW_PAGE_ROWS) {
            execute(
                &conn,
                &format!("INSERT INTO agents VALUES {}", chunk.join(",")),
            );
        }
        execute(&conn, "COMMIT");

        let mut projects = HashMap::new();
        let mut work = ScanWork::default();
        scan_project_inventory(&conn, &mut work, "agents", AGENTS_SQL, 1, &mut projects)
            .expect("the inventory pages through the NOCASE agent index");
        assert_eq!(projects.len(), 29);
    }

    #[test]
    fn inventory_pages_through_the_mailbox_importance_index() {
        // The index `am robot overview` picked on the live mailbox, where the
        // engine returned message rowids from project 2 for `project_id > 3`.
        for size in [OVERVIEW_PAGE_ROWS + 1, OVERVIEW_PAGE_ROWS * 4 + 13] {
            let (_dir, conn) = fixture();
            execute(
                &conn,
                "CREATE INDEX idx_msg_project_importance_created \
                 ON messages(project_id, importance, created_ts)",
            );
            seed(&conn, &[(2, size), (3, size), (4, size), (20, 7)]);
            let (actual, _) = inventory(&conn, true);
            assert_eq!(actual, [2, 3, 4, 20]);
        }
    }

    #[test]
    fn history_growth_does_not_grow_indexed_inventory_results() {
        for size in [OVERVIEW_PAGE_ROWS + 1, OVERVIEW_PAGE_ROWS * 4 + 13] {
            let (_dir, conn) = fixture();
            execute(
                &conn,
                "CREATE INDEX by_project ON messages(project_id, created_ts)",
            );
            seed(&conn, &[(77, size), (-8, size), (1, size)]);
            let (expected, old) = inventory(&conn, false);
            let (actual, new) = inventory(&conn, true);
            assert_eq!(actual, expected);
            assert_eq!(actual, [-8, 1, 77]);
            assert_eq!(new.rows[2], 3 * OVERVIEW_PAGE_ROWS);
            assert_eq!(new.queries, 4);
            assert_eq!(old.rows[2], 3 * size);
            assert!(new.queries <= old.queries);
            assert_eq!(new.peak_query_rows, OVERVIEW_PAGE_ROWS);
        }
    }

    #[test]
    fn one_row_projects_still_use_batches_not_one_query_per_project() {
        let (_dir, conn) = fixture();
        execute(&conn, "CREATE INDEX by_project ON messages(project_id)");
        let groups: Vec<_> = (0..OVERVIEW_PAGE_ROWS * 2 + 5)
            .map(|id| (i64::try_from(id).unwrap() - 500, 1))
            .collect();
        seed(&conn, &groups);
        let (expected, old) = inventory(&conn, false);
        let (actual, new) = inventory(&conn, true);
        assert_eq!(actual, expected);
        assert_eq!(new.rows[2], groups.len());
        assert_eq!(new.queries, old.queries);
        assert_eq!(new.queries, 3);
    }

    #[test]
    fn duplicate_page_tail_and_extreme_project_ids_preserve_every_project() {
        let (_dir, conn) = fixture();
        execute(&conn, "CREATE INDEX by_project ON messages(project_id)");
        seed(
            &conn,
            &[
                (i64::MAX, OVERVIEW_PAGE_ROWS + 1),
                (0, 2),
                (i64::MIN, OVERVIEW_PAGE_ROWS - 1),
            ],
        );
        let (ids, work) = inventory(&conn, true);
        assert_eq!(ids, [i64::MIN, 0, i64::MAX]);
        assert_eq!(work.rows[2], OVERVIEW_PAGE_ROWS * 2);
        assert_eq!(work.queries, 3);
    }

    #[test]
    fn missing_partial_expression_and_nonleading_indexes_keep_the_id_scan() {
        for ddl in [
            None,
            Some("CREATE INDEX unsuitable ON messages(project_id) WHERE project_id = 1"),
            Some("CREATE INDEX unsuitable ON messages((project_id + 0))"),
            Some("CREATE INDEX unsuitable ON messages(created_ts, project_id)"),
        ] {
            let (_dir, conn) = fixture();
            if let Some(ddl) = ddl {
                execute(&conn, ddl);
            }
            seed(&conn, &[(1, OVERVIEW_PAGE_ROWS + 3), (99, 1)]);
            assert!(
                project_inventory_index(&conn, "messages")
                    .unwrap()
                    .is_none()
            );
            let expected = inventory(&conn, false);
            let actual = inventory(&conn, true);
            assert_eq!(actual, expected, "unsuitable index: {ddl:?}");
            assert_eq!(actual.0, [1, 99]);
        }
    }

    #[test]
    fn quoted_descending_composite_index_is_usable() {
        let (_dir, conn) = fixture();
        execute(
            &conn,
            "CREATE INDEX \"project\"\"history\" ON messages(project_id DESC, created_ts)",
        );
        seed(&conn, &[(9, OVERVIEW_PAGE_ROWS + 3), (-4, 1)]);
        assert_eq!(
            project_inventory_index(&conn, "messages")
                .unwrap()
                .as_deref(),
            Some("project\"history")
        );
        let (ids, work) = inventory(&conn, true);
        assert_eq!(ids, [-4, 9]);
        assert_eq!(work.rows[2], OVERVIEW_PAGE_ROWS);
    }

    #[test]
    fn empty_index_has_one_empty_page_and_no_synthetic_project() {
        let (_dir, conn) = fixture();
        execute(&conn, "CREATE INDEX by_project ON messages(project_id)");
        let (ids, work) = inventory(&conn, true);
        assert_eq!(ids, Vec::<i64>::new());
        assert_eq!(work.queries, 1);
        assert_eq!(work.rows[2], 0);
    }

    #[test]
    fn indexed_live_build_keeps_orphans_counts_and_caller_transaction() {
        let (_dir, conn) = fixture();
        execute(
            &conn,
            "CREATE INDEX messages_by_project ON messages(project_id, created_ts)",
        );
        execute(
            &conn,
            "CREATE INDEX agents_by_project ON agents(project_id)",
        );
        execute(
            &conn,
            "INSERT INTO projects VALUES (1, 'alpha'), (2, 'empty')",
        );
        execute(&conn, "INSERT INTO agents VALUES (1, 777)");
        seed(&conn, &[(1, OVERVIEW_PAGE_ROWS * 2), (888, 1)]);
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES (1, 1, NULL, NULL), (1, 2, 0, NULL)",
        );
        let now = ACK_OVERDUE_THRESHOLD_US * 10;
        let (before, work) = build_at(&conn, now).unwrap();
        let alpha = before.iter().find(|row| row.slug == "alpha").unwrap();
        assert_eq!((alpha.unread, alpha.urgent, alpha.ack_overdue), (1, 1, 2));
        assert_eq!(before.len(), 4);
        assert!(before.iter().any(|row| row.slug == "[unknown-project-777]"));
        assert!(before.iter().any(|row| row.slug == "[unknown-project-888]"));
        assert_eq!(work.rows[2], OVERVIEW_PAGE_ROWS + 1);
        execute(&conn, "BEGIN");
        execute(
            &conn,
            "UPDATE messages SET project_id = 999 WHERE project_id = 888",
        );
        let inside = build_at(&conn, now).unwrap().0;
        assert!(inside.iter().any(|row| row.slug == "[unknown-project-999]"));
        assert!(!inside.iter().any(|row| row.slug == "[unknown-project-888]"));
        execute(&conn, "ROLLBACK");
        execute(&conn, "PRAGMA query_only = ON");
        let after = build_at(&conn, now).unwrap().0;
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap()
        );
    }

    #[test]
    fn index_probe_read_errors_are_not_reported_as_empty_inventory() {
        let (_dir, conn) = fixture();
        let mut work = ScanWork::default();
        let mut projects = HashMap::new();
        assert!(
            scan_project_inventory(
                &conn,
                &mut work,
                "missing_table",
                "SELECT id, project_id FROM missing_table",
                2,
                &mut projects
            )
            .is_err()
        );
        assert!(projects.is_empty());
    }

    #[test]
    #[ignore = "native DbConn inventory benchmark, not end-to-end CLI latency"]
    fn benchmark_project_inventory_against_id_scan() {
        let (_dir, conn) = fixture();
        execute(
            &conn,
            "CREATE INDEX messages_by_project ON messages(project_id, created_ts)",
        );
        let per_project: usize = std::env::var("AM_OVERVIEW_INVENTORY_MESSAGES_PER_PROJECT")
            .map_or(2000, |value| {
                value.parse().expect("positive inventory fixture size")
            });
        assert!(per_project > 0);
        let groups: Vec<_> = (1..=33).map(|id| (id, per_project)).collect();
        seed(&conn, &groups);
        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        let expected = inventory(&conn, false).0;
        for iteration in 0..6 {
            for indexed in [iteration % 2 == 0, iteration % 2 != 0] {
                let start = Instant::now();
                let (ids, work) = inventory(&conn, indexed);
                let elapsed = start.elapsed();
                assert_eq!(ids, expected);
                eprintln!("indexed={indexed} elapsed={elapsed:?} work={work:?}");
                if indexed {
                    new_times.push(elapsed);
                } else {
                    old_times.push(elapsed);
                }
            }
        }
        old_times.sort_unstable();
        new_times.sort_unstable();
        eprintln!(
            "33-project native inventory only; rows_per_project={per_project}; old_median={:?}; new_median={:?}",
            old_times[3], new_times[3]
        );
    }
}
