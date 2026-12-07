//! Schema invariant regression and deterministic stateful coverage.
//!
//! The normal tests keep the sequence small and replayable.  Set
//! `AM_SCHEMA_INVARIANT_ARTIFACT_DIR=/tmp/am-schema-invariants` to persist
//! JSON traces with replay commands for each seed.

#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::uninlined_format_args
)]

use crate::common;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use asupersync::{Cx, Outcome};
use mcp_agent_mail_db::invariants::{
    SCHEMA_INVARIANT_REPLAY_COMMAND, SchemaInvariantKind, check_schema_invariants,
    check_schema_invariants_conn,
};
use mcp_agent_mail_db::{
    DbConn, DbError, DbPool, DbPoolConfig, open_sqlite_file_with_recovery, queries,
};
use serde_json::json;
use sqlmodel_core::Value;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct MessageRef {
    recipient_id: i64,
    message_id: i64,
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_field_names)]
struct ReservationRef {
    project_id: i64,
    agent_id: i64,
    reservation_id: i64,
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_field_names)]
struct ContactRef {
    from_project_id: i64,
    from_agent_id: i64,
    to_project_id: i64,
    to_agent_id: i64,
}

#[derive(Debug)]
struct StatefulCorpus {
    projects: Vec<i64>,
    agents_by_project: Vec<Vec<i64>>,
    messages: Vec<MessageRef>,
    reservations: Vec<ReservationRef>,
    contacts: Vec<ContactRef>,
    products: Vec<i64>,
}

#[derive(Debug, Clone, Copy)]
struct Lcg(u64);

impl Lcg {
    const fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "cannot select from empty collection");
        (self.next() as usize) % len
    }
}

fn unique_suffix() -> u64 {
    COUNTER.fetch_add(1, Ordering::Relaxed)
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
        .join(format!("schema_invariants_{}.db", unique_suffix()));

    let init_conn = DbConn::open_file(db_path.display().to_string())
        .expect("open connection for schema invariant test pool");
    init_conn
        .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_BASE_SQL)
        .expect("apply init PRAGMAs");
    let cx = Cx::for_testing();
    match common::spin_poll(mcp_agent_mail_db::schema::migrate_to_latest_base(
        &cx, &init_conn,
    )) {
        Outcome::Ok(_) => {}
        other => panic!("schema invariant test pool migration failed: {other:?}"),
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
    let pool = DbPool::new(&config).expect("create schema invariant test pool");
    (pool, dir)
}

fn fresh_conn(pool: &DbPool) -> DbConn {
    open_sqlite_file_with_recovery(pool.sqlite_path()).expect("open fresh sqlite connection")
}

fn allow_corruption_fixture(conn: &DbConn) {
    conn.execute_raw("PRAGMA foreign_keys = OFF")
        .expect("disable foreign keys for intentional corruption fixture");
}

fn expect_outcome<T>(outcome: Outcome<T, DbError>, context: &str) -> T {
    match outcome {
        Outcome::Ok(value) => value,
        Outcome::Err(error) => panic!("{context} failed: {error:?}"),
        Outcome::Cancelled(reason) => panic!("{context} cancelled: {reason:?}"),
        Outcome::Panicked(panic) => panic!("{context} panicked: {panic:?}"),
    }
}

