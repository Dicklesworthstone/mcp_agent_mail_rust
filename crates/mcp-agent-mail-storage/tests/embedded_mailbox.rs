//! External consumer of the public embedded boundary, with actual process restarts.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::idempotency::IdempotentOutcome;
use mcp_agent_mail_db::queries::{self, AgentCredentialProof, MessageSenderProof};
use mcp_agent_mail_db::{DbError, DbPool, DbPoolConfig, create_pool};
use mcp_agent_mail_storage::mailbox::{
    ArchivePublication, Mailbox, MailboxError, MailboxRecoveryCursor, Recipient, RecipientKind,
    ReservationRequest, SendRequest,
};
use serde_json::{Value, json};

const CHILD_TEST: &str = "embedded_mailbox::consumer_process_fixture";
const THREAD: &str = "embedded-consumer";
const FIXTURE_DIR: &str = "AM_EMBEDDED_MAILBOX_FIXTURE_DIR";
const FIXTURE_PHASE: &str = "AM_EMBEDDED_MAILBOX_FIXTURE_PHASE";
const BAD_CONTROL: &str = "failing control: hidden delivery must not be visible";

fn success<T, E: Debug>(outcome: Outcome<T, E>) -> T {
    outcome.into_result().expect("embedded consumer operation")
}

fn receipt<T>(value: &IdempotentOutcome<T>) -> &T {
    value
        .result()
        .expect("a committed receipt, not a key conflict")
}

fn proof(project_id: i64, name: &'static str, token: &'static str) -> MessageSenderProof<'static> {
    MessageSenderProof::Token(AgentCredentialProof {
        project_id,
        agent_name: name,
        registration_token: token,
    })
}

async fn actor(cx: &Cx, pool: &DbPool, project_id: i64, name: &str, token: &str) {
    let row = success(
        queries::register_agent(
            cx,
            pool,
            project_id,
            name,
            "embedded-consumer",
            "fixture",
            None,
            None,
            None,
        )
        .await,
    );
    success(queries::update_agent_registration_token(cx, pool, row.id.unwrap(), token).await);
}

