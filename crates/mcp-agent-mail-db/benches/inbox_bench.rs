//! Criterion benchmark for the inbox-fetch hot path.
//!
//! Seeds an in-memory DB with 10K messages distributed across agents,
//! then measures `fetch_inbox_rows_from_conn` at various limits.
//! The GH#399 sparse-shared cases hold the delivery population fixed while
//! increasing unrelated project traffic, including an entirely read inbox.
//! The GH#286/GH#419 cursor cases cover empty tail polls, positioning, a
//! 550-event backlog, and first pages up to 36K retained recipient events.
//! Repeated polls also resume from an exhausted invisible shared history.
//! All cases use the runtime database engine.

use std::cell::OnceCell;
use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use mcp_agent_mail_db::DbConn;
use mcp_agent_mail_db::schema;
use mcp_agent_mail_db::sync::{
    InboxDeliveryEvent, InboxEventPosition, fetch_inbox_metadata_rows_from_conn,
    fetch_inbox_rows_from_conn, inbox_delivery_events_from_conn,
};
use sqlmodel_core::Value;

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

fn seeded_conn(n_messages: usize) -> (DbConn, i64, Vec<i64>) {
    seeded_conn_with_body_bytes(n_messages, 0)
}

fn seeded_conn_with_body_bytes(n_messages: usize, body_bytes: usize) -> (DbConn, i64, Vec<i64>) {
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

    conn.execute_raw("BEGIN IMMEDIATE")
        .expect("begin benchmark seed transaction");

    conn.execute_sync(
        "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'bench', '/tmp/bench', 1000000)",
        &[],
    )
    .expect("insert project");
    let project_id = 1;

    let n_agents: usize = 20;
    let mut agent_ids = Vec::with_capacity(n_agents);
    for i in 0..n_agents {
        let agent_id = i64::try_from(i + 1).expect("benchmark agent id fits i64");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, \
             inception_ts, last_active_ts) VALUES (?1, ?2, ?3, 'bench', 'bench', 'bench', 1000000, 1000000)",
            &[
                Value::BigInt(agent_id),
                Value::BigInt(project_id),
                Value::Text(format!("Agent{i}")),
            ],
        )
        .expect("insert agent");
        agent_ids.push(agent_id);
    }

    let base_ts: i64 = 1_700_000_000_000_000;
    let body_padding = "x".repeat(body_bytes);
    for i in 0..n_messages {
        let sender_idx = i % n_agents;
        let i_i64 = i64::try_from(i).expect("benchmark message index fits i64");
        let msg_id = i_i64 + 1;
        let ts = base_ts + i_i64 * 1_000_000;
        let importance = if i % 20 == 0 { "urgent" } else { "normal" };
        let ack_req = i64::from(i % 10 == 0);
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, importance, \
             ack_required, thread_id, created_ts, recipients_json, attachments) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '[]', '[]')",
            &[
                Value::BigInt(msg_id),
                Value::BigInt(project_id),
                Value::BigInt(agent_ids[sender_idx]),
                Value::Text(format!("Subject {i}")),
                Value::Text(format!(
                    "Body of message {i} with some realistic length content. {body_padding}"
                )),
                Value::Text(importance.to_string()),
                Value::BigInt(ack_req),
                Value::Text(format!("thread-{}", i / 5)),
                Value::BigInt(ts),
            ],
        )
        .expect("insert message");

        let recipient_idx = (i + 1) % n_agents;
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'to')",
            &[
                Value::BigInt(msg_id),
                Value::BigInt(agent_ids[recipient_idx]),
            ],
        )
        .expect("insert recipient");

        if i % 3 == 0 {
            let cc_idx = (i + 2) % n_agents;
            conn.execute_sync(
                "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?1, ?2, 'cc')",
                &[Value::BigInt(msg_id), Value::BigInt(agent_ids[cc_idx])],
            )
            .expect("insert cc recipient");
        }
    }

    conn.execute_raw("COMMIT")
        .expect("commit benchmark seed transaction");

    (conn, project_id, agent_ids)
}