#[test]
fn seeded_single_connection_pool_commits_autocommit_ddl() {
    let dir = tempfile::tempdir().expect("private mailbox");
    let db_path = dir.path().join("mailbox.sqlite3");
    let project = dir.path().join("project");
    fs::create_dir(&project).expect("create project");
    let pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", db_path.display()),
        storage_root: Some(dir.path().join("archive")),
        min_connections: 1,
        max_connections: 1,
        ..Default::default()
    })
    .expect("start the single-connection pool");

    let reservation_id = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
        &[("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")],
        || {
            let pool = &pool;
            let project = &project;
            block_on(|cx| async move {
                let project_id = expect_outcome(
                    queries::ensure_project(&cx, pool, project.to_str().expect("project path"))
                        .await,
                    "ensure project",
                )
                .id
                .expect("project ID");
                let agent_id = expect_outcome(
                    queries::register_agent(
                        &cx,
                        pool,
                        project_id,
                        "GreenLake",
                        "test",
                        "test",
                        None,
                        None,
                        None,
                    )
                    .await,
                    "register agent",
                )
                .id
                .expect("agent ID");
                let reservations = expect_outcome(
                    queries::create_file_reservations(
                        &cx,
                        pool,
                        project_id,
                        agent_id,
                        &["src/sample.rs"],
                        3600,
                        true,
                        "DDL test",
                    )
                    .await,
                    "create reservation",
                );
                assert_eq!(reservations.len(), 1);
                let reservation_id = reservations[0].id.expect("created reservation ID");

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(conn) => conn,
                    Outcome::Err(error) => panic!("acquire seeded pool connection: {error}"),
                    _ => panic!("seeded pool acquisition did not complete"),
                };
                conn.execute_raw("ALTER TABLE messages RENAME TO retained_messages")
                    .expect("commit pooled autocommit ALTER after seeding");
                let rows = conn
                    .query_sync("SELECT id FROM file_reservations", &[])
                    .expect("read after commit");
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].get_as::<i64>(0).unwrap(), reservation_id);
                conn.execute_raw("ALTER TABLE retained_messages RENAME TO restored_messages")
                    .expect("commit pooled autocommit ALTER after SELECT");
                reservation_id
            })
        },
    );
    let reopened = fresh_conn(&pool);
    assert_eq!(
        reopened
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'restored_messages'",
                &[],
            )
            .expect("reopen must see the committed schema")
            .len(),
        1
    );
    let rows = reopened
        .query_sync("SELECT id, path_pattern FROM file_reservations", &[])
        .expect("reopen must see the reservation");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get_as::<i64>(0).unwrap(), reservation_id);
    assert_eq!(rows[0].get_as::<String>(1).unwrap(), "src/sample.rs");
}

fn setup_project(pool: &DbPool, seed: u64, idx: usize) -> i64 {
    let pool = pool.clone();
    block_on(|cx| async move {
        let key = format!("/tmp/schema-invariants/{seed}/{idx}/{}", unique_suffix());
        expect_outcome(
            queries::ensure_project(&cx, &pool, &key).await,
            "ensure_project",
        )
        .id
        .expect("project id")
    })
}

fn setup_agent(pool: &DbPool, project_id: i64, name: &str) -> i64 {
    let pool = pool.clone();
    let name = name.to_string();
    block_on(|cx| async move {
        expect_outcome(
            queries::register_agent(
                &cx,
                &pool,
                project_id,
                &name,
                "schema-invariant-test",
                "test-model",
                Some("schema invariant deterministic harness"),
                None,
                None,
            )
            .await,
            "register_agent",
        )
        .id
        .expect("agent id")
    })
}

fn send_msg(
    pool: &DbPool,
    project_id: i64,
    sender_id: i64,
    recipient_id: i64,
    subject: &str,
    thread_id: Option<&str>,
    ack_required: bool,
) -> i64 {
    let pool = pool.clone();
    let subject = subject.to_string();
    let thread_id = thread_id.map(String::from);
    block_on(|cx| async move {
        expect_outcome(
            queries::create_message_with_recipients(
                &cx,
                &pool,
                project_id,
                sender_id,
                &subject,
                "schema invariant body",
                thread_id.as_deref(),
                "normal",
                ack_required,
                "[]",
                &[(recipient_id, "to")],
            )
            .await,
            "create_message_with_recipients",
        )
        .id
        .expect("message id")
    })
}

