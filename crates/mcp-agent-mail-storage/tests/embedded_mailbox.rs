//! External consumer of the public embedded boundary, with actual process restarts.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::idempotency::{IdempotentOutcome, idempotency_retention_secs};
use mcp_agent_mail_db::queries::{self, AgentCredentialProof, MessageSenderProof};
use mcp_agent_mail_db::{DbError, DbPool, DbPoolConfig, create_pool};
use mcp_agent_mail_storage::mailbox::{
    ArchivePublication, Mailbox, MailboxClock, MailboxError, MailboxRecoveryCursor, Recipient,
    RecipientKind, ReservationRequest, SendRequest,
};
use serde_json::{Value, json};

const CHILD_TEST: &str = "embedded_mailbox::consumer_process_fixture";
const THREAD: &str = "embedded-consumer";
const FIXTURE_DIR: &str = "AM_EMBEDDED_MAILBOX_FIXTURE_DIR";
const FIXTURE_PHASE: &str = "AM_EMBEDDED_MAILBOX_FIXTURE_PHASE";
const BAD_CONTROL: &str = "failing control: hidden delivery must not be visible";
const WRONG_OWNER: &str = "failing control: unexpected active lease owner";
const START: i64 = 1_700_000_000_123_456;
const GRANT: i64 = START + 4;
const EXPIRY: i64 = GRANT + 1_000_000;
const CLOCK_PHASES: [&str; 5] = [
    "clock-write",
    "clock-restart",
    "clock-salvage",
    "clock-archive",
    "clock-retention",
];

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
    let recovery_root = dir.path().join("receipt-recovery");
    std::fs::create_dir_all(recovery_root.join("project")).unwrap();
    for phase in ["receipt-failure", "receipt-repair", "receipt-restart"] {
        let output = run_child(&recovery_root, phase);
        assert!(
            output.status.success(),
            "{phase} consumer failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    println!(
        "EMBEDDED_MAILBOX_RECOVERY_RESULT {{\"passed_phases\":3,\"process_restarts\":2,\"ack_retries\":0}}"
    );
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
    run_clock_schedule(&dir.path().join("host-clock"));
}

fn run_clock_schedule(root: &Path) {
    std::fs::create_dir_all(root.join("project")).unwrap();
    for phase in CLOCK_PHASES {
        let output = run_child(root, phase);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{phase} consumer failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let marker = format!("EMBEDDED_CLOCK_PHASE {phase} ");
        assert_eq!(stdout.matches(&marker).count(), 1, "{stdout}");
        assert!(stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"));
        print!("{stdout}");
        if phase == "clock-restart" {
            let control = run_child(root, "clock-wrong-owner");
            assert!(!control.status.success(), "wrong lease owner was accepted");
            assert!(
                String::from_utf8_lossy(&control.stderr).contains(WRONG_OWNER),
                "wrong-owner control failed unexpectedly: {}",
                String::from_utf8_lossy(&control.stderr)
            );
        }
    }
    println!(
        "EMBEDDED_MAILBOX_CLOCK_RESULT {{\"passed_phases\":{},\"processes\":{},\"rejected_controls\":1}}",
        CLOCK_PHASES.len(),
        CLOCK_PHASES.len() + 1
    );
}

#[test]
#[ignore = "launched in isolated subprocesses by the consumer boundary test"]
fn consumer_process_fixture() {
    let root = std::env::var_os(FIXTURE_DIR).expect("parent supplies disposable root");
    let phase = std::env::var(FIXTURE_PHASE).expect("parent supplies fixture phase");
    let root = Path::new(&root);
    let mut config = Config {
        database_url: format!("sqlite:///{}", root.join("mailbox.db").display()),
        storage_root: root.join("storage"),
        ..Config::default()
    };
    let time = Arc::new(AtomicI64::new(match phase.as_str() {
        "clock-write" => START,
        "clock-restart" => EXPIRY,
        _ => EXPIRY + 1,
    }));
    let host_time = Arc::clone(&time);
    let clock = MailboxClock::new(move || Some(host_time.load(Ordering::Acquire)));
    if matches!(phase.as_str(), "clock-salvage" | "clock-archive") {
        recover_clock_store(root, &mut config, &clock, &phase);
    }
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
    if phase.starts_with("clock-") {
        let pool = pool.with_mailbox_clock(clock);
        runtime.block_on(clock_phase(&cx, &config, &pool, root, &phase, &time));
    } else if phase.starts_with("receipt-") {
        runtime.block_on(receipt_recovery_phase(&cx, &config, &pool, root, &phase));
    } else {
        runtime.block_on(consumer_phase(&cx, &config, &pool, root, &phase));
    }
}

fn recover_clock_store(root: &Path, config: &mut Config, clock: &MailboxClock, phase: &str) {
    use mcp_agent_mail_db::reconstruct::{
        reconstruct_from_archive, reconstruct_from_archive_with_private_salvage_and_clock,
    };

    // Each recovery forks from the same committed tree. Its subsequent sends
    // cannot seed another recovery or alter the original retry schedule.
    let checkout = root.join(phase);
    git2::Repository::clone(config.storage_root.to_str().unwrap(), &checkout).unwrap();
    let db = root.join(format!("{phase}.db"));
    let salvage = phase == "clock-salvage";
    let stats = if salvage {
        reconstruct_from_archive_with_private_salvage_and_clock(
            &db,
            &checkout,
            &root.join("mailbox.db"),
            clock,
        )
    } else {
        reconstruct_from_archive(&db, &checkout)
    }
    .expect("reconstruct isolated clock branch");
    assert_eq!(stats.recovery_state_from_salvage, salvage);
    assert_eq!(stats.messages, 2);
    config.database_url = format!("sqlite:///{}", db.display());
    config.storage_root = checkout;
}

struct ClockRun<'a> {
    config: &'a Config,
    pool: &'a DbPool,
    root: &'a Path,
    time: &'a AtomicI64,
    project_id: i64,
    slug: String,
    sender: Mailbox<'a>,
    recipient: Mailbox<'a>,
    sender_id: i64,
    recipient_id: i64,
}