fn bench_inbox_fetch(c: &mut Criterion) {
    let state = OnceCell::new();

    let mut group = c.benchmark_group("inbox_fetch_10k");
    group.sample_size(100);

    for limit in [50, 200, 1000] {
        group.bench_with_input(BenchmarkId::new("limit", limit), &limit, |b, &lim| {
            let (conn, project_id, agent_ids) = state.get_or_init(|| seeded_conn(10_000));
            b.iter(|| {
                black_box(
                    fetch_inbox_rows_from_conn(
                        conn,
                        *project_id,
                        agent_ids[1],
                        false,
                        false,
                        false,
                        None,
                        lim,
                    )
                    .expect("inbox fetch"),
                )
            });
        });
    }

    group.bench_function("urgent_only", |b| {
        let (conn, project_id, agent_ids) = state.get_or_init(|| seeded_conn(10_000));
        b.iter(|| {
            black_box(
                fetch_inbox_rows_from_conn(
                    conn,
                    *project_id,
                    agent_ids[1],
                    true,
                    false,
                    false,
                    None,
                    200,
                )
                .expect("inbox fetch urgent"),
            )
        });
    });

    group.bench_function("unread_only", |b| {
        let (conn, project_id, agent_ids) = state.get_or_init(|| seeded_conn(10_000));
        b.iter(|| {
            black_box(
                fetch_inbox_rows_from_conn(
                    conn,
                    *project_id,
                    agent_ids[1],
                    false,
                    true,
                    false,
                    None,
                    200,
                )
                .expect("inbox fetch unread"),
            )
        });
    });

    group.finish();
}

fn bench_inbox_fetch_since(c: &mut Criterion) {
    let state = OnceCell::new();
    let midpoint_ts: i64 = 1_700_000_000_000_000 + 5000 * 1_000_000;

    c.bench_function("inbox_fetch_10k_since_midpoint", |b| {
        let (conn, project_id, agent_ids) = state.get_or_init(|| seeded_conn(10_000));
        b.iter(|| {
            black_box(
                fetch_inbox_rows_from_conn(
                    conn,
                    *project_id,
                    agent_ids[1],
                    false,
                    false,
                    false,
                    Some(midpoint_ts),
                    200,
                )
                .expect("inbox fetch since"),
            )
        });
    });
}

fn bench_inbox_fetch_body_policy(c: &mut Criterion) {
    let state = OnceCell::new();

    let mut group = c.benchmark_group("inbox_fetch_body_policy");
    group.sample_size(20);

    group.bench_function("full_bodies_limit_50", |b| {
        let (conn, project_id, agent_ids) =
            state.get_or_init(|| seeded_conn_with_body_bytes(500, 512));
        b.iter(|| {
            black_box(
                fetch_inbox_rows_from_conn(
                    conn,
                    *project_id,
                    agent_ids[1],
                    false,
                    false,
                    false,
                    None,
                    50,
                )
                .expect("full inbox fetch"),
            )
        });
    });

    group.bench_function("metadata_only_limit_50", |b| {
        let (conn, project_id, agent_ids) =
            state.get_or_init(|| seeded_conn_with_body_bytes(500, 512));
        b.iter(|| {
            black_box(
                fetch_inbox_metadata_rows_from_conn(
                    conn,
                    *project_id,
                    agent_ids[1],
                    false,
                    false,
                    false,
                    None,
                    50,
                )
                .expect("metadata inbox fetch"),
            )
        });
    });

    group.finish();
}

fn bench_inbox_stats_query(c: &mut Criterion) {
    let state = OnceCell::new();

    c.bench_function("inbox_count_query_10k", |b| {
        let (conn, project_id, agent_ids) = state.get_or_init(|| seeded_conn(10_000));
        b.iter(|| {
            let rows = conn
                .query_sync(
                    "SELECT COUNT(*) AS cnt FROM message_recipients r \
                     JOIN messages m ON m.id = r.message_id \
                     WHERE r.agent_id = ? AND m.project_id = ?",
                    &[Value::BigInt(agent_ids[1]), Value::BigInt(*project_id)],
                )
                .expect("count query");
            black_box(rows);
        });
    });
}