fn mark_read(pool: &DbPool, recipient_id: i64, message_id: i64) {
    let pool = pool.clone();
    block_on(|cx| async move {
        expect_outcome(
            queries::mark_message_read(&cx, &pool, recipient_id, message_id).await,
            "mark_message_read",
        );
    });
}

fn acknowledge(pool: &DbPool, recipient_id: i64, message_id: i64) {
    let pool = pool.clone();
    block_on(|cx| async move {
        expect_outcome(
            queries::acknowledge_message(&cx, &pool, recipient_id, message_id).await,
            "acknowledge_message",
        );
    });
}

fn create_reservation(pool: &DbPool, project_id: i64, agent_id: i64, path: &str) -> i64 {
    let pool = pool.clone();
    let path = path.to_string();
    block_on(|cx| async move {
        let paths = [path.as_str()];
        let rows = expect_outcome(
            queries::create_file_reservations(
                &cx,
                &pool,
                project_id,
                agent_id,
                &paths,
                900,
                true,
                "schema invariant deterministic harness",
            )
            .await,
            "create_file_reservations",
        );
        rows.first().and_then(|row| row.id).expect("reservation id")
    })
}

fn release_reservation(pool: &DbPool, reservation: ReservationRef) {
    let pool = pool.clone();
    block_on(|cx| async move {
        let ids = [reservation.reservation_id];
        expect_outcome(
            queries::release_reservations(
                &cx,
                &pool,
                reservation.project_id,
                reservation.agent_id,
                None,
                Some(&ids),
            )
            .await,
            "release_reservations",
        );
    });
}

fn request_contact(pool: &DbPool, contact: ContactRef, step: usize) {
    let pool = pool.clone();
    block_on(|cx| async move {
        expect_outcome(
            queries::request_contact(
                &cx,
                &pool,
                contact.from_project_id,
                contact.from_agent_id,
                contact.to_project_id,
                contact.to_agent_id,
                &format!("schema invariant contact step {step}"),
                900,
            )
            .await,
            "request_contact",
        );
    });
}

fn respond_contact(pool: &DbPool, contact: ContactRef, accept: bool) {
    let pool = pool.clone();
    block_on(|cx| async move {
        expect_outcome(
            queries::respond_contact(
                &cx,
                &pool,
                contact.from_project_id,
                contact.from_agent_id,
                contact.to_project_id,
                contact.to_agent_id,
                accept,
                900,
            )
            .await,
            "respond_contact",
        );
    });
}

fn ensure_product_link(pool: &DbPool, uid: &str, project_id: i64) -> i64 {
    let pool = pool.clone();
    let uid = uid.to_string();
    block_on(|cx| async move {
        let product = expect_outcome(
            queries::ensure_product(&cx, &pool, Some(&uid), Some(&uid)).await,
            "ensure_product",
        );
        let product_id = product.id.expect("product id");
        expect_outcome(
            queries::link_product_to_projects(&cx, &pool, product_id, &[project_id]).await,
            "link_product_to_projects",
        );
        product_id
    })
}

fn invariant_failure(pool: &DbPool, context: &str) -> Option<String> {
    let conn = fresh_conn(pool);
    match check_schema_invariants_conn(&conn) {
        Ok(report) if report.is_healthy() => None,
        Ok(report) => Some(format!(
            "{context}: schema invariant findings={:?}; replay={}",
            report.findings, SCHEMA_INVARIANT_REPLAY_COMMAND
        )),
        Err(error) => Some(format!(
            "{context}: schema invariant check failed: {error:?}; replay={}",
            SCHEMA_INVARIANT_REPLAY_COMMAND
        )),
    }
}

fn assert_invariants_clean(pool: &DbPool, context: &str) {
    if let Some(failure) = invariant_failure(pool, context) {
        panic!("{failure}");
    }
}