fn run_child(root: &Path, phase: &str) -> Output {
    let mut child = Command::new(std::env::current_exe().expect("integration test executable"))
        .args(["--exact", CHILD_TEST, "--ignored", "--nocapture"])
        // Explicitly permit this disposable project's tempfile path. The
        // database and archive config are still injected by the consumer.
        .env("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")
        .env(FIXTURE_DIR, root)
        .env(FIXTURE_PHASE, phase)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn isolated consumer");
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut expired = false;
    while child.try_wait().expect("poll isolated consumer").is_none() {
        if Instant::now() >= deadline {
            expired = true;
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect isolated consumer");
    assert!(
        !expired,
        "{phase} consumer exceeded its deadline:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

#[test]
fn consumer_boundary_survives_process_restart_and_rejects_bad_control() {
    let dir = tempfile::tempdir().expect("disposable mailbox");
    std::fs::create_dir(dir.path().join("project")).expect("project directory");
    for phase in ["initialize", "restart"] {
        let output = run_child(dir.path(), phase);
        assert!(
            output.status.success(),
            "{phase} consumer failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    let control = run_child(dir.path(), "bad-visibility-control");
    assert!(
        !control.status.success(),
        "the deliberately wrong oracle must fail"
    );
    assert!(
        String::from_utf8_lossy(&control.stderr).contains(BAD_CONTROL),
        "control failed for an unrelated reason:\n{}\n{}",
        String::from_utf8_lossy(&control.stdout),
        String::from_utf8_lossy(&control.stderr)
    );
    println!(
        "EMBEDDED_MAILBOX_RESULT {{\"passed_phases\":2,\"rejected_controls\":1,\"process_restarts\":1}}"
    );
}

#[test]
#[ignore = "launched in isolated subprocesses by the consumer boundary test"]
fn consumer_process_fixture() {
    let root = std::env::var_os(FIXTURE_DIR).expect("parent supplies disposable root");
    let phase = std::env::var(FIXTURE_PHASE).expect("parent supplies fixture phase");
    let root = Path::new(&root);
    let config = Config {
        database_url: format!("sqlite:///{}", root.join("mailbox.db").display()),
        storage_root: root.join("storage"),
        ..Config::default()
    };
    std::fs::create_dir_all(&config.storage_root).expect("injected archive root");
    let pool = create_pool(&DbPoolConfig {
        database_url: config.database_url.clone(),
        storage_root: Some(config.storage_root.clone()),
        min_connections: 1,
        max_connections: 1,
        warmup_connections: 0,
        run_migrations: true,
        ..DbPoolConfig::default()
    })
    .expect("injected one-connection live pool");
    let cx = Cx::for_testing();
    let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("consumer-owned runtime");
    runtime.block_on(consumer_phase(&cx, &config, &pool, root, &phase));
}

#[allow(clippy::too_many_lines)]
async fn consumer_phase(cx: &Cx, config: &Config, pool: &DbPool, root: &Path, phase: &str) {
    let human_key = root.join("project").to_string_lossy().into_owned();
    // Registration is the host's trusted setup path; subsequent mailbox
    // mutations use the public authenticated storage boundary.
    let project = success(queries::ensure_project(cx, pool, &human_key).await);
    let project_id = project.id.expect("project identity");
    let initializing = phase == "initialize";
    if initializing {
        actor(cx, pool, project_id, "BlueLake", "sender-token").await;
        actor(cx, pool, project_id, "RedFox", "recipient-token").await;
        actor(cx, pool, project_id, "GreenStone", "blind-token").await;
        actor(cx, pool, project_id, "SilverPine", "outsider-token").await;
    }
    let sender_id = success(queries::get_agent(cx, pool, project_id, "BlueLake").await)
        .id
        .unwrap();
    let recipient_id = success(queries::get_agent(cx, pool, project_id, "RedFox").await)
        .id
        .unwrap();
    let blind_id = success(queries::get_agent(cx, pool, project_id, "GreenStone").await)
        .id
        .unwrap();
    let outsider_id = success(queries::get_agent(cx, pool, project_id, "SilverPine").await)
        .id
        .unwrap();
    let sender = success(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            sender_id,
            proof(project_id, "BlueLake", "sender-token"),
        )
        .await,
    );
    let recipient = success(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            recipient_id,
            proof(project_id, "RedFox", "recipient-token"),
        )
        .await,
    );
    let outsider = success(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            outsider_id,
            proof(project_id, "SilverPine", "outsider-token"),
        )
        .await,
    );
    if phase == "bad-visibility-control" {
        let visible = success(recipient.thread(cx, THREAD, 10).await);
        assert_eq!(visible.len(), 3, "{BAD_CONTROL}");
        return;
    }
    assert!(matches!(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            recipient_id,
            proof(project_id, "RedFox", "wrong-token")
        )
        .await,
        Outcome::Err(_)
    ));
    assert!(matches!(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            recipient_id,
            proof(project_id, "BlueLake", "sender-token")
        )
        .await,
        Outcome::Err(_)
    ));
    let recipients = [
        Recipient {
            agent_id: recipient_id,
            kind: RecipientKind::To,
        },
        Recipient {
            agent_id: blind_id,
            kind: RecipientKind::Bcc,
        },
    ];
    let first_request = SendRequest {
        subject: "Kickoff",
        body_md: "Implement the storage boundary.",
        recipients: &recipients,
        thread_id: Some(THREAD),
        topic: Some("storage"),
        importance: "normal",
        ack_required: true,
        idempotency_key: Some("kickoff-v1"),
    };
    let grant_request = ReservationRequest {
        paths: &["src/**"],
        ttl_seconds: 3600,
        exclusive: true,
        reason: "implement mailbox",
        idempotency_key: Some("lease-v1"),
    };
    let checkpoint_path = root.join("committed-receipts.json");
    let first_id;
    let lease_id;
    let expected_ack;
    if initializing {
        // Retain the committed receipt across failed archive publication.
        // Seed the allocator while the archive is readable so this obstruction
        // exercises post-commit publication rather than the preflight scan.
        success(
            pool.message_id_allocator()
                .archive_seed(cx, pool.storage_root())
                .await,
        );
        let projects = config.storage_root.join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        let blocked = projects.join(&project.slug);
        std::fs::write(&blocked, b"intentional publication obstruction").unwrap();
        let deferred = success(sender.send(cx, &first_request).await);
        assert!(matches!(deferred.value, IdempotentOutcome::Fresh(_)));
        assert!(matches!(
            deferred.archive,
            ArchivePublication::Deferred { .. }
        ));
        first_id = receipt(&deferred.value).id.unwrap();
        std::fs::rename(&blocked, root.join("preserved-publication-obstruction")).unwrap();
        let retry = success(sender.send(cx, &first_request).await);
        assert!(retry.value.is_replayed());
        assert_eq!(receipt(&retry.value).id, Some(first_id));
        assert_eq!(retry.archive, ArchivePublication::Published);
        let inbox = success(recipient.inbox(cx, None, 10, true).await);
        assert_eq!(inbox.len(), 1, "retry must not redeliver");
        assert_eq!(inbox[0].message.id, Some(first_id));
        check_read_without_ack(cx, &recipient, &outsider, first_id).await;
        let conflict = success(
            sender
                .send(
                    cx,
                    &SendRequest {
                        subject: "Changed",
                        ..first_request
                    },
                )
                .await,
        );
        assert!(conflict.value.is_conflict());
        assert_eq!(conflict.archive, ArchivePublication::NotRequired);
        let ack = success(recipient.acknowledge(cx, first_id, Some("ack-v1")).await);
        expected_ack = *receipt(&ack);
        assert!(expected_ack.0 > 0 && expected_ack.1 > 0);
        let reply_to = [Recipient {
            agent_id: sender_id,
            kind: RecipientKind::To,
        }];
        let reply = success(
            recipient
                .send(
                    cx,
                    &SendRequest {
                        subject: "Ready",
                        body_md: "The consumer is ready.",
                        recipients: &reply_to,
                        thread_id: Some(THREAD),
                        topic: None,
                        importance: "normal",
                        ack_required: false,
                        idempotency_key: Some("ready-v1"),
                    },
                )
                .await,
        );
        assert_eq!(reply.archive, ArchivePublication::Published);
        let private_to = [Recipient {
            agent_id: blind_id,
            kind: RecipientKind::To,
        }];
        let private = success(
            sender
                .send(
                    cx,
                    &SendRequest {
                        subject: "Private",
                        body_md: "Only GreenStone receives this.",
                        recipients: &private_to,
                        thread_id: Some(THREAD),
                        topic: None,
                        importance: "normal",
                        ack_required: false,
                        idempotency_key: Some("private-v1"),
                    },
                )
                .await,
        );
        assert_eq!(private.archive, ArchivePublication::Published);
        assert!(matches!(
            recipient
                .acknowledge(
                    cx,
                    receipt(&private.value).id.unwrap(),
                    Some("forbidden-ack")
                )
                .await,
            Outcome::Err(_)
        ));
        let grant = success(sender.reserve(cx, &grant_request).await);
        assert_eq!(grant.archive, ArchivePublication::Published);
        assert_eq!(receipt(&grant.value).len(), 1);
        lease_id = receipt(&grant.value)[0].id.unwrap();
        let retry = success(sender.reserve(cx, &grant_request).await);
        assert!(retry.value.is_replayed());
        assert_eq!(receipt(&retry.value)[0].id, Some(lease_id));
        assert_eq!(retry.archive, ArchivePublication::Published);
        std::fs::write(
            &checkpoint_path,
            json!({"first_id": first_id,
            "lease_id": lease_id, "ack": expected_ack})
            .to_string(),
        )
        .unwrap();
    } else {
        assert_eq!(phase, "restart");
        let checkpoint: Value =
            serde_json::from_slice(&std::fs::read(&checkpoint_path).unwrap()).unwrap();
        first_id = checkpoint["first_id"].as_i64().unwrap();
        lease_id = checkpoint["lease_id"].as_i64().unwrap();
        expected_ack = (
            checkpoint["ack"][0].as_i64().unwrap(),
            checkpoint["ack"][1].as_i64().unwrap(),
        );
        let replay = success(sender.send(cx, &first_request).await);
        assert!(replay.value.is_replayed());
        assert_eq!(receipt(&replay.value).id, Some(first_id));
        assert_eq!(replay.archive, ArchivePublication::Published);
        let grant = success(sender.reserve(cx, &grant_request).await);
        assert!(grant.value.is_replayed());
        assert_eq!(receipt(&grant.value)[0].id, Some(lease_id));
        assert_eq!(grant.archive, ArchivePublication::Published);
    }
    check_history_and_leases(
        cx,
        &sender,
        &recipient,
        &outsider,
        &grant_request,
        first_id,
        lease_id,
        expected_ack,
        initializing,
    )
    .await;
}

async fn check_read_without_ack(
    cx: &Cx,
    recipient: &Mailbox<'_>,
    outsider: &Mailbox<'_>,
    message_id: i64,
) {
    let unread = success(recipient.inbox(cx, None, 10, true).await);
    assert_eq!(unread.len(), 1);
    assert_eq!((unread[0].read_ts, unread[0].ack_ts), (None, None));
    assert!(matches!(
        outsider.mark_read(cx, message_id).await,
        Outcome::Err(_)
    ));
    let read_ts = success(recipient.mark_read(cx, message_id).await);
    assert!(read_ts > 0);
    assert_eq!(success(recipient.mark_read(cx, message_id).await), read_ts);
    let read = success(recipient.inbox(cx, None, 10, true).await);
    assert_eq!(read[0].message.id, Some(message_id));
    assert_eq!(
        (read[0].read_ts, read[0].ack_ts),
        (Some(read_ts), None),
        "consuming the message must leave its acknowledgement pending"
    );
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn check_history_and_leases(
    cx: &Cx,
    sender: &Mailbox<'_>,
    recipient: &Mailbox<'_>,
    outsider: &Mailbox<'_>,
    grant_request: &ReservationRequest<'_>,
    first_id: i64,
    lease_id: i64,
    expected_ack: (i64, i64),
    initializing: bool,
) {
    // This expected history is independent of the database/archive readers.
    let expected = BTreeMap::from([
        (
            "Kickoff".to_string(),
            "Implement the storage boundary.".to_string(),
        ),
        ("Ready".to_string(), "The consumer is ready.".to_string()),
    ]);
    let thread = success(recipient.thread(cx, THREAD, 10).await);
    assert_eq!(thread.len(), expected.len());
    assert_eq!(
        thread
            .iter()
            .map(|row| (row.subject.clone(), row.body_md.clone()))
            .collect::<BTreeMap<_, _>>(),
        expected
    );
    let kickoff = thread.iter().find(|row| row.id == first_id).unwrap();
    let envelope: Value = serde_json::from_str(&kickoff.recipients).unwrap();
    assert!(envelope.get("bcc").is_none(), "non-sender BCC privacy");
    let latest = success(recipient.thread(cx, THREAD, 1).await);
    assert_eq!(latest.len(), 1);
    assert_eq!(
        latest[0].subject, "Ready",
        "hidden newer messages cannot consume the limit"
    );
    assert!(success(outsider.thread(cx, THREAD, 10).await).is_empty());
    assert!(success(outsider.inbox(cx, None, 10, true).await).is_empty());
    let ack = success(recipient.acknowledge(cx, first_id, Some("ack-v1")).await);
    assert!(ack.is_replayed());
    assert_eq!(*receipt(&ack), expected_ack);
    let inbox = success(recipient.inbox(cx, None, 10, true).await);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].read_ts, Some(expected_ack.0));
    assert_eq!(inbox[0].ack_ts, Some(expected_ack.1));
    let overlapping = ReservationRequest {
        paths: &["src/lib.rs"],
        ttl_seconds: grant_request.ttl_seconds,
        exclusive: true,
        reason: "competing edit",
        idempotency_key: None,
    };
    assert!(matches!(
        recipient.reserve(cx, &overlapping).await,
        Outcome::Err(MailboxError::Database(DbError::ResourceBusy(_)))
    ));
    let foreign_release = success(recipient.release(cx, None, Some(&[lease_id])).await);
    assert!(foreign_release.value.is_empty());
    assert_eq!(foreign_release.archive, ArchivePublication::NotRequired);

    if !initializing {
        let released = success(sender.release(cx, None, Some(&[lease_id])).await);
        assert_eq!(released.value.len(), 1);
        assert!(released.value[0].released_ts.is_some());
        assert_eq!(released.archive, ArchivePublication::Published);
        let stale = success(sender.reserve(cx, grant_request).await);
        assert!(stale.value.is_replayed());
        assert!(
            receipt(&stale.value)[0].released_ts.is_none(),
            "the original receipt stays frozen"
        );
        assert_eq!(
            stale.archive,
            ArchivePublication::NotRequired,
            "a historical grant cannot resurrect authority"
        );
        let acquired = success(recipient.reserve(cx, &overlapping).await);
        assert!(matches!(acquired.value, IdempotentOutcome::Fresh(_)));
        assert_eq!(acquired.archive, ArchivePublication::Published);
        let mut cursor = MailboxRecoveryCursor::settled_before(mcp_agent_mail_db::now_micros());
        let report = success(
            sender
                .repair(cx, &mut cursor, &AtomicBool::new(false))
                .await,
        );
        assert!(report.agents.is_ok(), "{:?}", report.agents);
        assert!(report.messages.is_ok(), "{:?}", report.messages);
        assert!(
            report.active_reservations.is_ok(),
            "{:?}",
            report.active_reservations
        );
        assert!(
            report.released_reservations.is_ok(),
            "{:?}",
            report.released_reservations
        );
    }
    println!(
        "EMBEDDED_MAILBOX_PHASE {}",
        json!({
            "phase": if initializing { "initialize" } else { "restart" },
            "visible_messages": thread.len(), "inbox_deliveries": inbox.len(),
            "ack_replayed": ack.is_replayed(),
        })
    );
}
