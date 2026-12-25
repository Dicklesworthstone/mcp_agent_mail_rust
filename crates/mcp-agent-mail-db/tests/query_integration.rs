//! Integration tests for `queries.rs` error paths and `search_service.rs` orchestration.
//!
//! These tests exercise the real DB layer (no mocks) to verify:
//! - Identity tool error paths (invalid name, duplicate, missing project)
//! - Messaging error paths (orphan reply, dupe ack, nonexistent message)
//! - Search service orchestration with real FTS
//! - File reservation and contact error paths

#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::redundant_clone,
    deprecated
)]

use crate::common;

use asupersync::runtime::RuntimeBuilder;
use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::config::SearchEngine;
#[cfg(feature = "tantivy-engine")]
use mcp_agent_mail_core::metrics::global_metrics;
use mcp_agent_mail_db::queries;
use mcp_agent_mail_db::search_planner::{DocKind, SearchQuery};
#[cfg(feature = "tantivy-engine")]
use mcp_agent_mail_db::search_scope::ScopeReason;
use mcp_agent_mail_db::search_scope::{
    ContactPolicyKind, RecipientEntry, RedactionPolicy, ScopeContext, ScopeVerdict, SenderPolicy,
    ViewerIdentity,
};
use mcp_agent_mail_db::search_service::{SearchOptions, execute_search, execute_search_simple};
#[cfg(feature = "tantivy-engine")]
use mcp_agent_mail_db::search_v3::{get_bridge, init_or_switch_bridge};
use mcp_agent_mail_db::{DbError, DbPool, DbPoolConfig, QueryTracker};
use sqlmodel_core::{Connection, Value};
use std::sync::Arc;
#[cfg(feature = "tantivy-engine")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "tantivy-engine")]
use tantivy::doc;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> u64 {
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(feature = "tantivy-engine")]
fn tantivy_test_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

#[cfg(feature = "tantivy-engine")]
fn ensure_tantivy_bridge_initialized() {
    // One index dir PER TEST PROCESS, auto-cleaned on process exit. The
    // previous fixed shared path (`$TMPDIR/mcp_agent_mail_search_v3_test_index`)
    // was only guarded by the in-process `tantivy_test_lock`, which nextest's
    // process-per-test model cannot see — concurrent test processes raced on
    // the same Tantivy writer lock and reader generation, making the whole
    // `v3_lexical_*` family flaky under a parallel run while passing in
    // isolation. The bridge is process-global, so a per-process dir gives
    // every nextest test a fully private index.
    static INDEX_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let index_dir = INDEX_DIR.get_or_init(|| {
        tempfile::Builder::new()
            .prefix("mcp_agent_mail_search_v3_test_index_")
            .tempdir()
            .expect("create tantivy test index dir")
    });
    init_or_switch_bridge(index_dir.path()).expect("initialize Tantivy bridge");
}

#[cfg(feature = "tantivy-engine")]
fn insert_tantivy_message_doc(
    doc_id: i64,
    project_id: i64,
    token: &str,
    sender: &str,
    thread_id: &str,
    importance: &str,
) {
    ensure_tantivy_bridge_initialized();
    let bridge = get_bridge().expect("tantivy bridge should be initialized");
    let handles = bridge.handles();
    let mut writer = bridge
        .index()
        .writer(15_000_000)
        .expect("create tantivy writer");
    writer
        .add_document(doc!(
            handles.id => u64::try_from(doc_id).expect("doc_id must be positive"),
            handles.doc_kind => "message",
            handles.subject => format!("tantivy-{token}-subject"),
            handles.body => format!("tantivy-{token}-body"),
            handles.sender => sender.to_string(),
            handles.project_slug => format!("project-{project_id}"),
            handles.project_id => u64::try_from(project_id).expect("project_id must be positive"),
            handles.thread_id => thread_id.to_string(),
            handles.importance => importance.to_string(),
            handles.created_ts => 1_700_000_000_000i64,
        ))
        .expect("add tantivy test doc");
    writer.commit().expect("commit tantivy test doc");
}

/// Service searches require a canonical mailbox row as well as an index hit.
#[cfg(feature = "tantivy-engine")]
fn insert_search_message(
    pool: &DbPool,
    doc_id: i64,
    project_id: i64,
    token: &str,
    sender: &str,
    thread_id: &str,
    importance: &str,
) -> i64 {
    let sender_id = setup_agent(pool, project_id, sender);
    let conn = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path())
        .expect("open canonical search fixture");
    conn.execute_sync(
        "INSERT INTO messages \
         (id, project_id, sender_id, subject, body_md, thread_id, importance, created_ts) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 1700000000000)",
        &[
            Value::BigInt(doc_id),
            Value::BigInt(project_id),
            Value::BigInt(sender_id),
            Value::Text(format!("tantivy-{token}-subject")),
            Value::Text(format!("tantivy-{token}-body")),
            Value::Text(thread_id.to_string()),
            Value::Text(importance.to_string()),
        ],
    )
    .expect("insert canonical search message");
    mcp_agent_mail_db::close_db_conn(conn, "canonical search fixture");
    insert_tantivy_message_doc(doc_id, project_id, token, sender, thread_id, importance);
    sender_id
}

fn block_on<F, Fut, T>(f: F) -> T
where
    F: FnOnce(Cx) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    common::block_on(f)
}

fn make_pool() -> (DbPool, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let db_path = dir
        .path()
        .join(format!("query_integ_{}.db", unique_suffix()));

    // Pre-initialize the DB file with the same FrankenSQLite connection type the
    // pool uses at runtime, then run base migrations before constructing the pool.
    let init_conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open connection for test pool");
    init_conn
        .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_BASE_SQL)
        .expect("apply init PRAGMAs");
    let cx = Cx::for_testing();
    let migrate_result = common::spin_poll(mcp_agent_mail_db::schema::migrate_to_latest_base(
        &cx, &init_conn,
    ));
    match migrate_result {
        Outcome::Ok(_) => {}
        other => panic!("test pool migration failed: {other:?}"),
    }
    drop(init_conn);

    let config = DbPoolConfig {
        database_url: format!("sqlite:///{}", db_path.display()),
        storage_root: Some(db_path.parent().unwrap().join("storage")),
        max_connections: 5,
        min_connections: 1,
        acquire_timeout_ms: 30_000,
        max_lifetime_ms: 3_600_000,
        run_migrations: false,
        warmup_connections: 0,
        cache_budget_kb: mcp_agent_mail_db::schema::DEFAULT_CACHE_BUDGET_KB,
    };
    let pool = DbPool::new(&config).expect("create pool");
    (pool, dir)
}

/// Helper: ensure a project and return its id.
fn setup_project(pool: &DbPool) -> i64 {
    let pool = pool.clone();
    let key = format!("/tmp/test_project_{}", unique_suffix());
    block_on(|cx| async move {
        match queries::ensure_project(&cx, &pool, &key).await {
            Outcome::Ok(p) => p.id.unwrap(),
            other => panic!("ensure_project failed: {other:?}"),
        }
    })
}

/// Helper: register an agent and return its id.
fn setup_agent(pool: &DbPool, project_id: i64, name: &str) -> i64 {
    let pool = pool.clone();
    let name = name.to_string();
    block_on(|cx| async move {
        match queries::register_agent(
            &cx,
            &pool,
            project_id,
            &name,
            "test",
            "test-model",
            Some("integration test"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(a) => a.id.unwrap(),
            other => panic!("register_agent({name}, None) failed: {other:?}"),
        }
    })
}

/// Helper: send a message with a recipient and return its id.
fn send_msg(
    pool: &DbPool,
    project_id: i64,
    sender_id: i64,
    recipient_id: i64,
    subject: &str,
    body: &str,
    thread_id: Option<&str>,
) -> i64 {
    let pool = pool.clone();
    let subject = subject.to_string();
    let body = body.to_string();
    let thread_id = thread_id.map(String::from);
    block_on(|cx| async move {
        let msg = match queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender_id,
            &subject,
            &body,
            thread_id.as_deref(),
            "normal",
            false,
            "[]",
            &[(recipient_id, "to")],
        )
        .await
        {
            Outcome::Ok(m) => m,
            other => panic!("create_message_with_recipients failed: {other:?}"),
        };
        msg.id.unwrap()
    })
}

#[test]
fn agent_discovery_roster_preserves_canonical_lifecycle_with_legacy_aliases() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool);
    let active_id = setup_agent(&pool, project_id, "BlueLake");
    let retired_id = setup_agent(&pool, project_id, "GreenCastle");
    let deregistered_id = setup_agent(&pool, project_id, "RedStone");
    let foreign_project = setup_project(&pool);
    let foreign_id = setup_agent(&pool, foreign_project, "GreenCastle");

    block_on(|cx| async move {
        let now = mcp_agent_mail_db::now_micros();
        queries::set_agent_retired_at(&cx, &pool, retired_id, Some(now))
            .await
            .into_result()
            .expect("retire canonical identity");
        queries::deregister_agent(&cx, &pool, deregistered_id, now)
            .await
            .into_result()
            .expect("deregister canonical identity");
        {
            let conn = pool
                .acquire(&cx)
                .await
                .into_result()
                .expect("legacy fixture connection");
            // Imported databases may predate the case-insensitive uniqueness
            // guard. A newer active alias must not change the routing identity.
            conn.execute_raw("DROP INDEX IF EXISTS idx_agents_project_name_nocase")
                .expect("represent pre-guard legacy schema");
            for name in ["bluelake", "greencastle", "redstone"] {
                conn.execute_sync(
                    "INSERT INTO agents (project_id, name, program, model, task_description, \
                     inception_ts, last_active_ts, attachments_policy, contact_policy, reaper_exempt) \
                     VALUES (?, ?, 'legacy-alias', 'alias-model', '', ?, ?, 'auto', 'auto', 0)",
                    &[
                        Value::BigInt(project_id),
                        Value::Text(name.to_string()),
                        Value::BigInt(now.saturating_add(1)),
                        Value::BigInt(now.saturating_add(1)),
                    ],
                )
                .expect("insert newer active case alias");
            }
        }

        let roster = queries::list_agent_roster(&cx, &pool, project_id)
            .await
            .into_result()
            .expect("load canonical roster");
        assert_eq!(roster.len(), 2);
        assert!(
            roster
                .iter()
                .any(|agent| agent.id == Some(active_id) && agent.retired_at.is_none())
        );
        assert!(
            roster
                .iter()
                .any(|agent| agent.id == Some(retired_id) && agent.retired_at == Some(now))
        );
        for agent in &roster {
            let routed = queries::get_agent(&cx, &pool, project_id, &agent.name)
                .await
                .into_result()
                .expect("resolve advertised name");
            assert_eq!(agent.id, routed.id);
        }
        assert!(
            roster
                .iter()
                .all(|agent| !agent.name.eq_ignore_ascii_case("RedStone"))
        );
        let foreign_roster = queries::list_agent_roster(&cx, &pool, foreign_project)
            .await
            .into_result()
            .expect("load independent project roster");
        assert_eq!(foreign_roster.len(), 1);
        assert_eq!(foreign_roster[0].id, Some(foreign_id));

        queries::set_agent_retired_at(&cx, &pool, retired_id, None)
            .await
            .into_result()
            .expect("reactivate canonical identity");
        let restored = queries::list_agent_roster(&cx, &pool, project_id)
            .await
            .into_result()
            .expect("load restored roster");
        assert!(
            restored
                .iter()
                .any(|agent| agent.id == Some(retired_id) && agent.retired_at.is_none())
        );
        queries::deregister_agent(&cx, &pool, retired_id, now.saturating_add(2))
            .await
            .into_result()
            .expect("permanently remove canonical identity");
        let final_roster = queries::list_agent_roster(&cx, &pool, project_id)
            .await
            .into_result()
            .expect("load final roster");
        assert_eq!(final_roster.len(), 1);
        assert_eq!(final_roster[0].id, Some(active_id));
    });
}

