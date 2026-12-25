use super::*;
use std::time::Instant;

fn execute(conn: &DbConn, sql: &str) {
    conn.execute_sync(sql, &[]).expect(sql);
}

fn fixture(legacy: bool, ledger: bool) -> (tempfile::TempDir, DbConn) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("overview.sqlite3");
    let conn = DbConn::open_file(path.to_str().expect("UTF-8 path")).expect("open database");
    execute(
        &conn,
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL)",
    );
    execute(
        &conn,
        "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL)",
    );
    execute(
        &conn,
        "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL,
        importance TEXT, ack_required INTEGER, created_ts INTEGER)",
    );
    execute(
        &conn,
        "CREATE TABLE message_recipients (message_id INTEGER NOT NULL,
        agent_id INTEGER NOT NULL, read_ts INTEGER, ack_ts INTEGER,
        PRIMARY KEY (message_id, agent_id))",
    );
    let released_column = if legacy { ", released_ts INTEGER" } else { "" };
    execute(
        &conn,
        &format!(
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY,
        project_id INTEGER NOT NULL, created_ts INTEGER NOT NULL, expires_ts INTEGER NOT NULL
        {released_column})"
        ),
    );
    if ledger {
        execute(
            &conn,
            "CREATE TABLE file_reservation_releases (
            reservation_id INTEGER PRIMARY KEY, released_ts INTEGER)",
        );
    }
    (dir, conn)
}

fn json(projects: &[OverviewProject]) -> serde_json::Value {
    serde_json::to_value(projects).expect("serialize overview")
}

struct SlugReads<'a> {
    conn: &'a DbConn,
    fetched: std::cell::Cell<usize>,
}

impl SyncQuery for SlugReads<'_> {
    fn query_sync(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>, sqlmodel_core::Error> {
        if sql.starts_with(PROJECTS_SQL) {
            self.fetched.set(self.fetched.get() + 1);
        }
        self.conn.query_sync(sql, params)
    }

    fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
        self.conn.execute_raw(sql)
    }
}

#[test]
fn full_snapshot_preserves_duplicate_labels_and_explicit_orphan_identities() {
    let (_dir, conn) = fixture(false, false);
    execute(
        &conn,
        "INSERT INTO projects VALUES (1,'[unknown-project-9]'),(2,'same'),(3,'same')",
    );
    execute(&conn, "INSERT INTO agents VALUES (1,9)");
    execute(
        &conn,
        "INSERT INTO file_reservations VALUES (1,10,0,9223372036854775807)",
    );
    execute(&conn, "PRAGMA query_only = ON");
    let snapshot = full_snapshot_from_conn(&conn).unwrap();
    snapshot.validate().unwrap();
    assert_eq!(snapshot.project_count, 5);
    for (label, expected) in [("[unknown-project-9]", vec![1, 9]), ("same", vec![2, 3])] {
        let ids: Vec<_> = snapshot
            .projects
            .iter()
            .filter(|row| row.summary.slug == label)
            .map(|row| row.project_id)
            .collect();
        assert_eq!(ids, expected);
    }
    assert_eq!(
        snapshot
            .projects
            .iter()
            .find(|row| row.project_id == 10)
            .unwrap()
            .summary
            .reservations,
        1
    );
    let summaries: Vec<_> = snapshot
        .projects
        .iter()
        .map(|row| row.summary.clone())
        .collect();
    assert_eq!(summaries, build(&conn).unwrap());

    let mut duplicate = snapshot.clone();
    let first_id = duplicate.projects[0].project_id;
    duplicate.projects.last_mut().unwrap().project_id = first_id;
    assert!(
        duplicate.validate().is_err(),
        "display-label ordering cannot prove ID uniqueness"
    );
    let mut reordered = snapshot;
    reordered.projects.swap(0, 1);
    assert!(reordered.validate().is_err());
}