async fn clock_actors<'a>(
    cx: &Cx,
    config: &'a Config,
    pool: &'a DbPool,
    root: &'a Path,
    phase: &str,
    time: &'a AtomicI64,
) -> ClockRun<'a> {
    let human_key = root.join("project").to_string_lossy().into_owned();
    let project = success(queries::ensure_project(cx, pool, &human_key).await);
    let project_id = project.id.unwrap();
    if phase == "clock-write" {
        actor(cx, pool, project_id, "BlueLake", "original").await;
        actor(cx, pool, project_id, "RedFox", "recipient").await;
    }
    let blue = success(queries::get_agent(cx, pool, project_id, "BlueLake").await);
    let red = success(queries::get_agent(cx, pool, project_id, "RedFox").await);
    let authority = |name, inception_ts, token| {
        if matches!(phase, "clock-salvage" | "clock-archive") {
            // The fixture host owns both registrations. Git has no credentials.
            MessageSenderProof::Session {
                project_id,
                agent_name: name,
                inception_ts,
            }
        } else {
            proof(project_id, name, token)
        }
    };
    let sender_id = blue.id.unwrap();
    let recipient_id = red.id.unwrap();
    let token = if phase == "clock-write" {
        "original"
    } else {
        "rotated"
    };
    let sender = authority("BlueLake", blue.inception_ts, token);
    let recipient = authority("RedFox", red.inception_ts, "recipient");
    ClockRun {
        config,
        pool,
        root,
        time,
        project_id,
        slug: project.slug,
        sender_id,
        recipient_id,
        sender: success(Mailbox::open(cx, config, pool, project_id, sender_id, sender).await),
        recipient: success(
            Mailbox::open(cx, config, pool, project_id, recipient_id, recipient).await,
        ),
    }
}

async fn clock_phase(
    cx: &Cx,
    config: &Config,
    pool: &DbPool,
    root: &Path,
    phase: &str,
    time: &AtomicI64,
) {
    let run = clock_actors(cx, config, pool, root, phase, time).await;
    let recipient_id = run.recipient_id;
    let to = [Recipient {
        agent_id: recipient_id,
        kind: RecipientKind::To,
    }];
    let request = SendRequest {
        subject: "Clock",
        body_md: "Observe the lease boundary.",
        recipients: &to,
        thread_id: Some(THREAD),
        topic: None,
        importance: "normal",
        ack_required: true,
        idempotency_key: Some("clock-message"),
    };
    let ids = root.join("clock-ids.json");
    let (message, reply, lease) = if phase == "clock-write" {
        let initial = run.write(cx, &request).await;
        std::fs::write(ids, serde_json::to_vec(&initial).unwrap()).unwrap();
        initial
    } else {
        serde_json::from_slice(&std::fs::read(ids).unwrap()).unwrap()
    };
    run.check_history(cx, message, reply).await;
    match phase {
        "clock-write" | "clock-wrong-owner" => run.check_owner(cx, run.sender_id).await,
        "clock-restart" | "clock-salvage" => {
            run.replay(cx, &request, (message, reply, lease), phase)
                .await;
            run.check_history(cx, message, reply).await;
            run.check_owner(cx, recipient_id).await;
            if phase == "clock-salvage" {
                run.check_retention(cx, &request, message).await;
            }
        }
        "clock-archive" => {
            run.check_owner(cx, recipient_id).await;
            run.fresh_send(cx, &request, message).await;
        }
        _ => {
            assert_eq!(phase, "clock-retention", "unknown clock phase");
            run.check_owner(cx, recipient_id).await;
            run.check_retention(cx, &request, message).await;
        }
    }
    assert_eq!(
        mcp_agent_mail_storage::flush_async_commits_with_timeout(Duration::from_secs(30)),
        mcp_agent_mail_storage::AsyncCommitFlushStatus::Drained
    );
    let repo = git2::Repository::open(&config.storage_root).unwrap();
    let head = repo.head().unwrap().peel_to_commit().unwrap().id();
    println!(
        "EMBEDDED_CLOCK_PHASE {phase} now={} message={message} reply={reply} lease={lease} git={:.12}",
        time.load(Ordering::Acquire),
        head.to_string()
    );
}