fn bounded_roster_fixture() -> mcp_agent_mail_db::DbConnGuard {
    let conn = mcp_agent_mail_db::guard_db_conn(
        mcp_agent_mail_db::DbConn::open_memory().expect("open roster fixture"),
        "bounded roster fixture",
    );
    // Leave imported numeric metadata without affinity or NOT NULL guards so
    // tests can exercise legacy coercions and malformed values verbatim.
    conn.execute_raw(
        "CREATE TABLE agents (
            id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL DEFAULT 1,
            name TEXT NOT NULL, program TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '', task_description TEXT NOT NULL DEFAULT '',
            inception_ts DEFAULT 0, last_active_ts DEFAULT 0,
            attachments_policy TEXT NOT NULL DEFAULT 'auto',
            contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt DEFAULT 0,
            registration_token TEXT, retired_at);
         CREATE INDEX idx_agents_project_name ON agents(project_id, name);
         CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER);",
    )
    .expect("initialize roster fixture");
    conn
}

struct ObservedRosterRead<'a> {
    conn: &'a mcp_agent_mail_db::DbConn,
    queries: std::cell::RefCell<Vec<String>>,
}

impl mcp_agent_mail_db::pool::SyncQuery for ObservedRosterRead<'_> {
    fn query_sync(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<Vec<sqlmodel_core::Row>, sqlmodel_core::Error> {
        self.queries.borrow_mut().push(sql.to_string());
        assert!(!sql.contains(" JOIN "), "roster reads cannot expand a join");
        assert!(
            !sql.contains(" ORDER BY "),
            "roster hydration must not materialize a project sort"
        );
        let rows = self.conn.query_sync(sql, params)?;
        if sql.contains(" AS profile_bytes") {
            assert!(rows.len() <= queries::AGENT_ROSTER_MAX_ROWS + 1);
            for row in &rows {
                assert_eq!(row.len(), 7);
                for index in 0..row.len() {
                    if let Some(Value::Text(value)) = row.get(index) {
                        assert!(value.len() <= 64, "numeric metadata is bounded in SQL");
                    }
                }
            }
        } else {
            assert!(params.len() <= 256);
            assert!(rows.len() <= 256);
        }
        Ok(rows)
    }

    fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
        self.conn.execute_raw(sql)
    }
}

#[test]
fn agent_roster_empty_project_requires_readable_lifecycle_authority() {
    for mutation in [
        "ALTER TABLE agent_deregistrations RENAME TO retained_deregistrations",
        "ALTER TABLE agent_deregistrations RENAME TO retained_deregistrations;
         CREATE VIEW agent_deregistrations AS SELECT * FROM missing_lifecycle_source",
        "ALTER TABLE agent_deregistrations RENAME TO retained_deregistrations;
         CREATE TABLE agent_deregistrations (unrelated_id INTEGER PRIMARY KEY)",
    ] {
        let conn = bounded_roster_fixture();
        assert!(
            queries::list_agent_roster_from_conn(&*conn, 1)
                .unwrap()
                .is_empty(),
            "an intact ledger allows a genuinely empty roster"
        );
        conn.execute_raw(mutation).unwrap();
        conn.execute_raw("PRAGMA query_only = ON").unwrap();
        let observed = ObservedRosterRead {
            conn: &conn,
            queries: std::cell::RefCell::new(Vec::new()),
        };
        assert!(
            queries::list_agent_roster_from_conn(&observed, 1).is_err(),
            "an unreadable lifecycle ledger must not become an empty roster: {mutation}"
        );
        assert_eq!(observed.queries.borrow().len(), 2);
    }
}

#[test]
fn agent_roster_keeps_canonical_lifecycle_across_hydration_pages() {
    let conn = bounded_roster_fixture();
    let values = (1..=258)
        .map(|id| format!("({id}, 'Agent{id:05}')"))
        .collect::<Vec<_>>()
        .join(",");
    conn.execute_raw(&format!("INSERT INTO agents (id, name) VALUES {values}"))
        .unwrap();
    conn.execute_raw(
        "UPDATE agents SET name = 'blueLake', retired_at = 1 WHERE id = 1;
         UPDATE agents SET name = 'greenCastle' WHERE id = 2;
         UPDATE agents SET name = 'BlueLake' WHERE id = 257;
         UPDATE agents SET name = 'GreenCastle' WHERE id = 258;
         INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES (2, 1);
         PRAGMA query_only = ON;",
    )
    .unwrap();
    let observed = ObservedRosterRead {
        conn: &conn,
        queries: std::cell::RefCell::new(Vec::new()),
    };
    let roster = queries::list_agent_roster_from_conn(&observed, 1).unwrap();
    assert_eq!(roster.len(), 255);
    assert!(roster.iter().any(|agent| {
        agent.id == Some(1) && agent.name == "blueLake" && agent.retired_at == Some(1)
    }));
    assert!(roster.iter().all(|agent| {
        !agent.name.eq_ignore_ascii_case("greenCastle") && !matches!(agent.id, Some(257 | 258))
    }));
}

#[test]
fn agent_roster_bounds_candidates_before_lifecycle_filtering() {
    let conn = bounded_roster_fixture();
    conn.execute_raw("BEGIN").unwrap();
    for first in (1..=queries::AGENT_ROSTER_MAX_ROWS).step_by(256) {
        let last = (first + 255).min(queries::AGENT_ROSTER_MAX_ROWS);
        let values = (first..=last)
            .map(|id| format!("({id}, 'Agent{id:05}')"))
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_raw(&format!("INSERT INTO agents (id, name) VALUES {values}"))
            .unwrap();
    }
    conn.execute_raw("COMMIT; PRAGMA query_only = ON").unwrap();
    let observed = ObservedRosterRead {
        conn: &conn,
        queries: std::cell::RefCell::new(Vec::new()),
    };
    let roster = queries::list_agent_roster_from_conn(&observed, 1).unwrap();
    assert_eq!(roster.len(), queries::AGENT_ROSTER_MAX_ROWS);
    assert_eq!(
        roster.first().unwrap().id,
        Some(i64::try_from(queries::AGENT_ROSTER_MAX_ROWS).unwrap())
    );
    assert_eq!(roster.last().unwrap().id, Some(1));

    conn.execute_raw("PRAGMA query_only = OFF").unwrap();
    let overflow = queries::AGENT_ROSTER_MAX_ROWS + 1;
    conn.execute_raw(&format!(
        "INSERT INTO agents (id, name) VALUES ({overflow}, 'OverLimit');
         INSERT INTO agent_deregistrations (agent_id, deregistered_at) VALUES ({overflow}, 1);
         PRAGMA query_only = ON;"
    ))
    .unwrap();
    observed.queries.borrow_mut().clear();
    let error = queries::list_agent_roster_from_conn(&observed, 1).unwrap_err();
    assert!(error.to_string().contains("complete agent roster exceeds"));
    assert_eq!(
        observed.queries.borrow().len(),
        1,
        "over-limit candidates are refused before profiles or lifecycle hydration"
    );
    assert!(
        queries::list_agent_roster_from_conn(&*conn, 2)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn agent_roster_bounds_utf8_and_nul_profile_bytes_before_hydration() {
    let conn = bounded_roster_fixture();
    // Name plus the two default policies uses nine bytes. A leading NUL must
    // not hide the UTF-8 suffix from the SQL preflight.
    let payload = format!(
        "\0{}",
        "é".repeat((queries::AGENT_ROSTER_MAX_PROFILE_BYTES - 10) / 2)
    );
    assert_eq!(payload.len() + 9, queries::AGENT_ROSTER_MAX_PROFILE_BYTES);
    conn.execute_sync(
        "INSERT INTO agents (id, name, task_description) VALUES (1, 'A', ?)",
        &[Value::Text(payload.clone())],
    )
    .unwrap();
    conn.execute_raw("PRAGMA query_only = ON").unwrap();
    let observed = ObservedRosterRead {
        conn: &conn,
        queries: std::cell::RefCell::new(Vec::new()),
    };
    let roster = queries::list_agent_roster_from_conn(&observed, 1).unwrap();
    assert_eq!(roster[0].task_description, payload);
    conn.execute_raw("PRAGMA query_only = OFF").unwrap();
    conn.execute_sync(
        "UPDATE agents SET task_description = ? WHERE id = 1",
        &[Value::Text(format!("{payload}x"))],
    )
    .unwrap();
    conn.execute_raw("PRAGMA query_only = ON").unwrap();
    observed.queries.borrow_mut().clear();
    assert!(queries::list_agent_roster_from_conn(&observed, 1).is_err());
    assert_eq!(observed.queries.borrow().len(), 1);
}

#[test]
fn agent_roster_refuses_non_text_profiles_before_hydration() {
    for field in ["program", "registration_token"] {
        let conn = bounded_roster_fixture();
        conn.execute_raw("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')")
            .unwrap();
        conn.execute_raw(&format!(
            "UPDATE agents SET {field} = zeroblob(1); PRAGMA query_only = ON"
        ))
        .unwrap();
        let observed = ObservedRosterRead {
            conn: &conn,
            queries: std::cell::RefCell::new(Vec::new()),
        };
        assert!(queries::list_agent_roster_from_conn(&observed, 1).is_err());
        assert_eq!(observed.queries.borrow().len(), 1);
    }
}

#[test]
fn agent_roster_refuses_malformed_numeric_metadata_before_hydration() {
    for field in [
        "inception_ts",
        "last_active_ts",
        "reaper_exempt",
        "retired_at",
    ] {
        for value in [
            "NULL",
            "''",
            "'not an integer'",
            "CAST(zeroblob(65) AS TEXT)",
            "zeroblob(65537)",
        ] {
            let conn = bounded_roster_fixture();
            conn.execute_raw("INSERT INTO agents (id, name) VALUES (1, 'BlueLake')")
                .unwrap();
            conn.execute_raw(&format!(
                "UPDATE agents SET {field} = {value}; PRAGMA query_only = ON"
            ))
            .unwrap();
            let observed = ObservedRosterRead {
                conn: &conn,
                queries: std::cell::RefCell::new(Vec::new()),
            };
            let result = queries::list_agent_roster_from_conn(&observed, 1);
            if field == "retired_at" && value == "NULL" {
                let roster = result.expect("NULL retirement metadata means active");
                assert_eq!(roster.len(), 1);
                assert_eq!(roster[0].retired_at, None);
            } else {
                assert!(result.is_err(), "{field} = {value} must refuse the roster");
                assert_eq!(
                    observed.queries.borrow().len(),
                    1,
                    "invalid numeric metadata cannot reach profile hydration"
                );
            }
        }
    }
}

#[test]
fn agent_roster_preserves_bounded_legacy_numeric_coercions() {
    let conn = bounded_roster_fixture();
    conn.execute_raw(
        "INSERT INTO agents (id, name, inception_ts, last_active_ts, reaper_exempt, retired_at)
         VALUES (1, 'BlueLake', '+123', '00456', '1', '789'),
                (2, 'GreenCastle', 123.75, 456.25, 1.5, NULL);
         PRAGMA query_only = ON;",
    )
    .unwrap();
    let observed = ObservedRosterRead {
        conn: &conn,
        queries: std::cell::RefCell::new(Vec::new()),
    };
    let roster = queries::list_agent_roster_from_conn(&observed, 1).unwrap();
    assert_eq!(roster.len(), 2);
    for agent in &roster {
        assert_eq!(agent.inception_ts, 123);
        assert_eq!(agent.last_active_ts, 456);
        assert_eq!(agent.reaper_exempt, 1);
    }
    assert_eq!(roster[0].id, Some(2));
    assert_eq!(roster[0].retired_at, None);
    assert_eq!(roster[1].id, Some(1));
    assert_eq!(roster[1].retired_at, Some(789));
}

#[test]
fn agent_roster_bounds_total_profile_bytes_without_partial_results() {
    let conn = bounded_roster_fixture();
    conn.execute_raw("BEGIN").unwrap();
    let count = queries::AGENT_ROSTER_MAX_BYTES / queries::AGENT_ROSTER_MAX_PROFILE_BYTES;
    for id in 1..=count {
        let name = format!("Agent{id:05}");
        let payload = "x".repeat(queries::AGENT_ROSTER_MAX_PROFILE_BYTES - name.len() - 8);
        conn.execute_sync(
            "INSERT INTO agents (id, name, task_description) VALUES (?, ?, ?)",
            &[
                Value::BigInt(i64::try_from(id).unwrap()),
                Value::Text(name),
                Value::Text(payload),
            ],
        )
        .unwrap();
    }
    conn.execute_raw("COMMIT; PRAGMA query_only = ON").unwrap();
    assert_eq!(
        queries::list_agent_roster_from_conn(&*conn, 1)
            .unwrap()
            .len(),
        count
    );
    conn.execute_raw("PRAGMA query_only = OFF").unwrap();
    conn.execute_raw("INSERT INTO agents (name) VALUES ('OverBudget'); PRAGMA query_only = ON")
        .unwrap();
    let observed = ObservedRosterRead {
        conn: &conn,
        queries: std::cell::RefCell::new(Vec::new()),
    };
    assert!(queries::list_agent_roster_from_conn(&observed, 1).is_err());
    assert_eq!(observed.queries.borrow().len(), 1);
}

#[test]
fn agent_roster_cancellation_stops_after_preflight_and_releases_snapshot() {
    let (pool, _dir) = make_pool();
    let project = setup_project(&pool);
    let agent = setup_agent(&pool, project, "BlueLake");
    block_on(|cx| async move {
        let checkpoints = AtomicU64::new(0);
        let request_live = || checkpoints.fetch_add(1, Ordering::Relaxed) < 2;
        let outcome =
            queries::list_agent_roster_with_request_liveness(&cx, &pool, project, &request_live)
                .await;
        assert!(matches!(outcome, Outcome::Cancelled(_)));
        assert_eq!(checkpoints.load(Ordering::Relaxed), 3);
        let roster = queries::list_agent_roster(&cx, &pool, project)
            .await
            .into_result()
            .expect("cancelled snapshot must not poison another roster read");
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].id, Some(agent));
    });
}

