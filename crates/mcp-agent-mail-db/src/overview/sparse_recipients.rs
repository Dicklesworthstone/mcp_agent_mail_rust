//! Count unread mail and read-but-unacknowledged mail from disjoint candidates.
//!
//! Read mail that never asked for an acknowledgement keeps `ack_ts` NULL
//! forever. Treating that NULL as open work reads nearly every recipient of an
//! old mailbox. The route below reads the unread recipients, then starts from
//! the messages that ask and looks up only their recipients.

use std::collections::HashMap;

use sqlmodel_core::Value;

use super::{
    ACK_OVERDUE_THRESHOLD_US, OVERVIEW_PAGE_ROWS, OverviewProject, RECIPIENT_FILTER,
    RECIPIENT_LOOKUP_MESSAGES, RECIPIENTS_SQL, Scan, ScanWork, bounded_query,
    full_index_with_prefix, integer, lookup_messages, micros_ago, project, rows_of_messages,
    scan_pages,
};
use crate::error::DbError;
use crate::pool::SyncQuery;

const UNREAD_FILTER: &str = "read_ts IS NULL";
const ACK_MESSAGES_SQL: &str = "SELECT id, project_id FROM messages";
const ACK_MESSAGES_FILTER: &str = "ack_required = 1 AND created_ts < ?";
const ACK_OPEN_SQL: &str = "SELECT message_id FROM message_recipients";
const ACK_OPEN_FILTER: &str = "ack_ts IS NULL AND read_ts IS NOT NULL";

