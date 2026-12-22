//! Integration tests for client-supplied idempotency keys on mutating DB entry
//! points (br-idempotency-keys-mutating-tools-h0x9k).
//!
//! Exercises the real DB layer (no mocks) against a temp `FrankenSQLite` file to
//! prove the acceptance criteria at the transactional core that the tool layer
//! calls into:
//!   (a) POSITIVE  — a retry with the same key + byte-identical payload replays
//!       the original result (same id/timestamps), applies nothing, and marks
//!       the outcome replayed; the row exists exactly once.
//!   (b) NEGATIVE  — the same key with a DIFFERENT payload fingerprint is a
//!       typed conflict carrying both fingerprints, and writes no second row.
//!   (c) RETENTION — a replay inside the window succeeds; once the record's
//!       `expires_ts` is in the past, the pruning check treats the key as fresh.
//! Plus per-(project, tool) key scoping so unrelated tools never collide.

#![allow(clippy::too_many_lines, clippy::cast_possible_wrap)]

use crate::common;

use asupersync::Outcome;
use mcp_agent_mail_db::queries;
use mcp_agent_mail_db::{DbPool, DbPoolConfig, IdempotencyClaim, IdempotentOutcome, MessageRow};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_suffix() -> u64 {
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn block_on<F, Fut, T>(f: F) -> T
where
    F: FnOnce(asupersync::Cx) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    common::block_on(f)
}

/// Build a temp-file pool and return it together with the db file path (needed
/// to drive the retention test by ageing `expires_ts` directly).
fn make_pool() -> (DbPool, tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let db_path = dir.path().join(format!("idem_{}.db", unique_suffix()));

    let init_conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open connection for test pool");
    init_conn
        .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_BASE_SQL)
        .expect("apply init PRAGMAs");
    let cx = asupersync::Cx::for_testing();
    match common::spin_poll(mcp_agent_mail_db::schema::migrate_to_latest_base(
        &cx, &init_conn,
    )) {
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
    (pool, dir, db_path)
}

fn setup_project(pool: &DbPool) -> i64 {
    let pool = pool.clone();
    let key = format!("/tmp/idem_test_project_{}", unique_suffix());
    block_on(|cx| async move {
        match queries::ensure_project(&cx, &pool, &key).await {
            Outcome::Ok(p) => p.id.unwrap(),
            other => panic!("ensure_project failed: {other:?}"),
        }
    })
}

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
            Some("idempotency test"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(a) => a.id.unwrap(),
            other => panic!("register_agent({name}) failed: {other:?}"),
        }
    })
}

/// Count rows via an independent read connection so the assertion is grounded in
/// the durable table state, not the entry point's own return value.
fn count_rows(db_path: &Path, sql: &str) -> i64 {
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open count connection");
    let rows = conn.query_sync(sql, &[]).expect("count query");
    rows.first()
        .and_then(|r| r.get_as::<i64>(0).ok())
        .unwrap_or(-1)
}

/// Force every recorded idempotency key to be expired (retention test seam).
fn expire_all_idempotency_keys(db_path: &Path) {
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open expire connection");
    conn.execute_raw("UPDATE idempotency_keys SET expires_ts = 1")
        .expect("age idempotency keys");
}

fn assert_live_salvage_preserves_committed_message_retry(cross_project: bool) {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    const KEY: &str = "recovered-committed-send";
    const FINGERPRINT: &str = "opaque:original-payload-fingerprint";
    let (pool, dir, source_path) = make_pool();
    let home_project = setup_project(&pool);
    let delivery_project = if cross_project {
        setup_project(&pool)
    } else {
        home_project
    };
    let sender = setup_agent(&pool, home_project, "RedFox");
    let amber = setup_agent(&pool, delivery_project, "AmberForest");
    let blue = setup_agent(&pool, delivery_project, "BlueLake");
    let send = |pool: &DbPool,
                scope_project: i64,
                delivery_project: i64,
                sender: i64,
                recipients: [i64; 2],
                fingerprint: &str| {
        let pool = pool.clone();
        let fingerprint = fingerprint.to_owned();
        block_on(move |cx| async move {
            let recipients = [(recipients[0], "to"), (recipients[1], "to")];
            queries::create_message_with_recipients_idempotent(
                &cx,
                &pool,
                delivery_project,
                sender,
                "accepted subject",
                "accepted body",
                Some("accepted-thread"),
                "normal",
                true,
                "[]",
                &recipients,
                IdempotencyClaim {
                    project_id: scope_project,
                    tool: "send_message",
                    key: KEY,
                    fingerprint: &fingerprint,
                },
            )
            .await
        })
        .into_result()
        .expect("production idempotent send")
    };
    let accepted = match send(
        &pool,
        home_project,
        delivery_project,
        sender,
        [blue, amber],
        FINGERPRINT,
    ) {
        IdempotentOutcome::Fresh(row) => row,
        other => panic!("first send must commit: {other:?}"),
    };
    let original_id = accepted.id.expect("committed message id");
    let original_envelope: serde_json::Value =
        serde_json::from_str(&accepted.recipients_json).unwrap();
    assert_eq!(
        original_envelope["to"],
        serde_json::json!(["BlueLake", "AmberForest"])
    );

    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let project_key = |id| {
        source
            .query_sync(
                "SELECT human_key FROM projects WHERE id = ?",
                &[Value::BigInt(id)],
            )
            .unwrap()[0]
            .get_as::<String>(0)
            .unwrap()
    };
    let home_key = project_key(home_project);
    let delivery_key = project_key(delivery_project);
    let recorded = source
        .query_sync(
            "SELECT result_json, created_ts, expires_ts FROM idempotency_keys \
             WHERE project_id = ? AND tool = 'send_message' AND idempotency_key = ?",
            &[Value::BigInt(home_project), Value::Text(KEY.to_owned())],
        )
        .unwrap();
    assert_eq!(recorded.len(), 1);
    let mut expected: serde_json::Value =
        serde_json::from_str(&recorded[0].get_as::<String>(0).unwrap()).unwrap();
    assert_eq!(expected, serde_json::to_value(&accepted).unwrap());
    let created_ts = recorded[0].get_as::<i64>(1).unwrap();
    let expires_ts = recorded[0].get_as::<i64>(2).unwrap();
    source
        .execute_sync(
            "UPDATE messages SET thread_id = 'current-thread' WHERE id = ?",
            &[Value::BigInt(original_id)],
        )
        .unwrap();
    drop(source);
    drop(pool);

    // Occupy the original numeric IDs with unrelated archived identities so
    // every replay reference must follow the live salvage's identity maps.
    let storage = dir.path().join("recovery-archive");
    let occupied_projects = if cross_project {
        vec![
            (home_project, "archive-home"),
            (delivery_project, "archive-delivery"),
        ]
    } else {
        vec![(home_project, "archive-home")]
    };
    for (project_id, slug) in occupied_projects {
        let path = storage.join("projects").join(slug);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("project.json"),
            serde_json::json!({
                "id": project_id,
                "slug": slug,
                "human_key": format!("/{slug}"),
                "created_at": 17,
            })
            .to_string(),
        )
        .unwrap();
    }
    let archived_home = storage.join("projects/archive-home");
    for (name, id) in [
        ("ArchiveSender", sender),
        ("ArchiveAmber", amber),
        ("ArchiveBlue", blue),
    ] {
        let path = archived_home.join("agents").join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("profile.json"),
            serde_json::json!({
                "id": id,
                "project_id": home_project,
                "name": name,
                "program": "codex-cli",
                "model": "test-model",
                "inception_ts": 20,
                "last_active_ts": 30,
            })
            .to_string(),
        )
        .unwrap();
    }
    let archive_messages = archived_home.join("messages/2026/11");
    std::fs::create_dir_all(&archive_messages).unwrap();
    let archived_message = serde_json::json!({
        "id": original_id,
        "from": "ArchiveSender",
        "to": ["ArchiveAmber", "ArchiveBlue"],
        "cc": [],
        "bcc": [],
        "created_ts": 100 + original_id,
        "subject": "unrelated archived message",
        "attachments": [],
    });
    std::fs::write(
        archive_messages.join(format!("2026-11-22T00-00-00Z__unrelated__{original_id}.md")),
        format!("---json\n{archived_message}\n---\n\nunrelated archive body\n"),
    )
    .unwrap();

    let candidate = dir.path().join("reconstructed.db");
    mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect("reconstruct committed request through guarded live salvage");

    // Recovery output is canonical SQLite until pool admission. Do not open
    // this inode through FrankenSQLite while the canonical inspector is live.
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let project_id = |key: String| {
        recovered
            .query_sync(
                "SELECT id FROM projects WHERE human_key = ?",
                &[Value::Text(key)],
            )
            .unwrap()[0]
            .get_as::<i64>(0)
            .unwrap()
    };
    let mapped_home = project_id(home_key);
    let mapped_delivery = project_id(delivery_key);
    assert_ne!(mapped_home, home_project);
    assert_ne!(mapped_delivery, delivery_project);
    let agent_id = |project: i64, name: &str| {
        recovered
            .query_sync(
                "SELECT id FROM agents WHERE project_id = ? AND name = ?",
                &[Value::BigInt(project), Value::Text(name.to_owned())],
            )
            .unwrap()[0]
            .get_as::<i64>(0)
            .unwrap()
    };
    let mapped_sender = agent_id(mapped_home, "RedFox");
    let mapped_amber = agent_id(mapped_delivery, "AmberForest");
    let mapped_blue = agent_id(mapped_delivery, "BlueLake");
    assert_ne!(mapped_sender, sender);
    assert_ne!(mapped_amber, amber);
    assert_ne!(mapped_blue, blue);
    let messages = recovered
        .query_sync(
            "SELECT id, thread_id, recipients_json FROM messages \
             WHERE project_id = ? AND sender_id = ? AND subject = 'accepted subject'",
            &[Value::BigInt(mapped_delivery), Value::BigInt(mapped_sender)],
        )
        .unwrap();
    assert_eq!(messages.len(), 1);
    let mapped_message = messages[0].get_as::<i64>(0).unwrap();
    assert_ne!(mapped_message, original_id);
    assert_eq!(messages[0].get_as::<String>(1).unwrap(), "current-thread");
    let current_envelope: serde_json::Value =
        serde_json::from_str(&messages[0].get_as::<String>(2).unwrap()).unwrap();
    assert_eq!(
        current_envelope["to"],
        serde_json::json!(["AmberForest", "BlueLake"])
    );
    expected["id"] = serde_json::json!(mapped_message);
    expected["project_id"] = serde_json::json!(mapped_delivery);
    expected["sender_id"] = serde_json::json!(mapped_sender);
    let records = recovered
        .query_sync(
            "SELECT result_json, payload_fingerprint, created_ts, expires_ts \
             FROM idempotency_keys WHERE project_id = ? \
             AND tool = 'send_message' AND idempotency_key = ?",
            &[Value::BigInt(mapped_home), Value::Text(KEY.to_owned())],
        )
        .unwrap();
    assert_eq!(records.len(), 1);
    let restored_result: serde_json::Value =
        serde_json::from_str(&records[0].get_as::<String>(0).unwrap()).unwrap();
    assert_eq!(restored_result, expected);
    assert_eq!(records[0].get_as::<String>(1).unwrap(), FINGERPRINT);
    assert_eq!(records[0].get_as::<i64>(2).unwrap(), created_ts);
    assert_eq!(records[0].get_as::<i64>(3).unwrap(), expires_ts);
    drop(recovered);

    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .expect("admit reconstructed database through the production pool");
    let retry = |fingerprint| {
        send(
            &recovered_pool,
            mapped_home,
            mapped_delivery,
            mapped_sender,
            [mapped_blue, mapped_amber],
            fingerprint,
        )
    };
    let replayed = match retry(FINGERPRINT) {
        IdempotentOutcome::Replayed(row) => row,
        other => panic!("recovered retry must replay: {other:?}"),
    };
    assert_eq!(serde_json::to_value(replayed).unwrap(), expected);
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 2);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        4
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
    match retry("changed-payload-fingerprint") {
        IdempotentOutcome::Conflict(conflict) => {
            assert_eq!(conflict.tool, "send_message");
            assert_eq!(conflict.key, KEY);
            assert_eq!(conflict.original_fingerprint, FINGERPRINT);
            assert_eq!(
                conflict.attempted_fingerprint,
                "changed-payload-fingerprint"
            );
            assert_eq!(conflict.original_created_ts, created_ts);
        }
        other => panic!("changed recovered request must conflict: {other:?}"),
    }
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 2);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        4
    );
    expire_all_idempotency_keys(&candidate);
    match retry(FINGERPRINT) {
        IdempotentOutcome::Fresh(row) => assert_ne!(row.id, Some(mapped_message)),
        other => panic!("expired recovered request must become fresh: {other:?}"),
    }
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 3);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        6
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn live_salvage_preserves_local_committed_message_retry() {
    assert_live_salvage_preserves_committed_message_retry(false);
}