#[test]
fn full_snapshot_project_limit_covers_registered_and_every_orphan_inventory() {
    for lane in ["registered", "agent", "message", "reservation"] {
        let (_dir, conn) = fixture(false, false);
        execute(&conn, "INSERT INTO projects VALUES (1,'registered')");
        let insert = |id| match lane {
            "registered" => format!("INSERT INTO projects VALUES ({id},'project-{id}')"),
            "agent" => format!("INSERT INTO agents VALUES ({id},{id})"),
            "message" => format!("INSERT INTO messages VALUES ({id},{id},'normal',0,1)"),
            "reservation" => {
                format!("INSERT INTO file_reservations VALUES ({id},{id},0,9223372036854775807)")
            }
            _ => unreachable!(),
        };
        execute(&conn, &insert(2));
        let reads = SlugReads {
            conn: &conn,
            fetched: std::cell::Cell::new(0),
        };
        let bounds = OverviewBounds {
            projects: 2,
            bytes: 4096,
        };
        assert_eq!(
            full_snapshot_with_bounds(&reads, 1, bounds)
                .unwrap()
                .project_count,
            2
        );
        execute(&conn, &insert(3));
        execute(&conn, "PRAGMA query_only = ON");
        reads.fetched.set(0);
        let error = full_snapshot_with_bounds(&reads, 1, bounds)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds 2 projects"), "{lane}: {error}");
        if lane == "registered" {
            assert_eq!(
                reads.fetched.get(),
                0,
                "refuse before fetching overflowing registered slugs"
            );
        }
        assert!(conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err());
        assert_eq!(
            build(&conn).unwrap().len(),
            3,
            "cold overview retains its complete fallback"
        );
    }
}

#[test]
fn full_snapshot_checks_raw_bytes_before_fetch_and_escaped_bytes_before_returning() {
    for slug in ["x".repeat(257), "\0".repeat(257), "é".repeat(129)] {
        let (_dir, conn) = fixture(false, false);
        conn.execute_sync("INSERT INTO projects VALUES (1,?)", &[Value::Text(slug)])
            .unwrap();
        let reads = SlugReads {
            conn: &conn,
            fetched: std::cell::Cell::new(0),
        };
        let error = full_snapshot_with_bounds(
            &reads,
            1,
            OverviewBounds {
                projects: 2,
                bytes: 256,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("slug bytes"), "{error}");
        assert_eq!(
            reads.fetched.get(),
            0,
            "SQL byte preflight must precede string allocation"
        );
        assert!(conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err());
    }
    let (_dir, conn) = fixture(false, false);
    conn.execute_sync(
        "INSERT INTO projects VALUES (1,?)",
        &[Value::Text("\0".repeat(64))],
    )
    .unwrap();
    let reads = SlugReads {
        conn: &conn,
        fetched: std::cell::Cell::new(0),
    };
    let error = full_snapshot_with_bounds(
        &reads,
        1,
        OverviewBounds {
            projects: 2,
            bytes: 256,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("JSON bytes"), "{error}");
    assert_eq!(
        reads.fetched.get(),
        1,
        "raw bytes fit, escaped response does not"
    );

    let complete = full_snapshot_with_bounds(
        &conn,
        1,
        OverviewBounds {
            projects: 2,
            bytes: 4096,
        },
    )
    .unwrap();
    let exact = serde_json::to_vec(&complete).unwrap().len();
    assert!(
        full_snapshot_with_bounds(
            &conn,
            1,
            OverviewBounds {
                projects: 2,
                bytes: exact
            }
        )
        .is_ok()
    );
    assert!(
        full_snapshot_with_bounds(
            &conn,
            1,
            OverviewBounds {
                projects: 2,
                bytes: exact - 1
            }
        )
        .is_err()
    );
}

#[test]
fn full_snapshot_slug_preflight_and_fetch_share_one_wal_snapshot() {
    struct MutatingRead<'a> {
        reader: &'a DbConn,
        writer: &'a DbConn,
        mutated: std::cell::Cell<bool>,
    }
    impl SyncQuery for MutatingRead<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            let rows = self.reader.query_sync(sql, params)?;
            if sql.starts_with(PROJECT_SIZES_SQL) && !self.mutated.replace(true) {
                self.writer.execute_sync(
                    "UPDATE projects SET slug=?",
                    &[Value::Text("x".repeat(1025))],
                )?;
            }
            Ok(rows)
        }
        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.reader.execute_raw(sql)
        }
    }
    let (dir, reader) = fixture(false, false);
    execute(&reader, "PRAGMA journal_mode=WAL");
    execute(&reader, "INSERT INTO projects VALUES (1,'before')");
    let writer = DbConn::open_file(dir.path().join("overview.sqlite3").to_str().unwrap()).unwrap();
    execute(&writer, "PRAGMA busy_timeout=1000");
    let read = MutatingRead {
        reader: &reader,
        writer: &writer,
        mutated: std::cell::Cell::new(false),
    };
    let bounds = OverviewBounds {
        projects: 2,
        bytes: 512,
    };
    let snapshot = full_snapshot_with_bounds(&read, 1, bounds).unwrap();
    assert!(read.mutated.get());
    assert_eq!(snapshot.projects[0].summary.slug, "before");
    let error = full_snapshot_with_bounds(&reader, 1, bounds)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("slug bytes"),
        "next read observes the oversized replacement: {error}"
    );
    assert!(
        reader
            .execute_raw("RELEASE SAVEPOINT am_inbox_read")
            .is_err()
    );
}