fn seeded_sparse_shared_conn(unrelated_messages: usize) -> (DbConn, i64, Vec<i64>) {
    let (conn, project_id, agent_ids) = seeded_conn(0);
    let last_id = 256 + i64::try_from(unrelated_messages).expect("fixture size fits i64");
    let body = "x".repeat(512);
    conn.execute_raw("BEGIN IMMEDIATE")
        .expect("begin sparse shared seed");
    for first in (1..=last_id).step_by(128) {
        let last = (first + 127).min(last_id);
        let rows = (first..=last)
            .map(|id| {
                let created = 1_700_000_000_000_000_i64 + id * 1000;
                format!("({id},1,1,'subject-{id}','{body}',{created})")
            })
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_raw(&format!(
            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) VALUES {rows}"
        ))
        .expect("seed sparse shared message headers and bodies");
    }
    conn.execute_raw(
        "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
         SELECT id,project_id,'to',created_ts FROM messages WHERE id <= 256; \
         INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts) \
         SELECT id,2,CASE WHEN id <= 251 THEN 1700000001000000 ELSE NULL END \
         FROM messages WHERE id <= 256; \
         INSERT INTO message_recipients(message_id,agent_id,kind) \
         SELECT id,3,'to' FROM messages WHERE id > 256; \
         COMMIT; PRAGMA query_only = ON",
    )
    .expect("seed shared receipt state and unrelated direct deliveries");
    (conn, project_id, agent_ids)
}

fn bench_sparse_shared_unread(c: &mut Criterion) {
    let mut group = c.benchmark_group("inbox_sparse_shared_unread");
    group.sample_size(20);
    for unrelated in [0, 10_000, 50_000] {
        let state = OnceCell::new();
        for unread in [5, 0] {
            group.bench_with_input(
                BenchmarkId::new(format!("shared256_unread{unread}"), unrelated),
                &unread,
                |b, &unread| {
                    let (conn, project_id, agent_ids) =
                        state.get_or_init(|| seeded_sparse_shared_conn(unrelated));
                    if unread == 0 {
                        conn.execute_raw(
                            "PRAGMA query_only = OFF; \
                             UPDATE project_mailbox_receipts SET read_ts = 1700000001000000 \
                             WHERE agent_id = 2 AND read_ts IS NULL; \
                             PRAGMA query_only = ON",
                        )
                        .expect("mark the final shared deliveries read");
                    }
                    let fetch = || {
                        fetch_inbox_metadata_rows_from_conn(
                            conn,
                            *project_id,
                            agent_ids[1],
                            false,
                            true,
                            false,
                            None,
                            20,
                        )
                        .expect("sparse shared unread inbox")
                    };
                    // Both workloads exhaust their candidates without filling
                    // the limit: unrelated traffic cannot become a scan bound.
                    assert_eq!(fetch().len(), unread);
                    b.iter(|| black_box(fetch()));
                },
            );
        }
    }
    group.finish();
}

fn seeded_cursor_conn(n_messages: usize) -> (DbConn, i64, i64, i64, i64) {
    let (conn, project, agents) = seeded_conn(n_messages);
    let recipient = agents[1];
    // Give this monitor a substantial history while preserving the fixture's
    // other recipients and globally interleaved event sequence numbers.
    conn.execute_raw("BEGIN IMMEDIATE").unwrap();
    conn.execute_sync(
        "INSERT OR IGNORE INTO message_recipients(message_id,agent_id,kind) \
         SELECT id,?,'to' FROM messages ORDER BY id",
        &[Value::BigInt(recipient)],
    )
    .expect("seed cursor recipient history");
    conn.execute_raw("COMMIT; PRAGMA query_only=ON").unwrap();
    let tail = inbox_delivery_events_from_conn(&conn, project, recipient, None, 1)
        .expect("read durable cursor tail")
        .tail_cursor;
    let backlog_after = conn
        .query_sync(
            "SELECT seq FROM inbox_delivery_events WHERE agent_id = ? \
             ORDER BY seq DESC LIMIT 1 OFFSET 550",
            &[Value::BigInt(recipient)],
        )
        .expect("find cursor with 550 later recipient events")[0]
        .get_named::<i64>("seq")
        .unwrap();
    (conn, project, recipient, tail, backlog_after)
}

