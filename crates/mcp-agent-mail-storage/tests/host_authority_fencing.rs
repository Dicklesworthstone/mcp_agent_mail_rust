//! End-to-end integration tests for optional host-enforced authenticated
//! identity and lease-generation fencing (`host_authority` + `Mailbox`).

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::queries::{self, AgentCredentialProof, MessageSenderProof};
use mcp_agent_mail_db::{DbPool, DbPoolConfig, create_pool};
use mcp_agent_mail_storage::host_authority::{
    HostAuthorityError, HostAuthorityEventKind, HostFencedMailbox, HostLeaseAuthority,
    HostSessionBinding, LeaseEnforcementMode, PreparedProtectedWrite, verify_host_fencing_history,
};
use mcp_agent_mail_storage::mailbox::{
    ArchivePublication, Mailbox, MailboxClock, ReservationRequest,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CHILD_TEST: &str = "host_authority_fencing::fenced_mailbox_process_child";
const FIXTURE_DIR_ENV: &str = "AM_HOST_FENCE_FIXTURE_DIR";
const FIXTURE_PHASE_ENV: &str = "AM_HOST_FENCE_FIXTURE_PHASE";
const T0: i64 = 1_700_100_000_000_000;
const TTL_SECS: i64 = 10;
const T_AFTER_EXPIRY: i64 = T0 + (TTL_SECS + 5) * 1_000_000;

#[derive(Debug, Serialize, Deserialize)]
struct PausedWriterHandoff {
    session_a: HostSessionBinding,
    session_b: HostSessionBinding,
    prepared_stale_write: PreparedProtectedWrite,
    gen_a: u64,
    issuer_id: String,
    project_uid: String,
}

fn success<T, E: Debug>(outcome: Outcome<T, E>) -> T {
    outcome
        .into_result()
        .expect("embedded mailbox operation should succeed")
}

fn token_proof(
    project_id: i64,
    name: &'static str,
    token: &'static str,
) -> MessageSenderProof<'static> {
    MessageSenderProof::Token(AgentCredentialProof {
        project_id,
        agent_name: name,
        registration_token: token,
    })
}

async fn register_actor(cx: &Cx, pool: &DbPool, project_id: i64, name: &str, token: &str) -> i64 {
    let row = success(
        queries::register_agent(
            cx,
            pool,
            project_id,
            name,
            "host-fence-test",
            "fixture",
            None,
            None,
            None,
        )
        .await,
    );
    let id = row.id.expect("registered agent id");
    success(queries::update_agent_registration_token(cx, pool, id, token).await);
    id
}

