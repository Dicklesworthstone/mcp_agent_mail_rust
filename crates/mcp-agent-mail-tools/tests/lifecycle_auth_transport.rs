//! End-to-end tests for per-transport lifecycle authorization (PR #310
//! follow-up, option (c)).
//!
//! These drive the REAL `register_agent` / `retire_agent` / `unretire_agent`
//! / `deregister_agent` tool functions against a real SQLite-backed pool and
//! assert the transport policy at the tool boundary:
//!
//! - HTTP (`call_transport = "http"`) + pane context but no token => refused
//!   with `AUTHENTICATION_REQUIRED`, `reason = token_required`, and the
//!   message says how to obtain the token;
//! - HTTP + the agent's registration token => allowed, for every lifecycle
//!   tool;
//! - stdio (argument absent) + the token => allowed (unchanged); the stdio
//!   pane-only path is covered by the decision-function unit tests in
//!   `identity.rs`, because it needs a live tmux pane binding;
//! - a supplied-but-wrong token is refused on both transports, and a malformed
//!   `call_transport` is a typed `INVALID_ARGUMENT` refusal.

use asupersync::Cx;
use asupersync::runtime::RuntimeBuilder;
use fastmcp::prelude::McpContext;
use mcp_agent_mail_core::{Config, config::with_process_env_overrides_for_test};
use mcp_agent_mail_tools::{
    deregister_agent, ensure_project, file_reservation_paths, register_agent,
    release_file_reservations, renew_file_reservations, retire_agent, unretire_agent,
};
use serde_json::Value;
use std::sync::Mutex;

static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Run `f` serially with a fresh temp DB/storage. Mirrors the harness used by
/// the other tool-level integration tests.
fn run_with_fresh_state<F, Fut, T>(f: F) -> T
where
    F: FnOnce(Cx, String) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let _lock = TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp_root = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp directory");
    let tempdir = tempfile::Builder::new()
        .prefix("mcp-agent-mail-lifecycle-auth-")
        .tempdir_in(temp_root)
        .expect("lifecycle auth temp directory");
    let database_url = format!("sqlite://{}", tempdir.path().join("mail.sqlite3").display());
    let storage_root = tempdir.path().join("storage");
    let project_key = tempdir.path().join("project");
    std::fs::create_dir_all(&project_key).expect("project dir");
    let storage_root = storage_root.display().to_string();
    let project_key = project_key.display().to_string();
    let env: Vec<(&str, &str)> = vec![
        ("DATABASE_URL", database_url.as_str()),
        ("STORAGE_ROOT", storage_root.as_str()),
    ];
    with_process_env_overrides_for_test(&env, || {
        Config::reset_cached();
        let cx = Cx::for_testing();
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        let out = rt.block_on(f(cx, project_key.clone()));
        // Drain this test's archive writes (agent profiles from register /
        // retire / unretire / deregister) while its STORAGE_ROOT still exists.
        // Otherwise the process-global write-back queue executes them after
        // the tempdir is removed, they fail with ENOENT, and the sticky
        // durability flag makes every later send in this binary refuse with
        // DURABILITY_DEGRADED.
        mcp_agent_mail_storage::wbq_flush();
        mcp_agent_mail_storage::flush_async_commits();
        out
    })
}

fn error_payload(err: &fastmcp::McpError) -> Value {
    err.data
        .as_ref()
        .and_then(|root| root.get("error"))
        .cloned()
        .unwrap_or(Value::Null)
}