fn write_sequence_artifact(seed: u64, steps: &[String], failure: Option<&str>) {
    let Ok(dir) = std::env::var("AM_SCHEMA_INVARIANT_ARTIFACT_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    fs::create_dir_all(&dir).expect("create schema invariant artifact dir");
    let path = dir.join(format!("schema-invariants-seed-{seed}.json"));
    let payload = json!({
        "seed": seed,
        "op_count": steps.len(),
        "replay_command": SCHEMA_INVARIANT_REPLAY_COMMAND,
        "steps": steps,
        "failure": failure,
    });
    let bytes = serde_json::to_vec_pretty(&payload).expect("serialize schema invariant artifact");
    fs::write(path, bytes).expect("write schema invariant artifact");
}

fn seed_stateful_corpus(pool: &DbPool, seed: u64) -> StatefulCorpus {
    let agent_names = ["RedFox", "BlueLake", "GoldHawk"];
    let mut projects = Vec::new();
    let mut agents_by_project = Vec::new();
    for project_idx in 0..2 {
        let project_id = setup_project(pool, seed, project_idx);
        let agents = agent_names
            .iter()
            .map(|name| setup_agent(pool, project_id, name))
            .collect();
        projects.push(project_id);
        agents_by_project.push(agents);
    }

    StatefulCorpus {
        projects,
        agents_by_project,
        messages: Vec::new(),
        reservations: Vec::new(),
        contacts: Vec::new(),
        products: Vec::new(),
    }
}

fn run_stateful_sequence(seed: u64, op_count: usize) {
    let (pool, _dir) = make_pool();
    let mut rng = Lcg(seed);
    let mut steps = Vec::new();
    let mut corpus = seed_stateful_corpus(&pool, seed);
    assert_invariants_clean(&pool, &format!("seed {seed} after corpus seed"));

    for step in 0..op_count {
        let op = rng.next() % 8;
        let description = match op {
            0 => {
                let project_idx = rng.index(corpus.projects.len());
                let agents = &corpus.agents_by_project[project_idx];
                let sender_idx = rng.index(agents.len());
                let mut recipient_idx = rng.index(agents.len());
                if recipient_idx == sender_idx {
                    recipient_idx = (recipient_idx + 1) % agents.len();
                }
                let subject = format!("schema invariant seed {seed} step {step}");
                let thread = format!("schema-thread-{seed}-{}", rng.next() % 5);
                let message_id = send_msg(
                    &pool,
                    corpus.projects[project_idx],
                    agents[sender_idx],
                    agents[recipient_idx],
                    &subject,
                    Some(&thread),
                    rng.next().is_multiple_of(2),
                );
                corpus.messages.push(MessageRef {
                    recipient_id: agents[recipient_idx],
                    message_id,
                });
                format!("send_msg project_idx={project_idx} message_id={message_id}")
            }
            1 => {
                if corpus.messages.is_empty() {
                    "mark_read skipped=no_messages".to_string()
                } else {
                    let message = corpus.messages[rng.index(corpus.messages.len())];
                    mark_read(&pool, message.recipient_id, message.message_id);
                    format!("mark_read message_id={}", message.message_id)
                }
            }
            2 => {
                if corpus.messages.is_empty() {
                    "acknowledge skipped=no_messages".to_string()
                } else {
                    let message = corpus.messages[rng.index(corpus.messages.len())];
                    acknowledge(&pool, message.recipient_id, message.message_id);
                    format!("acknowledge message_id={}", message.message_id)
                }
            }
            3 => {
                let project_idx = rng.index(corpus.projects.len());
                let agents = &corpus.agents_by_project[project_idx];
                let agent_id = agents[rng.index(agents.len())];
                let path = format!("src/schema_invariant_seed_{seed}_step_{step}.rs");
                let reservation_id =
                    create_reservation(&pool, corpus.projects[project_idx], agent_id, &path);
                corpus.reservations.push(ReservationRef {
                    project_id: corpus.projects[project_idx],
                    agent_id,
                    reservation_id,
                });
                format!("create_reservation reservation_id={reservation_id}")
            }
            4 => {
                if corpus.reservations.is_empty() {
                    "release_reservation skipped=no_reservations".to_string()
                } else {
                    let reservation = corpus.reservations[rng.index(corpus.reservations.len())];
                    release_reservation(&pool, reservation);
                    format!(
                        "release_reservation reservation_id={}",
                        reservation.reservation_id
                    )
                }
            }
            5 => {
                let from_project_idx = rng.index(corpus.projects.len());
                let to_project_idx = (from_project_idx + 1) % corpus.projects.len();
                let from_agents = &corpus.agents_by_project[from_project_idx];
                let to_agents = &corpus.agents_by_project[to_project_idx];
                let contact = ContactRef {
                    from_project_id: corpus.projects[from_project_idx],
                    from_agent_id: from_agents[rng.index(from_agents.len())],
                    to_project_id: corpus.projects[to_project_idx],
                    to_agent_id: to_agents[rng.index(to_agents.len())],
                };
                request_contact(&pool, contact, step);
                corpus.contacts.push(contact);
                format!(
                    "request_contact from_agent={} to_agent={}",
                    contact.from_agent_id, contact.to_agent_id
                )
            }
            6 => {
                if corpus.contacts.is_empty() {
                    "respond_contact skipped=no_contacts".to_string()
                } else {
                    let contact = corpus.contacts[rng.index(corpus.contacts.len())];
                    let accept = rng.next().is_multiple_of(2);
                    respond_contact(&pool, contact, accept);
                    format!("respond_contact accept={accept}")
                }
            }
            7 => {
                let project_idx = rng.index(corpus.projects.len());
                let uid = format!("schema-seed-{seed}-step-{step}-{}", rng.next() % 10_000);
                let product_id = ensure_product_link(&pool, &uid, corpus.projects[project_idx]);
                corpus.products.push(product_id);
                format!("ensure_product_link product_id={product_id}")
            }
            _ => unreachable!("op modulo covers all cases"),
        };
        steps.push(description);
        if let Some(failure) = invariant_failure(&pool, &format!("seed {seed} step {step}")) {
            write_sequence_artifact(seed, &steps, Some(&failure));
            panic!("{failure}");
        }
    }

    write_sequence_artifact(seed, &steps, None);
}

#[test]
fn schema_invariants_report_clean_database_is_healthy() {
    let (pool, _dir) = make_pool();
    let report = block_on(|cx| async move {
        expect_outcome(
            check_schema_invariants(&cx, &pool).await,
            "check_schema_invariants",
        )
    });

    assert!(report.is_healthy(), "clean database should be healthy");
    assert!(
        report
            .checked_scopes
            .iter()
            .any(|scope| scope == "build_slots:file_backed_external"),
        "DB invariant scope should explicitly mark file-backed build slots as external"
    );
    assert!(
        report.table_counts.contains_key("message_recipients"),
        "report should include message_recipient table counts"
    );
}

#[test]
fn schema_invariants_detect_orphaned_message_recipient_startup_repair_class() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool, 100, 0);
    let sender_id = setup_agent(&pool, project_id, "RedFox");
    let recipient_id = setup_agent(&pool, project_id, "BlueLake");
    let orphaned_message_id = send_msg(
        &pool,
        project_id,
        sender_id,
        recipient_id,
        "orphaned parent regression",
        Some("orphaned-parent"),
        false,
    );
    let valid_message_id = send_msg(
        &pool,
        project_id,
        sender_id,
        recipient_id,
        "orphaned recipient regression",
        Some("orphaned-agent"),
        true,
    );

    let conn = fresh_conn(&pool);
    allow_corruption_fixture(&conn);
    conn.execute_raw("DROP TRIGGER IF EXISTS trg_messages_cascade_recipients")
        .expect("drop message cascade trigger for corruption fixture");
    conn.execute_sync(
        "DELETE FROM messages WHERE id = ?",
        &[Value::BigInt(orphaned_message_id)],
    )
    .expect("delete parent message while preserving recipient row");
    conn.execute_sync(
        "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) \
         VALUES (?, ?, 'to', NULL, NULL)",
        &[Value::BigInt(valid_message_id), Value::BigInt(990_001)],
    )
    .expect("insert missing-agent recipient row");
    conn.execute_sync(
        "INSERT OR IGNORE INTO inbox_stats \
         (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
         VALUES (?, 1, 1, 0, 1)",
        &[Value::BigInt(990_001)],
    )
    .expect("insert missing-agent inbox stats row");

    let report = check_schema_invariants_conn(&conn).expect("check invariants");
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanMessageRecipientMessage),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanMessageRecipientAgent),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanInboxStatsAgent),
        1
    );
}