fn clock_lease() -> ReservationRequest<'static> {
    ReservationRequest {
        paths: &["src/clock.rs"],
        ttl_seconds: 1,
        exclusive: true,
        reason: "clock",
        idempotency_key: Some("clock-lease"),
    }
}

impl ClockRun<'_> {
    async fn write(&self, cx: &Cx, request: &SendRequest<'_>) -> (i64, i64, i64) {
        success(
            self.pool
                .message_id_allocator()
                .archive_seed(cx, self.pool.storage_root())
                .await,
        );
        let projects = self.config.storage_root.join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        let blocked = projects.join(&self.slug);
        std::fs::write(&blocked, b"defer archive publication").unwrap();
        let send = success(self.sender.send(cx, request).await);
        assert!(matches!(send.archive, ArchivePublication::Deferred { .. }));
        assert!(matches!(send.value, IdempotentOutcome::Fresh(_)));
        let message = receipt(&send.value).id.unwrap();
        assert_eq!(receipt(&send.value).created_ts, START);
        std::fs::rename(blocked, self.root.join("clock-obstruction")).unwrap();
        let retry = success(self.sender.send(cx, request).await);
        assert!(retry.value.is_replayed());
        assert_eq!(receipt(&retry.value).id, Some(message));
        assert_eq!(retry.archive, ArchivePublication::Published);

        self.time.store(START + 1, Ordering::Release);
        assert_eq!(
            success(self.recipient.mark_read(cx, message).await),
            START + 1
        );
        self.time.store(START + 2, Ordering::Release);
        self.check_ack(cx, message, false).await;
        self.time.store(START + 3, Ordering::Release);
        let reply = self.check_reply(cx, message, false).await;
        self.time.store(GRANT, Ordering::Release);
        let grant = success(self.sender.reserve(cx, &clock_lease()).await);
        assert!(matches!(grant.value, IdempotentOutcome::Fresh(_)));
        assert_eq!(grant.archive, ArchivePublication::Published);
        let lease = &receipt(&grant.value)[0];
        assert_eq!((lease.created_ts, lease.expires_ts), (GRANT, EXPIRY));
        self.time.store(EXPIRY - 1, Ordering::Release);
        assert!(matches!(
            self.recipient.reserve(cx, &clock_lease()).await,
            Outcome::Err(MailboxError::Database(DbError::ResourceBusy(_)))
        ));
        success(
            queries::update_agent_registration_token(cx, self.pool, self.sender_id, "rotated")
                .await,
        );
        assert!(matches!(
            self.sender.send(cx, request).await,
            Outcome::Err(MailboxError::Database(DbError::InvalidArgument {
                field: "agent_credential_mismatch",
                ..
            }))
        ));
        assert!(matches!(
            self.sender.reserve(cx, &clock_lease()).await,
            Outcome::Err(MailboxError::Database(DbError::InvalidArgument {
                field: "agent_credential_mismatch",
                ..
            }))
        ));
        println!(
            "send=Fresh/Deferred retry=Replayed/Published read={} ack={} grant={GRANT} expiry={EXPIRY} before=busy rotated=refused",
            START + 1,
            START + 2
        );
        (message, reply, lease.id.unwrap())
    }

    async fn check_ack(&self, cx: &Cx, message: i64, replay: bool) {
        let ack = success(
            self.recipient
                .acknowledge(cx, message, Some("clock-ack"))
                .await,
        );
        assert_eq!(ack.is_replayed(), replay);
        assert_eq!(*receipt(&ack), (START + 1, START + 2));
    }

    async fn check_reply(&self, cx: &Cx, message: i64, replay: bool) -> i64 {
        let to = [Recipient {
            agent_id: self.sender_id,
            kind: RecipientKind::To,
        }];
        let request = SendRequest {
            subject: "Ready",
            body_md: "The consumer is ready.",
            recipients: &to,
            thread_id: None,
            topic: None,
            importance: "normal",
            ack_required: false,
            idempotency_key: Some("clock-reply"),
        };
        let reply = success(self.recipient.reply(cx, message, &request).await);
        assert_eq!(reply.value.is_replayed(), replay);
        assert_eq!(reply.archive, ArchivePublication::Published);
        receipt(&reply.value).id.unwrap()
    }

    async fn check_history(&self, cx: &Cx, message: i64, reply: i64) {
        let inbox = success(self.recipient.inbox(cx, None, 10, true).await);
        assert_eq!(inbox.len(), 1);
        let first = &inbox[0];
        assert_eq!(
            (first.message.id, first.message.created_ts),
            (Some(message), START)
        );
        assert_eq!(
            (first.read_ts, first.ack_ts),
            (Some(START + 1), Some(START + 2))
        );
        // This identity was rotated during setup. Read the reply through the
        // recipient's own thread and validate all committed Git copies.
        let history = success(self.recipient.thread(cx, THREAD, 10).await);
        assert_eq!(history.len(), 2);
        let response = history.iter().find(|row| row.id == reply).unwrap();
        assert_eq!(response.created_ts, START + 3);
        assert_eq!(response.sender_id, self.recipient_id);
        let row = success(queries::get_message(cx, self.pool, reply).await);
        assert_reply_archive(self.config, &self.slug, &row, message);
    }

    async fn check_owner(&self, cx: &Cx, expected: i64) {
        let active =
            success(queries::get_active_reservations(cx, self.pool, self.project_id).await);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path_pattern, "src/clock.rs");
        assert_eq!(active[0].agent_id, expected, "{WRONG_OWNER}");
        let deadline = if expected == self.sender_id {
            EXPIRY
        } else {
            EXPIRY + 86_400_000_000
        };
        assert_eq!(active[0].expires_ts, deadline);
        println!(
            "owner={expected} lease={} deadline={deadline}",
            active[0].id.unwrap()
        );
    }

    async fn replay(
        &self,
        cx: &Cx,
        request: &SendRequest<'_>,
        (message, reply, lease): (i64, i64, i64),
        phase: &str,
    ) {
        let send = success(self.sender.send(cx, request).await);
        assert!(send.value.is_replayed());
        assert_eq!(receipt(&send.value).id, Some(message));
        assert_eq!(send.archive, ArchivePublication::Published);
        let changed = SendRequest {
            subject: "Another payload",
            ..*request
        };
        let conflict = success(self.sender.send(cx, &changed).await);
        assert!(conflict.value.is_conflict());
        assert_eq!(conflict.archive, ArchivePublication::NotRequired);
        assert_eq!(
            success(self.recipient.mark_read(cx, message).await),
            START + 1
        );
        self.check_ack(cx, message, true).await;
        assert_eq!(self.check_reply(cx, message, true).await, reply);
        if phase == "clock-restart" {
            assert_eq!(self.time.load(Ordering::Acquire), EXPIRY);
            self.check_expired(cx, lease).await;
            assert!(
                success(queries::get_active_reservations(cx, self.pool, self.project_id).await)
                    .is_empty()
            );
            let next = ReservationRequest {
                ttl_seconds: 86_400,
                ..clock_lease()
            };
            let acquired = success(self.recipient.reserve(cx, &next).await);
            assert!(matches!(acquired.value, IdempotentOutcome::Fresh(_)));
            assert_eq!(acquired.archive, ArchivePublication::Published);
            let new = &receipt(&acquired.value)[0];
            assert_ne!(new.id, Some(lease));
            assert_eq!(new.created_ts, EXPIRY);
            self.time.store(EXPIRY + 1, Ordering::Release);
        }
        self.check_expired(cx, lease).await;
        println!(
            "send=Replayed/Published changed=Conflict/NotRequired ack=Replayed reply=Replayed/Published"
        );
    }

    async fn check_expired(&self, cx: &Cx, lease: i64) {
        let historical = success(self.sender.reserve(cx, &clock_lease()).await);
        assert!(historical.value.is_replayed());
        assert_eq!(historical.archive, ArchivePublication::NotRequired);
        let row = &receipt(&historical.value)[0];
        assert_eq!(row.id, Some(lease));
        assert_eq!(row.agent_id, self.sender_id);
        assert_eq!((row.created_ts, row.expires_ts), (GRANT, EXPIRY));
        println!(
            "now={} lease={lease} receipt=Replayed/NotRequired",
            self.time.load(Ordering::Acquire)
        );
    }

    async fn check_retention(&self, cx: &Cx, request: &SendRequest<'_>, message: i64) {
        let deadline = START + idempotency_retention_secs() * 1_000_000;
        assert!(
            deadline > EXPIRY + 1,
            "fixture needs retention longer than the lease"
        );
        self.time.store(deadline, Ordering::Release);
        let last = success(self.sender.send(cx, request).await);
        assert!(last.value.is_replayed());
        assert_eq!(last.archive, ArchivePublication::Published);
        assert_eq!(receipt(&last.value).id, Some(message));
        assert_eq!(
            success(self.recipient.inbox(cx, None, 10, true).await).len(),
            1
        );
        println!("retention_end={deadline} receipt=Replayed/Published");
        self.time.store(deadline + 1, Ordering::Release);
        self.fresh_send(cx, request, message).await;
    }

    async fn fresh_send(&self, cx: &Cx, request: &SendRequest<'_>, message: i64) {
        let fresh = success(self.sender.send(cx, request).await);
        assert!(matches!(fresh.value, IdempotentOutcome::Fresh(_)));
        assert_eq!(fresh.archive, ArchivePublication::Published);
        let next = receipt(&fresh.value).id.unwrap();
        assert_ne!(next, message);
        assert_eq!(
            success(self.recipient.inbox(cx, None, 10, true).await).len(),
            2
        );
        println!(
            "now={} message={next} receipt=Fresh/Published",
            self.time.load(Ordering::Acquire)
        );
    }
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
    let blind = success(
        Mailbox::open(
            cx,
            config,
            pool,
            project_id,
            blind_id,
            proof(project_id, "GreenStone", "blind-token"),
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
    let reply_to = [Recipient {
        agent_id: sender_id,
        kind: RecipientKind::To,
    }];
    let reply_request = SendRequest {
        subject: "Ready",
        body_md: "The consumer is ready.",
        recipients: &reply_to,
        thread_id: None,
        topic: None,
        importance: "normal",
        ack_required: false,
        idempotency_key: Some("ready-v1"),
    };
    let first_id;
    let reply_id;
    let lease_id;
    let private_id;
    let private_read_ts;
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
        let first_read = check_read_without_ack(cx, &recipient, &outsider, first_id).await;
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
        assert_eq!(
            expected_ack.0, first_read,
            "ACK must preserve the original read time"
        );
        let reply = success(recipient.reply(cx, first_id, &reply_request).await);
        assert!(matches!(reply.value, IdempotentOutcome::Fresh(_)));
        assert_eq!(reply.archive, ArchivePublication::Published);
        reply_id = receipt(&reply.value).id.unwrap();
        assert_reply_archive(config, &project.slug, receipt(&reply.value), first_id);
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
        private_id = receipt(&private.value).id.unwrap();
        assert!(matches!(
            recipient
                .reply(
                    cx,
                    private_id,
                    &SendRequest {
                        idempotency_key: None,
                        ..reply_request
                    },
                )
                .await,
            Outcome::Err(MailboxError::Database(DbError::NotFound { .. }))
        ));
        assert!(matches!(
            outsider.reply(cx, first_id, &reply_request).await,
            Outcome::Err(MailboxError::Database(DbError::NotFound { .. }))
        ));
        let changed_parent = success(recipient.reply(cx, private_id, &reply_request).await);
        assert!(changed_parent.value.is_conflict());
        assert_eq!(changed_parent.archive, ArchivePublication::NotRequired);
        assert!(matches!(
            recipient
                .acknowledge(cx, private_id, Some("forbidden-ack"))
                .await,
            Outcome::Err(_)
        ));
        assert!(matches!(
            recipient.mark_read(cx, private_id).await,
            Outcome::Err(_)
        ));
        private_read_ts = success(blind.mark_read(cx, private_id).await);
        assert!(private_read_ts > 0);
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
            json!({"first_id": first_id, "reply_id": reply_id,
            "lease_id": lease_id, "ack": expected_ack,
            "private_id": private_id, "private_read_ts": private_read_ts})
            .to_string(),
        )
        .unwrap();
    } else {
        assert_eq!(phase, "restart");
        let checkpoint: Value =
            serde_json::from_slice(&std::fs::read(&checkpoint_path).unwrap()).unwrap();
        first_id = checkpoint["first_id"].as_i64().unwrap();
        reply_id = checkpoint["reply_id"].as_i64().unwrap();
        lease_id = checkpoint["lease_id"].as_i64().unwrap();
        private_id = checkpoint["private_id"].as_i64().unwrap();
        private_read_ts = checkpoint["private_read_ts"].as_i64().unwrap();
        expected_ack = (
            checkpoint["ack"][0].as_i64().unwrap(),
            checkpoint["ack"][1].as_i64().unwrap(),
        );
        let replay = success(sender.send(cx, &first_request).await);
        assert!(replay.value.is_replayed());
        assert_eq!(receipt(&replay.value).id, Some(first_id));
        assert_eq!(replay.archive, ArchivePublication::Published);
        let reply = success(recipient.reply(cx, first_id, &reply_request).await);
        assert!(reply.value.is_replayed());
        assert_eq!(receipt(&reply.value).id, Some(reply_id));
        assert_eq!(reply.archive, ArchivePublication::Published);
        assert_reply_archive(config, &project.slug, receipt(&reply.value), first_id);
        let grant = success(sender.reserve(cx, &grant_request).await);
        assert!(grant.value.is_replayed());
        assert_eq!(receipt(&grant.value)[0].id, Some(lease_id));
        assert_eq!(grant.archive, ArchivePublication::Published);
    }
    // Read-only receipt state must already survive the process restart before
    // another receipt mutation is attempted. Reading one delivery cannot consume
    // a different delivery, even for the same recipient.
    let blind_inbox = success(blind.inbox(cx, None, 10, true).await);
    assert_eq!(blind_inbox.len(), 2);
    let private = blind_inbox
        .iter()
        .find(|row| row.message.id == Some(private_id))
        .unwrap();
    assert_eq!(private.read_ts, Some(private_read_ts));
    assert_eq!(
        private.ack_ts, None,
        "unacknowledged mail stays unacknowledged"
    );
    let kickoff = blind_inbox
        .iter()
        .find(|row| row.message.id == Some(first_id))
        .unwrap();
    assert_eq!(kickoff.read_ts, None, "another recipient's read is private");
    assert_eq!(kickoff.ack_ts, None);
    assert_eq!(
        success(blind.mark_read(cx, private_id).await),
        private_read_ts
    );

    // Opening the handle did not freeze its authorization. A stale proof
    // cannot use an otherwise eligible delivery after credential rotation.
    success(
        queries::update_agent_registration_token(cx, pool, blind_id, "rotated-blind-token").await,
    );
    assert!(matches!(
        blind.mark_read(cx, private_id).await,
        Outcome::Err(_)
    ));
    success(queries::update_agent_registration_token(cx, pool, blind_id, "blind-token").await);
    assert_eq!(
        success(blind.mark_read(cx, private_id).await),
        private_read_ts
    );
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