async fn register(ctx: &McpContext, project_key: &str, name: &str) -> String {
    let raw = register_agent(
        ctx,
        project_key.to_string(),
        "claude-code".to_string(),
        "opus-4.1".to_string(),
        Some(name.to_string()),
        Some("lifecycle auth transport test".to_string()),
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect("register_agent");
    let value: Value = serde_json::from_str(&raw).expect("register_agent JSON");
    value["registration_token"]
        .as_str()
        .expect("registration_token returned on registration")
        .to_string()
}

const HTTP: Option<&str> = Some("http");

fn opt(value: Option<&str>) -> Option<String> {
    value.map(str::to_string)
}

async fn assert_lifecycle_discovery(ctx: &McpContext, project_key: &str, name: &str, state: &str) {
    let directory: Value = serde_json::from_str(
        &mcp_agent_mail_tools::agents_list(ctx, project_key.to_string())
            .await
            .expect("agent directory resource"),
    )
    .expect("agent directory JSON");
    let project: Value = serde_json::from_str(
        &mcp_agent_mail_tools::project_details(ctx, project_key.to_string())
            .await
            .expect("project discovery resource"),
    )
    .expect("project resource JSON");
    let tool_roster: Value = serde_json::from_str(
        &mcp_agent_mail_tools::list_agents(ctx, project_key.to_string(), None, None)
            .await
            .expect("agent discovery tool"),
    )
    .expect("agent tool JSON");
    let contains = |rows: &Value| {
        rows.as_array()
            .expect("agent rows")
            .iter()
            .any(|agent| agent["name"] == name)
    };
    assert_eq!(contains(&directory["agents"]), state == "active");
    assert_eq!(contains(&directory["retired_agents"]), state == "retired");
    assert_eq!(contains(&project["agents"]), state == "active");
    assert_eq!(contains(&tool_roster), state == "active");
    for payload in [&directory, &project, &tool_roster] {
        assert!(
            !payload.to_string().contains("registration_token"),
            "discovery must not disclose registration credentials"
        );
    }
}

#[test]
fn http_pane_context_without_token_is_refused_with_guidance() {
    run_with_fresh_state(|cx, project_key| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project");
        let _token = register(&ctx, &project_key, "BlueLake").await;

        // The daemon-injected shape: pane + socket from the headers, no token.
        let err = retire_agent(
            &ctx,
            project_key.clone(),
            "BlueLake".to_string(),
            None,
            Some("%23".to_string()),
            Some("/tmp/tmux-1000/ntm".to_string()),
            opt(HTTP),
        )
        .await
        .expect_err("HTTP retire without a token must be refused");
        let payload = error_payload(&err);
        assert_eq!(payload["type"], "AUTHENTICATION_REQUIRED");
        assert_eq!(payload["data"]["transport"], "http");
        assert_eq!(payload["data"]["policy"], "token_required");
        assert_eq!(payload["data"]["reason"], "token_required");
        assert_eq!(payload["data"]["token_param"], "registration_token");
        assert!(
            payload["data"]["token_source"]
                .as_str()
                .is_some_and(|s| s.contains("register_agent")),
            "{payload}"
        );
        assert!(
            err.message
                .contains("over HTTP requires the registration_token")
                && err.message.contains("register_agent"),
            "message must say a token is required over HTTP and how to obtain it: {}",
            err.message
        );

        // The same refusal without any pane context at all.
        let err = deregister_agent(
            &ctx,
            project_key.clone(),
            "BlueLake".to_string(),
            None,
            None,
            None,
            opt(HTTP),
        )
        .await
        .expect_err("HTTP deregister without a token must be refused");
        assert_eq!(error_payload(&err)["data"]["reason"], "token_required");
    });
}

#[test]
fn http_with_valid_token_is_allowed_for_every_lifecycle_tool() {
    run_with_fresh_state(|cx, project_key| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project");
        let token = register(&ctx, &project_key, "GreenCastle").await;
        assert_lifecycle_discovery(&ctx, &project_key, "GreenCastle", "active").await;

        let retired = retire_agent(
            &ctx,
            project_key.clone(),
            "GreenCastle".to_string(),
            Some(token.clone()),
            Some("%23".to_string()),
            Some("/tmp/tmux-1000/ntm".to_string()),
            opt(HTTP),
        )
        .await
        .expect("HTTP retire with the token");
        let retired: Value = serde_json::from_str(&retired).expect("retire JSON");
        assert_eq!(retired["status"], "retired");
        assert_lifecycle_discovery(&ctx, &project_key, "GreenCastle", "retired").await;

        let active = unretire_agent(
            &ctx,
            project_key.clone(),
            "GreenCastle".to_string(),
            Some(token.clone()),
            None,
            None,
            opt(HTTP),
        )
        .await
        .expect("HTTP unretire with the token");
        let active: Value = serde_json::from_str(&active).expect("unretire JSON");
        assert_eq!(active["status"], "active");
        assert_lifecycle_discovery(&ctx, &project_key, "GreenCastle", "active").await;

        let gone = deregister_agent(
            &ctx,
            project_key.clone(),
            "GreenCastle".to_string(),
            Some(token),
            None,
            None,
            opt(HTTP),
        )
        .await
        .expect("HTTP deregister with the token");
        let gone: Value = serde_json::from_str(&gone).expect("deregister JSON");
        assert_eq!(gone["status"], "deregistered");
        assert_lifecycle_discovery(&ctx, &project_key, "GreenCastle", "deregistered").await;
    });
}