fn shared_mailbox_fixture() -> (tempfile::TempDir, DbConn) {
    let (dir, conn) = fixture(false, false);
    for sql in [
        "ALTER TABLE agents ADD COLUMN inception_ts INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE agents ADD COLUMN retired_at INTEGER",
        "ALTER TABLE agents ADD COLUMN contact_policy TEXT",
        "CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER NOT NULL)",
        "ALTER TABLE messages ADD COLUMN sender_id INTEGER NOT NULL DEFAULT 1",
        "CREATE TABLE project_mailbox_deliveries (
            message_id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL)",
        "CREATE TABLE project_mailbox_receipts (
            message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL,
            read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY (message_id, agent_id))",
    ] {
        execute(&conn, sql);
    }
    (dir, conn)
}

#[test]
fn shared_mailbox_overview_counts_visible_agent_obligations_without_writes() {
    let (_dir, conn) = shared_mailbox_fixture();
    let now = 10 * ACK_OVERDUE_THRESHOLD_US;
    let threshold = now - ACK_OVERDUE_THRESHOLD_US;
    let old = threshold - 1;
    execute(
        &conn,
        "INSERT INTO projects VALUES (1, 'alpha'), (2, 'beta'), (3, 'empty')",
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO agents (id, project_id, inception_ts, retired_at, contact_policy) VALUES
             (1, 1, 0, NULL, 'auto'), (2, 1, 0, NULL, 'auto'),
             (3, 1, 0, NULL, 'auto'), (4, 1, {now}, NULL, 'auto'),
             (5, 1, 0, 1, 'auto'), (6, 1, 0, NULL, 'BLOCK_ALL'),
             (7, 2, 0, NULL, 'auto'), (8, 2, 0, NULL, 'auto'),
             (9, 1, {old}, NULL, NULL)"
        ),
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO messages (id, project_id, importance, ack_required, created_ts, sender_id)
             VALUES (1, 1, 'urgent', 1, {old}, 1), (2, 1, 'high', 1, {threshold}, 1),
                    (3, 1, 'normal', 1, {old}, 1), (4, 2, 'high', 0, {old}, 7)"
        ),
    );
    execute(
        &conn,
        "INSERT INTO project_mailbox_deliveries VALUES (1, 1), (2, 1), (3, 1), (4, 2)",
    );
    // Agent 3 has a direct delivery of message 1. Its direct obligation wins
    // over its shared-mailbox receipt, even when that receipt says settled.
    execute(
        &conn,
        "INSERT INTO message_recipients VALUES (1, 3, NULL, NULL)",
    );
    execute(
        &conn,
        "INSERT INTO project_mailbox_receipts VALUES
         (1, 2, 0, NULL), (1, 3, 0, 0), (3, 2, 0, 0), (3, 3, 0, NULL), (3, 9, NULL, 0)",
    );
    execute(&conn, "PRAGMA query_only = ON");
    let (full, _) = build_at(&conn, now).expect("read-only overview with shared mail");
    let (counts, _) = build_at_mode(&conn, now, true).expect("read-only counts with shared mail");
    let snapshot = full_snapshot_with_bounds(&conn, now, OverviewBounds::SNAPSHOT)
        .expect("complete bounded shared-mailbox overview");
    assert_eq!(
        snapshot
            .projects
            .into_iter()
            .map(|row| row.summary)
            .collect::<Vec<_>>(),
        full
    );
    assert_eq!(json(&full), json(&counts));
    assert_eq!(
        json(&full),
        serde_json::json!([
            {"slug": "alpha", "unread": 6, "urgent": 5, "ack_overdue": 4, "reservations": 0},
            {"slug": "beta", "unread": 1, "urgent": 1, "ack_overdue": 0, "reservations": 0},
            {"slug": "empty", "unread": 0, "urgent": 0, "ack_overdue": 0, "reservations": 0}
        ])
    );
    let output =
        serde_json::to_value(OverviewCounts::from(counts.as_slice())).expect("counts JSON");
    assert_eq!(output["unread"], 7);
    assert_eq!(output["urgent"], 6);
    assert_eq!(output["ack_overdue"], 4);
    assert_eq!(
        integer(
            &conn
                .query_sync("SELECT COUNT(*) AS n FROM project_mailbox_receipts", &[])
                .expect("read receipts")[0],
            "n"
        )
        .expect("receipt count"),
        5,
        "overview must not materialize per-agent receipts"
    );
}