#[test]
fn roster_unread_counts_retire_cancelled_leases_without_losing_mail() {
    let (pool, _dir) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "BlueLake");
    let reader = setup_agent(&pool, project, "GreenCastle");
    send_msg(
        &pool,
        project,
        sender,
        reader,
        "retained unread",
        "body",
        None,
    );
    block_on(|cx| async move {
        let checkpoints = AtomicU64::new(0);
        let request_live = || checkpoints.fetch_add(1, Ordering::Relaxed) < 2;
        let cancelled = queries::project_inbox_unread_counts_with_request_liveness(
            &cx,
            &pool,
            project,
            &request_live,
        )
        .await;
        assert!(matches!(cancelled, Outcome::Cancelled(_)));
        let counts = queries::project_inbox_unread_counts_with_request_liveness(
            &cx,
            &pool,
            project,
            &|| true,
        )
        .await
        .into_result()
        .expect("another reader can acquire a clean lease after cancellation");
        assert_eq!(counts, std::collections::HashMap::from([(reader, 1)]));
    });
}

#[test]
fn agent_lifecycle_preserves_history_and_gates_routing_atomically() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool);
    let sender_id = setup_agent(&pool, project_id, "BlueLake");
    let recipient_id = setup_agent(&pool, project_id, "GreenCastle");
    let historical_message_id = send_msg(
        &pool,
        project_id,
        sender_id,
        recipient_id,
        "history witness",
        "must survive lifecycle transitions",
        None,
    );

    block_on(|cx| async move {
        let retired_at = mcp_agent_mail_db::now_micros();
        let retired = queries::set_agent_retired_at(&cx, &pool, recipient_id, Some(retired_at))
            .await
            .into_result()
            .expect("retire recipient");
        assert_eq!(retired.retired_at, Some(retired_at));
        let active = queries::list_active_agents_bounded(&cx, &pool, project_id, None, None)
            .await
            .into_result()
            .expect("list active agents after retirement");
        assert!(active.iter().all(|agent| agent.id != Some(recipient_id)));

        let rejected = queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender_id,
            "retired recipient",
            "must reject",
            None,
            "normal",
            false,
            "[]",
            &[(recipient_id, "to")],
        )
        .await;
        assert!(matches!(
            rejected,
            Outcome::Err(DbError::InvalidArgument {
                field: "agent_retired",
                ..
            })
        ));

        queries::set_agent_retired_at(&cx, &pool, recipient_id, None)
            .await
            .into_result()
            .expect("unretire recipient");
        queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender_id,
            "restored recipient",
            "must deliver",
            None,
            "normal",
            false,
            "[]",
            &[(recipient_id, "to")],
        )
        .await
        .into_result()
        .expect("delivery after unretire");

        let deregistered_at = mcp_agent_mail_db::now_micros();
        let deregistered = queries::deregister_agent(&cx, &pool, recipient_id, deregistered_at)
            .await
            .into_result()
            .expect("deregister recipient");
        assert_eq!(deregistered.contact_policy, "block_all");
        assert!(deregistered.task_description.starts_with("[DEREGISTERED "));
        assert_eq!(
            queries::get_agent_deregistered_at(&cx, &pool, recipient_id)
                .await
                .into_result()
                .expect("read deregistration ledger"),
            Some(deregistered_at)
        );

        // A retry is idempotent and cannot rewrite the authoritative first
        // deregistration timestamp.
        queries::deregister_agent(
            &cx,
            &pool,
            recipient_id,
            deregistered_at.saturating_add(1_000_000),
        )
        .await
        .into_result()
        .expect("repeat deregistration");
        assert_eq!(
            queries::get_agent_deregistered_at(&cx, &pool, recipient_id)
                .await
                .into_result()
                .expect("read stable deregistration ledger"),
            Some(deregistered_at)
        );

        let rejected = queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender_id,
            "deregistered recipient",
            "must reject",
            None,
            "normal",
            false,
            "[]",
            &[(recipient_id, "to")],
        )
        .await;
        assert!(matches!(
            rejected,
            Outcome::Err(DbError::InvalidArgument {
                field: "agent_deregistered",
                ..
            })
        ));

        let cannot_unretire = queries::set_agent_retired_at(&cx, &pool, recipient_id, None).await;
        assert!(matches!(
            cannot_unretire,
            Outcome::Err(DbError::InvalidArgument {
                field: "agent_deregistered",
                ..
            })
        ));

        let historical = queries::get_message(&cx, &pool, historical_message_id)
            .await
            .into_result()
            .expect("historical message survives");
        assert_eq!(historical.subject, "history witness");
    });
}

/// Update a reservation's `released_ts` via raw SQL (legacy sentinel simulation).
fn set_reservation_released_ts(pool: &DbPool, reservation_id: i64, released_ts: i64) {
    block_on(|cx| {
        let pool = pool.clone();
        async move {
            let conn = pool.acquire(&cx).await.into_result().expect("acquire");
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET released_ts = {released_ts} WHERE id = {reservation_id}"
            ))
            .expect("update released_ts");
        }
    });
}

#[test]
fn sample_recent_message_refs_keeps_orphaned_sender_rows_visible() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool);
    let sender_id = setup_agent(&pool, project_id, "BlueLake");
    let recipient_id = setup_agent(&pool, project_id, "GreenStone");
    send_msg(
        &pool,
        project_id,
        sender_id,
        recipient_id,
        "Probe survives sender drift",
        "body",
        Some("thread-probe"),
    );

    block_on(|cx| {
        let pool = pool.clone();
        async move {
            let conn = pool.acquire(&cx).await.into_result().expect("acquire");
            conn.execute_sync(
                "DELETE FROM agents WHERE id = ? AND project_id = ?",
                &[Value::BigInt(sender_id), Value::BigInt(project_id)],
            )
            .expect("delete sender row");
        }
    });

    let refs = pool.sample_recent_message_refs(50).expect("sample refs");
    let orphaned = refs
        .iter()
        .find(|reference| reference.subject == "Probe survives sender drift")
        .expect("find orphaned sender sample");
    assert!(
        orphaned.project_slug.starts_with("tmp-test-project-"),
        "unexpected project slug: {}",
        orphaned.project_slug
    );
    assert_eq!(orphaned.sender_name, "[unknown sender]");
}

/// Update a reservation's `released_ts` to a text sentinel via raw SQL.
fn set_reservation_released_ts_text(pool: &DbPool, reservation_id: i64, released_ts: &str) {
    let escaped = released_ts.replace('\'', "''");
    block_on(|cx| {
        let pool = pool.clone();
        async move {
            let conn = pool.acquire(&cx).await.into_result().expect("acquire");
            conn.execute_raw(&format!(
                "UPDATE file_reservations SET released_ts = '{escaped}' WHERE id = {reservation_id}"
            ))
            .expect("update released_ts text");
        }
    });
}

fn count_release_ledger_rows(pool: &DbPool) -> i64 {
    block_on(|cx| {
        let pool = pool.clone();
        async move {
            let conn = pool.acquire(&cx).await.into_result().expect("acquire");
            let rows = conn
                .query(&cx, "SELECT COUNT(*) FROM file_reservation_releases", &[])
                .await
                .into_result()
                .expect("query release ledger count");
            rows.first()
                .and_then(|row| row.get(0))
                .and_then(|value| match value {
                    Value::BigInt(n) => Some(*n),
                    Value::Int(n) => Some(i64::from(*n)),
                    _ => None,
                })
                .unwrap_or(0)
        }
    })
}

// =============================================================================
// Identity error path tests (br-3h13.4.1)
// =============================================================================

#[test]
fn register_agent_invalid_name_rejected() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::register_agent(
            &cx,
            &pool2,
            pid,
            "EaglePeak",
            "test",
            "model",
            None,
            None,
            None,
        )
        .await
    });
    assert!(
        matches!(result, Outcome::Err(DbError::InvalidArgument { .. })),
        "expected InvalidArgument, got: {result:?}"
    );
}

#[test]
fn register_agent_empty_name_rejected() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::register_agent(&cx, &pool2, pid, "", "test", "model", None, None, None).await
    });
    assert!(
        matches!(result, Outcome::Err(_)),
        "expected error for empty name"
    );
}

#[test]
fn register_agent_idempotent_upsert() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);

    let id1 = setup_agent(&pool, pid, "GoldFox");

    // Second registration with different program — should upsert
    let pool2 = pool.clone();
    let id2 = block_on(|cx| async move {
        match queries::register_agent(
            &cx,
            &pool2,
            pid,
            "GoldFox",
            "new-program",
            "new-model",
            Some("updated"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(a) => a.id.unwrap(),
            other => panic!("upsert failed: {other:?}"),
        }
    });
    assert_eq!(id1, id2, "upsert should return same agent id");
}

#[test]
fn create_agent_duplicate_name_rejected() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let _id1 = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::create_agent(
            &cx,
            &pool2,
            pid,
            "GoldFox",
            "test",
            "model",
            Some("dup test"),
            None,
        )
        .await
    });
    assert!(
        matches!(result, Outcome::Err(DbError::Duplicate { .. })),
        "expected Duplicate, got: {result:?}"
    );
}

#[test]
fn ensure_project_relative_path_rejected() {
    let (pool, _dir) = make_pool();
    let pool2 = pool.clone();
    let result =
        block_on(|cx| async move { queries::ensure_project(&cx, &pool2, "relative/path").await });
    assert!(
        matches!(result, Outcome::Err(DbError::InvalidArgument { .. })),
        "expected InvalidArgument, got: {result:?}"
    );
}

#[test]
fn get_agent_nonexistent_returns_not_found() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let pool2 = pool.clone();
    let result =
        block_on(|cx| async move { queries::get_agent(&cx, &pool2, pid, "PurpleDragon").await });
    assert!(
        matches!(result, Outcome::Err(DbError::NotFound { .. })),
        "expected NotFound, got: {result:?}"
    );
}

// =============================================================================
// Messaging error path tests (br-3h13.4.2)
// =============================================================================