#[test]
#[allow(clippy::too_many_lines)]
fn authorized_lifecycle_transitions_revoke_new_reservations_but_allow_release_and_replay() {
    run_with_fresh_state(|_cx, project_key| async move {
        let cx = Cx::current().expect("runtime context for reservation writes");
        let lifecycle_ctx = McpContext::new(cx.clone(), 1);
        // Use a separate, unbound trusted-local caller so lifecycle enforcement
        // cannot accidentally be supplied only by session-identity eviction.
        let reservation_ctx = McpContext::new(cx, 2);
        ensure_project(&lifecycle_ctx, project_key.clone(), None)
            .await
            .expect("project");
        let token = register(&lifecycle_ctx, &project_key, "GreenCastle").await;
        mcp_agent_mail_storage::wbq_flush();
        mcp_agent_mail_storage::flush_async_commits();

        let grant = file_reservation_paths(
            &reservation_ctx,
            project_key.clone(),
            "GreenCastle".into(),
            vec!["src/held.rs".into()],
            Some(3600),
            Some(true),
            Some("lifecycle test".into()),
            Some("lifecycle-original".into()),
            None,
        )
        .await
        .expect("active owner can reserve");
        let grant: Value = serde_json::from_str(&grant).unwrap();
        let id = grant["granted"][0]["id"].as_i64().expect("reservation id");
        retire_agent(
            &lifecycle_ctx,
            project_key.clone(),
            "GreenCastle".into(),
            Some(token.clone()),
            None,
            None,
            opt(HTTP),
        )
        .await
        .expect("authorized HTTP retirement");

        for permanent in [false, true] {
            if permanent {
                deregister_agent(
                    &lifecycle_ctx,
                    project_key.clone(),
                    "GreenCastle".into(),
                    Some(token.clone()),
                    None,
                    None,
                    opt(HTTP),
                )
                .await
                .expect("authorized HTTP deregistration");
            }
            let expected = if permanent {
                "AGENT_DEREGISTERED"
            } else {
                "AGENT_RETIRED"
            };
            for path in ["src/new.rs", "src/held.rs"] {
                let error = file_reservation_paths(
                    &reservation_ctx,
                    project_key.clone(),
                    "GreenCastle".into(),
                    vec![path.into()],
                    Some(7200),
                    Some(true),
                    Some("new work".into()),
                    None,
                    None,
                )
                .await
                .expect_err("inactive owner cannot acquire or reacquire");
                assert_eq!(error_payload(&error)["type"], expected);
                assert_eq!(
                    error_payload(&error)["data"]["reservation_acquire"]["blocks_edits"],
                    true
                );
            }
            let error = renew_file_reservations(
                &reservation_ctx,
                project_key.clone(),
                "GreenCastle".into(),
                Some(600),
                None,
                None,
            )
            .await
            .expect_err("inactive owner cannot renew");
            assert_eq!(error_payload(&error)["type"], expected);

            let released = release_file_reservations(
                &reservation_ctx,
                project_key.clone(),
                "GreenCastle".into(),
                None,
                None,
            )
            .await
            .expect("inactive owner may release leases");
            let released: Value = serde_json::from_str(&released).unwrap();
            assert_eq!(released["released"], 1);

            let replay = file_reservation_paths(
                &reservation_ctx,
                project_key.clone(),
                "GreenCastle".into(),
                vec!["src/held.rs".into()],
                Some(3600),
                Some(true),
                Some("lifecycle test".into()),
                Some("lifecycle-original".into()),
                None,
            )
            .await
            .expect("read-only historical replay remains available");
            let replay: Value = serde_json::from_str(&replay).unwrap();
            assert_eq!(replay["idempotent_replay"], true);
            assert_eq!(replay["granted"][0]["id"], id);

            if !permanent {
                unretire_agent(
                    &lifecycle_ctx,
                    project_key.clone(),
                    "GreenCastle".into(),
                    Some(token.clone()),
                    None,
                    None,
                    opt(HTTP),
                )
                .await
                .expect("authorized unretirement");
                mcp_agent_mail_storage::wbq_flush();
                mcp_agent_mail_storage::flush_async_commits();
                let active_grant = file_reservation_paths(
                    &reservation_ctx,
                    project_key.clone(),
                    "GreenCastle".into(),
                    vec!["src/restored.rs".into()],
                    Some(3600),
                    Some(true),
                    None,
                    None,
                    None,
                )
                .await
                .expect("unretirement restores acquisition");
                let active_grant: Value = serde_json::from_str(&active_grant).unwrap();
                assert_eq!(active_grant["granted"].as_array().unwrap().len(), 1);
                let renewed = renew_file_reservations(
                    &reservation_ctx,
                    project_key.clone(),
                    "GreenCastle".into(),
                    Some(600),
                    None,
                    None,
                )
                .await
                .expect("unretirement restores renewal");
                let renewed: Value = serde_json::from_str(&renewed).unwrap();
                assert_eq!(renewed["renewed"], 1);
            }
        }
    });
}