#[test]
fn live_salvage_preserves_cross_project_committed_message_retry() {
    assert_live_salvage_preserves_committed_message_retry(true);
}

fn reply_idem(
    pool: &DbPool,
    project: i64,
    sender: i64,
    recipient: i64,
    parent: i64,
    key: &str,
    fingerprint: &str,
) -> IdempotentOutcome<MessageRow> {
    let pool = pool.clone();
    let key = key.to_owned();
    let fingerprint = fingerprint.to_owned();
    block_on(move |cx| async move {
        queries::create_message_with_recipients_idempotent_topic(
            &cx,
            &pool,
            project,
            sender,
            "Re: accepted subject",
            "accepted reply",
            Some(&parent.to_string()),
            None,
            Some(parent),
            "normal",
            true,
            "[]",
            &[(recipient, "to")],
            None,
            IdempotencyClaim {
                project_id: project,
                tool: "reply_message",
                key: &key,
                fingerprint: &fingerprint,
            },
        )
        .await
    })
    .into_result()
    .expect("production idempotent reply")
}

fn assert_live_salvage_preserves_reply_retry(archive_reply: bool, remap_parent: bool) {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    const KEY: &str = "shared-send-and-reply-key";
    let (pool, dir, source_path) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "RedFox");
    let recipient = setup_agent(&pool, project, "BlueLake");
    let parent = match send_idem(
        &pool,
        project,
        sender,
        recipient,
        "parent body",
        KEY,
        "parent-fingerprint",
    ) {
        IdempotentOutcome::Fresh(row) => row,
        other => panic!("first parent send must commit: {other:?}"),
    };
    let parent_id = parent.id.unwrap();
    let fingerprint = format!("opaque-reply-request-with-parent:{parent_id}");
    let reply = match reply_idem(
        &pool,
        project,
        recipient,
        sender,
        parent_id,
        KEY,
        &fingerprint,
    ) {
        IdempotentOutcome::Fresh(row) => row,
        other => panic!("first reply must commit: {other:?}"),
    };
    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let project_key = source
        .query_sync(
            "SELECT human_key FROM projects WHERE id = ?",
            &[Value::BigInt(project)],
        )
        .unwrap()[0]
        .get_as::<String>(0)
        .unwrap();
    let recorded = source
        .query_sync(
            "SELECT created_ts, expires_ts FROM idempotency_keys WHERE tool = 'reply_message'",
            &[],
        )
        .unwrap();
    let recorded_created = recorded[0].get_as::<i64>(0).unwrap();
    let recorded_expires = recorded[0].get_as::<i64>(1).unwrap();
    drop(source);
    drop(pool);

    let storage = dir.path().join("reply-archive");
    let slug = if remap_parent {
        "unrelated"
    } else {
        "reply-recovery"
    };
    let archive_project = storage.join("projects").join(slug);
    std::fs::create_dir_all(&archive_project).unwrap();
    std::fs::write(
        archive_project.join("project.json"),
        serde_json::json!({
            "slug": slug,
            "human_key": if remap_parent { "/unrelated" } else { &project_key },
            "created_at": 1,
        })
        .to_string(),
    )
    .unwrap();
    for name in ["RedFox", "BlueLake"] {
        let profile = archive_project.join("agents").join(name);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("profile.json"),
            serde_json::json!({
                "name": name, "program": "test", "model": "test-model",
                "inception_ts": 1, "last_active_ts": 1,
            })
            .to_string(),
        )
        .unwrap();
    }
    if archive_reply || remap_parent {
        let messages = archive_project.join("messages/2026/11");
        std::fs::create_dir_all(&messages).unwrap();
        for (row, from, to, reply_to) in [
            (&parent, "RedFox", "BlueLake", None),
            (&reply, "BlueLake", "RedFox", Some(parent_id)),
        ] {
            if remap_parent && reply_to.is_some() {
                continue;
            }
            let mut metadata = serde_json::json!({
                "id": row.id, "from": from, "to": [to], "cc": [], "bcc": [],
                "thread_id": row.thread_id,
                "created": mcp_agent_mail_db::micros_to_iso(row.created_ts),
                "subject": row.subject, "importance": row.importance,
                "ack_required": row.ack_required != 0, "attachments": [],
            });
            if let Some(parent) = reply_to {
                metadata["reply_to"] = serde_json::json!(parent);
            }
            std::fs::write(
                messages.join(format!(
                    "2026-11-22T00-00-00Z__reply__{}.md",
                    row.id.unwrap()
                )),
                format!("---json\n{metadata}\n---\n\n{}", row.body_md),
            )
            .unwrap();
        }
    }

    let candidate = dir.path().join("reconstructed-replies.db");
    let result = mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    );
    if remap_parent {
        let error = result.expect_err("a numeric parent change must refuse the entire merge");
        assert!(
            error
                .to_string()
                .contains("numeric request identity changed"),
            "{error}"
        );
        let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
        for (table, expected_count) in [("messages", 1), ("idempotency_keys", 0)] {
            let rows = recovered
                .query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
                .unwrap();
            assert_eq!(rows[0].get_as::<i64>(0).unwrap(), expected_count, "{table}");
        }
        assert!(
            recovered
                .query_sync(
                    "SELECT 1 FROM projects WHERE human_key = ?",
                    &[Value::Text(project_key)]
                )
                .unwrap()
                .is_empty(),
            "the preceding project/message merge must roll back"
        );
        drop(recovered);
        assert_eq!(count_rows(&source_path, "SELECT COUNT(*) FROM messages"), 2);
        assert_eq!(
            count_rows(&source_path, "SELECT COUNT(*) FROM idempotency_keys"),
            2
        );
        return;
    }
    result.expect("reply retry protection must survive reconstruction");
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let restored = recovered
        .query_sync(
            "SELECT result_json, payload_fingerprint, created_ts, expires_ts \
             FROM idempotency_keys WHERE tool = 'reply_message' AND idempotency_key = ?",
            &[Value::Text(KEY.to_owned())],
        )
        .unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].get_as::<String>(1).unwrap(), fingerprint);
    assert_eq!(restored[0].get_as::<i64>(2).unwrap(), recorded_created);
    assert_eq!(restored[0].get_as::<i64>(3).unwrap(), recorded_expires);
    let expected: MessageRow =
        serde_json::from_str(&restored[0].get_as::<String>(0).unwrap()).unwrap();
    assert_eq!(expected.id, reply.id);
    assert_eq!(expected.thread_id, reply.thread_id);
    let metadata = recovered
        .query_sync(
            "SELECT archive_metadata_json FROM messages WHERE id = ?",
            &[Value::BigInt(expected.id.unwrap())],
        )
        .unwrap();
    assert_eq!(
        metadata[0].get_as::<String>(0).unwrap(),
        format!("{{\"reply_to\":{parent_id}}}")
    );
    let mapped_recipient = recovered
        .query_sync(
            "SELECT id FROM agents WHERE project_id = ? AND name = 'RedFox'",
            &[Value::BigInt(expected.project_id)],
        )
        .unwrap()[0]
        .get_as::<i64>(0)
        .unwrap();
    drop(recovered);
    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .unwrap();
    let recovered_outcome = reply_idem(
        &recovered_pool,
        expected.project_id,
        expected.sender_id,
        mapped_recipient,
        parent_id,
        KEY,
        &fingerprint,
    );
    let IdempotentOutcome::Replayed(replayed) = recovered_outcome else {
        panic!("recovered reply must replay: {recovered_outcome:?}");
    };
    assert_eq!(
        serde_json::to_value(replayed).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    let conflict = reply_idem(
        &recovered_pool,
        expected.project_id,
        expected.sender_id,
        mapped_recipient,
        parent_id,
        KEY,
        "changed-request",
    );
    assert!(
        matches!(conflict, IdempotentOutcome::Conflict(ref claim) if claim.tool == "reply_message")
    );
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 2);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        2
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        2
    );
}