#[test]
fn schema_invariants_detect_ack_before_read_and_bad_reservation_ttl() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool, 200, 0);
    let sender_id = setup_agent(&pool, project_id, "RedFox");
    let recipient_id = setup_agent(&pool, project_id, "BlueLake");
    let message_id = send_msg(
        &pool,
        project_id,
        sender_id,
        recipient_id,
        "timestamp drift regression",
        Some("timestamp-drift"),
        true,
    );
    let reservation_id = create_reservation(
        &pool,
        project_id,
        sender_id,
        "src/schema_invariant_bad_ttl.rs",
    );

    let conn = fresh_conn(&pool);
    allow_corruption_fixture(&conn);
    // br-orjjt: SET and composite-key WHERE placeholders must retain their
    // original binding order. Keep both the affected-row assertion and the
    // invariant checks below so a zero-row update cannot silently pass.
    let drift_rows = conn
        .execute_sync(
            "UPDATE message_recipients SET read_ts = ?, ack_ts = ? \
             WHERE message_id = ? AND agent_id = ?",
            &[
                Value::BigInt(200),
                Value::BigInt(100),
                Value::BigInt(message_id),
                Value::BigInt(recipient_id),
            ],
        )
        .expect("force ack-before-read drift");
    assert_eq!(
        drift_rows, 1,
        "ack-before-read seed must hit the recipient row (message {message_id}, agent {recipient_id})"
    );
    conn.execute_sync(
        "UPDATE file_reservations SET expires_ts = created_ts - 1 WHERE id = ?",
        &[Value::BigInt(reservation_id)],
    )
    .expect("force reservation expiry drift");
    conn.execute_sync(
        "INSERT INTO file_reservation_releases (reservation_id, released_ts) \
         SELECT id, created_ts - 1 FROM file_reservations WHERE id = ?",
        &[Value::BigInt(reservation_id)],
    )
    .expect("force release-before-create drift");
    conn.execute_sync(
        "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (?, ?)",
        &[Value::BigInt(990_002), Value::BigInt(1)],
    )
    .expect("insert orphan release row");

    let report = check_schema_invariants_conn(&conn).expect("check invariants");
    assert_eq!(report.finding_count(SchemaInvariantKind::AckBeforeRead), 1);
    assert_eq!(
        report.finding_count(SchemaInvariantKind::FileReservationExpiryBeforeCreate),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::FileReservationReleaseBeforeCreate),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanFileReservationRelease),
        1
    );
}