#[test]
fn shared_mailbox_overview_pages_past_settled_and_invisible_deliveries() {
    let (_dir, conn) = shared_mailbox_fixture();
    let now = 10 * ACK_OVERDUE_THRESHOLD_US;
    let old = now - ACK_OVERDUE_THRESHOLD_US - 1;
    execute(&conn, "INSERT INTO projects VALUES (1, 'alpha')");
    execute(
        &conn,
        "INSERT INTO agents (id, project_id) VALUES (1, 1), (2, 1)",
    );
    execute(&conn, "BEGIN");
    for id in 1..=2 * OVERVIEW_PAGE_ROWS {
        execute(
            &conn,
            &format!(
                "INSERT INTO messages (id, project_id, importance, ack_required, created_ts)
                 VALUES ({id}, 1, 'urgent', 1, {old})"
            ),
        );
        execute(
            &conn,
            &format!("INSERT INTO project_mailbox_deliveries VALUES ({id}, 1)"),
        );
        if id <= OVERVIEW_PAGE_ROWS {
            execute(
                &conn,
                &format!("INSERT INTO project_mailbox_receipts VALUES ({id}, 2, 0, 0)"),
            );
        } else {
            // A delivery with mismatched project authority is invisible to
            // every viewer, and cannot terminate pagination either.
            execute(
                &conn,
                &format!(
                    "UPDATE project_mailbox_deliveries SET project_id = 2 WHERE message_id = {id}"
                ),
            );
        }
    }
    execute(
        &conn,
        &format!(
            "INSERT INTO messages (id, project_id, importance, ack_required, created_ts)
             VALUES ({}, 1, 'urgent', 1, {old})",
            i64::MAX
        ),
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO project_mailbox_deliveries VALUES ({}, 1)",
            i64::MAX
        ),
    );
    execute(&conn, "COMMIT");
    let (rows, work) = build_at(&conn, now).expect("paged shared mailbox overview");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].unread, rows[0].urgent, rows[0].ack_overdue),
        (1, 1, 1)
    );
    assert_eq!(
        work.project_mailbox_message_rows,
        2 * OVERVIEW_PAGE_ROWS + 1
    );
    assert!(work.peak_query_rows <= OVERVIEW_PAGE_ROWS);
}

#[test]
fn shared_mailbox_overview_refuses_a_broken_receipt_schema() {
    let (_dir, conn) = fixture(false, false);
    execute(
        &conn,
        "CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY, project_id INTEGER)",
    );
    execute(
        &conn,
        "INSERT INTO project_mailbox_deliveries VALUES (1, 1)",
    );
    assert!(
        build(&conn).is_err(),
        "broken shared mail must not report zero unread"
    );
    assert!(
        counts_snapshot_from_conn(&conn).is_err(),
        "counts must report the same schema failure"
    );
}

#[test]
fn linear_overview_matches_current_main_across_release_schemas() {
    for legacy in [false, true] {
        for ledger in [false, true] {
            let (_dir, conn) = fixture(legacy, ledger);
            let now = crate::now_micros();
            let old = now - ACK_OVERDUE_THRESHOLD_US - 60_000_000;
            let future = now + 86_400_000_000;
            execute(
                &conn,
                "INSERT INTO projects VALUES (1, 'alpha'), (2, 'empty')",
            );
            execute(&conn, "INSERT INTO agents VALUES (1, 77), (2, 77), (3, 1)");
            execute(
                &conn,
                &format!(
                    "INSERT INTO messages VALUES
                (1, 1, 'urgent', 1, {old}), (2, 1, 'high', 0, {old}),
                (3, 1, 'normal', 1, {old}), (4, 88, 'urgent', 1, {old}),
                (5, 99, 'normal', 0, {old}), (6, 1, 'URGENT', 0, {old})"
                ),
            );
            execute(
                &conn,
                "INSERT INTO message_recipients VALUES
                (1, 1, NULL, NULL), (1, 2, 0, NULL), (1, 3, NULL, 0),
                (2, 1, NULL, NULL), (3, 1, 0, NULL), (4, 1, NULL, NULL),
                (6, 1, NULL, NULL), (999, 1, NULL, NULL)",
            );
            execute(
                &conn,
                &format!(
                    "INSERT INTO file_reservations
                (id, project_id, created_ts, expires_ts) VALUES
                (1, 1, {old}, {future}), (2, 66, {old}, {future}),
                (3, 55, {old}, {old}), (4, 44, {old}, {future}),
                (5, 33, {old}, {future})"
                ),
            );
            if ledger {
                execute(
                    &conn,
                    "INSERT INTO file_reservation_releases VALUES (4, NULL)",
                );
            }
            if legacy {
                execute(
                    &conn,
                    &format!("UPDATE file_reservations SET released_ts = {now} WHERE id = 5"),
                );
            }
            let actual = build(&conn).expect("linear overview");
            let reference = reference(&conn).expect("reference overview");
            assert_eq!(
                json(&actual),
                json(&reference),
                "legacy={legacy} ledger={ledger}"
            );
            let alpha = actual
                .iter()
                .find(|row| row.slug == "alpha")
                .expect("alpha");
            assert_eq!((alpha.unread, alpha.urgent, alpha.ack_overdue), (4, 3, 3));
            assert!(actual.iter().any(|row| row.slug == "[unknown-project-99]"));
            assert!(!actual.iter().any(|row| row.slug == "[unknown-project-55]"));
            assert_eq!(
                actual.iter().any(|row| row.slug == "[unknown-project-44]"),
                !ledger
            );
            assert_eq!(
                actual.iter().any(|row| row.slug == "[unknown-project-33]"),
                !legacy
            );
        }
    }
}