fn assert_reply_archive(
    config: &Config,
    project_slug: &str,
    reply: &mcp_agent_mail_db::MessageRow,
    parent_id: i64,
) {
    assert_eq!(reply.thread_id.as_deref(), Some(THREAD));
    let archive = mcp_agent_mail_storage::open_archive(config, project_slug)
        .unwrap()
        .expect("the published reply has a project archive");
    let created = mcp_agent_mail_db::micros_to_naive(reply.created_ts).and_utc();
    let paths = mcp_agent_mail_storage::message_paths(
        &archive,
        "RedFox",
        &["BlueLake".to_string()],
        &created,
        &reply.subject,
        reply.id.unwrap(),
    )
    .unwrap();
    let root = std::fs::canonicalize(&config.storage_root).unwrap();
    let repo = git2::Repository::open(&root).unwrap();
    let tree = repo
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .tree()
        .unwrap();
    for path in [&paths.canonical, &paths.outbox]
        .into_iter()
        .chain(&paths.inbox)
    {
        let (envelope, body) = mcp_agent_mail_storage::read_message_file(path).unwrap();
        assert_eq!(envelope["reply_to"], parent_id);
        assert_eq!(envelope["thread_id"], THREAD);
        assert_eq!(body, "The consumer is ready.");
        let canonical = std::fs::canonicalize(path).unwrap();
        let entry = tree
            .get_path(canonical.strip_prefix(&root).unwrap())
            .unwrap();
        let blob = repo.find_blob(entry.id()).unwrap();
        assert_eq!(
            blob.content(),
            std::fs::read(path).unwrap().as_slice(),
            "the exact reply parent must survive in every committed message copy"
        );
    }
}