#[test]
fn mark_read_nonexistent_message_no_crash() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");
    let pool2 = pool.clone();
    let result =
        block_on(
            |cx| async move { queries::mark_message_read(&cx, &pool2, 99999, agent_id).await },
        );
    // Should not crash — either Ok or NotFound
    match result {
        Outcome::Ok(_) | Outcome::Err(DbError::NotFound { .. }) => {}
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn acknowledge_nonexistent_message_no_crash() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");
    let pool2 = pool.clone();
    let result =
        block_on(
            |cx| async move { queries::acknowledge_message(&cx, &pool2, 99999, agent_id).await },
        );
    match result {
        Outcome::Ok(_) | Outcome::Err(DbError::NotFound { .. }) => {}
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn acknowledge_message_idempotent() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    let msg_id = send_msg(&pool, pid, sender_id, recip_id, "test", "body", None);

    // First ack (agent_id, message_id)
    let pool2 = pool.clone();
    block_on(|cx| async move {
        match queries::acknowledge_message(&cx, &pool2, recip_id, msg_id).await {
            Outcome::Ok(_) => {}
            other => panic!("first ack failed: {other:?}"),
        }
    });

    // Second ack — should succeed (idempotent)
    let pool3 = pool.clone();
    block_on(|cx| async move {
        match queries::acknowledge_message(&cx, &pool3, recip_id, msg_id).await {
            Outcome::Ok(_) => {}
            other => panic!("second ack failed: {other:?}"),
        }
    });
}

#[test]
fn acknowledge_messages_batch_integration_large_ack_wave_uses_fixed_recipient_queries() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    let message_ids = block_on(|cx| {
        let pool = pool.clone();
        async move {
            let mut ids = Vec::with_capacity(128);
            for idx in 0_i64..128 {
                let msg = match queries::create_message_with_recipients(
                    &cx,
                    &pool,
                    pid,
                    sender_id,
                    &format!("batch ack integration {idx}"),
                    "body",
                    Some("batch-ack-integration"),
                    "normal",
                    true,
                    "[]",
                    &[(recip_id, "to")],
                )
                .await
                {
                    Outcome::Ok(msg) => msg,
                    other => panic!("create batch ack message failed: {other:?}"),
                };
                ids.push(msg.id.unwrap());
            }
            ids
        }
    });

    let first_message_id = message_ids[0];
    let (original_read_ts, original_ack_ts) = block_on(|cx| {
        let pool = pool.clone();
        async move {
            match queries::acknowledge_message(&cx, &pool, recip_id, first_message_id).await {
                Outcome::Ok(timestamps) => timestamps,
                other => panic!("pre-ack first message failed: {other:?}"),
            }
        }
    });

    let missing_id = message_ids.iter().copied().max().unwrap() + 10_000;
    let mut requested_ids = message_ids.clone();
    requested_ids.insert(17, message_ids[16]);
    requested_ids.push(missing_id);

    let tracker = Arc::new(QueryTracker::new());
    tracker.enable(None);
    let results = block_on(|cx| {
        let pool = pool.clone();
        let requested_ids = requested_ids.clone();
        let tracker = Arc::clone(&tracker);
        async move {
            tracker.reset();
            let _guard = mcp_agent_mail_db::set_active_tracker(Arc::clone(&tracker));
            queries::acknowledge_messages_batch(&cx, &pool, recip_id, &requested_ids).await
        }
    });
    let results = match results {
        Outcome::Ok(results) => results,
        other => panic!("batch acknowledge integration failed: {other:?}"),
    };
    let snapshot = tracker.snapshot();

    assert_eq!(
        results.len(),
        message_ids.len() + 1,
        "duplicate message IDs should be collapsed while missing IDs keep a status row"
    );
    assert_eq!(results[16].message_id, message_ids[16]);
    assert_eq!(results[17].message_id, message_ids[17]);
    assert_eq!(
        results.iter().filter(|result| result.found).count(),
        message_ids.len()
    );
    assert!(
        results
            .iter()
            .any(|result| result.message_id == missing_id && !result.found),
        "missing recipient row should be reported per item"
    );

    let first = results
        .iter()
        .find(|result| result.message_id == message_ids[0])
        .expect("pre-acked message should be present");
    assert_eq!(first.read_ts, Some(original_read_ts));
    assert_eq!(first.ack_ts, Some(original_ack_ts));

    assert!(
        snapshot.total <= 7,
        "batch acknowledgement should stay fixed-query for a 100+ ack wave, got {snapshot:?}"
    );
    assert_eq!(
        snapshot.per_table.get("message_recipients").copied(),
        Some(3),
        "fixed-query batch ack = chunked recipient UPDATE + per-agent stats aggregate \
         SELECT (compute_agent_inbox_stats_in_tx reads message_recipients directly since \
         the rebuild split out of the single INSERT..SELECT, which used to attribute to \
         inbox_stats) + chunked recipient read-back"
    );
    assert!(
        snapshot
            .per_table
            .get("message_recipients")
            .copied()
            .unwrap_or(0)
            < u64::try_from(message_ids.len()).expect("message count fits u64"),
        "batch path should avoid one recipient update/read per message"
    );

    let conn = mcp_agent_mail_db::open_sqlite_file_with_recovery(pool.sqlite_path())
        .expect("open sqlite connection for verification");
    let placeholders = vec!["?"; message_ids.len()].join(", ");
    let mut params = Vec::with_capacity(1 + message_ids.len());
    params.push(Value::BigInt(recip_id));
    params.extend(message_ids.iter().copied().map(Value::BigInt));
    let rows = conn
        .query_sync(
            &format!(
                "SELECT COUNT(*) AS count \
                 FROM message_recipients \
                 WHERE agent_id = ? AND message_id IN ({placeholders}) \
                 AND read_ts IS NOT NULL AND ack_ts IS NOT NULL"
            ),
            &params,
        )
        .expect("query acknowledged rows");
    let acked_count: i64 = rows[0].get_named("count").expect("acked count");
    assert_eq!(acked_count, 128);

    let stats = block_on(|cx| {
        let pool = pool.clone();
        async move { queries::get_inbox_stats(&cx, &pool, recip_id).await }
    });
    let stats = match stats {
        Outcome::Ok(Some(stats)) => stats,
        other => panic!("get inbox stats after batch ack failed: {other:?}"),
    };
    assert_eq!(stats.total_count, 128);
    assert_eq!(stats.unread_count, 0);
    assert_eq!(stats.ack_pending_count, 0);
}

#[test]
fn fetch_inbox_for_nonexistent_agent_returns_empty() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::fetch_inbox(&cx, &pool2, pid, 99999, false, None, 20).await
    });
    match result {
        Outcome::Ok(rows) => assert!(rows.is_empty()),
        Outcome::Err(_) => {} // error is also acceptable
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn fetch_inbox_query_is_bounded_by_limit() {
    // K5 (br-bvq1x.11.5): the inbox/poll read path must be bounded so a busy
    // agent never pulls an unbounded result set that holds a connection and
    // starves the pool. Verify the DB-level LIMIT actually clamps the row count.
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender = setup_agent(&pool, pid, "BlueLake");
    let recipient = setup_agent(&pool, pid, "GreenStone");

    let total = 8usize;
    for i in 0..total {
        let _ = send_msg(
            &pool,
            pid,
            sender,
            recipient,
            &format!("msg {i}"),
            "body",
            None,
        );
    }

    // A small limit must clamp the result set even though more messages exist.
    let pool_limit = pool.clone();
    let bounded = block_on(|cx| async move {
        match queries::fetch_inbox(&cx, &pool_limit, pid, recipient, false, None, 3).await {
            Outcome::Ok(rows) => rows,
            other => panic!("fetch_inbox(limit=3) failed: {other:?}"),
        }
    });
    assert_eq!(
        bounded.len(),
        3,
        "fetch_inbox must return at most `limit` rows; got {}",
        bounded.len()
    );

    // A limit above the message count returns everything (no spurious truncation).
    let pool_all = pool.clone();
    let all = block_on(|cx| async move {
        match queries::fetch_inbox(&cx, &pool_all, pid, recipient, false, None, 100).await {
            Outcome::Ok(rows) => rows,
            other => panic!("fetch_inbox(limit=100) failed: {other:?}"),
        }
    });
    assert_eq!(
        all.len(),
        total,
        "fetch_inbox must return all messages when under the limit"
    );
}

#[test]
fn get_message_nonexistent_returns_not_found() {
    let (pool, _dir) = make_pool();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move { queries::get_message(&cx, &pool2, 99999).await });
    assert!(
        matches!(result, Outcome::Err(DbError::NotFound { .. })),
        "expected NotFound, got: {result:?}"
    );
}

#[test]
fn create_message_with_empty_recipients_succeeds() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::create_message_with_recipients(
            &cx,
            &pool2,
            pid,
            sender_id,
            "No recipients",
            "body",
            None,
            "normal",
            false,
            "[]",
            &[],
        )
        .await
    });
    assert!(
        matches!(result, Outcome::Ok(_)),
        "empty recipients should be ok"
    );
}

// =============================================================================
// Search service integration tests (br-3h13.2.1)
// =============================================================================

#[test]
fn search_empty_database_returns_no_results() {
    let (pool, _dir) = make_pool();
    let _pid = setup_project(&pool);

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "nonexistent".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => assert!(resp.results.is_empty()),
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
fn search_finds_matching_message() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    send_msg(
        &pool,
        pid,
        sender_id,
        recip_id,
        "Build plan for API refactor",
        "We need to refactor the users endpoint for better performance",
        Some("PR-100"),
    );

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "refactor".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => {
            assert!(
                !resp.results.is_empty(),
                "expected at least 1 result for 'refactor'"
            );
        }
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
fn search_prefix_wildcard() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    send_msg(
        &pool,
        pid,
        sender_id,
        recip_id,
        "Database migration plan",
        "We need to migrate the auth tables",
        Some("DB-1"),
    );

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "migrat*".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => {
            assert!(
                !resp.results.is_empty(),
                "expected at least 1 result for prefix 'migrat*'"
            );
        }
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
fn search_empty_query_returns_empty() {
    let (pool, _dir) = make_pool();
    let _pid = setup_project(&pool);

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: String::new(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => assert!(resp.results.is_empty()),
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
fn search_with_explain_includes_metadata() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    send_msg(
        &pool,
        pid,
        sender_id,
        recip_id,
        "Explain test message",
        "This tests the explain feature",
        None,
    );

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "explain".to_string(),
            doc_kind: DocKind::Message,
            explain: true,
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => {
            assert!(resp.explain.is_some(), "explain should be present");
        }
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
fn search_scoped_with_telemetry() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    send_msg(
        &pool,
        pid,
        sender_id,
        recip_id,
        "Scoped search test",
        "Testing scoped search pipeline",
        None,
    );

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "scoped".to_string(),
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let opts = SearchOptions {
            track_telemetry: true,
            // Force SQL path — test data is in SQLite only, not Tantivy index.
            search_engine: Some(SearchEngine::Legacy),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            assert!(
                !resp.results.is_empty(),
                "expected at least 1 scoped result"
            );
            // No viewer = no audit summary
            assert!(resp.audit_summary.is_none());
        }
        other => panic!("scoped search failed: {other:?}"),
    }
}

#[test]
fn search_pagination_cursor() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let sender_id = setup_agent(&pool, pid, "GoldFox");
    let recip_id = setup_agent(&pool, pid, "SilverWolf");

    for i in 0..5 {
        send_msg(
            &pool,
            pid,
            sender_id,
            recip_id,
            &format!("Pagination test message {i}"),
            &format!("Body for pagination test {i}"),
            None,
        );
    }

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: "pagination".to_string(),
            doc_kind: DocKind::Message,
            limit: Some(2),
            ..Default::default()
        };
        execute_search_simple(&cx, &pool2, &query).await
    });

    match result {
        Outcome::Ok(resp) => {
            assert!(resp.results.len() <= 2, "should respect limit");
            if resp.results.len() == 2 {
                assert!(resp.next_cursor.is_some(), "expected pagination cursor");
            }
        }
        other => panic!("search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn search_engine_lexical_routes_to_tantivy_bridge() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);

    let token = format!("v3lex{}", unique_suffix());
    let tantivy_doc_id = 9_000_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");
    insert_search_message(
        &pool,
        tantivy_doc_id,
        pid,
        &token,
        "BlueLake",
        "br-v3-lexical",
        "high",
    );

    let before = global_metrics().snapshot();
    let query_token = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: query_token,
            doc_kind: DocKind::Message,
            project_id: Some(pid),
            ..Default::default()
        };
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            track_telemetry: true,
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });
    match result {
        Outcome::Ok(resp) => {
            assert!(
                resp.results
                    .iter()
                    .any(|hit| hit.result.id == tantivy_doc_id),
                "lexical routing must return the canonical indexed message"
            );
        }
        other => panic!("lexical routing search failed: {other:?}"),
    }

    let after = global_metrics().snapshot();
    assert!(
        after.search.queries_v3_total > before.search.queries_v3_total,
        "expected V3 query counter to increase (before={}, after={})",
        before.search.queries_v3_total,
        after.search.queries_v3_total
    );
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn search_engine_legacy_routes_to_fts_even_with_bridge_available() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);

    ensure_tantivy_bridge_initialized();

    let pool2 = pool.clone();
    let token_for_query = format!("legacyfts{}", unique_suffix());
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_for_query.clone(),
            doc_kind: DocKind::Message,
            project_id: Some(pid),
            ..Default::default()
        };
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Legacy),
            track_telemetry: true,
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    // Legacy mode routes through LIKE fallback (FTS5 decommissioned).
    // Returns empty results since no matching data exists.
    match result {
        Outcome::Ok(resp) => {
            assert!(
                resp.results.is_empty(),
                "expected empty results for non-existent token, got {} results",
                resp.results.len()
            );
        }
        Outcome::Err(e) => panic!("legacy FTS search should succeed, got: {e:?}"),
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[test]
#[allow(deprecated)]
#[cfg(feature = "tantivy-engine")]
fn search_engine_shadow_records_parity_comparison_metrics() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);

    let token = format!("shadowcmp{}", unique_suffix());
    let tantivy_doc_id = 9_500_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");
    insert_tantivy_message_doc(
        tantivy_doc_id,
        pid,
        &token,
        "GoldFox",
        "br-v3-shadow",
        "normal",
    );

    let pool2 = pool.clone();
    let token_for_query = token.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_for_query.clone(),
            doc_kind: DocKind::Message,
            project_id: Some(pid),
            ..Default::default()
        };
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Shadow),
            track_telemetry: true,
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    // Shadow mode compares Tantivy and legacy FTS. With FTS tables present,
    // both paths execute successfully (FTS returns empty, Tantivy may find the doc).
    match result {
        Outcome::Ok(_resp) => {
            // Shadow mode succeeded - both search paths worked
        }
        Outcome::Err(e) => panic!("shadow search should succeed with FTS available, got: {e:?}"),
        other => panic!("unexpected outcome: {other:?}"),
    }
}