fn make_clock(start_us: i64) -> (Arc<AtomicI64>, MailboxClock) {
    let now = Arc::new(AtomicI64::new(start_us));
    let shared = Arc::clone(&now);
    let clock = MailboxClock::new(move || {
        let v = shared.load(Ordering::Acquire);
        (v > 0).then_some(v)
    });
    (now, clock)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn run_child(root: &Path, phase: &str) -> Output {
    let mut child = Command::new(std::env::current_exe().expect("integration test executable"))
        .args(["--exact", CHILD_TEST, "--ignored", "--nocapture"])
        .env("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1")
        .env(FIXTURE_DIR_ENV, root)
        .env(FIXTURE_PHASE_ENV, phase)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fenced mailbox child");
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut expired = false;
    while child.try_wait().expect("poll fenced child").is_none() {
        if Instant::now() >= deadline {
            expired = true;
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect fenced child");
    assert!(
        !expired,
        "{phase} timed out:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn gh430_host_fenced_mailbox_survives_os_restart_and_blocks_delayed_stale_writer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj = dir.path().join("project");
    fs::create_dir_all(proj.join("src")).expect("mkdir src");
    fs::write(proj.join("src/shared.rs"), b"initial-content\n").expect("seed shared.rs");
    fs::write(proj.join("src/advisory.rs"), b"advisory-content\n").expect("seed advisory.rs");

    for phase in ["acquire-and-pause", "restart-and-fence"] {
        let out = run_child(dir.path(), phase);
        assert!(
            out.status.success(),
            "phase {phase} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Final on-disk bytes must match B's authorized commit (never A's stale delayed write).
    let final_bytes = fs::read(proj.join("src/shared.rs")).expect("read final shared.rs");
    assert_eq!(final_bytes, b"version-2-from-b\n");
}

#[test]
#[ignore = "invoked in isolated child processes by gh430_host_fenced_mailbox_survives_os_restart_and_blocks_delayed_stale_writer"]
fn fenced_mailbox_process_child() {
    let root_os = std::env::var_os(FIXTURE_DIR_ENV).expect("fixture root env");
    let phase = std::env::var(FIXTURE_PHASE_ENV).expect("fixture phase env");
    let root = Path::new(&root_os);
    let proj = root.join("project");
    let auth_dir = root.join("host-authority");
    let handoff_path = root.join("paused_writer_handoff.json");

    let start_ts = match phase.as_str() {
        "acquire-and-pause" => T0,
        "restart-and-fence" => T_AFTER_EXPIRY,
        other => panic!("unexpected phase {other}"),
    };
    let (now_atomic, clock) = make_clock(start_ts);

    let config = Config {
        database_url: format!("sqlite:///{}", root.join("mailbox.db").display()),
        storage_root: root.join("storage"),
        ..Config::default()
    };
    fs::create_dir_all(&config.storage_root).expect("create storage root");
    let pool = create_pool(&DbPoolConfig {
        database_url: config.database_url.clone(),
        storage_root: Some(config.storage_root.clone()),
        min_connections: 1,
        max_connections: 1,
        warmup_connections: 0,
        run_migrations: true,
        ..DbPoolConfig::default()
    })
    .expect("create embedded mailbox pool")
    .with_mailbox_clock(clock.clone());

    let cx = Cx::for_testing();
    let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let human_key = proj.to_string_lossy().into_owned();
        let project = success(queries::ensure_project(&cx, &pool, &human_key).await);
        let project_id = project.id.expect("project id");

        if phase == "acquire-and-pause" {
            let id_a = register_actor(&cx, &pool, project_id, "BlueLake", "tok-a").await;
            let id_b = register_actor(&cx, &pool, project_id, "GreenCastle", "tok-b").await;

            let mb_a = success(
                Mailbox::open(
                    &cx,
                    &config,
                    &pool,
                    project_id,
                    id_a,
                    token_proof(project_id, "BlueLake", "tok-a"),
                )
                .await,
            );
            let mb_b = success(
                Mailbox::open(
                    &cx,
                    &config,
                    &pool,
                    project_id,
                    id_b,
                    token_proof(project_id, "GreenCastle", "tok-b"),
                )
                .await,
            );
            assert_eq!(mb_a.enforcement_mode(), LeaseEnforcementMode::AdvisoryOnly);
            assert_eq!(mb_b.enforcement_mode(), LeaseEnforcementMode::AdvisoryOnly);

            let authority = HostLeaseAuthority::open(&auth_dir, "host-issuer-real", clock.clone())
                .expect("open host authority");
            assert_eq!(
                authority.enforcement_mode(),
                LeaseEnforcementMode::HostEnforced
            );

            let session_a = authority
                .register_session(&proj, "host-principal-a", "proc1-inc-a", "BlueLake")
                .expect("register session A");
            let session_b = authority
                .register_session(&proj, "host-principal-b", "proc1-inc-b", "GreenCastle")
                .expect("register session B");

            // Display-name theft across authenticated sessions must fail closed.
            let steal =
                authority.register_session(&proj, "host-principal-c", "proc1-inc-c", "BlueLake");
            assert!(matches!(
                steal,
                Err(HostAuthorityError::DisplayNameBoundToOtherSession { .. })
            ));

            let fenced_a =
                HostFencedMailbox::bind(&mb_a, &authority, session_a.clone()).expect("bind A");
            assert_eq!(
                fenced_a.enforcement_mode(),
                LeaseEnforcementMode::HostEnforced
            );

            let res_a = fenced_a
                .reserve_fenced(
                    &cx,
                    Path::new("src/shared.rs"),
                    TTL_SECS,
                    "phase-1 fenced edit",
                    Some("fence-key-a-1"),
                )
                .await
                .expect("reserve fenced A");
            assert_eq!(res_a.mailbox_archive, ArchivePublication::Published);
            assert!(!res_a.mailbox_reservation_ids.is_empty());

            // Authorized commit by A succeeds.
            let prep1 = fenced_a.prepare_write(
                res_a.fence.clone(),
                "src/shared.rs",
                b"version-1-from-a\n".to_vec(),
            );
            let receipt1 = fenced_a.commit_write(&prep1).expect("authorized write A");
            assert_eq!(receipt1.generation, res_a.fence.generation);
            assert_eq!(
                fs::read(proj.join("src/shared.rs")).expect("read after A"),
                b"version-1-from-a\n"
            );

            // Prepare a delayed write held by A across expiry + OS process restart.
            let delayed = fenced_a.prepare_write(
                res_a.fence.clone(),
                "src/shared.rs",
                b"stale-write-from-a-must-never-land\n".to_vec(),
            );

            let handoff = PausedWriterHandoff {
                session_a,
                session_b,
                prepared_stale_write: delayed,
                gen_a: res_a.fence.generation,
                issuer_id: authority.issuer_id().expect("read issuer id"),
                project_uid: res_a.fence.project_uid,
            };
            fs::write(
                &handoff_path,
                serde_json::to_vec_pretty(&handoff).expect("serialize handoff"),
            )
            .expect("write handoff");
        } else {
            let handoff: PausedWriterHandoff =
                serde_json::from_slice(&fs::read(&handoff_path).expect("read handoff"))
                    .expect("parse handoff");

            let blue = success(queries::get_agent(&cx, &pool, project_id, "BlueLake").await);
            let green = success(queries::get_agent(&cx, &pool, project_id, "GreenCastle").await);

            let mb_a = success(
                Mailbox::open(
                    &cx,
                    &config,
                    &pool,
                    project_id,
                    blue.id.expect("blue id"),
                    token_proof(project_id, "BlueLake", "tok-a"),
                )
                .await,
            );
            let mb_b = success(
                Mailbox::open(
                    &cx,
                    &config,
                    &pool,
                    project_id,
                    green.id.expect("green id"),
                    token_proof(project_id, "GreenCastle", "tok-b"),
                )
                .await,
            );

            // Reopening persisted authority with a mismatched issuer MUST fail closed.
            let wrong_issuer =
                HostLeaseAuthority::open(&auth_dir, "wrong-reopen-id", clock.clone());
            assert!(matches!(
                wrong_issuer,
                Err(HostAuthorityError::AuthorityUnavailable { .. })
            ));

            // Reopen persisted authority in the fresh OS process with its canonical issuer.
            let authority = HostLeaseAuthority::open(&auth_dir, &handoff.issuer_id, clock.clone())
                .expect("reopen persisted host authority");
            assert_eq!(
                authority.issuer_id().expect("reopened issuer id"),
                handoff.issuer_id
            );

            let fenced_a = HostFencedMailbox::bind(&mb_a, &authority, handoff.session_a.clone())
                .expect("bind A after restart");
            let fenced_b = HostFencedMailbox::bind(&mb_b, &authority, handoff.session_b.clone())
                .expect("bind B after restart");

            // B acquires after expiry via a non-canonical relative path alias.
            let res_b = fenced_b
                .reserve_fenced(
                    &cx,
                    Path::new("./src/../src/shared.rs"),
                    TTL_SECS,
                    "phase-2 reacquire after expiry",
                    Some("fence-key-b-2"),
                )
                .await
                .expect("B reacquires after expiry");
            assert!(
                res_b.fence.generation > handoff.gen_a,
                "generation must strictly increase across OS restart ({} <= {})",
                res_b.fence.generation,
                handoff.gen_a
            );
            assert_eq!(res_b.fence.canonical_rel_path, "src/shared.rs");

            // B commits its authorized write.
            let prep_b = fenced_b.prepare_write(
                res_b.fence.clone(),
                "src/shared.rs",
                b"version-2-from-b\n".to_vec(),
            );
            fenced_b.commit_write(&prep_b).expect("B authorized commit");

            // Delayed writer A now resumes after restart with its pre-expiry token.
            let before_bytes = fs::read(proj.join("src/shared.rs")).expect("read before stale");
            let stale_err = fenced_a
                .commit_write(&handoff.prepared_stale_write)
                .expect_err("delayed stale writer A must be fenced at commit boundary");
            assert!(
                matches!(
                    stale_err,
                    HostAuthorityError::ForeignPrincipal { .. }
                        | HostAuthorityError::StaleGeneration { .. }
                        | HostAuthorityError::LeaseExpired { .. }
                ),
                "unexpected stale writer error: {stale_err:?}"
            );
            assert_eq!(
                fs::read(proj.join("src/shared.rs")).expect("read after stale"),
                before_bytes,
                "denied stale write must not mutate target bytes"
            );

            // Offline authority fails closed without downgrading to advisory mode.
            authority.set_available(false);
            let offline_err = fenced_b
                .reserve_fenced(&cx, Path::new("src/advisory.rs"), TTL_SECS, "offline", None)
                .await
                .expect_err("offline authority must fail closed");
            assert!(matches!(
                offline_err,
                HostAuthorityError::AuthorityUnavailable { .. }
            ));
            authority.set_available(true);

            // Unavailable host clock fails closed without downgrading to advisory mode.
            now_atomic.store(0, Ordering::Release);
            let clock_err = fenced_b
                .reserve_fenced(
                    &cx,
                    Path::new("src/advisory.rs"),
                    TTL_SECS,
                    "no-clock",
                    None,
                )
                .await
                .expect_err("unavailable clock must fail closed");
            assert!(matches!(
                clock_err,
                HostAuthorityError::ClockUnavailable { .. }
            ));
            now_atomic.store(T_AFTER_EXPIRY + 1_000, Ordering::Release);

            // Ordinary standalone advisory Mailbox path continues unchanged!
            assert_eq!(mb_b.enforcement_mode(), LeaseEnforcementMode::AdvisoryOnly);
            let adv_req = ReservationRequest {
                paths: &["src/advisory.rs"],
                ttl_seconds: 60,
                exclusive: true,
                reason: "ordinary advisory client unchanged",
                idempotency_key: Some("advisory-unchanged-1"),
            };
            let adv_pub = success(mb_b.reserve(&cx, &adv_req).await);
            assert_eq!(adv_pub.archive, ArchivePublication::Published);

            // Independent history verifier passes on the real two-process audit log.
            let events = authority.audit_history().expect("load audit events");
            let mut expected = BTreeMap::new();
            expected.insert(
                (handoff.project_uid.clone(), "src/shared.rs".to_string()),
                sha256_hex(b"version-2-from-b\n"),
            );
            verify_host_fencing_history(&events, &expected)
                .expect("two-process fenced history must verify cleanly");

            // Negative control 1: a reported WriteDenied that mutated bytes MUST fail verification.
            let mut mutated_denial = events.clone();
            let denied_ev = mutated_denial
                .iter_mut()
                .find(|e| e.kind == HostAuthorityEventKind::WriteDenied)
                .expect("real history must contain at least one WriteDenied");
            denied_ev.after_sha256 = Some("00".repeat(32));
            assert!(
                verify_host_fencing_history(&mutated_denial, &expected).is_err(),
                "verifier must reject WriteDenied with mutated bytes"
            );

            // Negative control 2: a stale WriteCommitted carrying gen_a after gen_b took over MUST fail.
            let mut stale_commit = events;
            let last_commit = stale_commit
                .iter()
                .rev()
                .find(|e| e.kind == HostAuthorityEventKind::WriteCommitted)
                .expect("real history must contain WriteCommitted")
                .clone();
            let mut forged = last_commit;
            forged.seq += 100;
            forged.generation = Some(handoff.gen_a);
            forged.principal_id = "host-principal-a".to_string();
            forged.session_incarnation = "proc1-inc-a".to_string();
            stale_commit.push(forged);
            assert!(
                verify_host_fencing_history(&stale_commit, &expected).is_err(),
                "verifier must reject stale generation commit"
            );
        }
    });
}

#[test]
fn gh430_symlinks_dangling_escapes_rename_revocation_and_cross_issuer_fencing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    let outside = dir.path().join("outside-secret.txt");
    fs::create_dir_all(proj_a.join("src")).expect("mkdir proj-a/src");
    fs::create_dir_all(proj_a.join("links")).expect("mkdir proj-a/links");
    fs::create_dir_all(proj_b.join("src")).expect("mkdir proj-b/src");
    fs::write(proj_a.join("src/target.rs"), b"v0\n").expect("seed target");
    fs::write(proj_b.join("src/target.rs"), b"other-proj\n").expect("seed proj-b target");
    fs::write(&outside, b"do-not-touch\n").expect("seed outside");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            proj_a.join("src/target.rs"),
            proj_a.join("links/target_alias.rs"),
        )
        .expect("create in-root symlink");
        std::os::unix::fs::symlink(
            dir.path().join("nonexistent-outside-target.txt"),
            proj_a.join("links/dangling_escape.rs"),
        )
        .expect("create dangling escape symlink");
    }

    let (now, clock) = make_clock(T0);
    let auth1 = HostLeaseAuthority::open(dir.path().join("auth-1"), "issuer-one", clock.clone())
        .expect("open auth-1");
    let auth2 = HostLeaseAuthority::open(dir.path().join("auth-2"), "issuer-two", clock.clone())
        .expect("open auth-2");
    let unsupported = HostLeaseAuthority::unsupported(dir.path().join("auth-unsupported"), clock);
    assert_eq!(
        unsupported.enforcement_mode(),
        LeaseEnforcementMode::AdvisoryOnly
    );
    assert!(matches!(
        unsupported.register_session(&proj_a, "p", "i", "Name"),
        Err(HostAuthorityError::Unsupported { .. })
    ));

    let sess_a1 = auth1
        .register_session(&proj_a, "principal-a", "inc-a-1", "BlueLake")
        .expect("sess_a1");
    let sess_b1 = auth1
        .register_session(&proj_a, "principal-b", "inc-b-1", "GreenCastle")
        .expect("sess_b1");
    let sess_proj_b = auth1
        .register_session(&proj_b, "principal-a", "inc-projb-1", "BlueLake")
        .expect("same display name allowed in independent project");
    let sess_a2 = auth2
        .register_session(&proj_a, "principal-a", "inc-a-1", "BlueLake")
        .expect("sess_a2 on independent issuer");

    let tok_a1 = auth1
        .acquire_lease(&sess_a1, Path::new("src/target.rs"), 30)
        .expect("tok_a1");
    let tok_a2 = auth2
        .acquire_lease(&sess_a2, Path::new("src/target.rs"), 30)
        .expect("tok_a2");
    assert_eq!(
        tok_a1.generation, tok_a2.generation,
        "independent issuers may share raw numeric generation 1"
    );
    assert_ne!(tok_a1.issuer_id, tok_a2.issuer_id);

    // Presenting issuer-two's generation-1 token to issuer-one MUST be rejected!
    let cross_issuer = auth1.commit_protected_write(
        &sess_a1,
        &auth1.prepare_protected_write(tok_a2, "src/target.rs", b"cross-issuer\n".to_vec()),
    );
    assert!(matches!(
        cross_issuer,
        Err(HostAuthorityError::StaleGeneration { .. })
    ));

    // Cross-project token presentation MUST be rejected with CrossProjectScope!
    let tok_proj_b = auth1
        .acquire_lease(&sess_proj_b, Path::new("src/target.rs"), 30)
        .expect("independent project acquires its own src/target.rs");
    let cross_proj = auth1.commit_protected_write(
        &sess_a1,
        &auth1.prepare_protected_write(tok_proj_b, "src/target.rs", b"cross-proj\n".to_vec()),
    );
    assert!(matches!(
        cross_proj,
        Err(HostAuthorityError::CrossProjectScope { .. })
    ));

    // Symlink alias to the same canonical target conflicts with A's active lease,
    // and dangling symlink escaping project root fails closed with PathEscapesProjectRoot.
    #[cfg(unix)]
    {
        let alias_conflict = auth1.acquire_lease(&sess_b1, Path::new("links/target_alias.rs"), 30);
        assert!(matches!(
            alias_conflict,
            Err(HostAuthorityError::LeaseConflict { .. })
        ));

        let dangling_escape =
            auth1.acquire_lease(&sess_b1, Path::new("links/dangling_escape.rs"), 30);
        assert!(matches!(
            dangling_escape,
            Err(HostAuthorityError::PathEscapesProjectRoot { .. })
        ));
    }

    // Atomic rename fences the pre-rename token and issues a strictly higher generation.
    let pre_rename_write = auth1.prepare_protected_write(
        tok_a1.clone(),
        "src/target.rs",
        b"stale-pre-rename\n".to_vec(),
    );
    let tok_renamed = auth1
        .rename_protected_object(
            &sess_a1,
            &tok_a1,
            Path::new("src/target.rs"),
            Path::new("src/renamed.rs"),
        )
        .expect("atomic rename");
    assert!(tok_renamed.generation > tok_a1.generation);
    assert_eq!(tok_renamed.canonical_rel_path, "src/renamed.rs");

    let stale_after_rename = auth1.commit_protected_write(&sess_a1, &pre_rename_write);
    assert!(matches!(
        stale_after_rename,
        Err(HostAuthorityError::LeaseRevoked { .. })
    ));

    let valid_renamed_write = auth1.prepare_protected_write(
        tok_renamed.clone(),
        "src/renamed.rs",
        b"v1-renamed\n".to_vec(),
    );
    auth1
        .commit_protected_write(&sess_a1, &valid_renamed_write)
        .expect("renamed generation write succeeds");
    assert_eq!(
        fs::read(proj_a.join("src/renamed.rs")).expect("read renamed"),
        b"v1-renamed\n"
    );

    // Revoking session A immediately invalidates its otherwise unexpired lease token.
    now.fetch_add(1_000_000, Ordering::AcqRel);
    auth1.revoke_session(&sess_a1).expect("revoke sess_a1");
    let post_revoke = auth1.commit_protected_write(
        &sess_a1,
        &auth1.prepare_protected_write(tok_renamed, "src/renamed.rs", b"after-revoke\n".to_vec()),
    );
    assert!(matches!(
        post_revoke,
        Err(HostAuthorityError::SessionNotActive { .. })
    ));
    assert_eq!(
        fs::read(proj_a.join("src/renamed.rs")).expect("unchanged after revoke"),
        b"v1-renamed\n"
    );
    assert_eq!(
        fs::read(&outside).expect("outside file untouched"),
        b"do-not-touch\n"
    );
}