#[test]
fn linear_overview_preserves_strict_time_boundaries_and_null_semantics() {
    let (_dir, conn) = fixture(false, true);
    let now = 10 * ACK_OVERDUE_THRESHOLD_US;
    let threshold = micros_ago(now, ACK_OVERDUE_THRESHOLD_US);
    execute(&conn, "INSERT INTO projects VALUES (1, 'alpha')");
    execute(
        &conn,
        &format!(
            "INSERT INTO messages VALUES
        (1, 1, 'high', 1, {}), (2, 1, 'urgent', 1, {threshold}),
        (3, 1, 'normal', 1, {}), (4, 1, NULL, NULL, NULL)",
            threshold - 1,
            threshold + 1
        ),
    );
    execute(
        &conn,
        "INSERT INTO message_recipients VALUES
        (1, 1, NULL, NULL), (1, 2, 0, NULL), (1, 3, NULL, 0),
        (1, 4, 0, 0), (2, 1, NULL, NULL), (3, 1, NULL, NULL), (4, 1, NULL, NULL)",
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO file_reservations VALUES
        (1, 1, 0, {now}), (2, 1, 0, {}), (3, 1, 0, {})",
            now + 1,
            now - 1
        ),
    );
    let (rows, work) = build_at(&conn, now).expect("overview at boundary");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].unread,
            rows[0].urgent,
            rows[0].ack_overdue,
            rows[0].reservations
        ),
        (5, 3, 2, 1)
    );
    assert_eq!(work.queries, 8);
    assert_eq!(work.rows, [1, 0, 1, 6, 1, 0]);
}

// Frozen live-build query shape from f8ca6f74 (before the linear collector).
// No cache and no timing assumptions: the benchmark compares the collectors.
fn reference(conn: &DbConn) -> Result<Vec<OverviewProject>, DbError> {
    let now = crate::now_micros();
    let mut projects = HashMap::new();
    let sql = "WITH live_projects AS (
         SELECT p.id AS project_id, p.slug FROM projects p
     ), orphan_project_ids AS (
         SELECT DISTINCT m.project_id AS raw_project_id FROM messages m
         LEFT JOIN projects p ON p.id = m.project_id WHERE p.id IS NULL
         UNION
         SELECT DISTINCT a.project_id AS raw_project_id FROM agents a
         LEFT JOIN projects p ON p.id = a.project_id WHERE p.id IS NULL
     )
     SELECT project_id AS id, slug FROM live_projects
     UNION ALL SELECT raw_project_id AS id,
         '[unknown-project-' || raw_project_id || ']' AS slug
     FROM orphan_project_ids";
    for row in conn.query_sync(sql, &[]).expect("reference inventory") {
        let id = integer(&row, "id")?;
        project(&mut projects, id, None)?.slug = row.get_named("slug").expect("reference slug");
    }
    let ledger = release_ledger_index(conn, has_file_reservation_release_ledger(conn)?)?;
    let predicate =
        active_reservation_candidate_sql(has_file_reservations_released_ts_column(conn)?, "fr");
    for row in conn
        .query_sync(
            &format!(
                "SELECT fr.id, fr.project_id FROM file_reservations fr
         WHERE ({predicate}) AND fr.expires_ts > ?"
            ),
            &[Value::BigInt(now)],
        )
        .expect("reference reservations")
    {
        if !ledger.contains(&integer(&row, "id")?) {
            project(&mut projects, integer(&row, "project_id")?, None)?.reservations += 1;
        }
    }
    let sql = "SELECT m.project_id AS project_id,
        SUM(CASE WHEN mr.read_ts IS NULL THEN 1 ELSE 0 END) AS unread,
        SUM(CASE WHEN mr.read_ts IS NULL AND m.importance IN ('urgent', 'high')
                 THEN 1 ELSE 0 END) AS urgent,
        SUM(CASE WHEN m.ack_required = 1 AND mr.ack_ts IS NULL AND m.created_ts < ?
                 THEN 1 ELSE 0 END) AS ack_overdue
        FROM message_recipients mr JOIN messages m ON m.id = mr.message_id
        GROUP BY m.project_id";
    for row in conn
        .query_sync(
            sql,
            &[Value::BigInt(micros_ago(now, ACK_OVERDUE_THRESHOLD_US))],
        )
        .expect("reference recipient aggregate")
    {
        let counts = project(&mut projects, integer(&row, "project_id")?, None)?;
        counts.unread = usize::try_from(integer(&row, "unread")?).expect("nonnegative unread");
        counts.urgent = usize::try_from(integer(&row, "urgent")?).expect("nonnegative urgent");
        counts.ack_overdue =
            usize::try_from(integer(&row, "ack_overdue")?).expect("nonnegative overdue");
    }
    let mut rows: Vec<_> = projects.into_values().collect();
    rows.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(rows)
}