#[test]
fn live_salvage_preserves_unarchived_reply_retry() {
    assert_live_salvage_preserves_reply_retry(false, false);
}

#[test]
fn live_salvage_preserves_archived_reply_retry() {
    assert_live_salvage_preserves_reply_retry(true, false);
}

#[test]
fn live_salvage_refuses_remapped_reply_parent_and_rolls_back() {
    assert_live_salvage_preserves_reply_retry(false, true);
}

#[test]
fn live_salvage_preserves_archived_cross_project_reply_retry() {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    const KEY: &str = "cross-project-reply";
    let (pool, dir, source_path) = make_pool();
    let home = setup_project(&pool);
    let delivery = setup_project(&pool);
    let blue = setup_agent(&pool, home, "BlueLake");
    let red = setup_agent(&pool, delivery, "RedFox");
    let parent = block_on(|cx| {
        let pool = pool.clone();
        async move {
            queries::create_message_with_recipients(
                &cx,
                &pool,
                home,
                red,
                "cross-project parent",
                "parent body",
                None,
                "normal",
                true,
                "[]",
                &[(blue, "to")],
            )
            .await
        }
    })
    .into_result()
    .expect("commit incoming cross-project parent");
    let parent_id = parent.id.unwrap();
    let fingerprint = format!("cross-project-reply-parent:{parent_id}");
    let retry = |pool: &DbPool, fingerprint: &str| {
        let pool = pool.clone();
        let fingerprint = fingerprint.to_owned();
        block_on(move |cx| async move {
            queries::create_message_with_recipients_idempotent_topic(
                &cx,
                &pool,
                delivery,
                blue,
                "Re: cross-project parent",
                "reply body",
                Some(&parent_id.to_string()),
                None,
                Some(parent_id),
                "normal",
                true,
                "[]",
                &[(red, "to")],
                None,
                IdempotencyClaim {
                    project_id: home,
                    tool: "reply_message",
                    key: KEY,
                    fingerprint: &fingerprint,
                },
            )
            .await
        })
        .into_result()
        .expect("admit cross-project reply transaction")
    };
    let accepted = match retry(&pool, &fingerprint) {
        IdempotentOutcome::Fresh(row) => row,
        other => panic!("first reply must commit: {other:?}"),
    };
    assert_eq!(parent.project_id, home);
    assert_eq!(accepted.project_id, delivery);

    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let identity = |id| {
        let rows = source
            .query_sync(
                "SELECT slug, human_key FROM projects WHERE id = ?",
                &[Value::BigInt(id)],
            )
            .unwrap();
        (
            rows[0].get_as::<String>(0).unwrap(),
            rows[0].get_as::<String>(1).unwrap(),
        )
    };
    let (home_slug, home_key) = identity(home);
    let (delivery_slug, delivery_key) = identity(delivery);
    drop(source);
    drop(pool);

    // Current qualified envelopes preserve the sender's home independently
    // from the delivery project. Keep original IDs in their archived profiles.
    let storage = dir.path().join("cross-project-archive");
    for (id, slug, key, name, agent_id) in [
        (home, &home_slug, &home_key, "BlueLake", blue),
        (delivery, &delivery_slug, &delivery_key, "RedFox", red),
    ] {
        let project = storage.join("projects").join(slug);
        let profile = project.join("agents").join(name);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            project.join("project.json"),
            serde_json::json!({
                "id": id, "slug": slug, "human_key": key, "created_at": 1,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            profile.join("profile.json"),
            serde_json::json!({
                "id": agent_id, "project_id": id, "name": name, "program": "test",
                "model": "test-model", "inception_ts": 1, "last_active_ts": 1,
            })
            .to_string(),
        )
        .unwrap();
    }
    for (message, slug, from, to, sender_slug, sender_key, reply_to) in [
        (
            &parent,
            &home_slug,
            "RedFox",
            "BlueLake",
            &delivery_slug,
            &delivery_key,
            None,
        ),
        (
            &accepted,
            &delivery_slug,
            "BlueLake",
            "RedFox",
            &home_slug,
            &home_key,
            Some(parent_id),
        ),
    ] {
        let messages = storage.join("projects").join(slug).join("messages/2026/11");
        std::fs::create_dir_all(&messages).unwrap();
        let mut envelope = serde_json::json!({
            "id": message.id, "from": from, "to": [to], "cc": [], "bcc": [],
            "sender_project": sender_key, "sender_project_slug": sender_slug,
            "thread_id": message.thread_id, "created": mcp_agent_mail_db::micros_to_iso(message.created_ts),
            "subject": message.subject, "importance": message.importance,
            "ack_required": message.ack_required != 0, "attachments": [],
        });
        if let Some(parent_id) = reply_to {
            envelope["reply_to"] = serde_json::json!(parent_id);
        }
        std::fs::write(
            messages.join(format!(
                "2026-11-22T00-00-00Z__message__{}.md",
                message.id.unwrap()
            )),
            format!("---json\n{envelope}\n---\n\n{}", message.body_md),
        )
        .unwrap();
    }
    let candidate = dir.path().join("reconstructed-cross-project.db");
    mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect("retain cross-project parent authority through reconstruction");
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let rows = recovered
        .query_sync(
            "SELECT m.project_id, m.archive_metadata_json, k.project_id AS claim_project, \
                k.payload_fingerprint, k.result_json FROM messages m \
         JOIN idempotency_keys k ON k.tool = 'reply_message' AND k.idempotency_key = ? \
         WHERE m.id = ?",
            &[
                Value::Text(KEY.to_owned()),
                Value::BigInt(accepted.id.unwrap()),
            ],
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get_named::<i64>("project_id").unwrap(), delivery);
    assert_eq!(rows[0].get_named::<i64>("claim_project").unwrap(), home);
    assert_eq!(
        rows[0]
            .get_named::<String>("archive_metadata_json")
            .unwrap(),
        format!("{{\"reply_to\":{parent_id}}}")
    );
    assert_eq!(
        rows[0].get_named::<String>("payload_fingerprint").unwrap(),
        fingerprint
    );
    let restored: MessageRow =
        serde_json::from_str(&rows[0].get_named::<String>("result_json").unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        serde_json::to_value(&accepted).unwrap()
    );
    drop(recovered);
    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .unwrap();
    let replayed = match retry(&recovered_pool, &fingerprint) {
        IdempotentOutcome::Replayed(row) => row,
        other => panic!("cross-project retry must replay: {other:?}"),
    };
    assert_eq!(
        serde_json::to_value(replayed).unwrap(),
        serde_json::to_value(accepted).unwrap()
    );
    assert!(matches!(
        retry(&recovered_pool, "changed-request"),
        IdempotentOutcome::Conflict(_)
    ));
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 2);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        2
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn live_salvage_refuses_corrupt_committed_retry_and_rolls_back_merge() {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    let (pool, dir, source_path) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "RedFox");
    let recipient = setup_agent(&pool, project, "BlueLake");
    for (key, body) in [("A-valid", "first send"), ("Z-corrupt", "second send")] {
        assert!(matches!(
            send_idem(&pool, project, sender, recipient, body, key, "original-fp"),
            IdempotentOutcome::Fresh(_)
        ));
    }
    drop(pool);

    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let rows = source
        .query_sync(
            "SELECT result_json FROM idempotency_keys WHERE idempotency_key = 'Z-corrupt'",
            &[],
        )
        .unwrap();
    let mut malformed: serde_json::Value =
        serde_json::from_str(&rows[0].get_as::<String>(0).unwrap()).unwrap();
    // This text used to trigger the outer corruption heuristic. A failure to
    // preserve a committed receipt must never become archive-only success.
    malformed["project_id"] = serde_json::json!("database disk image is malformed");
    source
        .execute_sync(
            "UPDATE idempotency_keys SET result_json = ? WHERE idempotency_key = 'Z-corrupt'",
            &[Value::Text(malformed.to_string())],
        )
        .unwrap();
    let claims = |connection: &DbConn| {
        connection
            .query_sync(
                "SELECT project_id, tool, idempotency_key, payload_fingerprint, \
                 result_json, created_ts, expires_ts FROM idempotency_keys \
                 ORDER BY project_id, idempotency_key",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get_as::<i64>(0).unwrap(),
                    row.get_as::<String>(1).unwrap(),
                    row.get_as::<String>(2).unwrap(),
                    row.get_as::<String>(3).unwrap(),
                    row.get_as::<String>(4).unwrap(),
                    row.get_as::<i64>(5).unwrap(),
                    row.get_as::<i64>(6).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let source_claims = claims(&source);
    assert_eq!(source_claims.len(), 2);
    drop(source);

    let storage = dir.path().join("empty-archive");
    std::fs::create_dir_all(storage.join("projects")).unwrap();
    let candidate = dir.path().join("refused.db");
    let error = mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect_err("a committed malformed result must refuse recovery");
    let message = error.to_string();
    assert!(message.contains("send idempotency recovery refused:"));
    assert!(message.contains("database disk image is malformed"));

    // A-valid sorts before Z-corrupt, so both the already-restored claim and
    // the preceding identity/message merge must roll back together.
    assert!(candidate.is_file());
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    for table in [
        "idempotency_keys",
        "messages",
        "message_recipients",
        "agents",
        "projects",
    ] {
        let rows = recovered
            .query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .unwrap();
        assert_eq!(rows[0].get_as::<i64>(0).unwrap(), 0, "rollback {table}");
    }
    drop(recovered);
    let unchanged_source = DbConn::open_file(source_path.display().to_string()).unwrap();
    assert_eq!(claims(&unchanged_source), source_claims);
    assert_eq!(
        unchanged_source
            .query_sync("SELECT COUNT(*) FROM messages", &[])
            .unwrap()[0]
            .get_as::<i64>(0)
            .unwrap(),
        2
    );
}

#[test]
fn live_salvage_skips_expired_orphan_before_decoding_or_mapping_retry() {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    let (pool, dir, source_path) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "RedFox");
    let recipient = setup_agent(&pool, project, "BlueLake");
    assert!(matches!(
        send_idem(
            &pool,
            project,
            sender,
            recipient,
            "retained send",
            "valid-key",
            "valid-fingerprint",
        ),
        IdempotentOutcome::Fresh(_)
    ));
    drop(pool);

    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    source
        .execute_sync(
            "INSERT INTO idempotency_keys \
             (project_id, tool, idempotency_key, payload_fingerprint, result_json, created_ts, expires_ts) \
             VALUES (?, 'send_message', 'expired-orphan', 'old-fingerprint', '{not-json', 0, 1)",
            &[Value::BigInt(i64::MAX)],
        )
        .unwrap();
    drop(source);

    let storage = dir.path().join("empty-archive");
    std::fs::create_dir_all(storage.join("projects")).unwrap();
    let candidate = dir.path().join("reconstructed.db");
    mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect("expired orphan must not prevent recovery of the valid send");
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let records = recovered
        .query_sync(
            "SELECT project_id, idempotency_key, result_json FROM idempotency_keys",
            &[],
        )
        .unwrap();
    assert_eq!(records.len(), 1);
    let mapped_project = records[0].get_as::<i64>(0).unwrap();
    assert_eq!(records[0].get_as::<String>(1).unwrap(), "valid-key");
    let frozen: MessageRow =
        serde_json::from_str(&records[0].get_as::<String>(2).unwrap()).unwrap();
    let mapped_recipient = recovered
        .query_sync(
            "SELECT id FROM agents WHERE project_id = ? AND name = 'BlueLake'",
            &[Value::BigInt(mapped_project)],
        )
        .unwrap()[0]
        .get_as::<i64>(0)
        .unwrap();
    drop(recovered);

    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .unwrap();
    let replayed = match send_idem(
        &recovered_pool,
        mapped_project,
        frozen.sender_id,
        mapped_recipient,
        "retained send",
        "valid-key",
        "valid-fingerprint",
    ) {
        IdempotentOutcome::Replayed(row) => row,
        other => panic!("valid recovered key must replay: {other:?}"),
    };
    assert_eq!(
        serde_json::to_value(replayed).unwrap(),
        serde_json::to_value(frozen).unwrap()
    );
    assert_eq!(count_rows(&candidate, "SELECT COUNT(*) FROM messages"), 1);
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM message_recipients"),
        1
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
    let unchanged_source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let expired = unchanged_source
        .query_sync(
            "SELECT project_id, result_json, expires_ts FROM idempotency_keys \
             WHERE idempotency_key = 'expired-orphan'",
            &[],
        )
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].get_as::<i64>(0).unwrap(), i64::MAX);
    assert_eq!(expired[0].get_as::<String>(1).unwrap(), "{not-json");
    assert_eq!(expired[0].get_as::<i64>(2).unwrap(), 1);
}