#[test]
fn schema_invariants_detect_contact_and_product_link_drift() {
    let (pool, _dir) = make_pool();
    let project_id = setup_project(&pool, 300, 0);
    let agent_id = setup_agent(&pool, project_id, "RedFox");
    let product_id = ensure_product_link(&pool, "schema-product-drift", project_id);
    // Since 8f8ae34f the recovery outbox triggers refuse to write a contact or
    // product link whose endpoints do not exist. Drift therefore arises after
    // a valid write: each link below is written while its endpoint exists, and
    // the endpoint then leaves. Deleting an agent would cascade its contact
    // links away, so the two linked agents move to another project instead.
    let departing_source = setup_agent(&pool, project_id, "BlueLake");
    let departing_target = setup_agent(&pool, project_id, "GreenStone");
    let destination_project = setup_project(&pool, 300, 1);
    let removed_project = setup_project(&pool, 300, 2);
    let removed_product = ensure_product_link(&pool, "schema-product-removed", project_id);

    let conn = fresh_conn(&pool);
    allow_corruption_fixture(&conn);
    conn.execute_sync(
        "INSERT INTO agent_links \
         (a_project_id, a_agent_id, b_project_id, b_agent_id, status, reason, created_ts, updated_ts, expires_ts) \
         VALUES (?, ?, ?, ?, 'pending', 'missing source', 10, 10, NULL)",
        &[
            Value::BigInt(project_id),
            Value::BigInt(departing_source),
            Value::BigInt(project_id),
            Value::BigInt(agent_id),
        ],
    )
    .expect("insert contact link whose source will leave");
    conn.execute_sync(
        "INSERT INTO agent_links \
         (a_project_id, a_agent_id, b_project_id, b_agent_id, status, reason, created_ts, updated_ts, expires_ts) \
         VALUES (?, ?, ?, ?, 'mystery', 'missing target and invalid status', 20, 20, 19)",
        &[
            Value::BigInt(project_id),
            Value::BigInt(agent_id),
            Value::BigInt(project_id),
            Value::BigInt(departing_target),
        ],
    )
    .expect("insert contact link whose target will leave");
    conn.execute_sync(
        "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (?, ?, ?)",
        &[
            Value::BigInt(product_id),
            Value::BigInt(removed_project),
            Value::BigInt(2),
        ],
    )
    .expect("insert product link whose project will be removed");
    conn.execute_sync(
        "UPDATE agents SET project_id = ? WHERE id IN (?, ?)",
        &[
            Value::BigInt(destination_project),
            Value::BigInt(departing_source),
            Value::BigInt(departing_target),
        ],
    )
    .expect("move the linked agents out of the link's project");
    conn.execute_sync(
        "DELETE FROM products WHERE id = ?",
        &[Value::BigInt(removed_product)],
    )
    .expect("remove a linked product");
    conn.execute_sync(
        "DELETE FROM projects WHERE id = ?",
        &[Value::BigInt(removed_project)],
    )
    .expect("remove a linked project");

    let report = check_schema_invariants_conn(&conn).expect("check invariants");
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanAgentLinkSource),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanAgentLinkTarget),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::InvalidAgentLinkStatus),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::AgentLinkExpiryBeforeCreate),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanProductProjectProduct),
        1
    );
    assert_eq!(
        report.finding_count(SchemaInvariantKind::OrphanProductProjectProject),
        1
    );
}