#[test]
fn stdio_token_path_is_unchanged_and_wrong_tokens_stay_loud_everywhere() {
    run_with_fresh_state(|cx, project_key| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project");
        let token = register(&ctx, &project_key, "RedStone").await;

        // stdio: `call_transport` absent (and blank) both select the stdio policy.
        for transport in [None, Some("  ")] {
            let err = retire_agent(
                &ctx,
                project_key.clone(),
                "RedStone".to_string(),
                Some("not-the-token".to_string()),
                Some("%23".to_string()),
                None,
                opt(transport),
            )
            .await
            .expect_err("a wrong token is refused over stdio");
            let payload = error_payload(&err);
            assert_eq!(payload["type"], "AUTHENTICATION_REQUIRED");
            assert_eq!(payload["data"]["transport"], "stdio");
            assert_eq!(payload["data"]["policy"], "token_or_bound_pane");
            assert_eq!(payload["data"]["reason"], "token_mismatch");
        }
        let err = retire_agent(
            &ctx,
            project_key.clone(),
            "RedStone".to_string(),
            Some("not-the-token".to_string()),
            Some("%23".to_string()),
            None,
            opt(HTTP),
        )
        .await
        .expect_err("a wrong token is refused over HTTP");
        assert_eq!(error_payload(&err)["data"]["reason"], "token_mismatch");

        // stdio without a token and without a bound pane: the pre-existing
        // refusal, now labelled.
        let err = retire_agent(
            &ctx,
            project_key.clone(),
            "RedStone".to_string(),
            None,
            Some("%2147483647".to_string()),
            None,
            None,
        )
        .await
        .expect_err("stdio without token or bound pane is refused");
        assert_eq!(error_payload(&err)["data"]["reason"], "no_bound_pane");

        // stdio with the token still works exactly as before.
        let retired = retire_agent(
            &ctx,
            project_key.clone(),
            "RedStone".to_string(),
            Some(token),
            None,
            None,
            None,
        )
        .await
        .expect("stdio retire with the token");
        let retired: Value = serde_json::from_str(&retired).expect("retire JSON");
        assert_eq!(retired["status"], "retired");
    });
}

#[test]
fn malformed_call_transport_is_a_typed_argument_refusal() {
    run_with_fresh_state(|cx, project_key| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project");
        let token = register(&ctx, &project_key, "GoldHarbor").await;

        let err = unretire_agent(
            &ctx,
            project_key.clone(),
            "GoldHarbor".to_string(),
            Some(token),
            None,
            None,
            Some("sse".to_string()),
        )
        .await
        .expect_err("unknown call_transport must not be accepted");
        let payload = error_payload(&err);
        assert_eq!(payload["type"], "INVALID_ARGUMENT");
        assert_eq!(payload["data"]["field"], "call_transport");
        assert_eq!(
            payload["data"]["allowed"],
            serde_json::json!(["stdio", "http"])
        );
    });
}