/// Convenience: send an idempotent message with the given key + fingerprint.
fn send_idem(
    pool: &DbPool,
    project_id: i64,
    sender_id: i64,
    recipient_id: i64,
    body: &str,
    key: &str,
    fingerprint: &str,
) -> IdempotentOutcome<MessageRow> {
    send_idem_result(
        pool,
        project_id,
        sender_id,
        recipient_id,
        body,
        key,
        fingerprint,
    )
    .into_result()
    .expect("idempotent send succeeds")
}

fn send_idem_result(
    pool: &DbPool,
    project_id: i64,
    sender_id: i64,
    recipient_id: i64,
    body: &str,
    key: &str,
    fingerprint: &str,
) -> Outcome<IdempotentOutcome<MessageRow>, mcp_agent_mail_db::DbError> {
    let pool = pool.clone();
    let body = body.to_string();
    let key = key.to_string();
    let fingerprint = fingerprint.to_string();
    block_on(|cx| async move {
        let recipients = [(recipient_id, "to")];
        let claim = IdempotencyClaim {
            project_id,
            tool: "send_message",
            key: &key,
            fingerprint: &fingerprint,
        };
        queries::create_message_with_recipients_idempotent(
            &cx,
            &pool,
            project_id,
            sender_id,
            "subject",
            &body,
            None,
            "normal",
            true,
            "[]",
            &recipients,
            claim,
        )
        .await
    })
}

fn ack_idem(
    pool: &DbPool,
    project_id: i64,
    agent_id: i64,
    message_id: i64,
    key: &str,
    fingerprint: &str,
) -> IdempotentOutcome<(i64, i64)> {
    let pool = pool.clone();
    let key = key.to_string();
    let fingerprint = fingerprint.to_string();
    block_on(|cx| async move {
        let claim = IdempotencyClaim {
            project_id,
            tool: "acknowledge_message",
            key: &key,
            fingerprint: &fingerprint,
        };
        match queries::acknowledge_message_idempotent(&cx, &pool, agent_id, message_id, claim).await
        {
            Outcome::Ok(outcome) => outcome,
            other => panic!("acknowledge_message_idempotent failed: {other:?}"),
        }
    })
}

fn reserve_idem(
    pool: &DbPool,
    project_id: i64,
    agent_id: i64,
    path: &str,
    key: &str,
    fingerprint: &str,
) -> IdempotentOutcome<Vec<mcp_agent_mail_db::FileReservationRow>> {
    let pool = pool.clone();
    let path = path.to_string();
    let key = key.to_string();
    let fingerprint = fingerprint.to_string();
    block_on(|cx| async move {
        let paths = [path.as_str()];
        let claim = IdempotencyClaim {
            project_id,
            tool: "file_reservation_paths",
            key: &key,
            fingerprint: &fingerprint,
        };
        match queries::create_file_reservations_idempotent(
            &cx, &pool, project_id, agent_id, &paths, 3600, true, "reason", claim,
        )
        .await
        {
            Outcome::Ok(outcome) => outcome,
            other => panic!("create_file_reservations_idempotent failed: {other:?}"),
        }
    })
}

fn active_reservation_count(pool: &DbPool, project_id: i64) -> usize {
    let pool = pool.clone();
    block_on(|cx| async move {
        match queries::get_active_reservations(&cx, &pool, project_id).await {
            Outcome::Ok(rows) => rows.len(),
            other => panic!("get_active_reservations failed: {other:?}"),
        }
    })
}

#[test]
fn send_message_idempotent_replays_same_id_and_writes_once() {
    // Criterion (a): the br-hpv61 failure mode — the write commits but the client
    // sees a timeout and retries with the same key + identical payload.
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let sender = setup_agent(&pool, pid, "GreenCastle");
    let recipient = setup_agent(&pool, pid, "BlueLake");

    let fresh = send_idem(&pool, pid, sender, recipient, "hello", "K1", "fp-A");
    let IdempotentOutcome::Fresh(fresh_row) = fresh else {
        panic!("first send must be Fresh, got {fresh:?}");
    };
    let original_id = fresh_row.id.expect("fresh row has id");

    // Retry with the SAME key + payload: replay, no second insert.
    let replay = send_idem(&pool, pid, sender, recipient, "hello", "K1", "fp-A");
    match &replay {
        IdempotentOutcome::Replayed(row) => {
            assert_eq!(row.id, Some(original_id), "replay must return original id");
            assert_eq!(row.body_md, "hello", "replay must return original body");
        }
        other => panic!("retry must be Replayed, got {other:?}"),
    }
    assert!(replay.is_replayed());

    // Exactly one message row and exactly one key record.
    assert_eq!(
        count_rows(
            &db_path,
            &format!("SELECT COUNT(*) FROM messages WHERE project_id = {pid}"),
        ),
        1,
        "message must exist exactly once after a replayed retry"
    );
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys"),
        1,
        "exactly one idempotency key must be recorded"
    );
}