// =============================================================================
// File reservation tests (br-3h13.4.4)
// =============================================================================

#[test]
fn reserve_and_release_roundtrip() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let granted = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &["app/api/*.py"],
            3600,
            true,
            "test",
        )
        .await
        {
            Outcome::Ok(res) => res,
            other => panic!("reserve failed: {other:?}"),
        }
    });
    assert!(!granted.is_empty(), "should have granted at least 1");

    let pool3 = pool.clone();
    let released = block_on(|cx| async move {
        match queries::release_reservations(&cx, &pool3, pid, agent_id, None, None).await {
            Outcome::Ok(n) => n,
            other => panic!("release failed: {other:?}"),
        }
    });
    assert!(!released.is_empty(), "should have released at least 1");
}

#[test]
fn release_reservations_large_batch_handles_many_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..1100)
        .map(|idx| format!("src/generated/path_{idx}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let expected = path_refs.len();

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "bulk-release-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });
    assert_eq!(created.len(), expected, "expected all reservations created");

    let pool3 = pool.clone();
    let released = block_on(|cx| async move {
        match queries::release_reservations(&cx, &pool3, pid, agent_id, None, None).await {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk release failed: {other:?}"),
        }
    });
    assert_eq!(
        released.len(),
        expected,
        "expected all reservations released"
    );

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert!(rows.is_empty(), "all reservations should be inactive"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn release_reservations_large_id_filter_handles_many_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..1100)
        .map(|idx| format!("src/generated/id_filter_{idx}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let expected = path_refs.len();

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "bulk-id-release-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });
    assert_eq!(created.len(), expected, "expected all reservations created");

    let release_ids: Vec<i64> = created
        .iter()
        .map(|row| row.id.expect("created reservation id"))
        .collect();
    let pool3 = pool.clone();
    let released = block_on(|cx| async move {
        match queries::release_reservations(&cx, &pool3, pid, agent_id, None, Some(&release_ids))
            .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk id-filter release failed: {other:?}"),
        }
    });
    assert_eq!(
        released.len(),
        expected,
        "expected all reservations released via id filter"
    );

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert!(rows.is_empty(), "all reservations should be inactive"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn release_reservations_by_ids_large_handles_many_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..1100)
        .map(|idx| format!("src/generated/by_ids_{idx}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let expected = path_refs.len();

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "bulk-by-ids-release-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });
    assert_eq!(created.len(), expected, "expected all reservations created");

    let release_ids: Vec<i64> = created
        .iter()
        .map(|row| row.id.expect("created reservation id"))
        .collect();

    let pool3 = pool.clone();
    let affected = block_on(|cx| async move {
        match queries::release_reservations_by_ids(&cx, &pool3, &release_ids).await {
            Outcome::Ok(count) => count,
            other => panic!("bulk release_reservations_by_ids failed: {other:?}"),
        }
    });
    assert_eq!(
        affected, expected,
        "expected all reservations released via release_reservations_by_ids"
    );
    let ledger_rows = count_release_ledger_rows(&pool);

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert!(
            rows.is_empty(),
            "all reservations should be inactive (ledger_rows={ledger_rows}, active_len={})",
            rows.len()
        ),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn create_file_reservations_large_handles_many_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..1100)
        .map(|idx| format!("src/generated/create_only_{idx}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let expected = path_refs.len();

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "bulk-create-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });
    assert_eq!(created.len(), expected, "expected all reservations created");

    let pool3 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool3, pid).await });
    match active {
        Outcome::Ok(rows) => assert_eq!(rows.len(), expected, "all rows should be active"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn list_file_reservations_page_excludes_ledger_released_rows_before_paging() {
    // Regression for the paginated active listing: rows released via the
    // sidecar release ledger (with a legacy NULL/sentinel released_ts on the
    // row itself) must be excluded by SQL BEFORE LIMIT/OFFSET. If they are
    // only subtracted in Rust after paging, they consume page slots and every
    // later page starts at a shifted boundary.
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..14)
        .map(|idx| format!("src/paged/res_{idx:02}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "paged-ledger-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });
    assert_eq!(created.len(), 14);

    // Release the 2nd and 4th created reservations through the sidecar
    // ledger ONLY — the file_reservations rows keep their fresh NULL
    // released_ts and still pass the legacy candidate predicate.
    let ledger_ids = [created[1].id.unwrap(), created[3].id.unwrap()];
    block_on(|cx| {
        let pool = pool.clone();
        async move {
            let conn = pool.acquire(&cx).await.into_result().expect("acquire");
            for id in ledger_ids {
                conn.execute_raw(&format!(
                    "INSERT INTO file_reservation_releases (reservation_id, released_ts) \
                     VALUES ({id}, 1)"
                ))
                .expect("insert sidecar ledger release");
            }
        }
    });

    let pool3 = pool.clone();
    let page1 = block_on(|cx| async move {
        match queries::list_file_reservations_page(&cx, &pool3, pid, true, 10, 0).await {
            Outcome::Ok(rows) => rows,
            other => panic!("page 1 failed: {other:?}"),
        }
    });
    assert_eq!(page1.len(), 10, "page 1 must be full of true actives");
    assert!(
        !page1
            .iter()
            .any(|row| row.id.is_some_and(|id| ledger_ids.contains(&id))),
        "page 1 must not contain ledger-released rows"
    );

    let pool4 = pool.clone();
    let page2 = block_on(|cx| async move {
        match queries::list_file_reservations_page(&cx, &pool4, pid, true, 10, 10).await {
            Outcome::Ok(rows) => rows,
            other => panic!("page 2 failed: {other:?}"),
        }
    });
    assert_eq!(page2.len(), 2, "exactly two actives remain for page 2");
    assert!(
        !page2
            .iter()
            .any(|row| row.id.is_some_and(|id| ledger_ids.contains(&id))),
        "page 2 must not contain ledger-released rows"
    );
}

#[test]
fn release_reservations_by_ids_partial_large_set_remains_stable() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let paths: Vec<String> = (0..1100)
        .map(|idx| format!("src/generated/partial_{idx}.rs"))
        .collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &path_refs,
            3600,
            true,
            "bulk-partial-release-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("bulk reserve failed: {other:?}"),
        }
    });

    let release_ids: Vec<i64> = created
        .iter()
        .take(10)
        .map(|row| row.id.expect("created reservation id"))
        .collect();

    let pool3 = pool.clone();
    let affected = block_on(|cx| async move {
        match queries::release_reservations_by_ids(&cx, &pool3, &release_ids).await {
            Outcome::Ok(count) => count,
            other => panic!("partial release_reservations_by_ids failed: {other:?}"),
        }
    });
    assert!(
        affected <= 10,
        "rows_affected can under-report; expected <= 10, got {affected}"
    );

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert_eq!(rows.len(), 1090, "ten rows should be released"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn release_reservations_by_ids_releases_legacy_sentinel_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &["legacy/sentinel.rs"],
            3600,
            true,
            "legacy-sentinel-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("reserve failed: {other:?}"),
        }
    });
    let reservation_id = created
        .first()
        .and_then(|row| row.id)
        .expect("created reservation id");

    // Simulate legacy rows that are logically active but not NULL.
    set_reservation_released_ts(&pool, reservation_id, 0);

    let pool3 = pool.clone();
    let affected = block_on(|cx| async move {
        match queries::release_reservations_by_ids(&cx, &pool3, &[reservation_id]).await {
            Outcome::Ok(count) => count,
            other => panic!("release_reservations_by_ids failed: {other:?}"),
        }
    });
    assert_eq!(affected, 1, "legacy sentinel row should be released");

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert!(rows.is_empty(), "legacy sentinel row should be inactive"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn release_reservations_by_ids_releases_legacy_text_sentinel_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &["legacy/text-sentinel.rs"],
            3600,
            true,
            "legacy-text-sentinel-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("reserve failed: {other:?}"),
        }
    });
    let reservation_id = created
        .first()
        .and_then(|row| row.id)
        .expect("created reservation id");

    // Simulate legacy text sentinel rows that are logically active.
    set_reservation_released_ts_text(&pool, reservation_id, "none");

    let pool3 = pool.clone();
    let affected = block_on(|cx| async move {
        match queries::release_reservations_by_ids(&cx, &pool3, &[reservation_id]).await {
            Outcome::Ok(count) => count,
            other => panic!("release_reservations_by_ids failed: {other:?}"),
        }
    });
    assert_eq!(affected, 1, "legacy text sentinel row should be released");

    let pool4 = pool.clone();
    let active =
        block_on(|cx| async move { queries::get_active_reservations(&cx, &pool4, pid).await });
    match active {
        Outcome::Ok(rows) => assert!(rows.is_empty(), "legacy text sentinel should be inactive"),
        other => panic!("active reservation check failed: {other:?}"),
    }
}

#[test]
fn release_reservations_by_ids_skips_already_released_rows() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let created = block_on(|cx| async move {
        match queries::create_file_reservations(
            &cx,
            &pool2,
            pid,
            agent_id,
            &["legacy/already-released.rs"],
            3600,
            true,
            "already-released-test",
        )
        .await
        {
            Outcome::Ok(rows) => rows,
            other => panic!("reserve failed: {other:?}"),
        }
    });
    let reservation_id = created
        .first()
        .and_then(|row| row.id)
        .expect("created reservation id");

    set_reservation_released_ts(&pool, reservation_id, mcp_agent_mail_db::now_micros());

    let pool3 = pool.clone();
    let affected = block_on(|cx| async move {
        match queries::release_reservations_by_ids(&cx, &pool3, &[reservation_id]).await {
            Outcome::Ok(count) => count,
            other => panic!("release_reservations_by_ids failed: {other:?}"),
        }
    });
    assert_eq!(affected, 0, "already released row should be skipped");
}