/// Return false without modifying project counters when recipients cannot be
/// found by message or a bounded sample is unread-heavy. Work includes the
/// strategy sample, which the fallback intentionally rereads; this costs at most
/// one page, not history.
/// All probes and both counting passes share `build_at`'s read snapshot.
pub(super) fn try_collect(
    conn: &impl SyncQuery,
    now_us: i64,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<bool, DbError> {
    if full_index_with_prefix(conn, "message_recipients", &["message_id"])?.is_none() {
        return Ok(false);
    }
    // Prefer the existing one-pass collector for unread-heavy traffic: it
    // already gets overdue metadata with the unread lookup. Do not decide by
    // counting a whole table.
    let sample = bounded_query(
        conn,
        &format!(
            "{RECIPIENTS_SQL} WHERE ({RECIPIENT_FILTER}) ORDER BY _rowid_ LIMIT {OVERVIEW_PAGE_ROWS}",
        ),
        &[],
        work,
    )?;
    work.recipient_sample_rows += sample.len();
    if sample.is_empty() {
        return Ok(true);
    }
    let mut read = 0;
    for row in &sample {
        read += usize::from(integer(row, "unread")? == 0);
    }
    if read * 2 < sample.len() {
        return Ok(false);
    }
    drop(sample);
    let threshold = micros_ago(now_us, ACK_OVERDUE_THRESHOLD_US);
    scan_pages(
        conn,
        work,
        Scan {
            select: RECIPIENTS_SQL,
            predicate: UNREAD_FILTER,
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
            let metadata = lookup_messages(conn, threshold, &ids, work)?;
            work.message_lookup_rows += metadata.len();
            let mut messages = HashMap::with_capacity(metadata.len());
            for row in metadata {
                messages.insert(
                    integer(&row, "id")?,
                    (
                        integer(&row, "project_id")?,
                        integer(&row, "urgent")? != 0,
                        integer(&row, "overdue")? != 0,
                    ),
                );
            }
            work.peak_message_keys = work.peak_message_keys.max(messages.len());
            for row in rows {
                // Preserve INNER JOIN semantics for dangling recipients and count
                // each recipient, not each distinct message in this metadata page.
                let Some(&(project_id, urgent, overdue)) = row
                    .get_by_name("message_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| messages.get(&id))
                else {
                    continue;
                };
                let counts = project(projects, project_id, work.bounds)?;
                counts.unread += 1;
                counts.urgent += usize::from(urgent);
                if overdue && integer(row, "unacked")? != 0 {
                    counts.ack_overdue += 1;
                }
            }
            Ok(())
        },
    )?;
    collect_read_ack_counts(conn, threshold, projects, work)?;
    Ok(true)
}

/// Add the recipients who read a message and still owe its acknowledgement.
///
/// The walk follows the message ids. The index on `ack_required` offers the same
/// pages, but the engine reads it from the first entry again for every page:
/// 130 to 250 ms against 2 ms at 200,000 messages (br-6eppj). Unread recipients
/// were counted in the first pass, so they are left out here.
fn collect_read_ack_counts(
    conn: &impl SyncQuery,
    threshold: i64,
    projects: &mut HashMap<i64, OverviewProject>,
    work: &mut ScanWork,
) -> Result<(), DbError> {
    scan_pages(
        conn,
        work,
        Scan {
            select: ACK_MESSAGES_SQL,
            predicate: ACK_MESSAGES_FILTER,
            key: "id",
            params: &[Value::BigInt(threshold)],
            slot: 5,
        },
        |messages, work| {
            let mut ids = Vec::with_capacity(messages.len());
            let mut message_projects = HashMap::with_capacity(messages.len());
            for row in messages {
                let id = integer(row, "id")?;
                ids.push(id);
                message_projects.insert(id, integer(row, "project_id")?);
            }
            work.peak_message_keys = work.peak_message_keys.max(message_projects.len());
            for ids in ids.chunks(RECIPIENT_LOOKUP_MESSAGES) {
                let open = rows_of_messages(conn, ACK_OPEN_SQL, ACK_OPEN_FILTER, ids, work)?;
                work.ack_open_rows += open.len();
                for row in open {
                    let Some(&project_id) = message_projects.get(&integer(&row, "message_id")?)
                    else {
                        return Err(DbError::Internal(
                            "overview received a recipient of another message".to_string(),
                        ));
                    };
                    project(projects, project_id, work.bounds)?.ack_overdue += 1;
                }
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use super::super::{build_at, collect_recipients_scan, rows_of_messages_sql};
    use super::*;
    use crate::DbConn;

    const NOW: i64 = 18_000_000_000;

    fn execute(conn: &DbConn, sql: &str) {
        conn.execute_sync(sql, &[]).expect(sql);
    }

    fn fixture() -> (tempfile::TempDir, DbConn) {
        let dir = tempfile::tempdir().expect("recipient fixture directory");
        let conn = DbConn::open_file(dir.path().join("recipients.sqlite3").to_str().unwrap())
            .expect("native recipient fixture");
        for sql in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL)",
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL)",
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, importance TEXT, ack_required INTEGER, created_ts INTEGER)",
            "CREATE INDEX inventory ON messages(project_id)",
            "CREATE INDEX ack_messages ON messages(ack_required, id)",
            "CREATE TABLE message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id))",
            "CREATE INDEX ack_recipients ON message_recipients(ack_ts, message_id)",
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER, expires_ts INTEGER)",
            "INSERT INTO projects VALUES (1, 'alpha'), (2, 'empty')",
        ] {
            execute(&conn, sql);
        }
        (dir, conn)
    }

    /// Unread, urgent and overdue numbers of each project that has any.
    fn open_mail(projects: &HashMap<i64, OverviewProject>) -> BTreeMap<i64, (usize, usize, usize)> {
        projects
            .iter()
            .map(|(id, row)| (*id, (row.unread, row.urgent, row.ack_overdue)))
            .filter(|(_, counts)| *counts != (0, 0, 0))
            .collect()
    }

    /// Both routes must give the same numbers. Returns the work of the scan,
    /// then that of the route under test.
    fn compare_with_scan(conn: &DbConn) -> (ScanWork, ScanWork) {
        let (mut expected, mut old) = (HashMap::new(), ScanWork::default());
        collect_recipients_scan(conn, NOW, &mut expected, &mut old).expect("scan");
        let (mut actual, mut new) = (HashMap::new(), ScanWork::default());
        assert!(try_collect(conn, NOW, &mut actual, &mut new).expect("sparse route"));
        assert_eq!(open_mail(&actual), open_mail(&expected));
        assert!(new.peak_query_rows <= OVERVIEW_PAGE_ROWS);
        assert!(new.peak_message_keys <= OVERVIEW_PAGE_ROWS);
        (old, new)
    }

    /// Runs the acknowledgement pass alone. One join, which shares no code with
    /// it, says what it must find.
    fn read_ack_counts(conn: &DbConn) -> (BTreeMap<i64, usize>, ScanWork) {
        let threshold = micros_ago(NOW, ACK_OVERDUE_THRESHOLD_US);
        let (mut projects, mut work) = (HashMap::new(), ScanWork::default());
        collect_read_ack_counts(conn, threshold, &mut projects, &mut work)
            .expect("acknowledgement pass");
        let counts: BTreeMap<_, _> = projects
            .into_iter()
            .map(|(id, row)| (id, row.ack_overdue))
            .collect();
        let expected: BTreeMap<_, _> = conn
            .query_sync(
                "SELECT m.project_id AS project_id, COUNT(*) AS open \
                 FROM message_recipients r JOIN messages m ON m.id = r.message_id \
                 WHERE r.read_ts IS NOT NULL AND r.ack_ts IS NULL \
                 AND m.ack_required = 1 AND m.created_ts < ? GROUP BY m.project_id",
                &[Value::BigInt(threshold)],
            )
            .expect("reference join")
            .iter()
            .map(|row| {
                let open = usize::try_from(integer(row, "open").unwrap()).unwrap();
                (integer(row, "project_id").unwrap(), open)
            })
            .collect();
        assert_eq!(counts, expected);
        (counts, work)
    }

    fn seed_history(conn: &DbConn, size: usize) {
        execute(conn, "BEGIN");
        for start in (1..=size).step_by(OVERVIEW_PAGE_ROWS) {
            let end = (start + OVERVIEW_PAGE_ROWS - 1).min(size);
            let messages: Vec<_> = (start..=end)
                .map(|id| format!("({id}, 1, 'normal', 0, 0)"))
                .collect();
            let recipients: Vec<_> = (start..=end)
                .map(|id| format!("({id}, 1, 0, NULL)"))
                .collect();
            execute(
                conn,
                &format!("INSERT INTO messages VALUES {}", messages.join(",")),
            );
            execute(
                conn,
                &format!(
                    "INSERT INTO message_recipients VALUES {}",
                    recipients.join(",")
                ),
            );
        }
        execute(conn, "COMMIT");
    }

    fn seed_settled_ack_history(conn: &DbConn, size: usize) {
        seed_history(conn, size);
        execute(conn, "UPDATE messages SET ack_required = 1");
        execute(conn, "UPDATE message_recipients SET ack_ts = 0");
    }

    #[test]
    fn read_non_ack_history_does_not_materialize_recipients_or_message_lookups() {
        for history in [OVERVIEW_PAGE_ROWS * 4 + 1, OVERVIEW_PAGE_ROWS * 16 + 1] {
            let (_dir, conn) = fixture();
            seed_history(&conn, history);
            execute(
                &conn,
                "INSERT INTO messages VALUES (99999, 77, 'high', 1, 0)",
            );
            execute(
                &conn,
                "INSERT INTO message_recipients VALUES (99999, 1, NULL, NULL), (99999, 2, 0, NULL)",
            );
            let (old, new) = compare_with_scan(&conn);
            assert_eq!(old.rows[3], history + 2);
            assert_eq!(new.rows[3], 1);
            assert_eq!(new.message_lookup_rows, 1);
            assert_eq!(new.rows[5], 1);
            assert_eq!(new.ack_open_rows, 1);
            assert!(new.queries < old.queries, "old={old:?} new={new:?}");
            let rows = build_at(&conn, NOW).unwrap().0;
            let orphan = rows
                .iter()
                .find(|row| row.slug == "[unknown-project-77]")
                .unwrap();
            assert_eq!(
                (orphan.unread, orphan.urgent, orphan.ack_overdue),
                (1, 1, 2)
            );
        }
    }

    #[test]
    fn every_recipient_of_one_message_that_still_owes_an_answer_is_counted() {
        let (_dir, conn) = fixture();
        let fanout = OVERVIEW_PAGE_ROWS * 3 + 7;
        execute(&conn, "INSERT INTO messages VALUES (1, 1, 'high', 1, 0)");
        execute(&conn, "BEGIN");
        for agent in 1..=fanout {
            execute(
                &conn,
                &format!("INSERT INTO message_recipients VALUES (1, {agent}, 0, NULL)"),
            );
        }
        execute(&conn, "COMMIT");
        let (_, new) = compare_with_scan(&conn);
        assert_eq!(new.rows[3], 0);
        assert_eq!(new.message_lookup_rows, 0);
        assert_eq!(new.rows[5], 1);
        assert_eq!(new.ack_open_rows, fanout);
        assert_eq!(new.peak_recipient_rows, fanout);
        let rows = build_at(&conn, NOW).unwrap().0;
        assert_eq!(rows[0].ack_overdue, fanout);
    }

    #[test]
    fn strict_deadlines_nulls_case_and_dangling_recipients_match_original() {
        let (_dir, conn) = fixture();
        let threshold = micros_ago(NOW, ACK_OVERDUE_THRESHOLD_US);
        execute(
            &conn,
            &format!(
                "INSERT INTO messages VALUES
            (1, 1, 'high', 1, {}), (2, 1, 'urgent', 1, {threshold}),
            (3, 1, 'normal', 1, {}), (4, 1, NULL, NULL, NULL),
            (5, 1, 'URGENT', 0, 0), (6, 88, 'high', 0, 0)",
                threshold - 1,
                threshold + 1
            ),
        );
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES
            (1, 1, NULL, NULL), (1, 2, 0, NULL), (1, 3, NULL, 0),
            (1, 4, 0, 0), (2, 1, NULL, NULL), (3, 1, NULL, NULL),
            (4, 1, NULL, NULL), (5, 1, NULL, NULL), (999, 1, NULL, NULL),
            (5, 2, 0, NULL), (5, 3, 0, NULL), (5, 4, 0, NULL),
            (5, 5, 0, NULL), (5, 6, 0, NULL), (5, 7, 0, NULL)",
        );
        let (_, work) = compare_with_scan(&conn);
        assert_eq!(work.rows[5], 1);
        let rows = build_at(&conn, NOW).unwrap().0;
        let alpha = rows.iter().find(|row| row.slug == "alpha").unwrap();
        assert_eq!((alpha.unread, alpha.urgent, alpha.ack_overdue), (6, 3, 2));
        assert!(rows.iter().any(|row| row.slug == "[unknown-project-88]"));
        assert!(!rows.iter().any(|row| row.slug == "[unknown-project-999]"));
    }

    #[test]
    fn acknowledgement_message_pages_include_signed_extremes_and_exact_boundaries() {
        for size in [OVERVIEW_PAGE_ROWS, OVERVIEW_PAGE_ROWS * 2 + 1] {
            let (_dir, conn) = fixture();
            execute(&conn, "BEGIN");
            for ordinal in 0..size {
                let id = if ordinal == 0 {
                    i64::MIN
                } else if ordinal == size - 1 {
                    i64::MAX
                } else {
                    -i64::try_from(ordinal).unwrap()
                };
                execute(
                    &conn,
                    &format!("INSERT INTO messages VALUES ({id}, 1, 'normal', 1, 0)"),
                );
                execute(
                    &conn,
                    &format!(
                        "INSERT INTO message_recipients VALUES ({id}, 1, 0, NULL), ({id}, 2, 0, 0)"
                    ),
                );
            }
            execute(&conn, "COMMIT");
            let (_, new) = compare_with_scan(&conn);
            assert_eq!(new.rows[5], size);
            assert_eq!(new.ack_open_rows, size);
            assert_eq!(build_at(&conn, NOW).unwrap().0[0].ack_overdue, size);
        }
    }

    #[test]
    fn fully_settled_mail_reads_no_message() {
        let (_dir, conn) = fixture();
        seed_settled_ack_history(&conn, OVERVIEW_PAGE_ROWS * 3);
        let (_, new) = compare_with_scan(&conn);
        assert_eq!(new.rows, [0; 6]);
        assert_eq!(new.ack_open_rows, 0);
        assert!(
            build_at(&conn, NOW)
                .unwrap()
                .0
                .iter()
                .all(|row| row.ack_overdue == 0)
        );
    }

    #[test]
    fn all_unread_mail_is_counted_once_without_a_second_ack_message_walk() {
        let (_dir, conn) = fixture();
        let size = OVERVIEW_PAGE_ROWS * 2 + 3;
        seed_history(&conn, size);
        execute(&conn, "UPDATE messages SET ack_required = 1");
        execute(&conn, "UPDATE message_recipients SET read_ts = NULL");
        let (mut projects, mut work) = (HashMap::new(), ScanWork::default());
        assert!(!try_collect(&conn, NOW, &mut projects, &mut work).unwrap());
        assert!(projects.is_empty());
        let (rows, work) = build_at(&conn, NOW).unwrap();
        assert_eq!(work.rows[3], size);
        assert_eq!(work.rows[5], 0);
        assert_eq!(work.ack_open_rows, 0);
        assert_eq!((rows[0].unread, rows[0].ack_overdue), (size, size));
    }

    #[test]
    fn recipients_that_no_index_finds_by_message_keep_the_scan() {
        for ddl in [
            None,
            Some("CREATE INDEX unsuitable ON message_recipients(message_id) WHERE message_id > 0"),
            Some("CREATE INDEX unsuitable ON message_recipients(agent_id, message_id)"),
            Some("CREATE INDEX unsuitable ON message_recipients((message_id + 0))"),
        ] {
            let (_dir, conn) = fixture();
            execute(&conn, "DROP TABLE message_recipients");
            execute(
                &conn,
                "CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER)",
            );
            if let Some(ddl) = ddl {
                execute(&conn, ddl);
            }
            seed_history(&conn, 1);
            let (mut projects, mut work) = (HashMap::new(), ScanWork::default());
            assert!(!try_collect(&conn, NOW, &mut projects, &mut work).unwrap());
            assert!(projects.is_empty());
            assert_eq!(work, ScanWork::default());
            assert_eq!(build_at(&conn, NOW).unwrap().1.rows[3], 1);
        }
    }

    #[test]
    fn counts_work_inside_a_read_only_caller_transaction() {
        let (_dir, conn) = fixture();
        execute(&conn, "INSERT INTO messages VALUES (1, 1, 'urgent', 1, 0)");
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES (1, 1, 0, NULL)",
        );
        execute(&conn, "PRAGMA query_only = ON");
        execute(&conn, "BEGIN");
        let (rows, work) = build_at(&conn, NOW).expect("query-only overview");
        assert_eq!(rows[0].ack_overdue, 1);
        assert_eq!(work.ack_open_rows, 1);
        execute(&conn, "ROLLBACK");
    }

    #[test]
    fn counts_recompute_time_and_mutations_without_a_max_timestamp_shortcut() {
        let (_dir, conn) = fixture();
        let threshold = micros_ago(NOW, ACK_OVERDUE_THRESHOLD_US);
        execute(
            &conn,
            &format!(
                "INSERT INTO messages VALUES (1, 1, 'high', 1, {threshold}), (2, 1, 'normal', 0, 0)"
            ),
        );
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES (1, 1, NULL, NULL), (2, 1, 999, 999), (2, 2, 0, NULL)",
        );
        let before = build_at(&conn, NOW).unwrap().0;
        let overdue = build_at(&conn, NOW + 1).unwrap().0;
        assert_eq!((before[0].unread, before[0].ack_overdue), (1, 0));
        assert_eq!((overdue[0].unread, overdue[0].ack_overdue), (1, 1));
        execute(
            &conn,
            "UPDATE message_recipients SET read_ts = 1, ack_ts = 1 WHERE message_id = 1",
        );
        let after = build_at(&conn, NOW + 1).unwrap().0;
        assert_eq!(
            (after[0].unread, after[0].urgent, after[0].ack_overdue),
            (0, 0, 0)
        );
    }

    #[test]
    fn an_obligation_behind_a_long_settled_history_is_found() {
        for history in [OVERVIEW_PAGE_ROWS * 4 + 1, OVERVIEW_PAGE_ROWS * 16 + 1] {
            let (_dir, conn) = fixture();
            seed_settled_ack_history(&conn, history);
            execute(
                &conn,
                "INSERT INTO messages VALUES (0, 1, 'normal', 0, 0), (99999, 77, 'high', 1, 0)",
            );
            execute(
                &conn,
                "INSERT INTO message_recipients VALUES (0, 1, 0, NULL), \
                 (99999, 1, 0, NULL), (99999, 2, NULL, NULL)",
            );
            compare_with_scan(&conn);
            let (counts, work) = read_ack_counts(&conn);
            assert_eq!(counts, BTreeMap::from([(77, 1)]));
            let asking = history + 1;
            assert_eq!(work.rows[5], asking);
            assert_eq!(work.ack_open_rows, 1);
            assert_eq!(
                work.queries,
                asking / OVERVIEW_PAGE_ROWS + 1 + asking.div_ceil(RECIPIENT_LOOKUP_MESSAGES)
            );
            execute(
                &conn,
                "UPDATE messages SET ack_required = 0 WHERE id = 99999",
            );
            assert_eq!(read_ack_counts(&conn).0, BTreeMap::new());
        }
    }

    #[test]
    fn open_mail_on_every_page_is_counted_with_few_rows_at_a_time() {
        let (_dir, conn) = fixture();
        let size = OVERVIEW_PAGE_ROWS * 3 + 7;
        seed_history(&conn, size);
        execute(&conn, "UPDATE messages SET ack_required = 1");
        let (counts, work) = read_ack_counts(&conn);
        assert_eq!(counts, BTreeMap::from([(1, size)]));
        assert_eq!(work.ack_open_rows, size);
        assert_eq!(work.peak_recipient_rows, RECIPIENT_LOOKUP_MESSAGES);
    }

    #[test]
    fn read_mail_that_never_asked_owes_nothing() {
        let (_dir, conn) = fixture();
        let size = OVERVIEW_PAGE_ROWS * 8 + 2;
        seed_history(&conn, size);
        execute(&conn, "UPDATE messages SET ack_required = id % 2");
        execute(
            &conn,
            "UPDATE message_recipients SET ack_ts = CASE WHEN message_id % 2 = 1 THEN 0 ELSE NULL END",
        );
        let (counts, work) = read_ack_counts(&conn);
        assert_eq!(counts, BTreeMap::new());
        assert_eq!(work.rows[5], size / 2);
        assert_eq!(work.ack_open_rows, 0);
    }

    #[test]
    fn unread_settled_and_dangling_recipients_owe_nothing_here() {
        let (_dir, conn) = fixture();
        execute(
            &conn,
            &format!(
                "INSERT INTO messages VALUES ({}, 1, 'high', 1, 0), (5, 1, 'high', 1, 0), \
                 ({}, 77, 'normal', 1, 0)",
                i64::MIN,
                i64::MAX
            ),
        );
        execute(
            &conn,
            &format!(
                "INSERT INTO message_recipients VALUES ({}, 1, 0, NULL), \
                 (-1, 1, 0, NULL), (5, 1, 0, 0), (5, 2, NULL, NULL), ({}, 1, 0, NULL)",
                i64::MIN,
                i64::MAX
            ),
        );
        assert_eq!(read_ack_counts(&conn).0, BTreeMap::from([(1, 1), (77, 1)]));
        compare_with_scan(&conn);
    }

    /// The tables and indexes that a statement reads from their first entry.
    fn walks(conn: &DbConn, sql: &str, params: &[Value]) -> Vec<String> {
        let program = conn
            .query_sync(&format!("EXPLAIN {sql}"), params)
            .expect("program of the statement");
        let mut stored = HashMap::new();
        let mut walked = Vec::new();
        for row in &program {
            let cursor = row.get_as::<i64>(2).expect("cursor");
            match row.get_as::<String>(1).expect("opcode").as_str() {
                "OpenRead" => {
                    stored.insert(cursor, row.get_as::<String>(5).expect("name"));
                }
                // The list of keys is a table of its own. Only stored ones count.
                "Rewind" | "Last" => walked.extend(stored.get(&cursor).cloned()),
                _ => {}
            }
        }
        assert!(!stored.is_empty(), "{sql}: {program:?}");
        walked
    }

    #[test]
    fn later_pages_and_lookups_never_read_from_the_first_row() {
        let (_dir, conn) = fixture();
        seed_history(&conn, OVERVIEW_PAGE_ROWS * 2);
        execute(&conn, "UPDATE messages SET ack_required = 1");
        let threshold = [Value::BigInt(1)];
        let (page, params) = Scan {
            select: ACK_MESSAGES_SQL,
            predicate: ACK_MESSAGES_FILTER,
            key: "id",
            params: &threshold,
            slot: 5,
        }
        .page(Some(256));
        assert_eq!(walks(&conn, &page, &params), Vec::<String>::new());
        let ids = [Value::BigInt(3), Value::BigInt(300)];
        let lookup = rows_of_messages_sql(ACK_OPEN_SQL, ACK_OPEN_FILTER, ids.len());
        assert_eq!(walks(&conn, &lookup, &ids), Vec::<String>::new());
        // Without this the two checks above could pass for any statement. When
        // the engine seeks here too, counting in the statement is the better way.
        let grouped = format!("{lookup} GROUP BY message_id");
        assert_ne!(walks(&conn, &grouped, &ids), Vec::<String>::new());
    }

    #[test]
    fn earlier_reopened_obligation_is_visible_on_the_next_overview() {
        let (_dir, conn) = fixture();
        seed_settled_ack_history(&conn, OVERVIEW_PAGE_ROWS * 4);
        execute(
            &conn,
            "INSERT INTO messages VALUES (99999, 77, 'normal', 0, 0)",
        );
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES (99999, 1, 0, NULL)",
        );
        assert!(
            build_at(&conn, NOW)
                .unwrap()
                .0
                .iter()
                .all(|row| row.ack_overdue == 0)
        );
        execute(
            &conn,
            "UPDATE message_recipients SET ack_ts = NULL WHERE message_id = 1",
        );
        assert_eq!(
            build_at(&conn, NOW)
                .unwrap()
                .0
                .iter()
                .find(|row| row.slug == "alpha")
                .unwrap()
                .ack_overdue,
            1
        );
        execute(
            &conn,
            "UPDATE message_recipients SET ack_ts = 0 WHERE message_id = 1",
        );
        assert!(
            build_at(&conn, NOW)
                .unwrap()
                .0
                .iter()
                .all(|row| row.ack_overdue == 0)
        );
    }

    #[test]
    fn pages_and_lookups_share_the_native_wal_read_snapshot() {
        let (dir, conn) = fixture();
        execute(&conn, "PRAGMA journal_mode = WAL");
        execute(
            &conn,
            "INSERT INTO messages VALUES (1, 1, 'high', 1, 0), (2, 77, 'high', 1, 0)",
        );
        execute(
            &conn,
            "INSERT INTO message_recipients VALUES (1, 1, 0, NULL), (2, 1, 0, 0)",
        );
        let writer =
            DbConn::open_file(dir.path().join("recipients.sqlite3").to_str().unwrap()).unwrap();
        execute(&conn, "SAVEPOINT held_overview");
        assert_eq!(read_ack_counts(&conn).0, BTreeMap::from([(1, 1)]));
        execute(&writer, "BEGIN IMMEDIATE");
        execute(
            &writer,
            "UPDATE message_recipients SET ack_ts = 1 WHERE message_id = 1",
        );
        execute(
            &writer,
            "UPDATE message_recipients SET ack_ts = NULL WHERE message_id = 2",
        );
        execute(&writer, "COMMIT");
        assert_eq!(read_ack_counts(&conn).0, BTreeMap::from([(1, 1)]));
        execute(&conn, "RELEASE held_overview");
        assert_eq!(read_ack_counts(&conn).0, BTreeMap::from([(77, 1)]));
    }

    #[test]
    #[ignore = "native DbConn recipient-phase benchmark; not end-to-end CLI latency"]
    fn benchmark_sparse_recipient_counts_against_pending_row_scan() {
        let (_dir, conn) = fixture();
        let history = std::env::var("AM_OVERVIEW_RECIPIENT_HISTORY").map_or(24_000, |value| {
            value.parse().expect("positive history size")
        });
        assert!(history > 0);
        seed_history(&conn, history);
        let active = history + 1;
        execute(
            &conn,
            &format!("INSERT INTO messages VALUES ({active}, 1, 'high', 1, 0)"),
        );
        execute(
            &conn,
            &format!(
                "INSERT INTO message_recipients VALUES ({active}, 1, NULL, NULL), ({active}, 2, 0, NULL)"
            ),
        );
        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        for iteration in 0..6 {
            for sparse in [iteration % 2 == 0, iteration % 2 != 0] {
                let mut projects = HashMap::new();
                let mut work = ScanWork::default();
                let start = Instant::now();
                if sparse {
                    assert!(try_collect(&conn, NOW, &mut projects, &mut work).unwrap());
                } else {
                    collect_recipients_scan(&conn, NOW, &mut projects, &mut work).unwrap();
                }
                let elapsed = start.elapsed();
                assert_eq!(open_mail(&projects), BTreeMap::from([(1, (1, 1, 2))]));
                eprintln!("sparse={sparse} elapsed={elapsed:?} work={work:?}");
                if sparse {
                    new_times.push(elapsed);
                } else {
                    old_times.push(elapsed);
                }
            }
        }
        old_times.sort_unstable();
        new_times.sort_unstable();
        eprintln!(
            "native recipient phase only; read_non_ack_history={history}; old_median={:?}; new_median={:?}",
            old_times[3], new_times[3]
        );
    }
}