#[test]
fn concurrent_first_message_claims_create_once_and_replay() {
    let (pool, _dir, db_path) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "GreenCastle");
    let recipient = setup_agent(&pool, project, "BlueLake");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    // Start both participants before joining either one at the barrier.
    let workers: [_; 2] = std::array::from_fn(|_| {
        let pool = pool.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            send_idem(&pool, project, sender, recipient, "hello", "race", "same")
        })
    });
    let outcomes: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(result, IdempotentOutcome::Fresh(_)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| result.is_replayed())
            .count(),
        1
    );
    assert_eq!(count_rows(&db_path, "SELECT COUNT(*) FROM messages"), 1);
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
    assert!(matches!(
        send_idem(
            &pool,
            project,
            sender,
            recipient,
            "changed",
            "race",
            "different"
        ),
        IdempotentOutcome::Conflict(_),
    ));
}

#[test]
fn message_replay_survives_exhausted_ids_and_cold_invalid_archive() {
    let (pool, _dir, db_path) = make_pool();
    let project = setup_project(&pool);
    let sender = setup_agent(&pool, project, "GreenCastle");
    let recipient = setup_agent(&pool, project, "BlueLake");
    let fresh = send_idem(&pool, project, sender, recipient, "hello", "K1", "fp-A");
    let IdempotentOutcome::Fresh(original) = fresh else {
        panic!("first send must create the message");
    };
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string()).unwrap();
    conn.execute_raw(
        "UPDATE sqlite_sequence SET seq = 9223372036854775807 WHERE name = 'messages'",
    )
    .unwrap();
    drop(conn);
    let sequence = || {
        count_rows(
            &db_path,
            "SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'messages'",
        )
    };
    assert_eq!(sequence(), i64::MAX);
    assert!(matches!(
        send_idem(&pool, project, sender, recipient, "hello", "K1", "fp-A"),
        IdempotentOutcome::Replayed(row) if row.id == original.id,
    ));
    assert!(matches!(
        send_idem(&pool, project, sender, recipient, "changed", "K1", "fp-B"),
        IdempotentOutcome::Conflict(_),
    ));
    let error = send_idem_result(&pool, project, sender, recipient, "fresh", "K2", "fp-C")
        .into_result()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("exhausted the positive i64 row-id range")
    );
    assert_eq!(sequence(), i64::MAX);

    let storage = pool.storage_root().to_path_buf();
    drop(pool);
    let bad = storage.join("projects/proj/messages/2026/05/01__40.md");
    std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, "not canonical frontmatter").unwrap();
    let cold = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", db_path.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .unwrap();
    assert!(cold.message_id_allocator().needs_archive_seed());
    assert!(matches!(
        send_idem(&cold, project, sender, recipient, "hello", "K1", "fp-A"),
        IdempotentOutcome::Replayed(row) if row.id == original.id,
    ));
    assert!(matches!(
        send_idem(&cold, project, sender, recipient, "changed", "K1", "fp-B"),
        IdempotentOutcome::Conflict(_),
    ));
    assert!(cold.message_id_allocator().needs_archive_seed());
    let error = send_idem_result(&cold, project, sender, recipient, "fresh", "K3", "fp-D")
        .into_result()
        .unwrap_err();
    assert!(error.to_string().contains("frontmatter"));
    assert!(cold.message_id_allocator().needs_archive_seed());
    assert_eq!(sequence(), i64::MAX);
    assert_eq!(count_rows(&db_path, "SELECT COUNT(*) FROM messages"), 1);
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn send_message_same_key_different_payload_is_typed_conflict() {
    // Criterion (b): a planted negative — same key, different body -> conflict.
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let sender = setup_agent(&pool, pid, "GreenCastle");
    let recipient = setup_agent(&pool, pid, "BlueLake");

    let fresh = send_idem(&pool, pid, sender, recipient, "original", "K2", "fp-A");
    assert!(matches!(fresh, IdempotentOutcome::Fresh(_)));

    // Same key K2, DIFFERENT fingerprint (body changed) -> conflict.
    let conflict = send_idem(&pool, pid, sender, recipient, "tampered", "K2", "fp-B");
    match conflict {
        IdempotentOutcome::Conflict(info) => {
            assert_eq!(info.tool, "send_message");
            assert_eq!(info.key, "K2");
            assert_eq!(info.original_fingerprint, "fp-A");
            assert_eq!(info.attempted_fingerprint, "fp-B");
            assert!(info.original_created_ts > 0);
        }
        other => panic!("mismatched payload must conflict, got {other:?}"),
    }

    // No second row was written under either payload.
    assert_eq!(
        count_rows(
            &db_path,
            &format!("SELECT COUNT(*) FROM messages WHERE project_id = {pid}"),
        ),
        1,
        "a conflict must not write a second message"
    );
}

#[test]
fn acknowledge_message_idempotent_replays_and_conflicts() {
    let (pool, _dir, _db_path) = make_pool();
    let pid = setup_project(&pool);
    let sender = setup_agent(&pool, pid, "GreenCastle");
    let recipient = setup_agent(&pool, pid, "BlueLake");

    // Seed a message so there is a recipient row to acknowledge.
    let fresh = send_idem(
        &pool, pid, sender, recipient, "ack me", "SEED-ACK", "fp-seed",
    );
    let IdempotentOutcome::Fresh(row) = fresh else {
        panic!("seed send must be Fresh");
    };
    let message_id = row.id.expect("seed message id");

    let ack1 = ack_idem(&pool, pid, recipient, message_id, "AK1", "fp-A");
    let IdempotentOutcome::Fresh((read1, ackts1)) = ack1 else {
        panic!("first ack must be Fresh, got {ack1:?}");
    };
    assert!(read1 > 0 && ackts1 > 0);

    // (a) replay: same key + payload -> Replayed with identical timestamps.
    let ack2 = ack_idem(&pool, pid, recipient, message_id, "AK1", "fp-A");
    match ack2 {
        IdempotentOutcome::Replayed((read2, ackts2)) => {
            assert_eq!((read2, ackts2), (read1, ackts1), "replay returns stored ts");
        }
        other => panic!("ack retry must be Replayed, got {other:?}"),
    }

    // (b) conflict: same key, different fingerprint.
    let ack3 = ack_idem(&pool, pid, recipient, message_id, "AK1", "fp-B");
    match ack3 {
        IdempotentOutcome::Conflict(info) => {
            assert_eq!(info.tool, "acknowledge_message");
            assert_eq!(info.original_fingerprint, "fp-A");
            assert_eq!(info.attempted_fingerprint, "fp-B");
        }
        other => panic!("mismatched ack payload must conflict, got {other:?}"),
    }
}

#[test]
fn file_reservation_idempotent_replays_and_conflicts() {
    let (pool, _dir, _db_path) = make_pool();
    let pid = setup_project(&pool);
    let agent = setup_agent(&pool, pid, "GreenCastle");

    let fresh = reserve_idem(&pool, pid, agent, "src/**", "R1", "fp-A");
    let IdempotentOutcome::Fresh(rows1) = fresh else {
        panic!("first reserve must be Fresh, got {fresh:?}");
    };
    assert_eq!(rows1.len(), 1);
    let original_id = rows1[0].id.expect("reservation id");
    assert_eq!(active_reservation_count(&pool, pid), 1);

    // (a) replay: same key + payload -> same reservation row, no second lease.
    let replay = reserve_idem(&pool, pid, agent, "src/**", "R1", "fp-A");
    match replay {
        IdempotentOutcome::Replayed(rows2) => {
            assert_eq!(rows2.len(), 1);
            assert_eq!(rows2[0].id, Some(original_id), "replay returns original id");
        }
        other => panic!("reserve retry must be Replayed, got {other:?}"),
    }
    assert_eq!(
        active_reservation_count(&pool, pid),
        1,
        "replay must not create a second reservation"
    );

    // (b) conflict: same key, different payload.
    let conflict = reserve_idem(&pool, pid, agent, "src/**", "R1", "fp-B");
    match conflict {
        IdempotentOutcome::Conflict(info) => {
            assert_eq!(info.tool, "file_reservation_paths");
            assert_eq!(info.original_fingerprint, "fp-A");
            assert_eq!(info.attempted_fingerprint, "fp-B");
        }
        other => panic!("mismatched reservation payload must conflict, got {other:?}"),
    }
    assert_eq!(
        active_reservation_count(&pool, pid),
        1,
        "a conflict must not create a second reservation"
    );
}