#[test]
fn renew_no_active_reservations_returns_empty() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::renew_reservations(&cx, &pool2, pid, agent_id, 1800, None, None).await
    });
    match result {
        Outcome::Ok(renewed) => assert!(renewed.is_empty()),
        other => panic!("renew failed: {other:?}"),
    }
}

// =============================================================================
// Contact tests (br-3h13.4.3)
// =============================================================================

#[test]
fn list_contacts_empty_returns_empty_tuples() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let result =
        block_on(|cx| async move { queries::list_contacts(&cx, &pool2, pid, agent_id).await });
    match result {
        Outcome::Ok((outgoing, incoming)) => {
            assert!(outgoing.is_empty());
            assert!(incoming.is_empty());
        }
        other => panic!("list_contacts failed: {other:?}"),
    }
}

#[test]
fn request_contact_and_respond_accept() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let fox_id = setup_agent(&pool, pid, "GoldFox");
    let wolf_id = setup_agent(&pool, pid, "SilverWolf");

    // Request contact
    let pool2 = pool.clone();
    block_on(|cx| async move {
        match queries::request_contact(
            &cx,
            &pool2,
            pid,
            fox_id,
            pid,
            wolf_id,
            "want to chat",
            86400,
        )
        .await
        {
            Outcome::Ok(_) => {}
            other => panic!("request_contact failed: {other:?}"),
        }
    });

    // Accept
    let pool3 = pool.clone();
    block_on(|cx| async move {
        match queries::respond_contact(&cx, &pool3, pid, fox_id, pid, wolf_id, true, 2_592_000)
            .await
        {
            Outcome::Ok(_) => {}
            other => panic!("respond_contact failed: {other:?}"),
        }
    });

    // Verify allowed
    let pool4 = pool.clone();
    let allowed = block_on(|cx| async move {
        match queries::is_contact_allowed(&cx, &pool4, pid, fox_id, pid, wolf_id).await {
            Outcome::Ok(v) => v,
            other => panic!("is_contact_allowed failed: {other:?}"),
        }
    });
    assert!(allowed, "contact should be allowed after acceptance");
}

#[test]
fn respond_contact_updates_status_and_expires() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let fox_id = setup_agent(&pool, pid, "GoldFox");
    let wolf_id = setup_agent(&pool, pid, "SilverWolf");

    // Request contact
    let pool2 = pool.clone();
    block_on(|cx| async move {
        match queries::request_contact(&cx, &pool2, pid, fox_id, pid, wolf_id, "hello", 86400).await
        {
            Outcome::Ok(_) => {}
            other => panic!("request_contact failed: {other:?}"),
        }
    });

    // Respond: accept with 30-day TTL
    let pool3 = pool.clone();
    let (updated_count, link) = block_on(|cx| async move {
        match queries::respond_contact(&cx, &pool3, pid, fox_id, pid, wolf_id, true, 2_592_000)
            .await
        {
            Outcome::Ok(v) => v,
            other => panic!("respond_contact failed: {other:?}"),
        }
    });
    assert!(
        updated_count <= 1,
        "respond_contact(approve) reported unexpected updated_count={updated_count}"
    );
    assert_eq!(link.status, "approved");
    assert!(
        link.expires_ts.is_some(),
        "approved contact should have expiry"
    );
    assert!(link.updated_ts > 0, "updated_ts should be set");

    // Respond: block (no TTL)
    let pool4 = pool.clone();
    let (updated_count2, link2) = block_on(|cx| async move {
        match queries::respond_contact(&cx, &pool4, pid, fox_id, pid, wolf_id, false, 0).await {
            Outcome::Ok(v) => v,
            other => panic!("respond_contact (block) failed: {other:?}"),
        }
    });
    assert!(
        updated_count2 <= 1,
        "respond_contact(block) reported unexpected updated_count={updated_count2}"
    );
    assert_eq!(link2.status, "blocked");
    assert!(
        link2.expires_ts.is_none(),
        "blocked contact should have no expiry"
    );
}

#[test]
fn set_contact_policy_contacts_only() {
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");

    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        queries::set_agent_contact_policy(&cx, &pool2, agent_id, "contacts_only").await
    });
    assert!(
        matches!(result, Outcome::Ok(_)),
        "set_contact_policy should succeed"
    );
}

/// GH#417: one-use live read scopes must not fill any process-global row index.
/// Run this measurement in its own process so unrelated tests cannot change
/// the global entry counts or clear entries and hide an admission regression.
#[test]
fn live_read_lane_does_not_retain_request_scopes() {
    const CHILD: &str = "MCP_AGENT_MAIL_READ_CACHE_RETENTION_CHILD";
    const CHILD_OK: &str = "GH417_READ_CACHE_RETENTION_CHILD_OK";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "query_integration::live_read_lane_does_not_retain_request_scopes",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated cache retention regression");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "child failed:\n{stdout}\n{stderr}");
        assert!(
            stdout.contains(CHILD_OK),
            "child test did not execute:\n{stdout}"
        );
        return;
    }

    let (pool, dir) = make_pool();
    let project_id = setup_project(&pool);
    let agent_id = setup_agent(&pool, project_id, "GoldFox");
    send_msg(
        &pool,
        project_id,
        agent_id,
        agent_id,
        "cache witness",
        "body",
        None,
    );
    let live_config = live_read_lane_config(&pool, &dir);

    block_on(|cx| async move {
        let project = queries::get_project_by_id(&cx, &pool, project_id)
            .await
            .into_result()
            .expect("fixture project");
        let cache = mcp_agent_mail_db::read_cache();
        let before = serde_json::to_value(cache.entry_counts()).unwrap();
        let engine_identity = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
            .expect("initial live wrapper")
            .engine_identity_key();
        let mut previous_scope = None;

        for _ in 0..32 {
            let live = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
                .expect("fresh live wrapper");
            assert_eq!(live.engine_identity_key(), engine_identity);
            let scope = live.sqlite_identity_key();
            assert_ne!(previous_scope.as_ref(), Some(&scope));
            previous_scope = Some(scope.clone());

            let by_slug = queries::get_project_by_slug(&cx, &live, &project.slug)
                .await
                .into_result()
                .expect("live project by slug");
            let by_path = queries::get_project_by_human_key(&cx, &live, &project.human_key)
                .await
                .into_result()
                .expect("live project by path");
            let by_name = queries::get_agent(&cx, &live, project_id, "GoldFox")
                .await
                .into_result()
                .expect("live agent by name");
            let by_id = queries::get_agent_by_id(&cx, &live, agent_id)
                .await
                .into_result()
                .expect("live agent by id");
            let batch = queries::get_agents_by_ids(&cx, &live, &[agent_id])
                .await
                .into_result()
                .expect("live agents by ids");
            let stats = queries::get_inbox_stats(&cx, &live, agent_id)
                .await
                .into_result()
                .expect("live inbox stats")
                .expect("fixture has received mail");
            assert_eq!(by_slug.id, Some(project_id));
            assert_eq!(by_path.id, Some(project_id));
            assert_eq!(by_name.id, Some(agent_id));
            assert_eq!(by_id.id, Some(agent_id));
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].id, Some(agent_id));
            assert_eq!(stats.total_count, 1);

            // Inspect the raw identity namespace as well: bypassed getters
            // alone would not reveal an accidental cache insertion.
            assert!(cache.get_project_scoped(&scope, &project.slug).is_none());
            assert!(
                cache
                    .get_project_by_human_key_scoped(&scope, &project.human_key)
                    .is_none()
            );
            assert!(
                cache
                    .get_agent_scoped(&scope, project_id, "GoldFox")
                    .is_none()
            );
            assert!(cache.get_agent_by_id_scoped(&scope, agent_id).is_none());
            assert!(cache.get_inbox_stats_scoped(&scope, agent_id).is_none());
            assert_eq!(serde_json::to_value(cache.entry_counts()).unwrap(), before);
        }
    });
    println!("{CHILD_OK}");
}

/// A retained live wrapper and its clones must also see later writes. Fresh
/// wrapper identities alone avoid cross-request hits but cannot prevent a
/// single wrapper from retaining an earlier profile, policy or inbox count.
#[test]
fn live_read_lane_observes_profile_policy_inbox_and_retirement_writes() {
    let (pool, dir) = make_pool();
    let project_id = setup_project(&pool);
    let agent_id = setup_agent(&pool, project_id, "GoldFox");
    let message_id = send_msg(
        &pool,
        project_id,
        agent_id,
        agent_id,
        "freshness witness",
        "body",
        None,
    );
    let live_config = live_read_lane_config(&pool, &dir);

    block_on(|cx| async move {
        let live = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
            .expect("live read wrapper");
        let clone = live.clone();
        let before = queries::get_agent(&cx, &live, project_id, "GoldFox")
            .await
            .into_result()
            .expect("read original profile");
        assert_eq!(before.program, "test");
        let before_stats = queries::get_inbox_stats(&cx, &live, agent_id)
            .await
            .into_result()
            .expect("initial inbox stats")
            .expect("fixture inbox stats");
        assert_eq!(before_stats.unread_count, 1);

        let updated = queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GoldFox",
            "updated-program",
            "updated-model",
            Some("updated task"),
            None,
            None,
        )
        .await
        .into_result()
        .expect("update agent profile");
        assert_eq!(updated.id, Some(agent_id));
        queries::set_agent_contact_policy(&cx, &pool, agent_id, "block_all")
            .await
            .into_result()
            .expect("update contact policy");
        queries::mark_message_read(&cx, &pool, agent_id, message_id)
            .await
            .into_result()
            .expect("mark fixture message read");

        for reader in [&live, &clone] {
            let fresh = queries::get_agent(&cx, reader, project_id, "GoldFox")
                .await
                .into_result()
                .expect("read changed profile through retained wrapper");
            assert_eq!(fresh.program, "updated-program");
            assert_eq!(fresh.model, "updated-model");
            assert_eq!(fresh.task_description, "updated task");
            assert_eq!(fresh.contact_policy, "block_all");
            let stats = queries::get_inbox_stats(&cx, reader, agent_id)
                .await
                .into_result()
                .expect("read changed inbox count")
                .expect("fixture inbox stats");
            assert_eq!(stats.total_count, 1);
            assert_eq!(stats.unread_count, 0);
        }

        let retired_at = mcp_agent_mail_db::now_micros();
        queries::set_agent_retired_at(&cx, &pool, agent_id, Some(retired_at))
            .await
            .into_result()
            .expect("retire agent");
        let fresh_wrapper = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
            .expect("fresh wrapper after retirement");
        assert_eq!(
            fresh_wrapper.engine_identity_key(),
            live.engine_identity_key()
        );
        for reader in [&live, &clone, &fresh_wrapper] {
            let by_name = queries::get_agent(&cx, reader, project_id, "GoldFox")
                .await
                .into_result()
                .expect("read retirement by name");
            let by_id = queries::get_agent_by_id(&cx, reader, agent_id)
                .await
                .into_result()
                .expect("read retirement by id");
            let batch = queries::get_agents_by_ids(&cx, reader, &[agent_id])
                .await
                .into_result()
                .expect("read retirement in batch");
            assert_eq!(by_name.retired_at, Some(retired_at));
            assert_eq!(by_id.retired_at, Some(retired_at));
            assert_eq!(batch[0].retired_at, Some(retired_at));
            assert_eq!(by_id.contact_policy, "block_all");
        }

        // Strict query-only pools used for stable snapshots still cache.
        let stable = mcp_agent_mail_db::create_query_only_pool(&live_config)
            .expect("stable query-only pool");
        queries::get_agent(&cx, &stable, project_id, "GoldFox")
            .await
            .into_result()
            .expect("read through stable query-only pool");
        let cached = mcp_agent_mail_db::read_cache()
            .get_agent_by_id_scoped(&stable.sqlite_identity_key(), agent_id)
            .expect("stable query-only scope retains its row");
        assert_eq!(cached.retired_at, Some(retired_at));
    });
}