#[test]
fn cold_overview_recomputes_time_boundaries_without_a_write() {
    let (_dir, conn) = fixture(false, true);
    let now = ACK_OVERDUE_THRESHOLD_US * 10;
    let threshold = micros_ago(now, ACK_OVERDUE_THRESHOLD_US);
    execute(&conn, "INSERT INTO projects VALUES (1, 'alpha')");
    execute(
        &conn,
        &format!("INSERT INTO messages VALUES (1, 1, 'high', 1, {threshold})"),
    );
    execute(
        &conn,
        "INSERT INTO message_recipients VALUES (1, 1, NULL, NULL)",
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO file_reservations VALUES (1, 1, 0, {})",
            now + 1
        ),
    );
    let (before, _) = build_at(&conn, now).expect("before deadline");
    let (after, _) = build_at(&conn, now + 1).expect("after deadline");
    assert_eq!((before[0].ack_overdue, before[0].reservations), (0, 1));
    assert_eq!((after[0].ack_overdue, after[0].reservations), (1, 0));
}

#[test]
fn cold_overview_works_read_only_and_preserves_the_callers_transaction() {
    let (_dir, conn) = fixture(false, false);
    execute(&conn, "BEGIN");
    execute(&conn, "INSERT INTO projects VALUES (1, 'not-committed')");
    assert_eq!(build(&conn).expect("nested read").len(), 1);
    execute(&conn, "ROLLBACK");
    execute(&conn, "PRAGMA query_only = ON");
    assert_eq!(
        build(&conn).expect("query-only read"),
        Vec::<OverviewProject>::new()
    );
}

#[test]
fn cold_overview_releases_its_savepoint_after_a_query_failure() {
    let (_dir, conn) = fixture(false, false);
    execute(&conn, "DROP TABLE message_recipients");
    assert!(build(&conn).is_err());
    assert!(
        conn.execute_sync("RELEASE SAVEPOINT am_inbox_read", &[])
            .is_err()
    );
    execute(
        &conn,
        "CREATE TABLE message_recipients (message_id INTEGER, read_ts INTEGER, ack_ts INTEGER)",
    );
    assert_eq!(
        build(&conn).expect("read after failed collection"),
        Vec::<OverviewProject>::new()
    );
}