fn assert_live_salvage_preserves_reservation_retry(released: bool, archived: bool) {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    const KEY: &str = "recovered-reservation";
    const FINGERPRINT: &str = "opaque:original-reservation-request";
    const PATH: &str = "src/recovered.rs";
    let (pool, dir, source_path) = make_pool();
    let project = setup_project(&pool);
    let owner = setup_agent(&pool, project, "GreenCastle");
    let IdempotentOutcome::Fresh(original) =
        reserve_idem(&pool, project, owner, PATH, KEY, FINGERPRINT)
    else {
        panic!("initial reservation must commit");
    };
    let original_id = original[0].id.unwrap();
    let live_pool = &pool;
    let current = block_on(|cx| async move {
        queries::create_file_reservations(
            &cx,
            live_pool,
            project,
            owner,
            &[PATH],
            7200,
            false,
            "newer intent",
        )
        .await
    })
    .into_result()
    .expect("advance the same lease's mutable intent");
    assert_eq!(current[0].id, Some(original_id));
    assert!(current[0].revision > original[0].revision);
    assert!(current[0].expires_ts > original[0].expires_ts);
    if released {
        assert_eq!(
            block_on(|cx| async move {
                queries::release_reservations_by_ids(&cx, live_pool, &[original_id]).await
            })
            .into_result()
            .unwrap(),
            1
        );
        let peer = setup_agent(&pool, project, "BlueLake");
        let peer_rows = block_on(|cx| async move {
            queries::create_file_reservations(
                &cx,
                live_pool,
                project,
                peer,
                &[PATH],
                3600,
                true,
                "peer after release",
            )
            .await
        })
        .into_result()
        .expect("peer may acquire a released path");
        assert_ne!(peer_rows[0].id, Some(original_id));
    }
    let source = DbConn::open_file(source_path.display().to_string()).unwrap();
    let identity = source
        .query_sync(
            "SELECT slug, human_key FROM projects WHERE id = ?",
            &[Value::BigInt(project)],
        )
        .unwrap();
    let slug = identity[0].get_as::<String>(0).unwrap();
    let human_key = identity[0].get_as::<String>(1).unwrap();
    // file_reservation_paths creates the identity here, before it archives a lease.
    let generation = block_on(|cx| async move { queries::db_generation_id(&cx, live_pool).await })
        .into_result()
        .unwrap()
        .expect("a migrated mailbox has an identity");
    let claim = source
        .query_sync(
            "SELECT result_json, created_ts, expires_ts FROM idempotency_keys \
         WHERE project_id = ? AND tool = 'file_reservation_paths' AND idempotency_key = ?",
            &[Value::BigInt(project), Value::Text(KEY.to_string())],
        )
        .unwrap();
    let mut expected: serde_json::Value =
        serde_json::from_str(&claim[0].get_as::<String>(0).unwrap()).unwrap();
    assert_eq!(expected, serde_json::to_value(&original).unwrap());
    let claim_created = claim[0].get_as::<i64>(1).unwrap();
    let claim_expires = claim[0].get_as::<i64>(2).unwrap();
    let original_releases = source
        .query_sync(
            "SELECT released_ts FROM file_reservation_releases WHERE reservation_id = ?",
            &[Value::BigInt(original_id)],
        )
        .unwrap();
    let original_release = original_releases
        .first()
        .map(|row| row.get_as::<i64>(0).unwrap());
    assert_eq!(original_release.is_some(), released);
    drop(source);
    drop(pool);

    // Occupy every original numeric identity with an unrelated archived lease.
    // The claim must follow the validated maps rather than the old counters.
    let storage = dir.path().join("reservation-archive");
    let occupied = storage.join("projects/aaa-occupied");
    std::fs::create_dir_all(occupied.join("agents/ArchiveOwner")).unwrap();
    std::fs::create_dir_all(occupied.join("file_reservations")).unwrap();
    std::fs::write(
        occupied.join("project.json"),
        serde_json::json!({
            "id": project, "slug": "aaa-occupied", "human_key": "/aaa-occupied", "created_at": 17,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        occupied.join("agents/ArchiveOwner/profile.json"),
        serde_json::json!({
            "id": owner, "project_id": project, "name": "ArchiveOwner",
            "program": "test", "model": "test", "inception_ts": 17, "last_active_ts": 17,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        occupied.join("file_reservations/occupied.json"),
        serde_json::json!({
            "id": original_id, "agent": "ArchiveOwner", "path_pattern": "unrelated/**",
            "exclusive": true, "reason": "unrelated lease", "created_ts": 17,
            "expires_ts": 18, "released_ts": 18, "revision": 1,
        })
        .to_string(),
    )
    .unwrap();
    if archived {
        // Same-generation archive provenance admits the original historical
        // snapshot, while live salvage owns its later revision and release.
        let home = storage.join("projects").join(&slug);
        std::fs::create_dir_all(home.join("agents/GreenCastle")).unwrap();
        std::fs::create_dir_all(home.join("file_reservations")).unwrap();
        std::fs::write(
            home.join("project.json"),
            serde_json::json!({
                "id": project + 100, "slug": slug, "human_key": human_key, "created_at": 17,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("agents/GreenCastle/profile.json"),
            serde_json::json!({
                "id": owner + 100, "project_id": project + 100, "name": "GreenCastle",
                "program": "test", "model": "test", "inception_ts": 17, "last_active_ts": 17,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join(format!(
                "file_reservations/id-{original_id}-g{generation}.json"
            )),
            serde_json::json!({
                "id": original_id, "db_generation": generation, "agent": "GreenCastle",
                "path_pattern": PATH, "exclusive": original[0].exclusive != 0,
                "reason": original[0].reason, "created_ts": original[0].created_ts,
                "expires_ts": original[0].expires_ts, "released_ts": null,
                "revision": original[0].revision,
            })
            .to_string(),
        )
        .unwrap();
    }

    let candidate = dir.path().join("reconstructed-reservations.db");
    mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect("recover the committed reservation claim and lease identity");
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let mapped_project = recovered
        .query_sync(
            "SELECT id FROM projects WHERE human_key = ?",
            &[Value::Text(human_key)],
        )
        .unwrap()[0]
        .get_as::<i64>(0)
        .unwrap();
    let mapped_owner = recovered
        .query_sync(
            "SELECT id FROM agents WHERE project_id = ? AND name = 'GreenCastle'",
            &[Value::BigInt(mapped_project)],
        )
        .unwrap()[0]
        .get_as::<i64>(0)
        .unwrap();
    let lease = recovered
        .query_sync(
            "SELECT id, expires_ts, revision, exclusive, reason FROM file_reservations \
         WHERE project_id = ? AND agent_id = ? AND path_pattern = ? AND created_ts = ?",
            &[
                Value::BigInt(mapped_project),
                Value::BigInt(mapped_owner),
                Value::Text(PATH.to_string()),
                Value::BigInt(original[0].created_ts),
            ],
        )
        .unwrap();
    assert_eq!(lease.len(), 1);
    let mapped_lease = lease[0].get_as::<i64>(0).unwrap();
    assert_ne!(mapped_project, project);
    assert_ne!(mapped_owner, owner);
    assert_ne!(mapped_lease, original_id);
    assert_eq!(lease[0].get_as::<i64>(1).unwrap(), current[0].expires_ts);
    assert_eq!(lease[0].get_as::<i64>(2).unwrap(), current[0].revision);
    assert_eq!(lease[0].get_as::<i64>(3).unwrap(), current[0].exclusive);
    assert_eq!(lease[0].get_as::<String>(4).unwrap(), current[0].reason);
    let ledger = recovered
        .query_sync(
            "SELECT released_ts FROM file_reservation_releases WHERE reservation_id = ?",
            &[Value::BigInt(mapped_lease)],
        )
        .unwrap();
    assert_eq!(
        ledger.first().map(|row| row.get_as::<i64>(0).unwrap()),
        original_release
    );
    expected[0]["id"] = serde_json::json!(mapped_lease);
    expected[0]["project_id"] = serde_json::json!(mapped_project);
    expected[0]["agent_id"] = serde_json::json!(mapped_owner);
    let retained = recovered
        .query_sync(
            "SELECT result_json, payload_fingerprint, created_ts, expires_ts FROM idempotency_keys \
         WHERE project_id = ? AND tool = 'file_reservation_paths' AND idempotency_key = ?",
            &[Value::BigInt(mapped_project), Value::Text(KEY.to_string())],
        )
        .unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&retained[0].get_as::<String>(0).unwrap())
            .unwrap(),
        expected
    );
    assert_eq!(retained[0].get_as::<String>(1).unwrap(), FINGERPRINT);
    assert_eq!(retained[0].get_as::<i64>(2).unwrap(), claim_created);
    assert_eq!(retained[0].get_as::<i64>(3).unwrap(), claim_expires);
    drop(recovered);

    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .expect("admit recovered reservations through the production pool");
    let replay = reserve_idem(
        &recovered_pool,
        mapped_project,
        mapped_owner,
        PATH,
        KEY,
        FINGERPRINT,
    );
    let IdempotentOutcome::Replayed(rows) = replay else {
        panic!("recovery must not renew or reacquire a historical grant: {replay:?}");
    };
    assert_eq!(serde_json::to_value(rows).unwrap(), expected);
    assert!(matches!(
        reserve_idem(
            &recovered_pool,
            mapped_project,
            mapped_owner,
            "different/**",
            KEY,
            "changed-request",
        ),
        IdempotentOutcome::Conflict(_)
    ));
    assert_eq!(active_reservation_count(&recovered_pool, mapped_project), 1);
    let after = DbConn::open_file(candidate.display().to_string()).unwrap();
    let state = after
        .query_sync(
            "SELECT expires_ts, revision, exclusive, reason FROM file_reservations WHERE id = ?",
            &[Value::BigInt(mapped_lease)],
        )
        .unwrap();
    assert_eq!(state[0].get_as::<i64>(0).unwrap(), current[0].expires_ts);
    assert_eq!(state[0].get_as::<i64>(1).unwrap(), current[0].revision);
    assert_eq!(state[0].get_as::<i64>(2).unwrap(), current[0].exclusive);
    assert_eq!(state[0].get_as::<String>(3).unwrap(), current[0].reason);
    let ledger = after
        .query_sync(
            "SELECT released_ts FROM file_reservation_releases WHERE reservation_id = ?",
            &[Value::BigInt(mapped_lease)],
        )
        .unwrap();
    assert_eq!(
        ledger.first().map(|row| row.get_as::<i64>(0).unwrap()),
        original_release
    );
    assert_eq!(
        after
            .query_sync(
                "SELECT COUNT(*) FROM file_reservations WHERE project_id = ?",
                &[Value::BigInt(mapped_project)],
            )
            .unwrap()[0]
            .get_as::<i64>(0)
            .unwrap(),
        if released { 2 } else { 1 }
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn live_salvage_preserves_reservation_retry_without_renewing_active_lease() {
    for archived in [false, true] {
        assert_live_salvage_preserves_reservation_retry(false, archived);
    }
}

#[test]
fn live_salvage_preserves_reservation_retry_without_reacquiring_released_lease() {
    for archived in [false, true] {
        assert_live_salvage_preserves_reservation_retry(true, archived);
    }
}

#[test]
fn live_salvage_preserves_empty_reservation_grant_without_acquiring_later() {
    use mcp_agent_mail_db::CanonicalDbConn;

    let (pool, dir, source_path) = make_pool();
    let project = setup_project(&pool);
    let owner = setup_agent(&pool, project, "GreenCastle");
    let live_pool = &pool;
    let empty = block_on(|cx| async move {
        // The tool fingerprints requested paths even when conflicts leave no
        // paths to grant in the atomic DB call. That empty result is durable.
        queries::create_file_reservations_idempotent(
            &cx,
            live_pool,
            project,
            owner,
            &[],
            3600,
            true,
            "reason",
            IdempotencyClaim {
                project_id: project,
                tool: "file_reservation_paths",
                key: "empty-grant",
                fingerprint: "requested-src-after-conflict",
            },
        )
        .await
    })
    .into_result()
    .unwrap();
    assert!(matches!(empty, IdempotentOutcome::Fresh(ref rows) if rows.is_empty()));
    drop(pool);
    let storage = dir.path().join("empty-archive");
    std::fs::create_dir_all(storage.join("projects")).unwrap();
    let candidate = dir.path().join("empty-grant.db");
    mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
        &candidate,
        &storage,
        &source_path,
    )
    .expect("retain the empty grant's retry protection");
    let recovered = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
    let identities = recovered
        .query_sync(
            "SELECT project_id, id FROM agents WHERE name = 'GreenCastle'",
            &[],
        )
        .unwrap();
    let mapped_project = identities[0].get_as::<i64>(0).unwrap();
    let mapped_owner = identities[0].get_as::<i64>(1).unwrap();
    drop(recovered);
    let recovered_pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", candidate.display()),
        storage_root: Some(storage),
        run_migrations: false,
        warmup_connections: 0,
        ..Default::default()
    })
    .unwrap();
    let replay = reserve_idem(
        &recovered_pool,
        mapped_project,
        mapped_owner,
        "src/**",
        "empty-grant",
        "requested-src-after-conflict",
    );
    assert!(matches!(replay, IdempotentOutcome::Replayed(ref rows) if rows.is_empty()));
    assert!(matches!(
        reserve_idem(
            &recovered_pool,
            mapped_project,
            mapped_owner,
            "different/**",
            "empty-grant",
            "different-request",
        ),
        IdempotentOutcome::Conflict(_)
    ));
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM file_reservations"),
        0
    );
    assert_eq!(
        count_rows(&candidate, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn live_salvage_refuses_unverifiable_reservation_receipt_and_rolls_back_all_leases() {
    use mcp_agent_mail_db::{CanonicalDbConn, DbConn};
    use sqlmodel_core::Value;

    for lost_release in [false, true] {
        let (pool, dir, source_path) = make_pool();
        let project = setup_project(&pool);
        let owner = setup_agent(&pool, project, "GreenCastle");
        reserve_idem(
            &pool,
            project,
            owner,
            "first/**",
            "A-valid",
            "first-request",
        );
        let IdempotentOutcome::Fresh(second) = reserve_idem(
            &pool,
            project,
            owner,
            "second/**",
            "Z-invalid",
            "second-request",
        ) else {
            panic!("second reservation must be fresh");
        };
        let source = DbConn::open_file(source_path.display().to_string()).unwrap();
        if lost_release {
            // Ledger membership is terminal even with timestamp zero. The
            // existing merger skips that marker, so the claim must refuse
            // promotion instead of certifying a resurrected active lease.
            source.execute_sync(
                "INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (?, 0)",
                &[Value::BigInt(second[0].id.unwrap())],
            ).unwrap();
        } else {
            let mut wrong: serde_json::Value = serde_json::to_value(&second).unwrap();
            wrong[0]["path_pattern"] = serde_json::json!("unrelated/**");
            source.execute_sync(
                "UPDATE idempotency_keys SET result_json = ? WHERE idempotency_key = 'Z-invalid'",
                &[Value::Text(wrong.to_string())],
            ).unwrap();
        }
        let recorded: Vec<String> = source
            .query_sync(
                "SELECT result_json FROM idempotency_keys ORDER BY idempotency_key",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get_as::<String>(0).unwrap())
            .collect();
        drop(source);
        drop(pool);
        let storage = dir.path().join("empty-archive");
        std::fs::create_dir_all(storage.join("projects")).unwrap();
        let candidate = dir.path().join("refused-reservation.db");
        let error = mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_live_salvage(
            &candidate,
            &storage,
            &source_path,
        )
        .expect_err("unverifiable reservation receipts must protect the entire merge");
        let detail = error.to_string();
        assert!(detail.contains("send idempotency recovery refused:"));
        assert!(
            detail.contains(if lost_release {
                "terminal source lease became active"
            } else {
                "recorded immutable lease identity differs"
            }),
            "{detail}"
        );
        let refused = CanonicalDbConn::open_file(candidate.display().to_string()).unwrap();
        for table in [
            "idempotency_keys",
            "file_reservations",
            "file_reservation_releases",
            "projects",
            "agents",
        ] {
            assert_eq!(
                refused
                    .query_sync(&format!("SELECT COUNT(*) FROM {table}"), &[],)
                    .unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                0,
                "rollback {table}"
            );
        }
        drop(refused);
        let unchanged = DbConn::open_file(source_path.display().to_string()).unwrap();
        let after: Vec<String> = unchanged
            .query_sync(
                "SELECT result_json FROM idempotency_keys ORDER BY idempotency_key",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get_as::<String>(0).unwrap())
            .collect();
        assert_eq!(after, recorded);
        assert_eq!(
            count_rows(&source_path, "SELECT COUNT(*) FROM file_reservations"),
            2
        );
    }
}

#[test]
fn idempotency_lookup_is_read_only_and_preserves_scope_and_expired_rows() {
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let other_pid = setup_project(&pool);
    let agent = setup_agent(&pool, pid, "GreenCastle");
    let read_pool = DbPool::new_query_only(&DbPoolConfig {
        database_url: format!("sqlite:///{}", db_path.display()),
        storage_root: Some(db_path.parent().expect("db parent").join("storage")),
        max_connections: 1,
        min_connections: 1,
        run_migrations: false,
        warmup_connections: 0,
        ..DbPoolConfig::default()
    })
    .expect("query-only idempotency pool");

    // Keep a real pooled reader alive across the writer's commit. Opening the
    // reader only after the key exists misses obsolete pager snapshots.
    let replay_pool = &read_pool;
    let missing = block_on(|cx| async move {
        queries::lookup_idempotency_result::<serde_json::Value>(
            &cx,
            replay_pool,
            IdempotencyClaim {
                project_id: pid,
                tool: "file_reservation_paths",
                key: "LOOKUP",
                fingerprint: "fp-A",
            },
        )
        .await
    })
    .into_result()
    .expect("prime read-only lookup before the key is committed");
    assert!(missing.is_none(), "uncommitted key cannot replay");

    let IdempotentOutcome::Fresh(original) =
        reserve_idem(&pool, pid, agent, "src/lib.rs", "LOOKUP", "fp-A")
    else {
        panic!("first reservation is fresh");
    };

    let replay_pool = &read_pool;
    block_on(|cx| async move {
        let claim = IdempotencyClaim {
            project_id: pid,
            tool: "file_reservation_paths",
            key: "LOOKUP",
            fingerprint: "fp-A",
        };
        let replay =
            queries::lookup_idempotency_result::<Vec<mcp_agent_mail_db::FileReservationRow>>(
                &cx,
                replay_pool,
                claim,
            )
            .await
            .into_result()
            .expect("query-only lookup")
            .expect("recorded key")
            .expect("matching payload");
        assert_eq!(replay[0].id, original[0].id);
        assert_eq!(replay[0].expires_ts, original[0].expires_ts);

        let changed =
            queries::lookup_idempotency_result::<Vec<mcp_agent_mail_db::FileReservationRow>>(
                &cx,
                replay_pool,
                IdempotencyClaim {
                    fingerprint: "fp-B",
                    ..claim
                },
            )
            .await
            .into_result()
            .expect("query-only conflict lookup")
            .expect("recorded key")
            .expect_err("changed payload is a typed conflict");
        assert_eq!(changed.original_fingerprint, "fp-A");
        assert_eq!(changed.attempted_fingerprint, "fp-B");

        for missing in [
            IdempotencyClaim {
                project_id: other_pid,
                ..claim
            },
            IdempotencyClaim {
                tool: "send_message",
                ..claim
            },
            IdempotencyClaim {
                key: "MISSING",
                ..claim
            },
        ] {
            let lookup =
                queries::lookup_idempotency_result::<serde_json::Value>(&cx, replay_pool, missing)
                    .await
                    .into_result()
                    .expect("scoped lookup");
            assert!(lookup.is_none(), "unrelated scope cannot replay the key");
        }
    });

    expire_all_idempotency_keys(&db_path);
    let expired = block_on(|cx| async move {
        queries::lookup_idempotency_result::<serde_json::Value>(
            &cx,
            &read_pool,
            IdempotencyClaim {
                project_id: pid,
                tool: "file_reservation_paths",
                key: "LOOKUP",
                fingerprint: "fp-A",
            },
        )
        .await
    })
    .into_result()
    .expect("expired lookup remains read-only");
    assert!(expired.is_none());
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys"),
        1,
        "read-only lookup must not prune an expired key"
    );
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM file_reservations"),
        1,
        "lookups never alter the recorded grant"
    );
}

#[test]
fn idempotency_lookup_rejects_corrupt_recorded_results_without_regranting() {
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let agent = setup_agent(&pool, pid, "GreenCastle");
    reserve_idem(&pool, pid, agent, "src/lib.rs", "CORRUPT", "fp-A");
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("open corruption fixture connection");
    conn.execute_raw("UPDATE idempotency_keys SET result_json = 'not JSON'")
        .expect("corrupt only the retained result");
    drop(conn);

    let result = block_on(|cx| async move {
        queries::lookup_idempotency_result::<Vec<mcp_agent_mail_db::FileReservationRow>>(
            &cx,
            &pool,
            IdempotencyClaim {
                project_id: pid,
                tool: "file_reservation_paths",
                key: "CORRUPT",
                fingerprint: "fp-A",
            },
        )
        .await
    });
    let Outcome::Err(error) = result else {
        panic!("corrupt replay must fail closed, got {result:?}");
    };
    assert!(error.to_string().contains("stored result is undecodable"));
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM file_reservations"),
        1
    );
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys"),
        1
    );
}

#[test]
fn reservation_reacquire_updates_intent_without_bypassing_conflicts_or_replay() {
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let holder = setup_agent(&pool, pid, "GreenCastle");
    let peer = setup_agent(&pool, pid, "BlueLake");

    block_on(|cx| async move {
        let shared = queries::create_file_reservations(
            &cx,
            &pool,
            pid,
            holder,
            &["src/lib.rs"],
            3600,
            false,
            "observe",
        )
        .await
        .into_result()
        .expect("shared lease");
        let id = shared[0].id;
        let claim = IdempotencyClaim {
            project_id: pid,
            tool: "file_reservation_paths",
            key: "UPGRADE",
            fingerprint: "exclusive-edit",
        };
        let upgraded = queries::create_file_reservations_idempotent(
            &cx,
            &pool,
            pid,
            holder,
            &["src/lib.rs"],
            3600,
            true,
            "edit",
            claim,
        )
        .await
        .into_result()
        .expect("exclusive upgrade");
        let IdempotentOutcome::Fresh(upgraded) = upgraded else {
            panic!("upgrade must be fresh");
        };
        assert_eq!(upgraded[0].id, id);
        assert_eq!(upgraded[0].exclusive, 1);
        assert_eq!(upgraded[0].reason, "edit");

        let refused = queries::create_file_reservations(
            &cx,
            &pool,
            pid,
            peer,
            &["src/lib.rs"],
            3600,
            false,
            "peer observe",
        )
        .await;
        assert!(matches!(
            refused,
            Outcome::Err(mcp_agent_mail_db::DbError::ResourceBusy(_))
        ));

        let downgraded = queries::create_file_reservations(
            &cx,
            &pool,
            pid,
            holder,
            &["src/lib.rs"],
            3600,
            false,
            "review",
        )
        .await
        .into_result()
        .expect("shared downgrade");
        assert_eq!(downgraded[0].id, id);
        assert_eq!(downgraded[0].exclusive, 0);
        assert_eq!(downgraded[0].reason, "review");

        let replay = queries::create_file_reservations_idempotent(
            &cx,
            &pool,
            pid,
            holder,
            &["src/lib.rs"],
            3600,
            true,
            "edit",
            claim,
        )
        .await
        .into_result()
        .expect("replay original upgrade");
        let IdempotentOutcome::Replayed(replayed) = replay else {
            panic!("old key must replay");
        };
        assert_eq!(replayed[0].id, id);
        assert_eq!(replayed[0].exclusive, 1);
        assert_eq!(replayed[0].reason, "edit");
        assert_eq!(replayed[0].expires_ts, upgraded[0].expires_ts);

        queries::create_file_reservations(
            &cx,
            &pool,
            pid,
            peer,
            &["src/lib.rs"],
            3600,
            false,
            "peer observe",
        )
        .await
        .into_result()
        .expect("replay must preserve current shared mode, so peer can join");
        let refused_upgrade = queries::create_file_reservations(
            &cx,
            &pool,
            pid,
            holder,
            &["src/lib.rs"],
            3600,
            true,
            "blocked edit",
        )
        .await;
        assert!(matches!(
            refused_upgrade,
            Outcome::Err(mcp_agent_mail_db::DbError::ResourceBusy(_))
        ));

        let active = queries::get_active_reservations(&cx, &pool, pid)
            .await
            .into_result()
            .expect("active leases");
        let current = active
            .iter()
            .find(|row| row.agent_id == holder)
            .expect("holder lease");
        assert_eq!(current.id, id);
        assert_eq!(
            current.exclusive, 0,
            "failed upgrade must not change shared intent"
        );
        assert_eq!(current.reason, "review");
        assert_eq!(current.expires_ts, downgraded[0].expires_ts);
    });
    assert_eq!(
        count_rows(&db_path, "SELECT COUNT(*) FROM file_reservations"),
        2
    );
}

#[test]
fn retention_window_replays_in_window_but_prunes_after_expiry() {
    // Criterion (c): a replay inside the window succeeds (covered above and here),
    // and once the record is past `expires_ts` the pruning check treats the key
    // as fresh — a subsequent call applies a NEW mutation instead of replaying.
    let (pool, _dir, db_path) = make_pool();
    let pid = setup_project(&pool);
    let agent = setup_agent(&pool, pid, "GreenCastle");

    // Prove retention via the idempotency_keys table itself (fully under this
    // layer's control), not via reservation row counts — the reservation layer
    // renews a holder's same-path lease instead of inserting a distinct row, so
    // it is the wrong observable. `created_ts` of the single key record tells us
    // whether a call recorded a NEW key (fresh) or left the record untouched
    // (replay). The Fresh/Replayed outcomes are themselves the criterion-(c)
    // proof; this corroborates them at the durable layer.
    let key_count = || count_rows(&db_path, "SELECT COUNT(*) FROM idempotency_keys");
    let key_created_ts = || count_rows(&db_path, "SELECT created_ts FROM idempotency_keys");

    // Fresh record (default 24h retention window).
    let fresh = reserve_idem(&pool, pid, agent, "docs/**", "TTL1", "fp-A");
    assert!(matches!(fresh, IdempotentOutcome::Fresh(_)));
    assert_eq!(key_count(), 1);
    let ts_original = key_created_ts();
    assert!(ts_original > 0, "fresh key must record a created_ts");

    // In-window retry replays: the stored record is returned untouched.
    let in_window = reserve_idem(&pool, pid, agent, "docs/**", "TTL1", "fp-A");
    assert!(in_window.is_replayed(), "in-window retry must replay");
    assert_eq!(key_count(), 1, "a replay records no new key");
    assert_eq!(
        key_created_ts(),
        ts_original,
        "a replay must not rewrite the key record"
    );

    // Age the key past its window; the next call prunes it and is treated fresh.
    expire_all_idempotency_keys(&db_path);
    let after_expiry = reserve_idem(&pool, pid, agent, "docs/**", "TTL1", "fp-A");
    assert!(
        matches!(after_expiry, IdempotentOutcome::Fresh(_)),
        "an expired key must be pruned and treated as fresh, got {after_expiry:?}"
    );
    // Exactly one key remains (expired pruned, fresh inserted), and it is a NEW
    // record — a strictly newer created_ts proves the prune-then-record path ran
    // rather than a stale replay.
    assert_eq!(
        key_count(),
        1,
        "pruning must leave exactly the one fresh key"
    );
    assert!(
        key_created_ts() > ts_original,
        "the pruned key was re-recorded fresh (newer created_ts)"
    );
}

#[test]
fn keys_are_scoped_per_tool() {
    // The same key value under different tools must not collide.
    let (pool, _dir, _db_path) = make_pool();
    let pid = setup_project(&pool);
    let sender = setup_agent(&pool, pid, "GreenCastle");
    let recipient = setup_agent(&pool, pid, "BlueLake");

    // Key "SHARED" first used by send_message.
    let msg = send_idem(&pool, pid, sender, recipient, "hi", "SHARED", "fp-msg");
    assert!(matches!(msg, IdempotentOutcome::Fresh(_)));

    // Same key value under file_reservation_paths must be independent (Fresh),
    // not a conflict or replay of the send_message record.
    let res = reserve_idem(&pool, pid, sender, "src/**", "SHARED", "fp-res");
    assert!(
        matches!(res, IdempotentOutcome::Fresh(_)),
        "same key under a different tool must be independent, got {res:?}"
    );
}