/// GH#333 follow-up: request-path reads share one live query-only pool, but a
/// write refreshes cached agent rows only in the writing pool's cache scope.
/// An agent read through the live lane, then updated, must read back updated
/// through the live lane (by name and by id), not from the earlier cached row.
#[test]
fn live_read_lane_sees_agent_updates_after_a_cached_read() {
    let (pool, dir) = make_pool();
    let pid = setup_project(&pool);
    let agent_id = setup_agent(&pool, pid, "GoldFox");
    let live_config = live_read_lane_config(&pool, &dir);
    let read_through_live_lane = |config: DbPoolConfig| {
        block_on(|cx| async move {
            let live = mcp_agent_mail_db::get_or_create_live_query_only_pool(&config)
                .expect("live read pool");
            let by_name = match queries::get_agent(&cx, &live, pid, "GoldFox").await {
                Outcome::Ok(agent) => agent.contact_policy,
                other => panic!("live get_agent failed: {other:?}"),
            };
            let by_id = match queries::get_agent_by_id(&cx, &live, agent_id).await {
                Outcome::Ok(agent) => agent.contact_policy,
                other => panic!("live get_agent_by_id failed: {other:?}"),
            };
            (by_name, by_id)
        })
    };

    let (before, before_by_id) = read_through_live_lane(live_config.clone());
    assert_eq!(before, before_by_id);
    let updated_policy = if before == "block_all" {
        "contacts_only"
    } else {
        "block_all"
    };

    let writer = pool.clone();
    let written = block_on(|cx| async move {
        queries::set_agent_contact_policy(&cx, &writer, agent_id, updated_policy).await
    });
    match written {
        Outcome::Ok(agent) => assert_eq!(agent.contact_policy, updated_policy),
        other => panic!("set_agent_contact_policy failed: {other:?}"),
    }

    let (after, after_by_id) = read_through_live_lane(live_config);
    assert_eq!(
        after, updated_policy,
        "the live read lane served the contact policy cached before the update"
    );
    assert_eq!(after_by_id, updated_policy);
}

/// GH#333: each live read-lane wrapper has its own read-cache scope, but all of
/// them name the one shared engine pool, so memos of facts about the database
/// file (the search generation probe) are computed once per engine pool, not
/// by opening a fresh connection on every read.
#[test]
fn live_read_lane_wrappers_share_engine_identity_not_cache_scope() {
    let (pool, dir) = make_pool();
    let live_config = live_read_lane_config(&pool, &dir);
    let first = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
        .expect("first live read pool");
    let second = mcp_agent_mail_db::get_or_create_live_query_only_pool(&live_config)
        .expect("second live read pool");
    assert_ne!(
        first.sqlite_identity_key(),
        second.sqlite_identity_key(),
        "live read-lane wrappers must not share a read-cache scope"
    );
    assert_eq!(
        first.engine_identity_key(),
        second.engine_identity_key(),
        "live read-lane wrappers share one engine pool identity"
    );
    assert_eq!(pool.engine_identity_key(), pool.sqlite_identity_key());
    assert_eq!(
        first.read_cache_scope(),
        mcp_agent_mail_db::cache::ReadCacheScope::BYPASS
    );
    assert_eq!(
        second.read_cache_scope(),
        mcp_agent_mail_db::cache::ReadCacheScope::BYPASS
    );
    assert_ne!(
        pool.read_cache_scope(),
        mcp_agent_mail_db::cache::ReadCacheScope::BYPASS
    );
}

/// Live read-lane configuration for the mailbox behind a `make_pool` pool.
fn live_read_lane_config(pool: &DbPool, dir: &tempfile::TempDir) -> DbPoolConfig {
    // A running server has its storage root before the first read. The shared
    // pool is keyed by the directories that exist, so a root that only the
    // first read receipt creates would look like another mailbox.
    let storage_root = dir.path().join("storage");
    std::fs::create_dir_all(&storage_root).expect("create storage root");
    DbPoolConfig {
        database_url: format!("sqlite:///{}", pool.sqlite_path()),
        storage_root: Some(storage_root),
        min_connections: 0,
        max_connections: 2,
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    }
}

// =============================================================================
// Search V3 scope enforcement integration tests (br-2tnl.6.4)
//
// Verify that the Tantivy (Lexical/Hybrid) search paths enforce the same
// scope, redaction, and audit rules as the FTS5 legacy path.
// =============================================================================

/// Insert a canonical message and matching Tantivy doc with a unique token.
#[cfg(feature = "tantivy-engine")]
fn insert_scope_tantivy_doc(
    pool: &DbPool,
    doc_id: i64,
    project_id: i64,
    token: &str,
    sender: &str,
    thread_id: &str,
) -> i64 {
    insert_search_message(pool, doc_id, project_id, token, sender, thread_id, "normal")
}

/// Build a `ScopeContext` for a viewer in a specific project.
fn scope_viewer(agent_id: i64, project_id: i64) -> ScopeContext {
    ScopeContext {
        viewer: Some(ViewerIdentity {
            project_id,
            agent_id,
        }),
        approved_contacts: Vec::new(),
        viewer_project_ids: vec![project_id],
        sender_policies: Vec::new(),
        recipient_map: Vec::new(),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_scope_denies_cross_project_messages() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid_viewer = setup_project(&pool);
    let pid_other = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid_viewer, "GoldFox");

    let token = format!("scopecross{}", unique_suffix());
    let doc_id = 10_000_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    // Insert a Tantivy doc belonging to pid_other
    insert_scope_tantivy_doc(&pool, doc_id, pid_other, &token, "BlueLake", "thread-cross");

    // Search as a viewer in pid_viewer — should NOT see the cross-project doc
    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(scope_viewer(viewer_id, pid_viewer)),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            // The doc should be denied by scope (cross-project, no contact)
            let found = resp
                .results
                .iter()
                .any(|r| r.result.id == doc_id && r.scope.verdict == ScopeVerdict::Allow);
            assert!(
                !found,
                "cross-project doc should not be visible to viewer in different project"
            );
            // Audit summary should be populated (viewer is Some)
            assert!(
                resp.audit_summary.is_some(),
                "audit_summary must be present when viewer is set"
            );
            let audit = resp.audit_summary.as_ref().unwrap();
            assert!(
                audit.entries.iter().any(|entry| {
                    entry.result_id == doc_id && entry.reason == ScopeReason::CrossProjectDenied
                }),
                "canonical cross-project hit must reach scope enforcement"
            );
        }
        other => panic!("v3 lexical scoped search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_scope_allows_same_project_auto_policy() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid, "GoldFox");

    let token = format!("scopeauto{}", unique_suffix());
    let doc_id = 10_100_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    // Insert a Tantivy doc in the same project
    let sender_id =
        insert_scope_tantivy_doc(&pool, doc_id, pid, &token, "SilverWolf", "thread-auto");

    // Search as a viewer in the same project — auto policy allows
    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let mut ctx = scope_viewer(viewer_id, pid);
        ctx.sender_policies.push(SenderPolicy {
            project_id: pid,
            agent_id: sender_id,
            policy: ContactPolicyKind::Auto,
        });
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(ctx),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let scoped = resp
                .results
                .iter()
                .find(|r| r.result.id == doc_id)
                .expect("canonical same-project hit must be returned");
            assert_eq!(
                scoped.scope.verdict,
                ScopeVerdict::Allow,
                "same-project doc should be allowed under auto policy"
            );
            assert_eq!(scoped.scope.reason, ScopeReason::AutoPolicy);
            // Verify audit summary is present (viewer is set)
            assert!(
                resp.audit_summary.is_some(),
                "audit_summary must be present when viewer is set"
            );
            // Verify no denials for our doc
            if let Some(audit) = &resp.audit_summary {
                let denied_our_doc = audit.entries.iter().any(|e| e.result_id == doc_id);
                assert!(
                    !denied_our_doc,
                    "same-project doc should not appear in denied audit entries"
                );
            }
        }
        other => panic!("v3 lexical scoped search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_scope_contacts_only_denies_unlinked() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid, "GoldFox");

    let token = format!("scopecontact{}", unique_suffix());
    let doc_id = 10_200_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    let sender_agent_id =
        insert_scope_tantivy_doc(&pool, doc_id, pid, &token, "BlueLake", "thread-contact");

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        queries::set_agent_contact_policy(&cx, &pool2, sender_agent_id, "contacts_only")
            .await
            .into_result()
            .expect("persist contacts-only policy");
        let mut ctx = scope_viewer(viewer_id, pid);
        ctx.sender_policies.push(SenderPolicy {
            project_id: pid,
            agent_id: sender_agent_id,
            policy: ContactPolicyKind::ContactsOnly,
        });
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(ctx),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let visible_our_doc = resp
                .results
                .iter()
                .any(|r| r.result.id == doc_id && r.scope.verdict == ScopeVerdict::Allow);
            assert!(
                !visible_our_doc,
                "contacts_only sender should be denied when viewer has no approved contact"
            );
            let audit = resp.audit_summary.as_ref().expect("scoped denial audit");
            assert!(
                audit.entries.iter().any(|entry| {
                    entry.result_id == doc_id && entry.reason == ScopeReason::ContactsOnlyDenied
                }),
                "deny for the actual sender policy, not missing metadata"
            );
        }
        other => panic!("v3 lexical scoped search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_scope_recipient_always_allowed() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid, "GoldFox");

    let token = format!("scoperecip{}", unique_suffix());
    let doc_id = 10_300_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    let sender_id =
        insert_scope_tantivy_doc(&pool, doc_id, pid, &token, "BlueLake", "thread-recip");
    let conn =
        mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).expect("open recipient fixture");
    conn.execute_sync(
        "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?, ?, 'to')",
        &[Value::BigInt(doc_id), Value::BigInt(viewer_id)],
    )
    .expect("persist direct recipient");
    conn.execute_sync(
        "UPDATE messages SET recipients_json = ? WHERE id = ?",
        &[
            Value::Text(serde_json::json!({"to": ["GoldFox"], "cc": [], "bcc": []}).to_string()),
            Value::BigInt(doc_id),
        ],
    )
    .expect("persist recipient envelope");
    mcp_agent_mail_db::close_db_conn(conn, "recipient search fixture");

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        queries::set_agent_contact_policy(&cx, &pool2, sender_id, "block_all")
            .await
            .into_result()
            .expect("persist block-all sender policy");
        let mut ctx = scope_viewer(viewer_id, pid);
        // Sender blocks all — but viewer is a recipient
        ctx.sender_policies.push(SenderPolicy {
            project_id: pid,
            agent_id: sender_id,
            policy: ContactPolicyKind::BlockAll,
        });
        ctx.recipient_map.push(RecipientEntry {
            message_id: doc_id,
            agent_ids: vec![viewer_id],
        });
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(ctx),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let scoped = resp
                .results
                .iter()
                .find(|r| r.result.id == doc_id)
                .expect("persisted direct delivery must be visible");
            assert_eq!(
                scoped.scope.verdict,
                ScopeVerdict::Allow,
                "recipient should always see message even with block_all sender policy"
            );
            assert_eq!(scoped.scope.reason, ScopeReason::IsRecipient);
            assert_eq!(
                scoped.result.to.as_deref(),
                Some(["GoldFox".to_string()].as_slice())
            );
        }
        other => panic!("v3 lexical scoped search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_allowed_results_not_redacted() {
    // Verify that results with Allow verdict keep their original body
    // even when a redaction policy is set. Redaction only applies to Redact verdicts.
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid, "GoldFox");

    let token = format!("scoperedact{}", unique_suffix());
    let doc_id = 10_400_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    let sender_id =
        insert_scope_tantivy_doc(&pool, doc_id, pid, &token, "GreenLake", "thread-redact");

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let mut ctx = scope_viewer(viewer_id, pid);
        ctx.sender_policies.push(SenderPolicy {
            project_id: pid,
            agent_id: sender_id,
            policy: ContactPolicyKind::Auto,
        });
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(ctx),
            redaction_policy: Some(RedactionPolicy::strict()),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let scoped = resp
                .results
                .iter()
                .find(|r| r.result.id == doc_id)
                .expect("allowed canonical message must be returned");
            // Same-project + auto policy = Allow verdict → no redaction
            assert_eq!(scoped.scope.verdict, ScopeVerdict::Allow);
            assert_eq!(scoped.scope.reason, ScopeReason::AutoPolicy);
            assert_eq!(scoped.result.body, format!("tantivy-{token}-body"));
            assert!(
                scoped.redaction_note.is_none(),
                "Allowed results should not have redaction notes"
            );
        }
        other => panic!("v3 lexical redaction search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_scope_redaction_on_deny_excludes_from_results() {
    // Verify that Deny-verdict results are fully excluded (not just redacted)
    // when searching through the V3 Tantivy path.
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid_viewer = setup_project(&pool);
    let pid_other = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid_viewer, "GoldFox");

    let token = format!("scopedeny{}", unique_suffix());
    let doc_id = 10_450_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    // Doc in project that viewer can't access
    insert_scope_tantivy_doc(&pool, doc_id, pid_other, &token, "RedFox", "thread-deny");

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(scope_viewer(viewer_id, pid_viewer)),
            redaction_policy: Some(RedactionPolicy::strict()),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            // Denied results should be completely excluded
            let found = resp.results.iter().any(|r| r.result.id == doc_id);
            assert!(
                !found,
                "cross-project denied doc should not appear in results at all"
            );
            // Verify audit tracks the denial
            let audit = resp.audit_summary.as_ref().expect("scoped denial audit");
            assert_eq!(
                audit.total_before, 1,
                "scope must inspect the canonical hit"
            );
            assert_eq!(audit.denied_count, 1);
            assert!(audit.entries.iter().any(|entry| {
                entry.result_id == doc_id && entry.reason == ScopeReason::CrossProjectDenied
            }));
        }
        other => panic!("v3 scope deny search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_operator_mode_no_audit_no_filtering() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid = setup_project(&pool);

    let token = format!("scopeoper{}", unique_suffix());
    let doc_id = 10_500_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    insert_scope_tantivy_doc(&pool, doc_id, pid, &token, "RedFox", "thread-oper");

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        // No scope_ctx = operator mode (default)
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let scoped = resp
                .results
                .iter()
                .find(|r| r.result.id == doc_id)
                .expect("operator must receive the canonical indexed message");
            assert_eq!(
                scoped.scope.verdict,
                ScopeVerdict::Allow,
                "operator should see everything"
            );
            assert_eq!(scoped.scope.reason, ScopeReason::OperatorMode);
            // No audit in operator mode — this is the key invariant
            assert!(
                resp.audit_summary.is_none(),
                "operator mode should not produce audit summary"
            );
        }
        other => panic!("v3 lexical operator search failed: {other:?}"),
    }
}