#[test]
fn daemon_overview_reads_cancel_between_queries_without_committing_the_caller() {
    use std::cell::Cell;

    struct Interrupt<'a> {
        conn: &'a DbConn,
        cx: &'a asupersync::Cx,
        target: &'a str,
        queries_after_cancel: Cell<usize>,
        releases_after_cancel: Cell<usize>,
    }
    impl SyncQuery for Interrupt<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            if self.cx.is_cancel_requested() {
                self.queries_after_cancel
                    .set(self.queries_after_cancel.get() + 1);
            }
            let rows = self.conn.query_sync(sql, params)?;
            if sql.starts_with(self.target) {
                self.cx.set_cancel_requested(true);
            }
            Ok(rows)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            if self.cx.is_cancel_requested() && sql == "RELEASE SAVEPOINT am_inbox_read" {
                self.releases_after_cancel
                    .set(self.releases_after_cancel.get() + 1);
            }
            self.conn.execute_raw(sql)
        }
    }

    let (_dir, conn) = fixture(false, false);
    execute(&conn, "BEGIN");
    execute(&conn, "INSERT INTO projects VALUES (1, 'caller-pending')");
    for (full, target) in [
        (false, PROJECTS_SQL),
        (false, RECIPIENTS_SQL),
        (false, RESERVATIONS_SQL),
        (true, PROJECT_SIZES_SQL),
        (true, PROJECTS_SQL),
        (true, RECIPIENTS_SQL),
        (true, RESERVATIONS_SQL),
    ] {
        let cx = asupersync::Cx::for_testing();
        let interrupt = Interrupt {
            conn: &conn,
            cx: &cx,
            target,
            queries_after_cancel: Cell::new(0),
            releases_after_cancel: Cell::new(0),
        };
        let cancelled = if full {
            matches!(
                full_snapshot(&cx, &interrupt),
                asupersync::Outcome::Cancelled(_)
            )
        } else {
            matches!(
                counts_snapshot(&cx, &interrupt),
                asupersync::Outcome::Cancelled(_)
            )
        };
        assert!(cancelled, "full={full}: {target}");
        assert_eq!(interrupt.queries_after_cancel.get(), 0, "{target}");
        assert_eq!(interrupt.releases_after_cancel.get(), 1, "{target}");
        assert!(conn.execute_raw("RELEASE SAVEPOINT am_inbox_read").is_err());
        let snapshot = counts_snapshot_from_conn(&conn).expect("connection remains usable");
        assert_eq!(snapshot.counts.project_count, 1);
    }
    execute(&conn, "ROLLBACK");
    execute(&conn, "PRAGMA query_only = ON");
    assert_eq!(
        counts_snapshot_from_conn(&conn)
            .unwrap()
            .counts
            .project_count,
        0
    );
}

#[test]
fn cold_overview_does_not_hide_mutations_below_a_max_timestamp() {
    let (_dir, conn) = fixture(false, true);
    let now = ACK_OVERDUE_THRESHOLD_US * 10;
    execute(&conn, "INSERT INTO projects VALUES (1, 'alpha')");
    execute(
        &conn,
        "INSERT INTO messages VALUES (1, 1, 'high', 1, 0), (2, 1, 'normal', 0, 0)",
    );
    execute(
        &conn,
        "INSERT INTO message_recipients VALUES (1, 1, NULL, NULL), (2, 1, 999, 999)",
    );
    let (before, _) = build_at(&conn, now).expect("before read");
    execute(
        &conn,
        "UPDATE message_recipients SET read_ts = 1, ack_ts = 1 WHERE message_id = 1",
    );
    let (after, _) = build_at(&conn, now).expect("after read below existing max");
    assert_eq!(
        (before[0].unread, before[0].urgent, before[0].ack_overdue),
        (1, 1, 1)
    );
    assert_eq!(
        (after[0].unread, after[0].urgent, after[0].ack_overdue),
        (0, 0, 0)
    );
    execute(
        &conn,
        &format!(
            "INSERT INTO file_reservations VALUES (1, 1, 0, {})",
            now + 1
        ),
    );
    assert_eq!(build_at(&conn, now).expect("grant").0[0].reservations, 1);
    execute(
        &conn,
        "INSERT INTO file_reservation_releases VALUES (1, NULL)",
    );
    assert_eq!(build_at(&conn, now).expect("release").0[0].reservations, 0);
}

#[test]
fn shared_overview_totals_preserve_counts_and_empty_mailboxes() {
    let rows = vec![
        OverviewProject {
            slug: "alpha".into(),
            unread: 3,
            urgent: 2,
            ack_overdue: 1,
            reservations: 4,
        },
        OverviewProject {
            slug: "empty".into(),
            unread: 0,
            urgent: 0,
            ack_overdue: 0,
            reservations: 0,
        },
    ];
    let counts = serde_json::to_value(OverviewCounts::from(rows.as_slice())).expect("counts JSON");
    assert_eq!(counts["project_count"], 2);
    assert_eq!(counts["unread"], 3);
    assert_eq!(counts["urgent"], 2);
    assert_eq!(counts["ack_overdue"], 1);
    assert!(counts.get("projects").is_none());
    assert!(counts.get("reservations").is_none());
    let empty = serde_json::to_value(OverviewCounts::from([].as_slice())).expect("empty JSON");
    assert_eq!(empty["project_count"], 0);
    assert_eq!(empty["unread"], 0);
    assert_eq!(empty["urgent"], 0);
    assert_eq!(empty["ack_overdue"], 0);
}