fn bench_inbox_delivery_cursor(c: &mut Criterion) {
    let mut group = c.benchmark_group("inbox_delivery_cursor");
    group.sample_size(20);
    for history in [1_000, 10_000, 36_000] {
        let state = OnceCell::new();
        for mode in ["empty_tail", "position_now", "backlog_550", "initial_page"] {
            group.bench_function(BenchmarkId::new(mode, history), |b| {
                let (conn, project, recipient, tail, backlog) =
                    state.get_or_init(|| seeded_cursor_conn(history));
                let position = match mode {
                    "empty_tail" => InboxEventPosition::After(Some(*tail)),
                    "position_now" => InboxEventPosition::Now,
                    "backlog_550" => InboxEventPosition::After(Some(*backlog)),
                    _ => InboxEventPosition::After(None),
                };
                let read = || {
                    inbox_delivery_events_from_conn(conn, *project, *recipient, position, 100)
                        .expect("read cursor page")
                };
                let page = read();
                assert_eq!(page.tail_cursor, *tail);
                if matches!(mode, "empty_tail" | "position_now") {
                    assert_eq!(page.events, []);
                    assert!(!page.has_more);
                    assert_eq!(page.next_cursor, *tail);
                } else {
                    assert_eq!(page.events.len(), 100);
                    assert!(page.has_more);
                    assert!(page.events.windows(2).all(|rows| rows[0].seq < rows[1].seq));
                }
                b.iter(|| black_box(read()));
            });
        }
    }
    group.finish();
}

fn seeded_invisible_cursor_conn(n_messages: usize) -> (DbConn, i64, i64) {
    let (conn, project, agents) = seeded_conn(n_messages);
    let recipient = agents.last().copied().expect("fixture has agents") + 1;
    let inception = conn
        .query_sync("SELECT MAX(created_ts) FROM messages", &[])
        .expect("find the end of retained message history")[0]
        .get_as::<i64>(0)
        .unwrap()
        + 1;
    conn.execute_raw("BEGIN IMMEDIATE").unwrap();
    conn.execute_sync(
        "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
         VALUES(?,?,'LateCursor','bench','bench',?,?)",
        &[
            Value::BigInt(recipient),
            Value::BigInt(project),
            Value::BigInt(inception),
            Value::BigInt(inception),
        ],
    )
    .expect("register a monitor after the shared history");
    conn.execute_raw(
        "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
         SELECT id,project_id,'to',created_ts FROM messages; \
         INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
         SELECT project_id,NULL,id,'project',created_ts FROM messages ORDER BY id; \
         COMMIT; PRAGMA query_only=ON",
    )
    .expect("seed shared events invisible to the new monitor");
    (conn, project, recipient)
}

fn bench_exhausted_invisible_cursor(c: &mut Criterion) {
    let mut group = c.benchmark_group("inbox_delivery_cursor_exhausted_shared");
    group.sample_size(20);
    for history in [1_000, 10_000, 36_000] {
        let state = OnceCell::new();
        group.bench_function(BenchmarkId::new("resume_empty", history), |b| {
            let (conn, project, recipient, first) = state.get_or_init(|| {
                let (conn, project, recipient) = seeded_invisible_cursor_conn(history);
                let first =
                    inbox_delivery_events_from_conn(&conn, project, recipient, Some(0), 100)
                        .expect("exhaust invisible shared history");
                assert_eq!(first.events, Vec::<InboxDeliveryEvent>::new());
                assert!(!first.has_more);
                assert!(first.tail_cursor > 0);
                (conn, project, recipient, first)
            });
            let mut cursor = first.next_cursor;
            // Behave like a monitor: persist the returned continuation, never
            // substitute tail_cursor. A stalled continuation therefore keeps
            // its history-dependent cost visible in this benchmark.
            b.iter(|| {
                let page =
                    inbox_delivery_events_from_conn(conn, *project, *recipient, Some(cursor), 100)
                        .expect("resume the last empty page");
                assert_eq!(page.events, Vec::<InboxDeliveryEvent>::new());
                assert!(!page.has_more);
                assert_eq!(page.tail_cursor, first.tail_cursor);
                assert!((cursor..=page.tail_cursor).contains(&page.next_cursor));
                cursor = page.next_cursor;
                black_box(page)
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_inbox_fetch,
    bench_inbox_fetch_since,
    bench_inbox_fetch_body_policy,
    bench_inbox_stats_query,
    bench_sparse_shared_unread,
    bench_inbox_delivery_cursor,
    bench_exhausted_invisible_cursor,
);
criterion_main!(benches);