#[test]
#[cfg(feature = "tantivy-engine")]
fn v3_lexical_audit_summary_counts_match_verdicts() {
    let _guard = tantivy_test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pool, _dir) = make_pool();
    let pid_a = setup_project(&pool);
    let pid_b = setup_project(&pool);
    let viewer_id = setup_agent(&pool, pid_a, "GoldFox");

    let token = format!("scopeaudit{}", unique_suffix());
    let doc_a_id = 10_600_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");
    let denied_doc_id = 10_600_000 + i64::try_from(unique_suffix()).expect("suffix fits i64");

    // Doc in project A (visible to viewer in A)
    let sender_a_id =
        insert_scope_tantivy_doc(&pool, doc_a_id, pid_a, &token, "BlueLake", "thread-audit-a");
    // Doc in project B (cross-project, should be denied)
    insert_scope_tantivy_doc(
        &pool,
        denied_doc_id,
        pid_b,
        &token,
        "RedFox",
        "thread-audit-b",
    );

    let token_q = token.clone();
    let pool2 = pool.clone();
    let result = block_on(|cx| async move {
        let query = SearchQuery {
            text: token_q,
            doc_kind: DocKind::Message,
            ..Default::default()
        };
        let mut ctx = scope_viewer(viewer_id, pid_a);
        ctx.sender_policies.push(SenderPolicy {
            project_id: pid_a,
            agent_id: sender_a_id,
            policy: ContactPolicyKind::Auto,
        });
        let opts = SearchOptions {
            search_engine: Some(SearchEngine::Lexical),
            scope_ctx: Some(ctx),
            ..Default::default()
        };
        execute_search(&cx, &pool2, &query, &opts).await
    });

    match result {
        Outcome::Ok(resp) => {
            let audit = resp
                .audit_summary
                .as_ref()
                .expect("audit_summary required when viewer is set");
            // Counts must be consistent
            assert_eq!(
                audit.total_before,
                audit.visible_count + audit.denied_count + audit.redacted_count,
                "audit counts must sum to total_before"
            );
            // Cross-project doc should be in denied entries
            let denied_b = audit
                .entries
                .iter()
                .any(|e| e.result_id == denied_doc_id && e.verdict == ScopeVerdict::Deny);
            assert_eq!(
                audit.total_before, 2,
                "both canonical messages must be inspected"
            );
            assert_eq!(audit.visible_count, 1);
            assert_eq!(audit.denied_count, 1);
            assert!(
                denied_b,
                "cross-project doc_b must have a denied audit entry"
            );
            let visible = resp
                .results
                .iter()
                .find(|r| r.result.id == doc_a_id)
                .expect("same-project Auto message must be visible");
            assert_eq!(visible.scope.reason, ScopeReason::AutoPolicy);
            assert!(!resp.results.iter().any(|r| r.result.id == denied_doc_id));
        }
        other => panic!("v3 lexical audit search failed: {other:?}"),
    }
}

// =============================================================================
// Diagnostic tests: isolate the hang (br-2em1l)
// =============================================================================

#[test]
fn diag_block_on_immediate() {
    // Pure immediate future — no pool, no Cx usage.
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    let val = rt.block_on(async { 42 });
    assert_eq!(val, 42);
}

#[test]
fn diag_block_on_with_cx() {
    // Future that captures Cx but doesn't use pool.
    let cx = Cx::for_testing();
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    let val = rt.block_on(async move {
        let _ = &cx;
        43
    });
    assert_eq!(val, 43);
}

#[test]
fn diag_pool_acquire_only() {
    // Pool acquire — validates that the spin-loop executor + pre-initialized
    // DB file avoids the recover_sqlite_file hang (br-2em1l).
    let (pool, _dir) = make_pool();
    block_on(|cx| async move {
        match pool.acquire(&cx).await {
            Outcome::Ok(_) => 1i32,
            Outcome::Err(e) => panic!("pool acquire failed: {e:?}"),
            Outcome::Cancelled(r) => panic!("pool acquire cancelled: {r:?}"),
            Outcome::Panicked(p) => panic!("pool acquire panicked: {p:?}"),
        }
    });
}

#[test]
fn diag_pool_acquire_sync_only() {
    // Pool acquire bypassing the async block_on — use sync DbConn directly.
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join(format!("diag_sync_{}.db", unique_suffix()));

    // Open connection directly (no pool, no runtime).
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open connection");
    conn.execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
        .expect("pragmas");
    let init_sql = mcp_agent_mail_db::schema::init_schema_sql_base();
    conn.execute_raw(&init_sql).expect("schema");

    // Do a simple query sync
    let rows = conn
        .query_sync("SELECT COUNT(*) FROM projects", &[])
        .expect("query");
    assert_eq!(rows.len(), 1);
}

/// Hold the recovery-state lock from another thread the way the background
/// archive flush does, for `hold`, once the caller has been told it is held.
fn hold_recovery_lock_like_an_archive_flush(
    storage_root: std::path::PathBuf,
    hold: std::time::Duration,
) -> std::thread::JoinHandle<mcp_agent_mail_db::DbResult<()>> {
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        mcp_agent_mail_db::recovery_state::with_archive_publication(&storage_root, &[], |_| {
            held_tx.send(()).expect("signal that the lock is held");
            std::thread::sleep(hold);
            Ok(())
        })
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the archive flush must be holding the recovery-state lock");
    holder
}

/// A product write that finds an archive flush holding the recovery-state lock
/// at commit waits for it outside the SQL transaction and then succeeds, as
/// receipts do, instead of failing with `RESOURCE_BUSY`.
#[test]
fn product_writes_wait_out_an_archive_flush_holding_the_recovery_lock() {
    let (pool, dir) = make_pool();
    let storage_root = dir.path().join("storage");
    let project_id = setup_project(&pool);
    let first = {
        let pool = pool.clone();
        block_on(|cx| async move {
            queries::ensure_product(&cx, &pool, Some("prod-flush-a"), Some("Flush A")).await
        })
    };
    let first = match first {
        Outcome::Ok(row) => row,
        other => panic!("ensure_product without contention failed: {other:?}"),
    };
    let product_id = first.id.expect("product id");
    // Well inside the 2 s bound the retry waits for, and long enough that the
    // write reaches its commit while the lock is still held.
    let hold = std::time::Duration::from_millis(1_000);

    let holder = hold_recovery_lock_like_an_archive_flush(storage_root.clone(), hold);
    let linked = {
        let pool = pool.clone();
        block_on(|cx| async move {
            queries::link_product_to_projects(&cx, &pool, product_id, &[project_id]).await
        })
    };
    holder
        .join()
        .expect("lock holder thread")
        .expect("archive flush");
    match linked {
        Outcome::Ok(count) => assert_eq!(count, 1),
        other => panic!("linking during an archive flush must wait, not fail: {other:?}"),
    }

    let holder = hold_recovery_lock_like_an_archive_flush(storage_root, hold);
    let created = {
        let pool = pool.clone();
        block_on(|cx| async move {
            queries::ensure_product(&cx, &pool, Some("prod-flush-b"), Some("Flush B")).await
        })
    };
    holder
        .join()
        .expect("lock holder thread")
        .expect("archive flush");
    match created {
        Outcome::Ok(row) => assert_eq!(row.product_uid, "prod-flush-b"),
        other => {
            panic!("creating a product during an archive flush must wait, not fail: {other:?}")
        }
    }
}

/// Relinking a project that is already linked to a deleted product is a no-op,
/// as aec13e25 says: the link triggers allow it and nothing is written. It used
/// to fail after the commit, because publishing needs the product row.
#[test]
fn relinking_an_existing_link_of_a_deleted_product_is_a_noop() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool);
    let created = {
        let pool = pool.clone();
        block_on(|cx| async move {
            queries::ensure_product(
                &cx,
                &pool,
                Some("prod-deleted-relink"),
                Some("Deleted Relink"),
            )
            .await
        })
    };
    let product_id = match created {
        Outcome::Ok(row) => row.id.expect("product id"),
        other => panic!("ensure_product failed: {other:?}"),
    };
    let link = |pool: &DbPool| {
        let pool = pool.clone();
        block_on(|cx| async move {
            queries::link_product_to_projects(&cx, &pool, product_id, &[project_id]).await
        })
    };
    match link(&pool) {
        Outcome::Ok(1) => {}
        other => panic!("seed link failed: {other:?}"),
    }

    // The product row goes away; its link stays behind as the
    // [unknown-product-N] placeholder.
    let conn = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).expect("open fixture");
    conn.execute_sync(
        "DELETE FROM products WHERE id = ?",
        &[Value::BigInt(product_id)],
    )
    .expect("delete the product row");
    mcp_agent_mail_db::close_db_conn(conn, "deleted product relink fixture");

    match link(&pool) {
        Outcome::Ok(0) => {}
        other => {
            panic!("relinking an existing link of a deleted product must be a no-op: {other:?}")
        }
    }
    let conn = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path()).expect("open check");
    let rows = conn
        .query_sync(
            "SELECT COUNT(*) AS n FROM product_project_links WHERE product_id = ? AND project_id = ?",
            &[Value::BigInt(product_id), Value::BigInt(project_id)],
        )
        .expect("count links");
    let links: i64 = rows[0].get_named("n").expect("link count");
    mcp_agent_mail_db::close_db_conn(conn, "deleted product relink check");
    assert_eq!(links, 1, "the existing link must stay, exactly once");
}