fn seed_scale(conn: &DbConn, projects: usize, per_project: usize) {
    let now = crate::now_micros();
    let old = now - ACK_OVERDUE_THRESHOLD_US - 60_000_000;
    execute(conn, "BEGIN");
    for p in 1..=projects {
        execute(
            conn,
            &format!("INSERT INTO projects VALUES ({p}, 'project-{p:04}')"),
        );
        execute(conn, &format!("INSERT INTO agents VALUES ({p}, {p})"));
        for m in 1..=per_project {
            let id = (p - 1) * per_project + m;
            execute(
                conn,
                &format!("INSERT INTO messages VALUES ({id}, {p}, 'high', 1, {old})"),
            );
            execute(
                conn,
                &format!(
                    "INSERT INTO message_recipients VALUES
                ({id}, 1, NULL, NULL), ({id}, 2, 0, NULL), ({id}, 3, 0, 0)"
                ),
            );
            execute(
                conn,
                &format!("INSERT INTO file_reservations VALUES ({id}, {p}, {old}, {old})"),
            );
        }
    }
    execute(conn, "COMMIT");
}

#[test]
fn linear_overview_work_is_bounded_by_input_rows_not_project_times_recipients() {
    for projects in [1, 10, 50] {
        let (_dir, conn) = fixture(false, false);
        seed_scale(&conn, projects, 10);
        let (rows, work) = build_at(&conn, crate::now_micros()).expect("overview");
        let pages = |count: usize| count / OVERVIEW_PAGE_ROWS + 1;
        let messages = projects * 10;
        // Projects, two inventories, the sample, unread recipients with their
        // messages, asking messages with their recipients, reservations.
        assert_eq!(
            work.queries,
            pages(projects)
                + 2
                + 1
                + pages(messages)
                + messages.div_ceil(OVERVIEW_PAGE_ROWS)
                + pages(messages)
                + messages.div_ceil(RECIPIENT_LOOKUP_MESSAGES)
                + 1
        );
        assert!(work.peak_query_rows <= OVERVIEW_PAGE_ROWS);
        assert!(work.peak_message_keys <= OVERVIEW_PAGE_ROWS);
        let inventory = [projects, projects, projects];
        assert_eq!(work.rows[..3], inventory);
        assert_eq!(work.rows[3..], [messages, 0, messages]);
        assert_eq!(rows.len(), projects);
        for row in rows {
            assert_eq!(
                (row.unread, row.urgent, row.ack_overdue, row.reservations),
                (10, 10, 20, 0)
            );
        }
    }
    for sql in [PROJECTS_SQL, MESSAGES_SQL, RECIPIENTS_SQL] {
        assert!(!sql.contains("JOIN"));
        assert!(!sql.contains("GROUP BY"));
        assert!(!sql.contains("DISTINCT"));
    }
}

#[test]
#[ignore = "native-engine benchmark; run explicitly in release mode with --nocapture"]
fn benchmark_linear_overview_against_current_main() {
    let (_dir, conn) = fixture(false, false);
    let per_project = std::env::var("AM_OVERVIEW_BENCH_MESSAGES_PER_PROJECT")
        .map_or(480, |value| {
            value.parse().expect("positive messages-per-project count")
        });
    assert!(per_project > 0);
    seed_scale(&conn, 50, per_project);
    let baseline = reference(&conn).expect("reference");
    assert_eq!(json(&build(&conn).expect("linear")), json(&baseline));
    let mut old = Vec::new();
    let mut new = Vec::new();
    for iteration in 0..6 {
        // Alternate order to reduce filesystem/page-cache ordering bias.
        for linear in [iteration % 2 == 0, iteration % 2 != 0] {
            let start = Instant::now();
            let result = if linear {
                build(&conn)
            } else {
                reference(&conn)
            };
            let elapsed = start.elapsed();
            assert_eq!(json(&result.expect("benchmark result")), json(&baseline));
            if linear {
                new.push(elapsed);
            } else {
                old.push(elapsed);
            }
        }
    }
    old.sort_unstable();
    new.sort_unstable();
    let reference = old[old.len() / 2];
    let linear = new[new.len() / 2];
    eprintln!(
        "native DbConn live-build benchmark (not CLI startup), 50 projects / {} messages / {} recipients / {} expired reservations: reference_median={reference:?}, linear_median={linear:?}, speedup={:.3}",
        50 * per_project,
        150 * per_project,
        50 * per_project,
        reference.as_secs_f64() / linear.as_secs_f64()
    );
    // Opt-in benchmark gate, never a wall-clock assertion in regular tests.
    if std::env::var("AM_OVERVIEW_BENCH_REQUIRE_SPEEDUP").as_deref() == Ok("1") {
        assert!(
            linear < reference,
            "linear scan must improve the native reference on this fixture"
        );
    }
}

mod bounded;