async fn check_read_without_ack(
    cx: &Cx,
    recipient: &Mailbox<'_>,
    outsider: &Mailbox<'_>,
    message_id: i64,
) -> i64 {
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
    read_ts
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
    assert_eq!(
        success(recipient.mark_read(cx, first_id).await),
        expected_ack.0
    );
    let inbox = success(recipient.inbox(cx, None, 10, true).await);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].read_ts, Some(expected_ack.0));
    assert_eq!(inbox[0].ack_ts, Some(expected_ack.1));
    let ack = success(recipient.acknowledge(cx, first_id, Some("ack-v1")).await);
    assert!(ack.is_replayed());
    assert_eq!(*receipt(&ack), expected_ack);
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
        assert!(report.recovery_state.is_ok(), "{:?}", report.recovery_state);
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

async fn pending_receipt_count(cx: &Cx, pool: &DbPool) -> i64 {
    let conn = success(pool.acquire(cx).await);
    conn.query_sync("SELECT COUNT(*) AS n FROM recovery_receipt_outbox", &[])
        .unwrap()[0]
        .get_named("n")
        .unwrap()
}

fn wait_for_recovery_git(root: &Path) {
    let revision_path = Path::new("recovery-state/read-revision.json");
    let expected = std::fs::read(root.join(revision_path)).unwrap();
    let repo = git2::Repository::open(root).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let published = repo
            .head()
            .and_then(|head| head.peel_to_commit())
            .and_then(|commit| commit.tree())
            .and_then(|tree| tree.get_path(revision_path))
            .and_then(|entry| repo.find_blob(entry.id()))
            .is_ok_and(|blob| blob.content() == expected.as_slice());
        if published {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "a quiet embedded repair must start Git publication without an explicit flush"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn archived_receipt(
    root: &Path,
    message_id: i64,
    agent_id: i64,
) -> Option<(Option<i64>, Option<i64>)> {
    let mut result = None;
    mcp_agent_mail_db::recovery_state::visit_records(root, |record| {
        if let mcp_agent_mail_db::recovery_state::RecoveryRecord::Receipt(receipt) = record
            && receipt.message_id == message_id
            && receipt.agent.id == agent_id
        {
            result = Some((receipt.read_ts, receipt.ack_ts));
        }
        Ok(())
    })
    .unwrap()
    .expect("completed recovery baseline");
    result
}

#[allow(clippy::too_many_lines)]
async fn receipt_recovery_phase(cx: &Cx, config: &Config, pool: &DbPool, root: &Path, phase: &str) {
    let checkpoint_path = root.join("failed-ack-receipt.json");
    if phase == "receipt-failure" {
        let human_key = root.join("project").to_string_lossy().into_owned();
        let project = success(queries::ensure_project(cx, pool, &human_key).await);
        let project_id = project.id.unwrap();
        actor(cx, pool, project_id, "BlueLake", "sender-token").await;
        actor(cx, pool, project_id, "RedFox", "recipient-token").await;
        let sender_id = success(queries::get_agent(cx, pool, project_id, "BlueLake").await)
            .id
            .unwrap();
        let recipient_id = success(queries::get_agent(cx, pool, project_id, "RedFox").await)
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
        let recipients = [Recipient {
            agent_id: recipient_id,
            kind: RecipientKind::To,
        }];
        let sent = success(
            sender
                .send(
                    cx,
                    &SendRequest {
                        subject: "Recover a committed ACK",
                        body_md: "The host must repair this without repeating the ACK.",
                        recipients: &recipients,
                        thread_id: Some("receipt-recovery"),
                        topic: None,
                        importance: "normal",
                        ack_required: true,
                        idempotency_key: Some("recovery-send"),
                    },
                )
                .await,
        );
        assert_eq!(sent.archive, ArchivePublication::Published);
        let message_id = receipt(&sent.value).id.unwrap();
        assert_eq!(
            mcp_agent_mail_storage::flush_async_commits_with_timeout(Duration::from_secs(10)),
            mcp_agent_mail_storage::AsyncCommitFlushStatus::Drained
        );
        // A malformed manifest refuses publication before its revision can
        // change. The normal public ACK still commits its SQL receipt and
        // transaction-coupled outbox first; only that publication may fail.
        let active_path = config.storage_root.join("recovery-state/active.json");
        let manifest = std::fs::read(&active_path).unwrap();
        std::fs::write(
            &active_path,
            b"intentional recovery publication obstruction",
        )
        .unwrap();
        let failed = recipient
            .acknowledge(cx, message_id, Some("recovery-ack"))
            .await;
        std::fs::write(&active_path, manifest).unwrap();
        assert!(
            matches!(failed, Outcome::Err(MailboxError::Database(ref error))
                if mcp_agent_mail_db::recovery_state::is_publication_error(error)),
            "expected a post-commit recovery publication error: {failed:?}"
        );
        let inbox = success(recipient.inbox(cx, None, 10, true).await);
        assert_eq!(inbox.len(), 1);
        let read_ts = inbox[0].read_ts.expect("the committed read must survive");
        let ack_ts = inbox[0].ack_ts.expect("the committed ACK must survive");
        assert!(read_ts > 0 && ack_ts > 0);
        assert_eq!(pending_receipt_count(cx, pool).await, 1);
        assert_eq!(
            archived_receipt(&config.storage_root, message_id, recipient_id),
            None,
            "the failure must leave real unpublished debt for the restarted host"
        );
        std::fs::write(
            &checkpoint_path,
            json!({
                "project_id": project_id, "recipient_id": recipient_id,
                "message_id": message_id, "read_ts": read_ts, "ack_ts": ack_ts,
            })
            .to_string(),
        )
        .unwrap();
        println!("EMBEDDED_MAILBOX_RECOVERY_PHASE receipt-failure");
        return;
    }

    repair_saved_receipt(cx, config, pool, root, phase, &checkpoint_path).await;
}

#[allow(clippy::too_many_lines)]
async fn repair_saved_receipt(
    cx: &Cx,
    config: &Config,
    pool: &DbPool,
    root: &Path,
    phase: &str,
    checkpoint_path: &Path,
) {
    let saved: Value = serde_json::from_slice(&std::fs::read(checkpoint_path).unwrap()).unwrap();
    let project_id = saved["project_id"].as_i64().unwrap();
    let recipient_id = saved["recipient_id"].as_i64().unwrap();
    let message_id = saved["message_id"].as_i64().unwrap();
    let expected = (
        Some(saved["read_ts"].as_i64().unwrap()),
        Some(saved["ack_ts"].as_i64().unwrap()),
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
    if phase == "receipt-repair" {
        assert_eq!(pending_receipt_count(cx, pool).await, 1);
        assert_eq!(
            archived_receipt(&config.storage_root, message_id, recipient_id),
            None,
            "startup alone must not erase the missing-publication control"
        );
        let mut cursor = MailboxRecoveryCursor::settled_before(mcp_agent_mail_db::now_micros());
        let stopped = success(
            recipient
                .repair(cx, &mut cursor, &AtomicBool::new(true))
                .await,
        );
        assert!(stopped.recovery_state.unwrap().interrupted);
        assert_eq!(pending_receipt_count(cx, pool).await, 1);
        let mut published = 0;
        for _ in 0..8 {
            let report = success(
                recipient
                    .repair(cx, &mut cursor, &AtomicBool::new(false))
                    .await,
            );
            assert!(report.agents.is_ok(), "{:?}", report.agents);
            assert!(report.messages.is_ok(), "{:?}", report.messages);
            assert!(report.active_reservations.is_ok());
            assert!(report.released_reservations.is_ok());
            let state = report.recovery_state.expect("bounded recovery state pass");
            assert!(state.attempted <= 32);
            published += state.published;
            if !state.more {
                break;
            }
        }
        assert_eq!(
            published, 1,
            "repair must retire the committed ACK exactly once"
        );
        assert_eq!(pending_receipt_count(cx, pool).await, 0);
        // Observe publication without a flush call that could itself start
        // the worker and hide a missing embedded scheduling step.
        wait_for_recovery_git(&config.storage_root);
    } else {
        assert_eq!(phase, "receipt-restart");
        assert_eq!(pending_receipt_count(cx, pool).await, 0);
        // Recover from a fresh checkout of committed Git objects. No source
        // database, untracked sidecar, runtime queue or process memory is used.
        let checkout = root.join("committed-archive");
        git2::Repository::clone(config.storage_root.to_str().unwrap(), &checkout)
            .expect("fresh checkout of the committed mailbox archive");
        let candidate = root.join("reconstructed-mailbox.db");
        let stats = mcp_agent_mail_db::reconstruct::reconstruct_from_archive(&candidate, &checkout)
            .expect("archive-only reconstruction after embedded repair");
        assert_eq!(stats.messages, 1);
        assert_eq!(stats.archived_receipts, 1);
        assert!(stats.recovery_checkpoint_complete);
        assert!(!stats.recovery_state_from_salvage);
        let conn =
            mcp_agent_mail_db::CanonicalDbConn::open_file(candidate.to_str().unwrap()).unwrap();
        let rows = mcp_agent_mail_db::pool::SyncQuery::query_sync(
            &conn,
            &format!(
                "SELECT read_ts, ack_ts FROM message_recipients \
                 WHERE message_id = {message_id} AND agent_id = {recipient_id}"
            ),
            &[],
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].get_named::<Option<i64>>("read_ts").unwrap(),
                rows[0].get_named::<Option<i64>>("ack_ts").unwrap(),
            ),
            expected,
            "Git-only reconstruction must preserve the original committed ACK"
        );
    }
    assert_eq!(
        archived_receipt(&config.storage_root, message_id, recipient_id),
        Some(expected)
    );
    let inbox = success(recipient.inbox(cx, None, 10, true).await);
    assert_eq!(inbox.len(), 1, "repair must never redeliver the message");
    assert_eq!((inbox[0].read_ts, inbox[0].ack_ts), expected);
    println!("EMBEDDED_MAILBOX_RECOVERY_PHASE {phase}");
}