#[test]
fn deterministic_state_sequence_keeps_schema_invariants_healthy() {
    for seed in [
        0x05C0_FFEE_u64,
        0x000A_11CE_u64,
        0x0BAD_C0DE_u64,
        0x0D15_EA5E_u64,
    ] {
        run_stateful_sequence(seed, 24);
    }
}

#[test]
fn recovery_candidate_rejects_each_missing_mailbox_schema_predicate() {
    use mcp_agent_mail_db::{
        CanonicalDbConn, sqlite_recovery_candidate_is_standalone,
        sqlite_recovery_candidate_passes_full_integrity_check,
    };

    // Independent legacy schema fixture: no production signature constant is
    // reused, so dropping a required predicate from the validator is detectable.
    const LEGACY_SCHEMA: &str = "
        CREATE TABLE projects (id INTEGER, slug TEXT, human_key TEXT);
        CREATE TABLE agents (id INTEGER, project_id INTEGER, name TEXT);
        CREATE TABLE messages (
            id INTEGER, project_id INTEGER, sender_id INTEGER,
            subject TEXT, body_md TEXT
        );
        CREATE TABLE message_recipients (
            message_id INTEGER, agent_id INTEGER, kind TEXT
        );";
    let cases = [
        ("projects", None),
        ("agents", None),
        ("messages", None),
        ("message_recipients", None),
        ("projects", Some("id")),
        ("projects", Some("slug")),
        ("projects", Some("human_key")),
        ("agents", Some("id")),
        ("agents", Some("project_id")),
        ("agents", Some("name")),
        ("messages", Some("id")),
        ("messages", Some("project_id")),
        ("messages", Some("sender_id")),
        ("messages", Some("subject")),
        ("messages", Some("body_md")),
        ("message_recipients", Some("message_id")),
        ("message_recipients", Some("agent_id")),
        ("message_recipients", Some("kind")),
    ];

    for (table, column) in cases {
        // Never progressively damage one shared database: every predicate gets
        // its own complete, independently accepted starting image.
        let dir = tempfile::tempdir().expect("fresh schema predicate fixture");
        let path = dir.path().join("candidate.sqlite3");
        let conn = CanonicalDbConn::open_file(path.to_str().expect("UTF-8 fixture path"))
            .expect("open canonical fixture");
        conn.execute_raw(LEGACY_SCHEMA)
            .expect("create legacy schema");
        drop(conn);
        assert!(
            sqlite_recovery_candidate_passes_full_integrity_check(&path)
                .expect("complete schema probe"),
            "complete fixture must pass before changing {table}.{column:?}"
        );

        let (rename, restore) = column.map_or_else(
            || {
                (
                    format!("ALTER TABLE {table} RENAME TO omitted_predicate"),
                    format!("ALTER TABLE omitted_predicate RENAME TO {table}"),
                )
            },
            |column| {
                (
                    format!("ALTER TABLE {table} RENAME COLUMN {column} TO omitted_predicate"),
                    format!("ALTER TABLE {table} RENAME COLUMN omitted_predicate TO {column}"),
                )
            },
        );
        let conn = CanonicalDbConn::open_file(path.to_str().expect("UTF-8 fixture path"))
            .expect("open fixture for one rename");
        conn.execute_raw(&rename)
            .expect("rename exactly one predicate");
        let integrity = conn
            .query_sync("PRAGMA integrity_check", &[])
            .expect("canonical full integrity after rename");
        assert_eq!(integrity.len(), 1, "{rename}: integrity row count");
        assert_eq!(
            integrity[0].get_as::<String>(0).expect("integrity result"),
            "ok",
            "{rename}: schema mutation must leave a valid SQLite file"
        );
        drop(conn);
        assert!(sqlite_recovery_candidate_is_standalone(&path));
        assert!(
            !sqlite_recovery_candidate_passes_full_integrity_check(&path)
                .expect("single missing predicate probe"),
            "public validator must reject {rename}"
        );

        // Reversing only that rename must restore acceptance. This rules out
        // unrelated corruption or sidecars being the reason for rejection.
        let conn = CanonicalDbConn::open_file(path.to_str().expect("UTF-8 fixture path"))
            .expect("open fixture to restore predicate");
        conn.execute_raw(&restore)
            .expect("restore only the missing predicate");
        drop(conn);
        assert!(
            sqlite_recovery_candidate_passes_full_integrity_check(&path)
                .expect("restored schema probe"),
            "restoring {table}.{column:?} must restore acceptance"
        );
    }
}

// Heavier replay lane for local or nightly rch runs:
// rch exec -- cargo test -p mcp-agent-mail-db schema_invariant_heavy_replay_lane -- --ignored --nocapture
#[test]
#[ignore = "heavier deterministic replay lane; run the documented rch command"]
fn schema_invariant_heavy_replay_lane() {
    for seed in 0x51A7_E000_u64..0x51A7_E010_u64 {
        run_stateful_sequence(seed, 128);
    }
}
