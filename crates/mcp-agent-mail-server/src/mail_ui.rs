//! Mail UI HTTP route handlers.
//!
//! Implements the `/mail/*` HTML routes that display the agent mail web interface.
//! Each route loads data from the DB, renders a Jinja template, and returns HTML.

#![forbid(unsafe_code)]

mod unified;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use std::future::Future;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use asupersync::Cx;
use asupersync::time::wall_now;
// Tests run outside the HTTP server's async runtime, so `fastmcp_core::block_on`
// is safe there. Production code uses `spin_block_on` instead (see below).
#[cfg(test)]
use fastmcp_core::block_on;
use mcp_agent_mail_core::config::Config;
#[cfg(test)]
use mcp_agent_mail_db::get_or_create_pool;
use mcp_agent_mail_db::models::{AgentRow, ProjectRow};
use mcp_agent_mail_db::pool::DbPool;
use mcp_agent_mail_db::search_planner::TextFieldScope;
use mcp_agent_mail_db::timestamps::{micros_to_iso, micros_to_naive, now_micros};
use mcp_agent_mail_db::{DbPoolConfig, queries};
use mcp_agent_mail_storage::{self as storage, ensure_archive_root};
use serde::{Deserialize, Serialize};

use crate::markdown;
use crate::templates;

/// Keep the owner alive while fixtures exercise the real message allocator.
#[cfg(test)]
fn message_fixture_runtime() -> asupersync::runtime::Runtime {
    asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("build mail UI message fixture runtime")
}

/// Mail UI request budget helper.
///
/// `asupersync::Budget` deadlines are absolute timestamps in asupersync's
/// process-relative clock. Request handlers need a fresh relative deadline for
/// every request, so keep the conversion at this boundary.
struct Budget;

impl Budget {
    fn with_deadline_secs(secs: u64) -> asupersync::Budget {
        let deadline = wall_now() + Duration::from_secs(secs);
        asupersync::Budget::new().with_deadline(deadline)
    }
}

/// Render one page of a static export from `snapshot` alone.
///
/// Returns `None` for a path no page handles and `Err((status, message))` on
/// failure. Neither the configured mailbox nor its Git archive is opened, so a
/// page cannot show anything the snapshot left out. Archive pages read Git and
/// are therefore not available here.
pub fn render_export_page(
    path: &str,
    query: &str,
    snapshot: &DbPool,
) -> Result<Option<String>, (u16, String)> {
    let cx = crate::runtime_request_cx(Budget::with_deadline_secs(30));
    let sub = path.strip_prefix("/mail").unwrap_or(path);
    dispatch_database_route(sub, query, "GET", "", &cx, snapshot, snapshot)
}

/// Dispatch against the initialized pool already owned by the live server.
///
/// A browser arriving during startup must not bootstrap a second pool, wait
/// on the initialization gate, or reconstruct a private archive snapshot.
/// Archive-only routes remain usable while SQLite is unavailable.
pub fn dispatch_live_with_cx(
    path: &str,
    query: &str,
    method: &str,
    body: &str,
    cx: &Cx,
) -> Result<Option<String>, (u16, String)> {
    let sub = path.strip_prefix("/mail").unwrap_or(path);
    if sub.starts_with("/archive/") {
        return render_archive_route(sub, query, method);
    }

    let pool = mcp_agent_mail_db::get_cached_pool(&DbPoolConfig::from_env())
        .filter(DbPool::is_initialized);
    let Some(pool) = pool else {
        let detail = "Database is initializing or unavailable; retry shortly";
        return if crate::HttpState::is_mail_json_route(path, method) {
            json_detail_err(503, detail)
        } else {
            Err((503, detail.to_string()))
        };
    };
    dispatch_database_route(sub, query, method, body, cx, &pool, &pool)
}

fn dispatch_database_route(
    sub: &str,
    query: &str,
    method: &str,
    body: &str,
    cx: &Cx,
    read_pool: &DbPool,
    live_pool: &DbPool,
) -> Result<Option<String>, (u16, String)> {
    match sub {
        // Python parity: GET /mail and /mail/unified-inbox → unified inbox.
        "" | "/" | "/unified-inbox" => {
            let limit = extract_query_int(query, "limit", 1000).clamp(1, 1000);
            let filter_importance = extract_query_str(query, "filter_importance");
            render_unified_inbox(
                cx,
                read_pool,
                limit,
                filter_importance.as_deref(),
                is_static_export_request(query),
            )
        }
        // Explicit projects list route (legacy Python: GET /mail/projects).
        "/projects" => render_projects_list(cx, read_pool),
        _ if sub.starts_with("/api/") => {
            handle_api_route(sub, query, method, body, cx, read_pool, live_pool)
        }
        _ => dispatch_project_route(sub, method, body, cx, read_pool, live_pool, query),
    }
}

/// The configured mailbox, or a copy rebuilt from its archive when it lags.
#[cfg(test)]
fn open_observed_mailbox() -> Result<crate::ObservabilityDbPool, String> {
    let config = Config::from_env();
    crate::open_observability_db_pool(&config.database_url, &config.storage_root, "mail ui test")
}

#[cfg(test)]
fn initialized_test_pool(prefix: &str) -> DbPool {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock should be after unix epoch")
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("{prefix}-{nonce}.sqlite3"));
    let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
        .expect("test sqlite file should initialize");
    conn.execute_raw("PRAGMA journal_mode=WAL")
        .expect("test sqlite journal mode should initialize");
    let cfg = DbPoolConfig {
        database_url: format!("sqlite:///{}", db_path.display()),
        // All these database files have the same temporary parent. Default
        // ephemeral rerouting hashes that parent, so it would give unrelated
        // fixtures one shared archive despite their distinct database paths.
        storage_root: Some(db_path.with_extension("archive")),
        ..DbPoolConfig::default()
    };
    get_or_create_pool(&cfg).expect("test pool should initialize")
}

#[cfg(test)]
mod request_budget_tests {
    use super::*;

    #[test]
    fn initialized_test_pools_do_not_share_archive_authority() {
        let ephemeral_base = tempfile::tempdir().expect("private ephemeral archive base");
        let ephemeral_base_text = ephemeral_base.path().to_string_lossy();
        mcp_agent_mail_core::config::with_isolated_default_storage_root_and_env_overrides_for_test(
            &[
                ("AM_EPHEMERAL_MODE", "auto"),
                ("ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE", "false"),
                ("AM_EPHEMERAL_ROOT", ephemeral_base_text.as_ref()),
            ],
            |_| {
                let runtime = message_fixture_runtime();
                let cx = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);
                let _guard = Cx::set_current(Some(cx));
                let first = initialized_test_pool("mail-ui-archive-isolation");
                let second = initialized_test_pool("mail-ui-archive-isolation");
                assert_ne!(
                    first.storage_root(),
                    second.storage_root(),
                    "distinct test mailboxes must never reconcile through the same archive"
                );
            },
        );
    }

    #[test]
    fn mail_ui_request_budget_deadline_is_relative_to_now() {
        let budget = Budget::with_deadline_secs(30);
        let now = wall_now();

        assert!(
            !budget.is_past_deadline(now),
            "mail UI request deadlines must be relative to the current asupersync clock"
        );
    }

    #[test]
    fn mail_ui_db_bridge_expired_context_does_not_poll_database_write() {
        let pool = initialized_test_pool("mail-ui-expired-admission");
        let cx = Cx::for_request_with_budget(
            asupersync::Budget::INFINITE.with_deadline(asupersync::Time::ZERO),
        );
        let polled = std::cell::Cell::new(false);
        let result = block_on_outcome(&cx, async {
            polled.set(true);
            queries::ensure_project(&cx, &pool, "/mail-ui-expired-admission").await
        });
        assert_eq!(result.unwrap_err(), (503, "Request cancelled".to_string()));
        assert!(
            !polled.get(),
            "expired requests must not start database work"
        );

        let read_cx = Cx::for_testing();
        let projects = block_on_outcome(&read_cx, queries::list_projects(&read_cx, &pool))
            .expect("read back actual database");
        assert!(
            projects.is_empty(),
            "expired request must not create a project"
        );
    }

    #[test]
    fn mail_ui_db_bridge_preserves_completed_write_and_ambient_context() {
        let pool = initialized_test_pool("mail-ui-ready-cancel");
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("native runtime");
        let cx = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);
        let _guard = Cx::set_current(Some(cx.clone()));
        let project = block_on_outcome(&cx, async {
            let ambient = Cx::current().expect("caller context remains installed");
            assert_eq!(ambient.task_id(), cx.task_id());
            assert_eq!(ambient.region_id(), cx.region_id());
            let result = queries::ensure_project(&cx, &pool, "/mail-ui-ready-cancel").await;
            cx.cancel_with(asupersync::types::CancelKind::User, Some("completed write"));
            result
        })
        .expect("completed write outcome must survive a concurrent cancellation");
        assert!(cx.is_cancel_requested());

        let read_cx = runtime.request_cx_with_budget(asupersync::Budget::INFINITE);
        let projects = {
            // The pool's timer also observes the ambient request. Read back
            // through a fresh request, then restore the cancelled write context.
            let _read_guard = Cx::set_current(Some(read_cx.clone()));
            block_on_outcome(&read_cx, queries::list_projects(&read_cx, &pool))
                .expect("read back committed database row")
        };
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, project.id);
        assert_eq!(projects[0].human_key, "/mail-ui-ready-cancel");
        assert_eq!(
            Cx::current().expect("ambient context retained").task_id(),
            cx.task_id()
        );
    }

    #[test]
    fn mail_ui_db_bridge_expired_context_refuses_cached_project() {
        let pool = initialized_test_pool("mail-ui-expired-cache");
        let seed_cx = Cx::for_testing();
        let project = block_on_outcome(
            &seed_cx,
            queries::ensure_project(&seed_cx, &pool, "/mail-ui-expired-cache"),
        )
        .expect("seed real project and read cache");
        let cx = Cx::for_request_with_budget(
            asupersync::Budget::INFINITE.with_deadline(asupersync::Time::ZERO),
        );
        let result = block_on_outcome(&cx, queries::get_project_by_slug(&cx, &pool, &project.slug));
        assert_eq!(result.unwrap_err(), (503, "Request cancelled".to_string()));
    }

    // R3: the following three tests replace the database future with a pending
    // future to force polling-boundary failures. They prove this bridge's error
    // contract only. The real database/cache tests above compensate for the
    // persistence path; br-22gm3 retains broader pool cancellation work.
    #[test]
    fn mail_ui_db_bridge_cancelled_pending_returns_503() {
        let cx = Cx::for_testing();
        let result: Result<(), _> = block_on_outcome(
            &cx,
            std::future::poll_fn(|_| {
                cx.cancel_with(asupersync::types::CancelKind::User, Some("pending request"));
                Poll::Pending
            }),
        );
        assert_eq!(result, Err((503, "Request cancelled".to_string())));
    }

    #[test]
    fn mail_ui_db_bridge_deadline_pending_returns_503() {
        let cx = Cx::for_request_with_budget(
            asupersync::Budget::INFINITE.with_deadline(wall_now() + Duration::from_millis(10)),
        );
        let result: Result<(), _> = block_on_outcome(&cx, std::future::pending());
        assert_eq!(result, Err((503, "Request cancelled".to_string())));
        assert!(
            cx.is_cancel_requested(),
            "deadline must be acknowledged through Cx"
        );
    }

    #[test]
    fn mail_ui_db_bridge_poll_exhaustion_returns_503() {
        let cx = Cx::for_request_with_budget(asupersync::Budget::INFINITE);
        let result: Result<(), _> = block_on_outcome(&cx, std::future::pending());
        assert_eq!(
            result,
            Err((503, "Database operation did not complete".to_string()))
        );
    }

    #[test]
    fn mail_ui_db_bridge_retryable_database_errors_return_503() {
        use mcp_agent_mail_db::DbError;

        let cx = Cx::for_testing();
        for error in [
            DbError::Sqlite(
                "database initialization still in progress after 30s; \
                 the mailbox is warming up or its archive reconcile is \
                 slow — retry shortly (bounded init-gate wait, GH#245)"
                    .to_string(),
            ),
            DbError::ResourceBusy("database is locked".to_string()),
            DbError::PoolExhausted {
                message: "pool acquisition timed out".to_string(),
                pool_size: 1,
                max_overflow: 0,
            },
            DbError::Sqlite("Too many open files (os error 24)".to_string()),
        ] {
            let future = std::future::ready(asupersync::Outcome::Err(error));
            let result: Result<(), _> = block_on_outcome(&cx, future);
            assert_eq!(
                result,
                Err((
                    503,
                    "Database temporarily unavailable; retry shortly".to_string()
                ))
            );
        }
    }

    #[test]
    fn mail_ui_db_bridge_preserves_permanent_error_and_not_found_statuses() {
        use mcp_agent_mail_db::DbError;

        let cx = Cx::for_testing();
        for error in [
            DbError::Sqlite("database disk image is malformed".to_string()),
            DbError::Schema("no such table: messages".to_string()),
            DbError::Pool("permission denied: /private/mailbox.sqlite3".to_string()),
            DbError::invalid("project", "invalid project key"),
        ] {
            let future = std::future::ready(asupersync::Outcome::Err(error));
            let result: Result<(), _> = block_on_outcome(&cx, future);
            assert_eq!(result, Err((500, "Internal server error".to_string())));
        }
        let missing: Result<(), _> = block_on_outcome(
            &cx,
            std::future::ready(asupersync::Outcome::Err(DbError::not_found(
                "Project",
                "private-project-key",
            ))),
        );
        assert_eq!(missing, Err((404, "Not found".to_string())));
    }
}

#[cfg(test)]
mod route_regressions {
    use super::*;
    use asupersync::Outcome;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tempfile::tempdir;

    fn outcome_ok<T>(outcome: Outcome<T, mcp_agent_mail_db::DbError>) -> T {
        match outcome {
            Outcome::Ok(value) => value,
            Outcome::Err(err) => panic!("db error: {err}"),
            Outcome::Cancelled(_) => panic!("db operation cancelled"),
            Outcome::Panicked(panic) => panic!("db operation panicked: {}", panic.message()),
        }
    }

    fn unique_nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos()
    }

    fn make_test_pool(label: &str) -> DbPool {
        initialized_test_pool(label)
    }

    fn write_archive_ahead_fixture(base: &Path) -> (PathBuf, PathBuf) {
        let storage_root = base.join("storage");
        let db_path = base.join("mail-ui-stale.sqlite3");
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        std::fs::create_dir_all(&agent_dir).expect("create agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .expect("write project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"Alice","program":"coder","model":"test","registered_ts":"2026-03-22T00:00:00Z"}"#,
        )
        .expect("write agent profile");
        std::fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__first__1.md"),
            r#"---json
{
  "id": 1,
  "from": "Alice",
  "to": ["Bob"],
  "subject": "First copy",
  "importance": "normal",
  "created_ts": "2026-03-22T12:00:00Z"
}
---

first body
"#,
        )
        .expect("write canonical message");

        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init schema");
        drop(conn);
        (storage_root, db_path)
    }

    fn with_mail_ui_env<T>(storage_root: &Path, database_path: &Path, f: impl FnOnce() -> T) -> T {
        let database_url = format!("sqlite:///{}", database_path.display());
        let storage_root_str = storage_root
            .to_str()
            .expect("mail ui storage root utf-8")
            .to_string();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root_str.as_str()),
            ],
            f,
        )
    }

    #[test]
    fn archive_dispatch_reads_committed_content_without_database() {
        let dir = tempdir().expect("private archive directory");
        let storage_root = dir.path().join("archive");
        let storage_root_text = storage_root.to_string_lossy().into_owned();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("STORAGE_ROOT", storage_root_text.as_str()),
                ("DATABASE_URL", "unsupported://archive-routing-test"),
            ],
            || {
                let config = Config::from_env();
                let archive = storage::ensure_archive(&config, "demo").expect("initialize Git");
                std::fs::write(
                    archive.root.join("project.json"),
                    r#"{"slug":"demo","human_key":"/demo"}"#,
                )
                .expect("write archive project");
                let content = "Committed archive content survives an unavailable index.";
                std::fs::write(archive.root.join("notes.txt"), content)
                    .expect("write archive file");
                storage::commit_paths_with_retry(
                    &archive.repo_root,
                    &config,
                    "seed committed archive",
                    &["projects/demo/project.json", "projects/demo/notes.txt"],
                )
                .expect("commit real archive files");
                std::fs::write(archive.root.join("notes.txt"), "uncommitted working copy")
                    .expect("change working copy after commit");

                let dispatch = |path: &str, query: &str, method: &str| {
                    dispatch_live_with_cx(path, query, method, "", &Cx::for_testing())
                };
                let (status, _) = dispatch("/mail/projects", "", "GET")
                    .expect_err("database-backed route must still reject the unavailable index");
                assert_eq!(status, 503);

                let payload = dispatch("/mail/archive/browser/demo/file", "path=notes.txt", "GET")
                    .expect("archive file must not require an initialized pool")
                    .expect("archive file route must be handled");
                assert_eq!(serde_json::from_str::<String>(&payload).unwrap(), content);

                for (path, query) in [
                    ("/mail/archive/guide", ""),
                    ("/mail/archive/activity", ""),
                    ("/mail/archive/timeline", "project=demo"),
                    ("/mail/archive/browser", "project=demo"),
                    ("/mail/archive/network", "project=demo"),
                    ("/mail/archive/time-travel", ""),
                ] {
                    let html = dispatch(path, query, "GET")
                        .unwrap_or_else(|error| panic!("{path} failed without SQLite: {error:?}"))
                        .expect("archive route must be handled");
                    assert!(!html.is_empty(), "{path} must render an archive page");
                }
                assert_eq!(dispatch("/mail/archive/unknown", "", "GET").unwrap(), None);
                assert_eq!(
                    dispatch("/mail/archive/guide", "", "POST")
                        .expect_err("archive writes remain forbidden")
                        .0,
                    405
                );
            },
        );
    }

    #[test]
    fn json_err_escapes_error_detail() {
        let detail = "bad \"quote\"\nline";
        let Err((status, body)) = json_err(422, detail) else {
            panic!("json_err should return error payload");
        };
        assert_eq!(status, 422);
        let parsed: serde_json::Value =
            serde_json::from_str(&body).expect("error body should be valid json");
        assert_eq!(parsed["error"], detail);
    }

    #[test]
    fn json_detail_err_escapes_detail_payload() {
        let detail = "missing \"field\"\\path";
        let Err((status, body)) = json_detail_err(404, detail) else {
            panic!("json_detail_err should return error payload");
        };
        assert_eq!(status, 404);
        let parsed: serde_json::Value =
            serde_json::from_str(&body).expect("detail error body should be valid json");
        assert_eq!(parsed["detail"], detail);
    }

    #[test]
    fn unified_message_view_populates_client_fields() {
        let aggregate = UnifiedMessageAggregate {
            id: 7,
            subject: "Weekly update".to_string(),
            body_md: "# Hello\nThis is the body".to_string(),
            created_ts: now_micros(),
            importance: "high".to_string(),
            thread_id: "br-7".to_string(),
            project_slug: "demo".to_string(),
            project_name: "Demo".to_string(),
            sender: "GreenCastle".to_string(),
            recipients: BTreeSet::from(["BlueLake".to_string(), "AmberPeak".to_string()]),
            recipient_read: BTreeMap::from([
                ("AmberPeak".to_string(), true),
                ("BlueLake".to_string(), true),
            ]),
            all_read: true,
        };

        let view = aggregate.into_view();
        assert_eq!(view.recipients, "AmberPeak, BlueLake");
        assert_eq!(view.recipient_names, vec!["AmberPeak", "BlueLake"]);
        assert_eq!(
            view.recipient_read,
            BTreeMap::from([
                ("AmberPeak".to_string(), true),
                ("BlueLake".to_string(), true),
            ])
        );
        assert!(view.read);
        assert!(view.excerpt.contains("Hello"));
        assert_eq!(view.created_ts, view.created);
        assert_ne!(view.created_full, "");
        assert_ne!(view.created_relative, "");
    }

    #[test]
    fn unified_api_page_preserves_client_fields_and_utf8_lengths() {
        let message = UnifiedMessageAggregate {
            id: 9,
            subject: "API parity".to_string(),
            body_md: "Réply with \"quotes\"\nand a newline".to_string(),
            created_ts: now_micros(),
            importance: "normal".to_string(),
            thread_id: "br-unified".to_string(),
            project_slug: "demo".to_string(),
            project_name: "Demo".to_string(),
            sender: "GreenCastle".to_string(),
            recipients: BTreeSet::from(["BlueLake".to_string()]),
            recipient_read: BTreeMap::from([("BlueLake".to_string(), false)]),
            all_read: false,
        };
        let expected_length = message.body_md.len();
        let created = ts_display(message.created_ts);
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let encoded = encode_unified_api_page(&cx, vec![message], Some(&[])).unwrap();
        let page: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(page["projects"], serde_json::json!([]));
        let payload = &page["messages"][0];
        assert_eq!(payload["body_length"], expected_length);
        assert_eq!(payload["body_md"], "Réply with \"quotes\"\nand a newline");
        assert_eq!(payload["recipients"], "BlueLake");
        assert_eq!(payload["recipient_names"], serde_json::json!(["BlueLake"]));
        assert_eq!(
            payload["recipient_read"],
            serde_json::json!({ "BlueLake": false })
        );
        assert_eq!(payload["read"], false);
        assert_eq!(payload["created_ts"], created);
        assert!(
            payload["excerpt"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
    }

    #[test]
    fn unified_api_page_refuses_cancelled_render_and_omits_unrequested_projects() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let encoded = encode_unified_api_page(&cx, Vec::new(), None).unwrap();
        let page: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(page, serde_json::json!({"messages": []}));
        cx.cancel_with(asupersync::types::CancelKind::User, Some("inbox closed"));
        assert_eq!(
            encode_unified_api_page(&cx, Vec::new(), None).unwrap_err(),
            (503, "Request cancelled".to_string())
        );
    }

    #[test]
    fn project_page_renders_from_archive_snapshot_when_live_db_is_stale() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());

        with_mail_ui_env(&storage_root, &db_path, || {
            let observed = open_observed_mailbox().expect("archive snapshot should open");
            let html = render_export_page("/mail/ahead-project", "", observed.pool())
                .expect("page should render")
                .expect("route should return html");
            assert!(html.contains("ahead-project"), "{html}");
            assert!(html.contains("Alice"), "{html}");
        });
    }

    #[test]
    fn resolve_project_slug_defaults_to_archive_inventory_before_db_only_projects() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-archive-default-source");

        let _db_only_project = outcome_ok(block_on(queries::ensure_project(&cx, &pool, "/a")));

        with_mail_ui_env(&storage_root, &db_path, || {
            let (slug, human_key) =
                resolve_project_slug(None).expect("archive default should resolve");
            assert_eq!(slug, "ahead-project");
            assert_eq!(human_key, "/ahead-project");
        });
    }

    #[test]
    fn render_api_project_agents_falls_back_to_archive_without_registered_project() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-archive-agents");

        with_mail_ui_env(&storage_root, &db_path, || {
            let payload = render_api_project_agents(&cx, &pool, "ahead-project")
                .expect("archive agent lookup should succeed")
                .expect("archive agent lookup should return json");
            assert_eq!(payload, "{\"agents\":[\"Alice\"]}");
        });
    }

    #[test]
    fn archive_snapshot_file_reservations_query_handles_archive_ahead_fixture() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));

        with_mail_ui_env(&storage_root, &db_path, || {
            let read_pool =
                open_observed_mailbox().expect("archive snapshot read pool should open");
            let project = block_on_outcome(
                &cx,
                queries::get_project_by_slug(&cx, read_pool.pool(), "ahead-project"),
            )
            .expect("archive snapshot should expose ahead-project");
            let project_id = project.id.expect("ahead-project id");
            let rows = match block_on(queries::list_file_reservations(
                &cx,
                read_pool.pool(),
                project_id,
                false,
            )) {
                Outcome::Ok(rows) => rows,
                Outcome::Err(error) => {
                    panic!("archive snapshot file reservation query failed: {error}")
                }
                Outcome::Cancelled(_) => panic!("archive snapshot query cancelled"),
                Outcome::Panicked(panic) => {
                    panic!("archive snapshot query panicked: {}", panic.message())
                }
            };
            assert!(rows.is_empty(), "fixture should have no file reservations");
        });
    }

    #[test]
    fn file_reservations_page_renders_from_archive_snapshot_when_live_db_is_stale() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());

        with_mail_ui_env(&storage_root, &db_path, || {
            let observed = open_observed_mailbox().expect("archive snapshot should open");
            let html = render_export_page(
                "/mail/ahead-project/file_reservations",
                "__static_export=1",
                observed.pool(),
            )
            .expect("page should render")
            .expect("file reservations route should return html");
            assert!(html.contains("ahead-project"), "{html}");
        });
    }

    #[test]
    fn file_reservations_page_accepts_presence_only_static_export_flag() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());

        with_mail_ui_env(&storage_root, &db_path, || {
            let observed = open_observed_mailbox().expect("archive snapshot should open");
            let html = render_export_page(
                "/mail/ahead-project/file_reservations",
                "__static_export",
                observed.pool(),
            )
            .expect("page should render")
            .expect("file reservations route should return html");
            assert!(html.contains("ahead-project"), "{html}");
        });
    }

    /// Regression for #157: the static-export / live file_reservations page must
    /// distinguish Released, Expired and Active leases — it previously labeled
    /// every unreleased row "Active" (ignoring `expires_ts`) and counted every
    /// row, including released ones, in the "N active reservations" headline.
    #[test]
    fn file_reservations_page_labels_released_expired_and_active_distinctly() {
        let project = ProjectView {
            id: 1,
            slug: "demo".to_string(),
            human_key: "Demo".to_string(),
            created_at: String::new(),
        };
        let now = now_micros();
        let hour = 3_600_000_000_i64;

        let mk = |id: i64, expires_ts: i64, released_ts: Option<i64>| {
            let status = if released_ts.is_some_and(|ts| ts > 0) {
                "Released"
            } else if expires_ts <= now {
                "Expired"
            } else {
                "Active"
            };
            ReservationView {
                id,
                agent: format!("agent{id}"),
                path_pattern: format!("src/file{id}.rs"),
                exclusive: true,
                reason: String::new(),
                created: ts_display(now - hour),
                expires: ts_display(expires_ts),
                released: ts_display_opt(released_ts),
                status,
            }
        };

        // 1 active (future expiry, unreleased), 1 expired (past expiry,
        // unreleased), 1 released — only the first is genuinely "active".
        let reservations = vec![
            mk(1, now + hour, None),
            mk(2, now - hour, None),
            mk(3, now + hour, Some(now - hour)),
        ];
        let active_count = reservations.iter().filter(|r| r.status == "Active").count();
        assert_eq!(active_count, 1, "exactly one lease should be active");

        let html = render(
            "mail_file_reservations.html",
            FileReservationsCtx {
                project,
                file_reservations: reservations,
                active_count,
            },
        )
        .expect("render should succeed")
        .expect("render should return html");

        // Headline reflects the live count (1), not the total row count (3).
        assert!(
            html.contains(">1</span> active"),
            "headline should show 1 active, got: {html}"
        );
        assert!(
            html.contains("of 3 total"),
            "headline should show total of 3, got: {html}"
        );
        // Scope badge assertions to the reservations <tbody> so unrelated
        // chrome icons in the base layout can't skew the counts.
        let tbody = html
            .split("<tbody")
            .nth(1)
            .and_then(|s| s.split("</tbody>").next())
            .expect("rendered page should contain a reservations tbody");
        // Each lifecycle badge renders exactly once. The badge icons are
        // unambiguous (the literal words also appear in the column tooltip):
        // clock = Active, timer-off = Expired, check-circle = Released. Exactly
        // one of each proves the expired-unreleased row is no longer "Active".
        assert_eq!(
            tbody.matches("data-lucide=\"clock\"").count(),
            1,
            "exactly one Active badge expected in tbody: {tbody}"
        );
        assert_eq!(
            tbody.matches("data-lucide=\"timer-off\"").count(),
            1,
            "exactly one Expired badge expected in tbody: {tbody}"
        );
        assert_eq!(
            tbody.matches("data-lucide=\"check-circle\"").count(),
            1,
            "exactly one Released badge expected in tbody: {tbody}"
        );
    }

    #[test]
    fn archive_time_travel_snapshot_uses_archive_without_registered_project() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());

        with_mail_ui_env(&storage_root, &db_path, || {
            let payload =
                render_archive_time_travel_snapshot("ahead-project", "Alice", "2026-03-22T12:00")
                    .expect("archive snapshot should succeed")
                    .expect("archive snapshot should return json");
            assert!(payload.contains("\"requested_time\":\"2026-03-22T12:00\""));
        });
    }

    #[test]
    fn observed_mailbox_fails_closed_when_archive_snapshot_setup_fails() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());
        let tmpdir_file = dir.path().join("tmpdir-file");
        std::fs::write(&tmpdir_file, "not a directory").expect("write tmpdir file");
        let tmpdir = tmpdir_file
            .to_str()
            .expect("tmpdir override utf-8")
            .to_string();

        let database_url = format!("sqlite:///{}", db_path.display());
        let storage_root_str = storage_root
            .to_str()
            .expect("mail ui storage root utf-8")
            .to_string();
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root_str.as_str()),
                ("TMPDIR", tmpdir.as_str()),
            ],
            || {
                let Err(err) = open_observed_mailbox() else {
                    panic!("a failed archive snapshot must not fall back to the stale mailbox");
                };
                assert!(err.contains("observability snapshot dir"), "{err}");
            },
        );
    }

    #[test]
    fn load_recipes_uses_live_metadata_db_when_archive_is_ahead() {
        let dir = tempdir().expect("tempdir");
        let (storage_root, db_path) = write_archive_ahead_fixture(dir.path());
        let live_conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open db");
        mcp_agent_mail_db::search_recipes::insert_recipe(
            &live_conn,
            &mcp_agent_mail_db::search_recipes::SearchRecipe {
                name: "Live saved recipe".to_string(),
                query_text: "First".to_string(),
                ..Default::default()
            },
        )
        .expect("insert recipe");
        live_conn
            .execute_sync(
                "INSERT INTO projects (id, slug, human_key, created_at) VALUES (77, 'pinned-proj', '/pinned-proj', 0)",
                &[],
            )
            .expect("insert pinned project");
        let pinned_id = mcp_agent_mail_db::search_recipes::insert_recipe(
            &live_conn,
            &mcp_agent_mail_db::search_recipes::SearchRecipe {
                name: "Pinned project recipe".to_string(),
                scope_mode: mcp_agent_mail_db::search_recipes::ScopeMode::Project,
                scope_id: Some(77),
                ..Default::default()
            },
        )
        .expect("insert pinned recipe");
        drop(live_conn);

        let recipes = with_mail_ui_env(&storage_root, &db_path, || {
            load_recipes("ahead-project", None)
        });
        let live = recipes
            .iter()
            .find(|recipe| recipe.name == "Live saved recipe")
            .expect("live recipe listed");
        assert!(
            live.href.starts_with("/mail/ahead-project/search?"),
            "{}",
            live.href
        );
        let pinned = recipes
            .iter()
            .find(|recipe| recipe.name == "Pinned project recipe")
            .expect("pinned recipe listed");
        // A project-scoped saved search opens in its own project.
        assert!(
            pinned.href.starts_with("/mail/pinned-proj/search?"),
            "{}",
            pinned.href
        );
        assert!(pinned.href.ends_with(&format!("recipe={pinned_id}")));
        assert_eq!(pinned.use_count, 0);

        // Following its link counts a use.
        let recipes = with_mail_ui_env(&storage_root, &db_path, || {
            load_recipes("ahead-project", Some(pinned_id))
        });
        let pinned = recipes
            .iter()
            .find(|recipe| recipe.name == "Pinned project recipe")
            .expect("pinned recipe listed");
        assert_eq!(pinned.use_count, 1);
    }

    #[test]
    fn render_attachments_lists_message_attachments() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("attachments");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-attachments-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let message = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Attachment delivery",
            "See attached artifact",
            Some("br-attachments"),
            "normal",
            false,
            r#"[{"name":"artifact.txt","path":"attachments/demo.txt","content_type":"text/plain","size":"128"}]"#,
            &[(recipient.id.unwrap_or(0), "to")],
        )));
        let message_id = message.id.unwrap_or(0);

        let fetched_message = outcome_ok(block_on(queries::get_message(&cx, &pool, message_id)));

        let inbox = outcome_ok(block_on(queries::fetch_inbox(
            &cx,
            &pool,
            project_id,
            recipient.id.unwrap_or(0),
            false,
            None,
            50,
        )));
        assert_eq!(fetched_message.attachments, message.attachments);
        assert_eq!(
            inbox.first().map(|row| row.message.attachments.as_str()),
            Some(message.attachments.as_str())
        );

        let html = render_attachments(&cx, &pool, &project.slug)
            .expect("attachments render should succeed")
            .expect("attachments route should return html");
        assert!(html.contains("artifact.txt"), "{html}");
        assert!(html.contains("128"), "{html}");
    }

    #[test]
    fn overseer_compose_offers_active_agents_and_not_itself() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("overseer-recipients");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-overseer-{}", unique_nonce()),
        )));
        let pid = project.id.unwrap_or(0);
        outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            pid,
            "CopperHawk",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let retired = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            pid,
            "SilverFern",
            "test",
            "test",
            None,
            None,
            None,
        )));
        outcome_ok(block_on(queries::set_agent_retired_at(
            &cx,
            &pool,
            retired.id.unwrap_or(0),
            Some(1),
        )));
        outcome_ok(block_on(queries::insert_system_agent(
            &cx,
            &pool,
            pid,
            OVERSEER_AGENT_NAME,
            "WebUI",
            "Human",
            "operator",
        )));

        let html = render_overseer_compose(&cx, &pool, &project.slug)
            .expect("overseer compose should render")
            .expect("overseer compose returns html");
        assert!(html.contains("CopperHawk"), "{html}");
        assert!(
            !html.contains("SilverFern"),
            "retired agents are not recipients"
        );
        assert!(
            !html.contains(OVERSEER_AGENT_NAME),
            "the overseer does not write to itself"
        );
    }

    #[test]
    fn project_page_hides_deregistered_agents_and_sets_retired_ones_apart() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("project-page-roster");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-project-roster-{}", unique_nonce()),
        )));
        let pid = project.id.unwrap_or(0);
        let register = |name: &str| {
            outcome_ok(block_on(queries::register_agent(
                &cx, &pool, pid, name, "test", "test", None, None, None,
            )))
        };
        register("CopperHawk");
        let retired = register("SilverFern");
        outcome_ok(block_on(queries::set_agent_retired_at(
            &cx,
            &pool,
            retired.id.unwrap_or(0),
            Some(1),
        )));
        let gone = register("AmberCove");
        outcome_ok(block_on(queries::set_agent_retired_at(
            &cx,
            &pool,
            gone.id.unwrap_or(0),
            Some(2),
        )));
        outcome_ok(block_on(queries::deregister_agent(
            &cx,
            &pool,
            gone.id.unwrap_or(0),
            3,
        )));

        let html = render_project(&cx, &pool, &project.slug, false)
            .expect("project page should render")
            .expect("project page returns html");
        assert!(
            !html.contains("AmberCove"),
            "deregistered agents never return, so the page does not list them"
        );
        assert!(html.contains("1 active · 1 retired"), "{html}");
        let retired_section = html
            .find("data-retired-agents")
            .expect("retired agents get their own section");
        let active = html.find("CopperHawk").expect("active agent listed");
        let retired = html.find("SilverFern").expect("retired agent listed");
        assert!(active < retired_section, "active agents come first");
        assert!(
            retired > retired_section,
            "retired agents are listed in the retired section"
        );
    }

    #[test]
    fn parse_attachment_views_accepts_content_type_and_size_aliases() {
        let attachments = parse_attachment_views(
            r#"[{"name":"artifact.txt","path":"attachments/demo.txt","content_type":"text/plain","size":"128"}]"#,
        );
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].name.as_deref(), Some("artifact.txt"));
        assert_eq!(attachments[0].path.as_deref(), Some("attachments/demo.txt"));
        assert_eq!(attachments[0].media_type.as_deref(), Some("text/plain"));
        assert_eq!(attachments[0].bytes, Some(128));
    }

    #[test]
    fn parse_attachment_views_preserves_malformed_entries_with_placeholder_labels() {
        let attachments = parse_attachment_views(r"[{},null,17]");
        assert_eq!(attachments.len(), 3);
        assert_eq!(
            attachments[0].name.as_deref(),
            Some("[unknown-attachment-1]")
        );
        assert_eq!(
            attachments[1].name.as_deref(),
            Some("[unknown-attachment-2]")
        );
        assert_eq!(
            attachments[2].name.as_deref(),
            Some("[unknown-attachment-3]")
        );
    }

    #[test]
    fn render_attachments_preserves_messages_with_malformed_attachment_json() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("attachments-malformed");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-attachments-malformed-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Malformed attachment delivery",
            "See attached artifact",
            Some("br-attachments-malformed"),
            "normal",
            false,
            "[{}]",
            &[(recipient.id.unwrap_or(0), "to")],
        )));

        let html = render_attachments(&cx, &pool, &project.slug)
            .expect("attachments render should succeed")
            .expect("attachments route should return html");
        assert!(html.contains("[unknown-attachment-1]"), "{html}");
        assert!(html.contains("Malformed attachment delivery"), "{html}");
    }

    #[test]
    fn render_attachments_preserves_messages_when_agent_rows_are_missing() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("attachments-orphaned-agents");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!(
                "/tmp/mail-ui-attachments-orphaned-agents-{}",
                unique_nonce()
            ),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Orphaned attachment delivery",
            "See attached orphan-safe artifact",
            Some("br-attachments-orphaned"),
            "normal",
            false,
            r#"[{"name":"artifact.txt","path":"attachments/demo.txt","content_type":"text/plain","size":"128"}]"#,
            &[(recipient.id.unwrap_or(0), "to")],
        )));

        let conn = match block_on(pool.acquire(&cx)) {
            Outcome::Ok(conn) => conn,
            Outcome::Err(err) => panic!("acquire pooled conn: {err}"),
            Outcome::Cancelled(reason) => panic!("acquire pooled conn cancelled: {reason}"),
            Outcome::Panicked(payload) => {
                panic!("acquire pooled conn panicked: {}", payload.message())
            }
        };
        conn.execute_sync(
            "DELETE FROM agents WHERE project_id = ?",
            &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(project_id)],
        )
        .expect("delete project agents");

        let html = render_attachments(&cx, &pool, &project.slug)
            .expect("attachments render should succeed")
            .expect("attachments route should return html");
        assert!(html.contains("artifact.txt"), "{html}");
        assert!(html.contains("Orphaned attachment delivery"), "{html}");
    }

    #[test]
    fn render_message_renders_sender_recipients_and_thread_preview() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("message");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-message-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let blue = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let amber = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "AmberPeak",
            "test",
            "test",
            None,
            None,
            None,
        )));

        let thread_ref = "br-message";
        let root = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Thread root",
            "First message",
            Some(thread_ref),
            "high",
            false,
            "[]",
            &[(blue.id.unwrap_or(0), "to"), (amber.id.unwrap_or(0), "cc")],
        )));
        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            blue.id.unwrap_or(0),
            "Thread reply",
            "Reply body",
            Some(thread_ref),
            "normal",
            false,
            "[]",
            &[(sender.id.unwrap_or(0), "to")],
        )));

        let html = render_message(&cx, &pool, &project.slug, root.id.unwrap_or(0), false)
            .expect("message render should succeed")
            .expect("message route should return html");
        assert!(html.contains("GreenCastle"));
        assert!(html.contains("BlueLake"));
        assert!(html.contains("AmberPeak"));
        assert!(html.contains("Part of a Conversation Thread"));
    }

    #[test]
    fn render_message_root_seed_uses_numeric_thread_reference() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("message-root-thread");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-message-root-thread-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let root = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Numeric thread root",
            "Kickoff",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.unwrap_or(0), "to")],
        )));
        let root_id = root.id.unwrap_or(0);
        let root_thread_ref = root_id.to_string();
        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            recipient.id.unwrap_or(0),
            "Numeric thread reply",
            "Reply",
            Some(&root_thread_ref),
            "normal",
            false,
            "[]",
            &[(sender.id.unwrap_or(0), "to")],
        )));

        let html = render_message(&cx, &pool, &project.slug, root_id, false)
            .expect("message render should succeed")
            .expect("message route should return html");
        assert!(
            html_contains_url(&html, &mail_thread_href(&project.slug, &root_thread_ref)),
            "{html}"
        );
        assert!(html.contains("Part of a Conversation Thread"));
    }

    #[test]
    fn render_inbox_root_seed_uses_numeric_thread_reference() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("inbox-root-thread");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-inbox-root-thread-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let root = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Inbox numeric thread root",
            "Kickoff",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.unwrap_or(0), "to")],
        )));
        let root_id = root.id.unwrap_or(0);
        let root_thread_ref = root_id.to_string();
        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            recipient.id.unwrap_or(0),
            "Inbox numeric thread reply",
            "Reply",
            Some(&root_id.to_string()),
            "normal",
            false,
            "[]",
            &[(sender.id.unwrap_or(0), "to")],
        )));

        let html = render_inbox(&cx, &pool, &project.slug, &recipient.name, 50, 1, false)
            .expect("inbox render should succeed")
            .expect("inbox route should return html");
        assert!(
            html_contains_url(&html, &mail_thread_href(&project.slug, &root_thread_ref)),
            "{html}"
        );
        assert!(
            html.contains("window.agentMailAppendAuth(`/mail/"),
            "{html}"
        );
        assert!(
            html.contains("window.agentMailAppendAuth(item.thread_url)"),
            "{html}"
        );
        assert!(
            html.contains(
                "window.agentMailAppendAuth(`/mail/${projectSlug}/inbox/${encodeURIComponent(agentName)}/mark-read`)"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "window.agentMailAppendAuth(`/mail/${projectSlug}/inbox/${encodeURIComponent(agentName)}/mark-all-read`)"
            ),
            "{html}"
        );
    }

    #[test]
    fn render_message_does_not_client_render_raw_markdown_fallback() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("message-no-client-markdown");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-message-no-client-markdown-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let message = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Sanitized body",
            "<script>alert('xss')</script>",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.unwrap_or(0), "to")],
        )));

        let html = render_message(&cx, &pool, &project.slug, message.id.unwrap_or(0), false)
            .expect("message render should succeed")
            .expect("message route should return html");
        assert!(!html.contains("marked.parse(markdownContent)"), "{html}");
    }

    #[test]
    fn render_message_preserves_orphaned_sender_with_placeholder() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("message-orphaned-sender");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-message-orphaned-sender-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let message = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            "Sender drift",
            "Still render this message",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.unwrap_or(0), "to")],
        )));

        let conn = match block_on(pool.acquire(&cx)) {
            Outcome::Ok(conn) => conn,
            Outcome::Err(err) => panic!("acquire pooled conn: {err}"),
            Outcome::Cancelled(reason) => panic!("acquire pooled conn cancelled: {reason}"),
            Outcome::Panicked(payload) => {
                panic!("acquire pooled conn panicked: {}", payload.message())
            }
        };
        conn.execute_sync(
            "DELETE FROM agents WHERE id = ?",
            &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(
                sender.id.unwrap_or(0),
            )],
        )
        .expect("delete sender row");

        let html = render_message(&cx, &pool, &project.slug, message.id.unwrap_or(0), false)
            .expect("message render should succeed")
            .expect("message route should return html");
        assert!(
            html.contains(&format!("[unknown-agent-{}]", sender.id.unwrap_or(0))),
            "{html}"
        );
        assert!(html.contains("BlueLake"), "{html}");
        assert!(html.contains("Sender drift"), "{html}");
    }

    #[test]
    fn render_unified_inbox_static_export_marks_snapshot_mode() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-static");
        let html = render_unified_inbox(&cx, &pool, 10, None, true)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(html.contains("Static export snapshot"));
    }

    #[test]
    fn render_unified_inbox_does_not_client_render_raw_markdown_fallback() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-no-client-markdown");
        let html = render_unified_inbox(&cx, &pool, 10, None, false)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(!html.contains("marked.parse(msg.body_md)"), "{html}");
    }

    #[test]
    fn render_unified_inbox_serializes_normalized_importance_filter() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-importance-filter-template");
        let html = render_unified_inbox(&cx, &pool, 10, Some(" HIGH "), false)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(html.contains(r#"const initialImportanceFilter = "high";"#));
    }

    #[test]
    fn render_unified_inbox_wires_importance_filter_refresh_handler() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-importance-filter-handler");
        let html = render_unified_inbox(&cx, &pool, 10, None, false)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(html.contains(r#"@change="handleImportanceFilterChange()""#));
        assert!(html.contains("async handleImportanceFilterChange()"));
    }

    #[test]
    fn render_unified_inbox_mark_read_feedback_accounts_for_already_read() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-mark-read-feedback");
        let html = render_unified_inbox(&cx, &pool, 10, None, false)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(html.contains("alreadyReadCount"));
        assert!(html.contains("selected recipient message(s) were already read"));
    }

    #[test]
    fn render_unified_inbox_uses_auth_helper_for_client_actions() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("unified-auth-helper");
        let html = render_unified_inbox(&cx, &pool, 10, None, false)
            .expect("unified inbox render should succeed")
            .expect("unified inbox should return html");
        assert!(
            html.contains(
                "window.agentMailAppendAuth(`/mail/api/unified-inbox?${params.toString()}`)"
            ),
            "{html}"
        );
        assert!(
            html.contains("window.agentMailAppendAuth(`/mail/${selectedMessage.project_slug}`)"),
            "{html}"
        );
        assert!(
            html.contains(
                "window.agentMailAppendAuth(`/mail/${selectedMessage.project_slug}/message/${selectedMessage.id}`)"
            ),
            "{html}"
        );
        assert!(
            html.contains("window.agentMailAppendAuth(selectedMessage.thread_url)"),
            "{html}"
        );
        assert!(
            html.contains(
                "window.agentMailAppendAuth(`/mail/${request.projectSlug}/inbox/${encodeURIComponent(request.agentName)}/mark-read`)"
            ),
            "{html}"
        );
        // Regression for #129: the helpers must be DEFINED (in base.html), not merely
        // referenced. The previous tests only asserted call sites, which passed even
        // though `window.agentMailAppendAuth`/`agentMailNavigate` were undefined,
        // leaving every `:href` binding inert.
        assert!(
            html.contains("window.agentMailAppendAuth = function"),
            "base.html must DEFINE window.agentMailAppendAuth, not just reference it: {html}"
        );
        assert!(
            html.contains("window.agentMailNavigate = function"),
            "base.html must DEFINE window.agentMailNavigate, not just reference it: {html}"
        );
        // "Copy link" buttons call agentMailAbsoluteUrl; it was never defined,
        // so every click threw before copying.
        assert!(
            html.contains("window.agentMailAbsoluteUrl = function"),
            "base.html must DEFINE window.agentMailAbsoluteUrl: {html}"
        );
        // Server-rendered links, GET forms and fetch() calls carry the token
        // through these hooks; without them every plain href 401s.
        for hook in [
            "window.agentMailWithToken = function",
            "document.addEventListener('click', carryOnLink, true)",
            "document.addEventListener('submit', function (event)",
            "window.fetch = function (input, init)",
        ] {
            assert!(html.contains(hook), "base.html must install {hook}: {html}");
        }
    }
}

enum DbPollError {
    Cancelled,
    PollLimit,
}

impl DbPollError {
    fn into_http_error(self) -> (u16, String) {
        let message = match self {
            Self::Cancelled => "Request cancelled",
            Self::PollLimit => "Database operation did not complete",
        };
        (503, message.to_string())
    }
}

/// Drive a database future with the caller's cancellation context.
///
/// **Why not `fastmcp_core::block_on`?**
///
/// `fastmcp_core::block_on` creates its own single-threaded `asupersync`
/// runtime and installs a *new* `Cx` as the thread-local context.  When the
/// mail UI handlers are called from within the HTTP server's async handler
/// (which already has its own runtime and `Cx`), this causes:
///
/// 1. The thread-local `Cx` to be silently replaced, breaking cancellation
///    propagation and budget enforcement for in-flight pool operations.
/// 2. Potential deadlocks when the inner runtime contends with the outer
///    runtime for the same thread — particularly when the connection pool's
///    `test_on_checkout` triggers an async `ping()` validation query during
///    `pool.acquire()`.
///
/// FrankenSQLite operations are synchronous and normally resolve on the first
/// poll. Check the caller's budget before starting work and between pending
/// polls without replacing its thread-local context. A completed outcome is
/// preserved even if cancellation arrives during that poll. The poll limit is
/// a final failure bound for futures that never complete, including callers
/// with an infinite budget. Operations that block inside a poll must enforce
/// their own cancellation and timeout checks.
///
/// See: <https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/72>
fn spin_block_on<F: Future>(cx: &Cx, future: F) -> Result<F::Output, DbPollError> {
    const MAX_POLLS: u64 = 500_000;

    let waker = Waker::noop();
    let mut task_cx = Context::from_waker(waker);
    let mut future = Box::pin(future);

    for _ in 0..MAX_POLLS {
        cx.checkpoint().map_err(|_| DbPollError::Cancelled)?;
        match future.as_mut().poll(&mut task_cx) {
            Poll::Ready(output) => return Ok(output),
            Poll::Pending => {
                // Yield to allow other threads to make progress (e.g. pool
                // lock holders).
                std::thread::yield_now();
            }
        }
    }
    tracing::error!(MAX_POLLS, "Mail UI database future exceeded its poll limit");
    Err(DbPollError::PollLimit)
}

fn block_on_outcome<T>(
    cx: &Cx,
    fut: impl Future<Output = asupersync::Outcome<T, mcp_agent_mail_db::DbError>>,
) -> Result<T, (u16, String)> {
    match spin_block_on(cx, fut).map_err(DbPollError::into_http_error)? {
        asupersync::Outcome::Ok(v) => Ok(v),
        asupersync::Outcome::Err(e) => {
            let status = if matches!(e, mcp_agent_mail_db::DbError::NotFound { .. }) {
                404
            } else if e.is_retryable() {
                // A bounded startup wait or busy pool is temporary, not a
                // broken database. Keep internal diagnostics in the log.
                503
            } else {
                500
            };
            tracing::error!("DB error (status {status}): {e}");
            Err((
                status,
                match status {
                    404 => "Not found".to_string(),
                    503 => "Database temporarily unavailable; retry shortly".to_string(),
                    _ => "Internal server error".to_string(),
                },
            ))
        }
        asupersync::Outcome::Cancelled(_) => Err((503, "Request cancelled".to_string())),
        asupersync::Outcome::Panicked(p) => {
            tracing::error!("Task panicked: {}", p.message());
            Err((500, "Internal server error".to_string()))
        }
    }
}

fn render(name: &str, ctx: impl Serialize) -> Result<Option<String>, (u16, String)> {
    templates::render_template(name, ctx)
        .map(Some)
        .map_err(|e| {
            tracing::error!("Template render error: {e}");
            (500, "Internal server error".to_string())
        })
}

// ---------------------------------------------------------------------------
// Query-string helpers
// ---------------------------------------------------------------------------

fn extract_query_str(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.is_empty()
        {
            return Some(percent_decode_component(v));
        }
    }
    None
}

fn extract_query_int(query: &str, key: &str, default: usize) -> usize {
    extract_query_str(query, key)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn extract_query_bool(query: &str, key: &str) -> Option<bool> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, raw_value) = pair
            .split_once('=')
            .map_or((pair, None), |(key, value)| (key, Some(value)));
        if k != key {
            continue;
        }

        let Some(raw_value) = raw_value else {
            return Some(true);
        };

        let normalized = percent_decode_component(raw_value)
            .trim()
            .to_ascii_lowercase();
        if normalized.is_empty() {
            return Some(true);
        }
        return Some(!matches!(normalized.as_str(), "0" | "false" | "no" | "off"));
    }
    None
}

fn is_static_export_request(query: &str) -> bool {
    extract_query_bool(query, "__static_export").unwrap_or(false)
}

fn is_synthetic_project_identifier(slug: &str) -> bool {
    let Some(rest) = slug.strip_prefix("[unknown-project-") else {
        return false;
    };
    let Some(project_id) = rest.strip_suffix(']') else {
        return false;
    };
    !project_id.is_empty() && project_id.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_project_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_valid_project_identifier(slug: &str) -> bool {
    is_valid_project_slug(slug) || is_synthetic_project_identifier(slug)
}

fn is_valid_archive_agent_name(name: &str) -> bool {
    // Keep historical alphanumeric archive names readable, including system
    // identities. Punctuated IDs use the common portable-name rules, with
    // exact spelling so this path boundary rejects whitespace aliases.
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()))
        || mcp_agent_mail_core::models::normalize_agent_name(name).as_deref() == Some(name)
}

fn is_valid_time_travel_timestamp(timestamp: &str) -> bool {
    // Python parity: must match prefix YYYY-MM-DDTHH:MM, with optional trailing
    // seconds/fraction/timezone.
    let bytes = timestamp.as_bytes();
    if bytes.len() < 16 {
        return false;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' {
        return false;
    }

    bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[14..16].iter().all(u8::is_ascii_digit)
}

fn archive_browser_file_project_slug(sub: &str) -> Option<&str> {
    let rest = sub.strip_prefix("/archive/browser/")?;
    let (project_slug, tail) = rest.split_once('/')?;
    if project_slug.is_empty() || tail != "file" {
        return None;
    }
    Some(project_slug)
}

/// Percent-decode a single URL query component.
///
/// This is intentionally minimal (no `;` separators, no nested decoding), but:
/// - preserves invalid/truncated `%` escapes verbatim
/// - decodes bytes and then interprets them as UTF-8 (lossy), so non-ASCII works
fn percent_decode_component(input: &str) -> String {
    percent_decode_impl(input, true)
}

fn percent_decode_path_segment(input: &str) -> String {
    percent_decode_impl(input, false)
}

fn percent_decode_impl(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = bytes[i + 1];
                let lo = bytes[i + 2];
                let hex = [hi, lo];
                if let Ok(hex_str) = std::str::from_utf8(&hex)
                    && let Ok(value) = u8::from_str_radix(hex_str, 16)
                {
                    out.push(value);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(*byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn mail_thread_href(project_slug: &str, thread_id: &str) -> String {
    // Browsers normalize dot path segments even when their dots are encoded.
    // Keep those legitimate conversation keys in a query parameter instead.
    if matches!(thread_id, "." | "..") {
        return format!(
            "/mail/{project_slug}/thread?thread_id={}",
            percent_encode_path_segment(thread_id)
        );
    }
    format!(
        "/mail/{project_slug}/thread/{}",
        percent_encode_path_segment(thread_id)
    )
}

fn mail_thread_href_for_mode(project_slug: &str, thread_id: &str, static_export: bool) -> String {
    if static_export {
        crate::static_export::export_thread_route(project_slug, thread_id)
    } else {
        mail_thread_href(project_slug, thread_id)
    }
}

#[cfg(test)]
fn html_escape_forward_slashes(input: &str) -> String {
    input.replace('/', "&#x2f;")
}

#[cfg(test)]
fn html_contains_url(html: &str, url: &str) -> bool {
    html.contains(url) || html.contains(&html_escape_forward_slashes(url))
}

#[cfg(test)]
mod query_decode_tests {
    use super::{
        mail_thread_href, percent_decode_component, percent_decode_path_segment,
        percent_encode_path_segment,
    };

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode_component("hello"), "hello");
        assert_eq!(percent_decode_component("hello+world"), "hello world");
        assert_eq!(percent_decode_component("hello%20world"), "hello world");
        assert_eq!(percent_decode_component("%40user"), "@user");
        assert_eq!(percent_decode_component("key%3Dvalue"), "key=value");
    }

    #[test]
    fn percent_decode_invalid_hex_is_preserved() {
        assert_eq!(percent_decode_component("%ZZ"), "%ZZ");
        assert_eq!(percent_decode_component("abc%2"), "abc%2");
    }

    #[test]
    fn percent_decode_utf8_multibyte() {
        // "€" U+20AC is UTF-8 bytes E2 82 AC.
        assert_eq!(percent_decode_component("%E2%82%AC"), "€");
    }

    #[test]
    fn percent_decode_path_segment_keeps_plus_literal() {
        // `+` must stay literal (unlike query strings where `+` means space),
        // and `%2B` must still decode to `+`. Both occurrences land on the
        // same byte, so the expected output is `topic+a+b`.
        assert_eq!(percent_decode_path_segment("topic+a%2Bb"), "topic+a+b");
    }

    #[test]
    fn percent_encode_path_segment_escapes_reserved_bytes() {
        assert_eq!(
            percent_encode_path_segment("topic/a b+"),
            "topic%2Fa%20b%2B"
        );
    }

    #[test]
    fn mail_thread_href_encodes_thread_path_segment() {
        assert_eq!(
            mail_thread_href("demo", "topic/a b+"),
            "/mail/demo/thread/topic%2Fa%20b%2B"
        );
    }
}

#[cfg(test)]
mod utility_tests {
    use super::*;

    // --- extract_query_str ---

    #[test]
    fn extract_query_str_found() {
        assert_eq!(
            extract_query_str("page=2&q=hello", "q"),
            Some("hello".to_string())
        );
    }

    #[test]
    fn extract_query_str_not_found() {
        assert_eq!(extract_query_str("page=2&q=hello", "missing"), None);
    }

    #[test]
    fn extract_query_str_empty_value_returns_none() {
        assert_eq!(extract_query_str("q=", "q"), None);
    }

    #[test]
    fn extract_query_str_with_encoding() {
        assert_eq!(
            extract_query_str("q=hello+world", "q"),
            Some("hello world".to_string())
        );
    }

    #[test]
    fn extract_query_str_first_match() {
        assert_eq!(
            extract_query_str("q=first&q=second", "q"),
            Some("first".to_string())
        );
    }

    #[test]
    fn extract_query_str_empty_query() {
        assert_eq!(extract_query_str("", "q"), None);
    }

    #[test]
    fn extract_query_bool_presence_only_flag_returns_true() {
        assert_eq!(extract_query_bool("boost", "boost"), Some(true));
        assert_eq!(extract_query_bool("boost=", "boost"), Some(true));
    }

    #[test]
    fn extract_query_bool_false_tokens_return_false() {
        assert_eq!(extract_query_bool("boost=0", "boost"), Some(false));
        assert_eq!(extract_query_bool("boost=false", "boost"), Some(false));
        assert_eq!(extract_query_bool("boost=off", "boost"), Some(false));
    }

    #[test]
    fn is_static_export_request_accepts_presence_only_flag() {
        assert!(is_static_export_request("__static_export"));
    }

    #[test]
    fn parse_mail_search_field_scope_accepts_new_and_legacy_params() {
        assert_eq!(
            parse_mail_search_field_scope("field=subject").unwrap(),
            "subject"
        );
        assert_eq!(parse_mail_search_field_scope("scope=body").unwrap(), "body");
        assert_eq!(parse_mail_search_field_scope("field=both").unwrap(), "");
    }

    #[test]
    fn parse_mail_search_field_scope_ignores_cross_surface_scope_values() {
        assert_eq!(parse_mail_search_field_scope("scope=project").unwrap(), "");
        assert_eq!(parse_mail_search_field_scope("scope=global").unwrap(), "");
        assert_eq!(parse_mail_search_field_scope("scope=product").unwrap(), "");
    }

    #[test]
    fn mail_search_field_is_a_search_parameter_not_a_query_prefix() {
        assert_eq!(
            mail_search_text_fields(&parse_mail_search_field_scope("field=subject").unwrap()),
            TextFieldScope::Subject
        );
        assert_eq!(
            mail_search_text_fields(&parse_mail_search_field_scope("scope=body").unwrap()),
            TextFieldScope::Body
        );
        assert_eq!(
            mail_search_text_fields(&parse_mail_search_field_scope("field=both").unwrap()),
            TextFieldScope::SubjectAndBody
        );
        // A project/product scope value is not a field scope.
        assert_eq!(
            mail_search_text_fields(&parse_mail_search_field_scope("scope=project").unwrap()),
            TextFieldScope::SubjectAndBody
        );
    }

    #[test]
    fn inbox_pages_reach_past_the_newest_ten_thousand() {
        assert_eq!(inbox_fetch_window(1, 50), (0, 51));
        assert_eq!(inbox_fetch_window(2, 50), (50, 101));
        // The default page size: page 3 must read past row 20,000.
        assert_eq!(inbox_fetch_window(3, 10_000), (20_000, 30_001));
        assert_eq!(
            inbox_fetch_window(0, 0),
            (0, 2),
            "page and limit floor at 1"
        );
    }

    #[test]
    fn mail_search_direction_needs_an_agent() {
        assert_eq!(
            parse_mail_search_direction("direction=inbox", "").unwrap(),
            ""
        );
        assert_eq!(
            parse_mail_search_direction("direction=outbox", "").unwrap(),
            ""
        );
        assert_eq!(
            parse_mail_search_direction("direction=inbox", "BlueLake").unwrap(),
            "inbox"
        );
        assert_eq!(parse_mail_search_direction("q=x", "BlueLake").unwrap(), "");
    }

    #[test]
    fn parse_mail_search_order_accepts_sort_aliases() {
        assert_eq!(parse_mail_search_order("order=time"), "time");
        assert_eq!(parse_mail_search_order("sort=relevance"), "relevance");
        assert_eq!(parse_mail_search_order("sort=newest"), "time");
        // Saved searches carry sort=oldest; it is its own order, not newest.
        assert_eq!(parse_mail_search_order("sort=oldest"), "oldest");
    }

    #[test]
    fn parse_importance_filter_params_accepts_repeated_values() {
        let parsed = parse_importance_filter_params("imp=urgent&imp=high").unwrap();
        assert_eq!(
            parsed,
            vec![
                mcp_agent_mail_db::search_planner::Importance::Urgent,
                mcp_agent_mail_db::search_planner::Importance::High,
            ]
        );
    }

    #[test]
    fn parse_importance_filter_params_accepts_comma_separated_values() {
        let parsed = parse_importance_filter_params("imp=urgent%2Chigh").unwrap();
        assert_eq!(
            parsed,
            vec![
                mcp_agent_mail_db::search_planner::Importance::Urgent,
                mcp_agent_mail_db::search_planner::Importance::High,
            ]
        );
    }

    // --- parse_ack_filter_param ---

    #[test]
    fn parse_ack_filter_param_accepts_legacy_words() {
        assert_eq!(parse_ack_filter_param("required").unwrap(), Some(true));
        assert_eq!(parse_ack_filter_param("not_required").unwrap(), Some(false));
    }

    #[test]
    fn parse_ack_filter_param_accepts_tui_bool_aliases() {
        assert_eq!(parse_ack_filter_param("1").unwrap(), Some(true));
        assert_eq!(parse_ack_filter_param("true").unwrap(), Some(true));
        assert_eq!(parse_ack_filter_param("0").unwrap(), Some(false));
        assert_eq!(parse_ack_filter_param("false").unwrap(), Some(false));
    }

    #[test]
    fn parse_ack_filter_param_rejects_unknown_values() {
        assert_eq!(parse_ack_filter_param("any").unwrap(), None);
        assert_eq!(parse_ack_filter_param("").unwrap(), None);
        assert_eq!(parse_ack_filter_param("banana").unwrap_err().0, 400);
    }

    #[test]
    fn mail_search_rejects_invalid_facets_without_dropping_valid_values() {
        for query in ["imp=urgent&imp=bogus", "imp=urgent%2Cbogus", "imp=%2C"] {
            assert_eq!(parse_importance_filter_params(query).unwrap_err().0, 400);
        }
        for query in ["field=bogus", "field=bogus&scope=body", "scope=bogus"] {
            assert_eq!(parse_mail_search_field_scope(query).unwrap_err().0, 400);
        }
        assert_eq!(
            parse_mail_search_field_scope("field=subject&scope=bogus").unwrap(),
            "subject",
            "the explicit field keeps precedence over the legacy alias"
        );
        for agent in ["", "BlueLake"] {
            assert_eq!(
                parse_mail_search_direction("direction=bogus", agent)
                    .unwrap_err()
                    .0,
                400
            );
        }
        assert_eq!(parse_importance_filter_params("imp=").unwrap(), Vec::new());
    }

    #[test]
    fn mail_search_date_filters_are_valid_and_inclusive() {
        for (from, to) in [
            ("not-a-date", ""),
            ("", "2026-02-30"),
            ("2026-11-28", "2026-11-27"),
        ] {
            assert_eq!(parse_mail_search_time_range(from, to).unwrap_err().0, 400);
        }
        let range = parse_mail_search_time_range("2024-02-29", "2024-02-29").unwrap();
        let start = chrono::NaiveDate::from_ymd_opt(2024, 2, 29)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        assert_eq!(range.min_ts, Some(start));
        assert_eq!(range.max_ts, Some(start + 86_400_000_000 - 1));
        let empty = parse_mail_search_time_range("", "").unwrap();
        assert!(empty.min_ts.is_none() && empty.max_ts.is_none());
        let maximum = chrono::NaiveDate::MAX.format("%Y-%m-%d").to_string();
        let range = parse_mail_search_time_range(&maximum, &maximum).unwrap();
        assert!(range.max_ts.unwrap() > range.min_ts.unwrap());
    }

    #[test]
    fn build_search_next_page_url_adds_cursor_and_preserves_filters() {
        let next =
            build_search_next_page_url("proj", "q=deploy&imp=urgent%2Chigh&order=time", "abc 123");
        assert_eq!(
            next,
            "/mail/proj/search?q=deploy&imp=urgent%2Chigh&order=time&cursor=abc%20123"
        );
    }

    #[test]
    fn build_search_next_page_url_replaces_existing_cursor() {
        let next = build_search_next_page_url("proj", "q=deploy&cursor=old&order=time", "new");
        assert_eq!(next, "/mail/proj/search?q=deploy&order=time&cursor=new");
    }

    // --- extract_query_int ---

    #[test]
    fn extract_query_int_found() {
        assert_eq!(extract_query_int("page=5&limit=20", "limit", 10), 20);
    }

    #[test]
    fn extract_query_int_not_found_returns_default() {
        assert_eq!(extract_query_int("page=5", "limit", 10), 10);
    }

    #[test]
    fn extract_query_int_invalid_number_returns_default() {
        assert_eq!(extract_query_int("limit=abc", "limit", 10), 10);
    }

    // --- truncate_body ---

    #[test]
    fn truncate_body_short_unchanged() {
        assert_eq!(truncate_body("hello", 100), "hello");
    }

    #[test]
    fn truncate_body_long_truncated() {
        let result = truncate_body("hello world this is a long body", 10);
        assert!(result.ends_with('…'));
        assert!(result.len() <= 14); // 10 bytes + ellipsis char
    }

    #[test]
    fn truncate_body_at_char_boundary() {
        // "café" is 5 bytes (é is 2 bytes), max=4 should not split the é
        let result = truncate_body("café latte", 4);
        assert!(result.ends_with('…'));
        assert!(!result.contains('é')); // Should truncate before the multibyte char
    }

    #[test]
    fn truncate_body_exact_length() {
        assert_eq!(truncate_body("hello", 5), "hello");
    }

    // --- ts_display / ts_display_opt ---

    #[test]
    fn ts_display_formats_micros() {
        let result = ts_display(1_700_000_000_000_000); // ~2023-11-14
        assert!(result.contains("2023"));
    }

    #[test]
    fn ts_display_opt_none_returns_empty() {
        assert_eq!(ts_display_opt(None), "");
    }

    #[test]
    fn ts_display_opt_some_returns_formatted() {
        let result = ts_display_opt(Some(1_700_000_000_000_000));
        assert_ne!(result, "");
    }

    #[test]
    fn matches_importance_filter_requires_exact_importance() {
        assert!(matches_importance_filter("high", Some("high")));
        assert!(matches_importance_filter("HIGH", Some("high")));
        assert!(matches_importance_filter("urgent", Some("urgent")));
        assert!(matches_importance_filter("low", None));
        assert!(!matches_importance_filter("urgent", Some("high")));
        assert!(!matches_importance_filter("high", Some("urgent")));
        assert!(!matches_importance_filter("normal", Some("low")));
    }

    // --- archive time-travel validation ---

    #[test]
    fn project_slug_validation_python_parity() {
        assert!(is_valid_project_slug("alpha"));
        assert!(is_valid_project_slug("alpha-beta_01"));
        assert!(!is_valid_project_slug("alpha-beta_01.v2"));
        assert!(!is_valid_project_slug("[unknown-project-7]"));
        assert!(!is_valid_project_slug(""));
        assert!(!is_valid_project_slug("../etc/passwd"));
        assert!(!is_valid_project_slug("project with spaces"));
    }

    #[test]
    fn project_identifier_validation_accepts_synthetic_placeholder_projects() {
        assert!(is_valid_project_identifier("alpha"));
        assert!(is_valid_project_identifier("alpha-beta_01"));
        assert!(is_valid_project_identifier("[unknown-project-7]"));
        assert!(!is_valid_project_identifier("[unknown-project-]"));
        assert!(!is_valid_project_identifier("[unknown-project-seven]"));
        assert!(!is_valid_project_identifier("../etc/passwd"));
    }

    #[test]
    fn archive_agent_name_validation_accepts_legacy_and_explicit_identities() {
        for name in [
            "Agent123",
            "A",
            "bluelake",
            "HumanOverseer",
            "AirTrafficControl",
            "agent-name",
            "Review-API",
            "db.migrations_2",
        ] {
            assert!(is_valid_archive_agent_name(name), "rejected {name:?}");
        }
        assert!(!is_valid_archive_agent_name(""));
        assert!(!is_valid_archive_agent_name("agent name"));
        assert!(!is_valid_archive_agent_name("agent!"));
        let maximum = format!("task-{}", "x".repeat(123));
        assert!(is_valid_archive_agent_name(&maximum));
        assert!(!is_valid_archive_agent_name(&format!("{maximum}x")));
    }

    #[test]
    fn time_travel_timestamp_validation_python_parity() {
        assert!(is_valid_time_travel_timestamp("2026-02-11T05:43"));
        assert!(is_valid_time_travel_timestamp("2026-02-11T05:43:59Z"));
        assert!(is_valid_time_travel_timestamp("2026-02-11T05:43:59+05:30"));
        assert!(is_valid_time_travel_timestamp(
            "2026-02-11T05:43:59.123456-08:00"
        ));

        assert!(!is_valid_time_travel_timestamp(""));
        assert!(!is_valid_time_travel_timestamp("2026-02-11"));
        assert!(!is_valid_time_travel_timestamp("2026-02-11T05"));
        assert!(!is_valid_time_travel_timestamp("not-a-timestamp"));
    }

    #[test]
    fn archive_browser_file_project_slug_parser_enforces_exact_shape() {
        assert_eq!(
            archive_browser_file_project_slug("/archive/browser/demo/file"),
            Some("demo")
        );
        assert_eq!(
            archive_browser_file_project_slug("/archive/browser/demo/file/extra"),
            None
        );
        assert_eq!(
            archive_browser_file_project_slug("/archive/browser/demo"),
            None
        );
    }

    #[test]
    fn run_command_stdout_with_timeout_returns_stdout_for_fast_command() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf '42K /tmp/archive\\n'"]);
        let stdout =
            run_command_stdout_with_timeout(&mut command, std::time::Duration::from_millis(250))
                .expect("stdout");
        assert_eq!(stdout, "42K /tmp/archive\n");
    }

    #[test]
    fn run_command_stdout_with_timeout_kills_hung_command() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 1"]);
        let started = std::time::Instant::now();
        let stdout =
            run_command_stdout_with_timeout(&mut command, std::time::Duration::from_millis(50));
        assert!(stdout.is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "timeout helper should return promptly instead of waiting for the full child runtime"
        );
    }

    #[test]
    fn time_travel_timestamp_rejects_invalid_separators() {
        assert!(!is_valid_time_travel_timestamp("2026/02/11T05:43"));
        assert!(!is_valid_time_travel_timestamp("2026-02-11 05:43"));
    }

    #[test]
    fn highlight_snippet_safely_escapes_and_matches() {
        // "mark" shouldn't match inside the inserted <mark> tag.
        let body = "This is a mark and another mark.";
        let html = highlight_snippet(body, "mark", 100);
        assert_eq!(
            html,
            "This is a <mark>mark</mark> and another <mark>mark</mark>."
        );

        // "amp" shouldn't match inside the &amp; entity.
        let body_with_amp = "amp & voltage";
        let html_amp = highlight_snippet(body_with_amp, "amp", 100);
        assert_eq!(html_amp, "<mark>amp</mark> &amp; voltage");

        // Overlapping terms are merged cleanly.
        let body_overlap = "authenticate";
        let html_overlap = highlight_snippet(body_overlap, "auth thenticate", 100);
        assert_eq!(html_overlap, "<mark>authenticate</mark>");
    }
}

#[cfg(test)]
mod route_hardening_tests {
    use super::*;

    fn make_test_pool() -> DbPool {
        initialized_test_pool("mail-ui-route")
    }

    // F2: Malformed project slugs are rejected with 400 before DB access.
    #[test]
    fn dispatch_project_rejects_path_traversal_slug() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result = dispatch_project_route("/../../etc/passwd", "GET", "", &cx, &pool, &pool, "");
        let (status, _msg) = result.expect_err("path traversal slug should be rejected");
        assert_eq!(status, 400);
    }

    #[test]
    fn dispatch_project_rejects_dot_dot_slug() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result = dispatch_project_route("/..", "GET", "", &cx, &pool, &pool, "");
        let (status, _msg) = result.expect_err(".. slug should be rejected");
        assert_eq!(status, 400);
    }

    #[test]
    fn dispatch_project_rejects_special_chars_in_slug() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        for bad_slug in &["/foo bar", "/slug;drop", "/slug'inject", "/slug<xss>"] {
            let result = dispatch_project_route(bad_slug, "GET", "", &cx, &pool, &pool, "");
            let (status, _msg) =
                result.expect_err(&format!("slug {bad_slug:?} should be rejected"));
            assert_eq!(status, 400, "slug {bad_slug:?} should return 400");
        }
    }

    #[test]
    fn dispatch_project_accepts_valid_slug_format() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // Valid slug format passes validation (may then 404 on project lookup).
        let result = dispatch_project_route("/my-project_1", "GET", "", &cx, &pool, &pool, "");
        // Should not be a 400 — either Ok or a different error from DB lookup.
        if let Err((400, _)) = result {
            panic!("valid slug should not be rejected as 400");
        }
    }

    #[test]
    fn dispatch_project_accepts_synthetic_placeholder_identifier_format() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result =
            dispatch_project_route("/[unknown-project-77]", "GET", "", &cx, &pool, &pool, "");
        if let Err((400, _)) = result {
            panic!("synthetic placeholder should not be rejected as 400");
        }
    }

    // F3: Unknown inbox sub-actions return Ok(None) → 404, not the inbox page.
    #[test]
    fn inbox_unknown_subaction_returns_none() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result = dispatch_project_route(
            "/my-project/inbox/some-agent/unknown-action",
            "GET",
            "",
            &cx,
            &pool,
            &pool,
            "",
        );
        // Ok(None) means 404 at the HTTP handler level.
        assert_eq!(
            result.unwrap(),
            None,
            "unknown inbox sub-action should return None (404)"
        );
    }

    #[test]
    fn inbox_deep_subpath_returns_none() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result = dispatch_project_route(
            "/my-project/inbox/agent/foo/bar/baz",
            "GET",
            "",
            &cx,
            &pool,
            &pool,
            "",
        );
        assert_eq!(
            result.unwrap(),
            None,
            "deep inbox sub-path should return None (404)"
        );
    }
}

/// F4 regression test suite: comprehensive authorization + route hardening
/// assertions to prevent regressions in slug validation, IDOR prevention,
/// route dispatch strictness, and archive input sanitization.
#[cfg(test)]
mod auth_route_hardening_regression_suite {
    use super::*;
    use asupersync::Outcome;
    use mcp_agent_mail_db::sqlmodel_core::Value;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tempfile::tempdir;

    fn outcome_ok<T>(outcome: Outcome<T, mcp_agent_mail_db::DbError>) -> T {
        match outcome {
            Outcome::Ok(v) => v,
            Outcome::Err(e) => panic!("db error: {e}"),
            Outcome::Cancelled(_) => panic!("db operation cancelled"),
            Outcome::Panicked(panic) => panic!("db operation panicked: {}", panic.message()),
        }
    }

    fn make_test_pool() -> DbPool {
        initialized_test_pool("mail-ui-f4")
    }

    fn unique_nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos()
    }

    // -- Slug validation regression (F2 scope) --

    #[test]
    fn regression_slug_url_encoded_traversal_rejected() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // Slugs containing non-alphanumeric/hyphen/underscore chars → 400.
        for slug in &["..%2F..%2Fetc", ".hidden", "slug with space"] {
            let path = format!("/{slug}");
            let result = dispatch_project_route(&path, "GET", "", &cx, &pool, &pool, "");
            match result {
                Err((400, _)) => {} // expected
                other => panic!("slug {slug:?} should yield 400, got {other:?}"),
            }
        }
    }

    #[test]
    fn regression_path_traversal_in_rest_yields_404_not_traversal() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // "foo/../bar" → slug="foo" (valid), rest="../bar" (unknown route → 404).
        // Path traversal in the rest segment can't escape because routes are
        // matched by exact string, not filesystem paths.
        //
        // `dispatch_project_route` signals "unrecognized route" as `Ok(None)`
        // (the HTTP layer translates that to a 404 response) — this matches
        // the convention spelled out in `inbox_unknown_subaction_returns_none`.
        // What the regression is really asserting is that the traversal is
        // NOT honored: no rendered body, no error that leaks the traversal
        // target.
        let result = dispatch_project_route("/foo/../bar", "GET", "", &cx, &pool, &pool, "");
        assert_eq!(
            result.expect("path traversal must not surface as an error body"),
            None,
            "unknown rest segment must drop to the 404 path, not a rendered response",
        );
    }

    #[test]
    fn regression_archive_browser_file_slug_validated() {
        // archive_browser_file_project_slug must reject invalid slugs.
        assert!(archive_browser_file_project_slug("/archive/browser/../../../etc/file").is_none());
        assert!(archive_browser_file_project_slug("/archive/browser//file").is_none());
        assert!(archive_browser_file_project_slug("/archive/browser/ok/file").is_some());
    }

    #[test]
    fn regression_time_travel_rejects_bad_agent_name() {
        // Explicit task IDs must not weaken the archive path boundary or
        // introduce platform-specific aliases that registration would refuse.
        for name in [
            "",
            "../etc",
            "agent/other",
            "agent\\other",
            "agent;DROP",
            "a b c",
            "agent%2Fother",
            "agent@project",
            "project:demo#agent",
            "agent..other",
            "agent.work.",
            "NUL.archive",
            "COM1.archive",
            "LPT9.archive",
            "YOUR_AGENT",
            "review-placeholder",
            "codex-cli",
            "claude-sonnet-4.5",
            "réview-api",
            " review-api",
            "review-api ",
            "\treview-api\n",
        ] {
            assert!(!is_valid_archive_agent_name(name), "accepted {name:?}");
        }
        assert!(is_valid_archive_agent_name("BlueLake"));
        assert!(is_valid_archive_agent_name("Agent42"));
        assert!(is_valid_archive_agent_name("review-api"));
        assert!(is_valid_archive_agent_name("Review.API_2"));
    }

    #[test]
    fn regression_time_travel_rejects_bad_timestamp() {
        assert!(!is_valid_time_travel_timestamp(""));
        assert!(!is_valid_time_travel_timestamp("not-a-date"));
        assert!(!is_valid_time_travel_timestamp("2026/02/11T05:43"));
        assert!(!is_valid_time_travel_timestamp("'; DROP TABLE messages;--"));
        assert!(is_valid_time_travel_timestamp("2026-02-11T05:43"));
    }

    // -- Route dispatch strictness (F3 scope) --

    #[test]
    fn regression_inbox_post_to_nonexistent_action_is_method_not_allowed() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // POST to an unknown inbox sub-action should be 405, not silently handled.
        let result = dispatch_project_route(
            "/my-project/inbox/some-agent/nonexistent",
            "POST",
            "",
            &cx,
            &pool,
            &pool,
            "",
        );
        let (status, _) = result.expect_err("unknown POST inbox action should be rejected");
        assert_eq!(status, 405);
    }

    #[test]
    fn regression_archive_routes_reject_post_method() {
        let result = render_archive_route("/archive/guide", "", "POST");
        let (status, _) = result.expect_err("POST to archive should be 405");
        assert_eq!(status, 405);
    }

    #[test]
    fn regression_unknown_archive_subpath_returns_none() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let result =
            dispatch_project_route("/archive/nonexistent", "", "GET", &cx, &pool, &pool, "");
        assert_eq!(
            result.unwrap(),
            None,
            "unknown archive path should return None (404)"
        );
    }

    // -- Aggregate: slug validation applies consistently across entry points --

    #[test]
    fn regression_all_slug_validators_agree_on_boundary_inputs() {
        let boundary_inputs = vec![
            ("valid-slug", true),
            ("slug_with_underscore", true),
            ("slug123", true),
            ("", false),
            (".", false),
            ("..", false),
            ("slug/path", false),
            ("slug space", false),
            ("slug;inject", false),
            ("slug<xss>", false),
            ("slug'quote", false),
            ("slug\"double", false),
            ("slug&param=val", false),
            ("slug%00null", false),
        ];

        for (input, expected_valid) in &boundary_inputs {
            assert_eq!(
                is_valid_project_slug(input),
                *expected_valid,
                "is_valid_project_slug({input:?}) mismatch"
            );
        }
    }

    #[test]
    fn regression_placeholder_project_route_uses_db_fallback() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-placeholder-project-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let conn = match block_on(pool.acquire(&cx)) {
            Outcome::Ok(conn) => conn,
            Outcome::Err(err) => panic!("acquire pooled conn: {err}"),
            Outcome::Cancelled(reason) => panic!("acquire pooled conn cancelled: {reason}"),
            Outcome::Panicked(payload) => {
                panic!("acquire pooled conn panicked: {}", payload.message())
            }
        };
        conn.execute_sync(
            "DELETE FROM projects WHERE id = ?",
            &[Value::BigInt(project_id)],
        )
        .expect("orphan project row");
        drop(conn);

        let route = format!("/[unknown-project-{project_id}]");
        let html = dispatch_project_route(&route, "GET", "", &cx, &pool, &pool, "")
            .expect("placeholder route should succeed")
            .expect("placeholder route should render html");
        assert!(html.contains("[unknown-project-"));
        assert!(html.contains("BlueLake"));
    }

    #[test]
    fn regression_archive_default_skips_placeholder_projects() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let dir = tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let placeholder_project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-archive-placeholder-{}", unique_nonce()),
        )));
        let placeholder_id = placeholder_project.id.unwrap_or(0);
        outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            placeholder_id,
            "BlueLake",
            "test",
            "test",
            None,
            None,
            None,
        )));

        let real_project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-archive-real-{}", unique_nonce()),
        )));
        let storage_root_str = storage_root
            .to_str()
            .expect("storage root utf-8")
            .to_string();

        let conn = match block_on(pool.acquire(&cx)) {
            Outcome::Ok(conn) => conn,
            Outcome::Err(err) => panic!("acquire pooled conn: {err}"),
            Outcome::Cancelled(reason) => panic!("acquire pooled conn cancelled: {reason}"),
            Outcome::Panicked(payload) => {
                panic!("acquire pooled conn panicked: {}", payload.message())
            }
        };
        conn.execute_sync(
            "DELETE FROM projects WHERE id = ?",
            &[Value::BigInt(placeholder_id)],
        )
        .expect("orphan placeholder project");
        drop(conn);

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("STORAGE_ROOT", storage_root_str.as_str())],
            || {
                let config = Config::from_env();
                let archive = storage::ensure_archive(&config, &real_project.slug)
                    .expect("archive should initialize");
                storage::write_project_metadata_with_config(
                    &archive,
                    &config,
                    &real_project.human_key,
                    real_project.id.unwrap(),
                    real_project.created_at,
                )
                .expect("archive metadata should persist");

                let (slug, _) = resolve_project_slug(None).expect("archive default should resolve");
                assert_eq!(slug, real_project.slug);
            },
        );
    }

    #[test]
    fn regression_archive_time_travel_filters_placeholder_projects() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let dir = tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let placeholder_project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-archive-picker-placeholder-{}", unique_nonce()),
        )));
        let placeholder_id = placeholder_project.id.unwrap_or(0);
        outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            placeholder_id,
            "BlueLake",
            "test",
            "test",
            None,
            None,
            None,
        )));

        let real_project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-archive-picker-real-{}", unique_nonce()),
        )));
        let storage_root_str = storage_root
            .to_str()
            .expect("storage root utf-8")
            .to_string();

        let conn = match block_on(pool.acquire(&cx)) {
            Outcome::Ok(conn) => conn,
            Outcome::Err(err) => panic!("acquire pooled conn: {err}"),
            Outcome::Cancelled(reason) => panic!("acquire pooled conn cancelled: {reason}"),
            Outcome::Panicked(payload) => {
                panic!("acquire pooled conn panicked: {}", payload.message())
            }
        };
        conn.execute_sync(
            "DELETE FROM projects WHERE id = ?",
            &[Value::BigInt(placeholder_id)],
        )
        .expect("orphan placeholder project");
        drop(conn);

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("STORAGE_ROOT", storage_root_str.as_str())],
            || {
                let config = Config::from_env();
                let archive = storage::ensure_archive(&config, &real_project.slug)
                    .expect("archive should initialize");
                storage::write_project_metadata_with_config(
                    &archive,
                    &config,
                    &real_project.human_key,
                    real_project.id.unwrap(),
                    real_project.created_at,
                )
                .expect("archive metadata should persist");

                let html = render_archive_time_travel()
                    .expect("archive time travel should succeed")
                    .expect("archive time travel should render html");
                assert!(html.contains(&real_project.slug));
                assert!(!html.contains(&format!("[unknown-project-{placeholder_id}]")));
            },
        );
    }

    #[test]
    fn archive_timeline_mermaid_payload_is_inserted_as_text() {
        let template = include_str!("../templates/archive_timeline.html");
        assert!(
            template.contains("pre.textContent = mermaidCode"),
            "Mermaid payload must be assigned as text, not HTML"
        );
        assert!(
            !template
                .contains("container.innerHTML = `<pre class=\"mermaid\">${mermaidCode}</pre>`"),
            "Git-controlled author/sender labels must not be interpolated through innerHTML"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_archive_project_ignores_symlinked_project_metadata() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let storage_root_str = storage_root
            .to_str()
            .expect("storage root utf-8")
            .to_string();

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("STORAGE_ROOT", storage_root_str.as_str())],
            || {
                let config = Config::from_env();
                let archive =
                    storage::ensure_archive(&config, "demo").expect("archive should initialize");
                storage::write_project_metadata_with_config(&archive, &config, "/tmp/demo", 1, 1)
                    .expect("archive metadata should persist");

                let outside = dir.path().join("outside-project.json");
                std::fs::write(&outside, r#"{"human_key":"/tmp/evil"}"#)
                    .expect("outside metadata should persist");

                let metadata_path = archive.root.join("project.json");
                std::fs::remove_file(&metadata_path).expect("remove committed metadata copy");
                symlink(&outside, &metadata_path).expect("metadata symlink should persist");

                let project =
                    resolve_archive_project("demo").expect("project resolution should succeed");
                assert_eq!(project.slug, "demo");
                assert_eq!(
                    project.human_key, "demo",
                    "symlinked project.json must be ignored"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_archive_projects_skips_symlinked_projects_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempdir().expect("tempdir");
        let storage_root = dir.path().join("storage");
        let storage_root_str = storage_root
            .to_str()
            .expect("storage root utf-8")
            .to_string();
        let outside_projects = dir.path().join("outside-projects");
        std::fs::create_dir_all(&storage_root).expect("storage root dir");
        std::fs::create_dir_all(&outside_projects).expect("outside projects dir");
        std::fs::set_permissions(&outside_projects, std::fs::Permissions::from_mode(0o000))
            .expect("outside permissions");
        symlink(&outside_projects, storage_root.join("projects"))
            .expect("projects symlink should persist");

        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("STORAGE_ROOT", storage_root_str.as_str())],
            list_archive_projects,
        );

        std::fs::set_permissions(&outside_projects, std::fs::Permissions::from_mode(0o755))
            .expect("restore outside permissions");

        let projects = result.expect("symlinked projects dir must be skipped");
        assert!(
            projects.is_empty(),
            "symlinked projects directory must not be traversed"
        );
    }

    // -- Cross-project route scoping (F1 scope) --

    #[test]
    fn regression_message_route_format_requires_numeric_id() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // message/{mid} where mid is not numeric → 404 (invalid parse returns None).
        let result =
            dispatch_project_route("/my-project/message/abc", "GET", "", &cx, &pool, &pool, "");
        // Non-numeric message IDs should gracefully fail (Ok(None) or Err(400/404)).
        match result {
            Ok(None) | Err((400 | 404, _)) => {} // acceptable
            other => panic!("non-numeric message id should fail gracefully, got {other:?}"),
        }
    }

    #[test]
    fn regression_thread_route_decodes_percent_encoded_thread_id() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-encoded-thread-{}", unique_nonce()),
        )));
        let project_id = project.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let sender_id = sender.id.unwrap_or(0);
        let thread_id = "topic/with space+plus";

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender_id,
            "Encoded thread subject",
            "Encoded thread body",
            Some(thread_id),
            "normal",
            false,
            "[]",
            &[(sender_id, "to")],
        )));

        let route = format!(
            "/{}/thread/{}",
            project.slug,
            percent_encode_path_segment(thread_id)
        );
        let html = dispatch_project_route(&route, "GET", "", &cx, &pool, &pool, "")
            .expect("thread route should succeed")
            .expect("thread route should return html");

        assert!(html.contains("Encoded thread subject"));
        assert!(
            html.contains(&html_escape_forward_slashes("topic/with space+plus")),
            "{html}"
        );
    }

    // -- Method enforcement on known routes --

    #[test]
    fn regression_mark_read_only_accepts_post() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // GET on mark-read should be 405.
        let result = dispatch_project_route(
            "/my-project/inbox/agent/mark-read",
            "GET",
            "",
            &cx,
            &pool,
            &pool,
            "",
        );
        // GET on a POST-only action should return Ok(None) from the ("GET", _) arm.
        assert_eq!(
            result.unwrap(),
            None,
            "GET on mark-read should not render anything (404)"
        );
    }

    #[test]
    fn regression_overseer_send_only_accepts_post() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        // GET /mail/{project}/overseer/send → should not render (only POST accepted).
        let result = dispatch_project_route(
            "/my-project/overseer/send",
            "GET",
            "",
            &cx,
            &pool,
            &pool,
            "",
        );
        assert_eq!(
            result.unwrap(),
            None,
            "GET on overseer/send should return None (404)"
        );
    }
}

// ---------------------------------------------------------------------------
// Timestamp formatting for templates
// ---------------------------------------------------------------------------

fn ts_display(micros: i64) -> String {
    micros_to_iso(micros)
}

fn ts_display_opt(micros: Option<i64>) -> String {
    micros.map_or_else(String::new, ts_display)
}

/// Format micros as "Month DD, YYYY at I:MM PM UTC" (Python parity: `created_full`,
/// extended with an explicit UTC label so the rendered string is honest about
/// its zone when the client-side `formatTimestampLocal` helper isn't available).
fn ts_display_full(micros: i64) -> String {
    micros_to_naive(micros)
        .format("%B %d, %Y at %l:%M %p UTC")
        .to_string()
}

/// Format micros as relative time (e.g. "5m ago", "2h ago", "3d ago").
/// Python parity: `created_relative`.
fn ts_display_relative(micros: i64) -> String {
    let now = now_micros();
    let delta_secs = (now - micros).max(0) / 1_000_000;
    if delta_secs < 60 {
        "Just now".to_string()
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86400 {
        format!("{}h ago", delta_secs / 3600)
    } else {
        format!("{}d ago", delta_secs / 86400)
    }
}

/// Extract a plain-text excerpt from markdown body (first 150 chars).
fn body_excerpt(body: &str, max_len: usize) -> String {
    // Strip basic markdown/HTML for a clean excerpt.
    let plain: String = body
        .chars()
        .filter(|c| *c != '#' && *c != '*' && *c != '`')
        .collect();
    let trimmed = plain.trim();
    if trimmed.len() <= max_len {
        trimmed.to_string()
    } else {
        let mut end = max_len;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    }
}

// ---------------------------------------------------------------------------
// Route: GET /mail — project index
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct IndexCtx {
    projects: Vec<IndexProject>,
    total_agents: usize,
}

#[derive(Serialize)]
struct IndexProject {
    id: i64,
    slug: String,
    human_key: String,
    created_at: String,
    agent_count: usize,
    confirmed_siblings: Vec<IndexSibling>,
    suggested_siblings: Vec<IndexSibling>,
}

#[derive(Clone, Serialize)]
struct IndexSibling {
    suggestion_id: i64,
    score: f64,
    rationale: String,
    peer: IndexSiblingPeer,
}

#[derive(Clone, Serialize)]
struct IndexSiblingPeer {
    id: i64,
    human_key: String,
}

#[derive(Default)]
struct IndexSiblingBuckets {
    confirmed: Vec<IndexSibling>,
    suggested: Vec<IndexSibling>,
}

fn render_index(cx: &Cx, pool: &DbPool) -> Result<Option<String>, (u16, String)> {
    let projects = block_on_outcome(cx, queries::list_projects(cx, pool))?;
    let mut agent_counts = block_on_outcome(cx, queries::count_agents_by_project(cx, pool))?;
    let total_agents = agent_counts.values().sum();
    let sibling_suggestions =
        block_on_outcome(cx, queries::list_project_sibling_suggestions(cx, pool))?;
    let mut sibling_buckets: BTreeMap<i64, IndexSiblingBuckets> = BTreeMap::new();
    for suggestion in sibling_suggestions {
        let for_a = IndexSibling {
            suggestion_id: suggestion.id,
            score: suggestion.score,
            rationale: suggestion.rationale.clone(),
            peer: IndexSiblingPeer {
                id: suggestion.project_b.id,
                human_key: suggestion.project_b.human_key.clone(),
            },
        };
        let for_b = IndexSibling {
            suggestion_id: suggestion.id,
            score: suggestion.score,
            rationale: suggestion.rationale,
            peer: IndexSiblingPeer {
                id: suggestion.project_a.id,
                human_key: suggestion.project_a.human_key,
            },
        };
        match suggestion.status {
            queries::ProjectSiblingStatus::Confirmed => {
                sibling_buckets
                    .entry(suggestion.project_a.id)
                    .or_default()
                    .confirmed
                    .push(for_a);
                sibling_buckets
                    .entry(suggestion.project_b.id)
                    .or_default()
                    .confirmed
                    .push(for_b);
            }
            queries::ProjectSiblingStatus::Suggested
                if suggestion.score >= queries::PROJECT_SIBLING_MIN_SUGGESTION_SCORE =>
            {
                sibling_buckets
                    .entry(suggestion.project_a.id)
                    .or_default()
                    .suggested
                    .push(for_a);
                sibling_buckets
                    .entry(suggestion.project_b.id)
                    .or_default()
                    .suggested
                    .push(for_b);
            }
            queries::ProjectSiblingStatus::Suggested | queries::ProjectSiblingStatus::Dismissed => {
            }
        }
    }

    let mut items: Vec<IndexProject> = Vec::with_capacity(projects.len());
    for p in &projects {
        let project_id = p.id.unwrap_or(0);
        let siblings = sibling_buckets.remove(&project_id).unwrap_or_default();
        items.push(IndexProject {
            id: project_id,
            slug: p.slug.clone(),
            human_key: p.human_key.clone(),
            created_at: ts_display(p.created_at),
            agent_count: agent_counts.remove(&project_id).unwrap_or_default(),
            confirmed_siblings: siblings.confirmed,
            suggested_siblings: siblings.suggested,
        });
    }
    render(
        "mail_index.html",
        IndexCtx {
            projects: items,
            total_agents,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/projects — explicit projects list (Python parity)
// ---------------------------------------------------------------------------

fn render_projects_list(cx: &Cx, pool: &DbPool) -> Result<Option<String>, (u16, String)> {
    // Reuse the index renderer — Python's /mail/projects renders the same template
    // as the old /mail root (project list view).
    render_index(cx, pool)
}

// ---------------------------------------------------------------------------
// JSON response helper (for POST endpoints returning JSON)
// ---------------------------------------------------------------------------

fn json_ok(value: &serde_json::Value) -> Result<Option<String>, (u16, String)> {
    serde_json::to_string(value)
        .map(Some)
        .map_err(|e| (500, format!("JSON error: {e}")))
}

fn encode_json_error_body(field: &str, detail: &str) -> Result<String, (u16, String)> {
    let body = serde_json::json!({ field: detail });
    serde_json::to_string(&body).map_err(|e| (500, format!("JSON error: {e}")))
}

fn json_err(status: u16, detail: &str) -> Result<Option<String>, (u16, String)> {
    let s = encode_json_error_body("error", detail)?;
    // Return the JSON as a successful dispatch result so the caller can set the HTTP status.
    // We embed the status in the Err variant so the server can return the right code.
    Err((status, s))
}

fn json_detail_err(status: u16, detail: &str) -> Result<Option<String>, (u16, String)> {
    let s = encode_json_error_body("detail", detail)?;
    Err((status, s))
}

// ---------------------------------------------------------------------------
// Route: GET /mail/unified-inbox
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct UnifiedInboxCtx {
    projects: Vec<UnifiedProject>,
    messages: Vec<UnifiedMessage>,
    total_agents: usize,
    total_messages: usize,
    filter_importance: String,
    static_export: bool,
}

#[derive(Serialize)]
struct UnifiedProject {
    id: i64,
    slug: String,
    human_key: String,
    created_at: String,
    agent_count: usize,
    agents: Vec<UnifiedAgent>,
}

#[derive(Serialize)]
struct UnifiedAgent {
    id: i64,
    name: String,
    program: String,
    model: String,
    last_active: String,
}

#[derive(Serialize)]
struct UnifiedMessage {
    id: i64,
    subject: String,
    body_md: String,
    body_length: usize,
    body_html: String,
    created: String,
    created_ts: String,
    created_full: String,
    created_relative: String,
    importance: String,
    thread_id: String,
    thread_url: String,
    project_slug: String,
    project_name: String,
    sender: String,
    recipients: String,
    recipient_names: Vec<String>,
    recipient_read: BTreeMap<String, bool>,
    read: bool,
    excerpt: String,
}

#[derive(Debug, Serialize)]
struct UnifiedMessageAggregate {
    id: i64,
    subject: String,
    body_md: String,
    created_ts: i64,
    importance: String,
    thread_id: String,
    project_slug: String,
    project_name: String,
    sender: String,
    recipients: std::collections::BTreeSet<String>,
    recipient_read: BTreeMap<String, bool>,
    all_read: bool,
}

impl UnifiedMessageAggregate {
    fn from_inbox_row(project: &ProjectRow, recipient_name: &str, row: &queries::InboxRow) -> Self {
        let message = &row.message;
        let mut recipients = std::collections::BTreeSet::new();
        recipients.insert(recipient_name.to_string());
        let mut recipient_read = BTreeMap::new();
        recipient_read.insert(recipient_name.to_string(), row.read_ts.is_some());
        Self {
            id: message.id.unwrap_or(0),
            subject: message.subject.clone(),
            body_md: message.body_md.clone(),
            created_ts: message.created_ts,
            importance: message.importance.clone(),
            thread_id: queries::canonical_thread_id(
                message.id.unwrap_or(0),
                message.thread_id.as_deref(),
            ),
            project_slug: project.slug.clone(),
            project_name: project.human_key.clone(),
            sender: row.sender_name.clone(),
            recipients,
            recipient_read,
            all_read: row.read_ts.is_some(),
        }
    }

    fn absorb(&mut self, recipient_name: &str, row: &queries::InboxRow) {
        self.recipients.insert(recipient_name.to_string());
        self.recipient_read
            .insert(recipient_name.to_string(), row.read_ts.is_some());
        self.all_read &= row.read_ts.is_some();
    }

    fn into_view(self) -> UnifiedMessage {
        let recipient_names = self.recipients.into_iter().collect::<Vec<_>>();
        let recipients = recipient_names.join(", ");
        let created = ts_display(self.created_ts);
        UnifiedMessage {
            id: self.id,
            subject: self.subject,
            body_html: markdown::render_markdown_to_safe_html(&self.body_md),
            excerpt: body_excerpt(&self.body_md, 150),
            body_length: self.body_md.len(),
            body_md: self.body_md,
            created_ts: created.clone(),
            created_full: ts_display_full(self.created_ts),
            created_relative: ts_display_relative(self.created_ts),
            created,
            importance: self.importance,
            thread_url: mail_thread_href(&self.project_slug, &self.thread_id),
            thread_id: self.thread_id,
            project_slug: self.project_slug,
            project_name: self.project_name,
            sender: self.sender,
            recipients,
            recipient_names,
            recipient_read: self.recipient_read,
            read: self.all_read,
        }
    }
}

#[cfg(test)]
fn reference_collect_unified_message_aggregates(
    cx: &Cx,
    pool: &DbPool,
    projects_rows: &[ProjectRow],
    limit: usize,
    filter_importance: Option<&str>,
) -> Result<Vec<UnifiedMessageAggregate>, (u16, String)> {
    // Applying the importance filter after a tight per-agent inbox window can
    // hide matching messages behind newer non-matching rows. Over-fetch when a
    // server-side importance filter is active so the filtered unified view stays
    // complete and then truncate after aggregation.
    let per_agent_limit = if filter_importance.is_some() {
        limit.max(10_000)
    } else {
        limit.max(1)
    };
    let mut messages: BTreeMap<i64, UnifiedMessageAggregate> = BTreeMap::new();

    for project in projects_rows {
        let pid = project.id.unwrap_or(0);
        let agents_rows = block_on_outcome(cx, queries::list_agents(cx, pool, pid))?;
        let mut project_inbox_rows = Vec::new();
        for agent in &agents_rows {
            let aid = agent.id.unwrap_or(0);
            let inbox = block_on_outcome(
                cx,
                queries::fetch_inbox(cx, pool, pid, aid, false, None, per_agent_limit),
            )?;
            for row in inbox {
                let message = &row.message;
                if !matches_importance_filter(&message.importance, filter_importance) {
                    continue;
                }
                project_inbox_rows.push((agent.name.clone(), row));
            }
        }

        for (agent_name, row) in project_inbox_rows {
            let message = &row.message;
            let Some(message_id) = message.id else {
                continue;
            };
            if let Some(entry) = messages.get_mut(&message_id) {
                entry.absorb(&agent_name, &row);
                continue;
            }

            let aggregate = UnifiedMessageAggregate::from_inbox_row(project, &agent_name, &row);
            messages.insert(message_id, aggregate);
        }
    }

    let mut out: Vec<UnifiedMessageAggregate> = messages.into_values().collect();
    out.sort_by(|a, b| b.created_ts.cmp(&a.created_ts).then(b.id.cmp(&a.id)));
    out.truncate(limit);
    Ok(out)
}

fn render_unified_inbox(
    cx: &Cx,
    pool: &DbPool,
    limit: usize,
    filter_importance: Option<&str>,
    static_export: bool,
) -> Result<Option<String>, (u16, String)> {
    let normalized_filter = filter_importance
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    let mut page = unified::collect(cx, pool, limit, normalized_filter.as_deref())?;
    let mut projects = Vec::new();
    let mut total_agents: usize = 0;
    for p in &page.projects {
        let pid = p.id.unwrap_or(0);
        let agents = page.agents.remove(&pid).unwrap_or_default();
        if agents.is_empty() {
            continue;
        }
        total_agents += agents.len();
        projects.push(UnifiedProject {
            id: pid,
            slug: p.slug.clone(),
            human_key: p.human_key.clone(),
            created_at: ts_display(p.created_at),
            agent_count: agents.len(),
            agents,
        });
    }

    let messages = page
        .messages
        .into_iter()
        .map(UnifiedMessageAggregate::into_view)
        .map(|mut message| {
            message.thread_url =
                mail_thread_href_for_mode(&message.project_slug, &message.thread_id, static_export);
            message
        })
        .collect::<Vec<_>>();

    let total_messages = messages.len();
    render(
        "mail_unified_inbox.html",
        UnifiedInboxCtx {
            projects,
            messages,
            total_agents,
            total_messages,
            filter_importance: normalized_filter.unwrap_or_default(),
            static_export,
        },
    )
}

fn matches_importance_filter(message_importance: &str, filter_importance: Option<&str>) -> bool {
    filter_importance.is_none_or(|filter| message_importance.eq_ignore_ascii_case(filter))
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project} — project detail
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ProjectCtx {
    project: ProjectView,
    /// Agents that are not retired, most recently active first.
    agents: Vec<AgentView>,
    /// Retired agents, listed apart from the active ones. Deregistered agents
    /// appear in neither list (GH#358).
    retired_agents: Vec<AgentView>,
    threads: Vec<ConversationView>,
    threads_url: String,
    has_more_threads: bool,
    static_export: bool,
}

const RECENT_CONVERSATIONS: usize = 6;
const DEFAULT_CONVERSATIONS_PAGE_SIZE: usize = 50;
const MAX_CONVERSATIONS_PAGE_SIZE: usize = 200;

#[derive(Serialize)]
struct ConversationView {
    thread_id: String,
    subject: String,
    message_count: i64,
    first_activity: String,
    last_activity: String,
    last_activity_relative: String,
    thread_url: String,
}

fn conversation_view(project_slug: &str, row: queries::ProjectThreadSummary) -> ConversationView {
    ConversationView {
        thread_url: mail_thread_href(project_slug, &row.thread_id),
        thread_id: row.thread_id,
        subject: row.subject,
        message_count: row.message_count,
        first_activity: ts_display(row.first_created_ts),
        last_activity: ts_display(row.last_created_ts),
        last_activity_relative: ts_display_relative(row.last_created_ts),
    }
}

#[derive(Serialize)]
struct ProjectView {
    id: i64,
    slug: String,
    human_key: String,
    created_at: String,
}

#[derive(Serialize)]
struct AgentView {
    id: i64,
    name: String,
    program: String,
    model: String,
    task_description: String,
    last_active: String,
    /// Display timestamp of retirement; empty for an active agent.
    retired_at: String,
}

fn project_view(p: &ProjectRow) -> ProjectView {
    ProjectView {
        id: p.id.unwrap_or(0),
        slug: p.slug.clone(),
        human_key: p.human_key.clone(),
        created_at: ts_display(p.created_at),
    }
}

fn archive_project_view(project: &ArchiveProjectSummary) -> ProjectView {
    ProjectView {
        id: 0,
        slug: project.slug.clone(),
        human_key: project.human_key.clone(),
        created_at: String::new(),
    }
}

fn resolve_mail_project_view(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
) -> Result<(ProjectView, Option<i64>), (u16, String)> {
    match block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug)) {
        Ok(project) => Ok((project_view(&project), project.id)),
        Err((404, _)) => {
            let project = resolve_archive_project(project_slug)?;
            Ok((archive_project_view(&project), None))
        }
        Err(err) => Err(err),
    }
}

fn agent_view(a: &AgentRow) -> AgentView {
    AgentView {
        id: a.id.unwrap_or(0),
        name: a.name.clone(),
        program: a.program.clone(),
        model: a.model.clone(),
        task_description: a.task_description.clone(),
        last_active: ts_display(a.last_active_ts),
        retired_at: ts_display_opt(a.retired_at),
    }
}

fn render_project(
    cx: &Cx,
    pool: &DbPool,
    slug: &str,
    static_export: bool,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, slug))?;
    // The roster keeps retired agents but drops permanent deregistrations,
    // which can never return (GH#358). It is ordered most recently active
    // first, and the partition below keeps that order within each list.
    let roster = block_on_outcome(cx, queries::list_agent_roster(cx, pool, p.id.unwrap_or(0)))?;
    let (retired, active): (Vec<_>, Vec<_>) =
        roster.iter().partition(|agent| agent.retired_at.is_some());
    // Static snapshots do not export the dynamic conversation browser.
    let (threads, has_more_threads) = if static_export {
        (Vec::new(), false)
    } else {
        let page = block_on_outcome(
            cx,
            queries::list_project_threads(cx, pool, p.id.unwrap_or(0), RECENT_CONVERSATIONS, None),
        )?;
        let has_more = page.next_cursor.is_some();
        (
            page.threads
                .into_iter()
                .map(|row| conversation_view(&p.slug, row))
                .collect(),
            has_more,
        )
    };
    render(
        "mail_project.html",
        ProjectCtx {
            project: project_view(&p),
            agents: active.into_iter().map(agent_view).collect(),
            retired_agents: retired.into_iter().map(agent_view).collect(),
            threads,
            threads_url: format!("/mail/{}/threads", p.slug),
            has_more_threads,
            static_export,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/threads — canonical project conversations
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ThreadsCtx {
    project: ProjectView,
    threads: Vec<ConversationView>,
    threads_url: String,
    next_page_url: String,
    previous_page_url: String,
    page_size: usize,
    static_export: bool,
}

/// Bind navigation state to its project and page size. The snapshot watermark
/// keeps newly arriving messages from moving conversations between pages.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationCursor {
    version: u8,
    project_id: i64,
    page_size: usize,
    position: queries::ProjectThreadCursor,
}

fn conversations_page_size(query: &str) -> Result<usize, (u16, String)> {
    let Some(raw) = extract_query_str(query, "limit") else {
        return Ok(DEFAULT_CONVERSATIONS_PAGE_SIZE);
    };
    let size = raw
        .parse::<usize>()
        .map_err(|_| (400, "Invalid conversation page size".to_string()))?;
    Ok(size.clamp(1, MAX_CONVERSATIONS_PAGE_SIZE))
}

fn decode_conversation_cursor(
    raw: &str,
    project_id: i64,
    page_size: usize,
) -> Result<queries::ProjectThreadCursor, (u16, String)> {
    use base64::Engine as _;

    let invalid = || (400, "Invalid conversation cursor".to_string());
    if raw.len() > 1024 {
        return Err(invalid());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| invalid())?;
    let cursor: ConversationCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.version != 1
        || cursor.project_id != project_id
        || cursor.page_size != page_size
        || cursor.position.anchor_message_id <= 0
        || cursor.position.snapshot_id < cursor.position.anchor_message_id
    {
        return Err(invalid());
    }
    Ok(cursor.position)
}

fn conversation_page_url(
    project: &ProjectRow,
    page_size: usize,
    position: Option<queries::ProjectThreadCursor>,
    static_export: bool,
) -> Result<String, (u16, String)> {
    use base64::Engine as _;

    let Some(position) = position else {
        return Ok(String::new());
    };
    let bytes = serde_json::to_vec(&ConversationCursor {
        version: 1,
        project_id: project.id.unwrap_or(0),
        page_size,
        position,
    })
    .map_err(|err| (500, format!("Could not encode conversation cursor: {err}")))?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let suffix = if static_export {
        "&__static_export=1"
    } else {
        ""
    };
    Ok(format!(
        "/mail/{}/threads?limit={page_size}&cursor={encoded}{suffix}",
        project.slug
    ))
}

fn render_project_threads(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    query: &str,
) -> Result<Option<String>, (u16, String)> {
    let page_size = conversations_page_size(query)?;
    let project = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let project_id = project.id.unwrap_or(0);
    let cursor = extract_query_str(query, "cursor")
        .map(|raw| decode_conversation_cursor(&raw, project_id, page_size))
        .transpose()?;
    let page = block_on_outcome(
        cx,
        queries::list_project_threads(cx, pool, project_id, page_size, cursor.as_ref()),
    )?;
    let static_export = is_static_export_request(query);
    render(
        "mail_threads.html",
        ThreadsCtx {
            project: project_view(&project),
            threads: page
                .threads
                .into_iter()
                .map(|row| conversation_view(&project.slug, row))
                .collect(),
            threads_url: format!("/mail/{}/threads", project.slug),
            next_page_url: conversation_page_url(
                &project,
                page_size,
                page.next_cursor,
                static_export,
            )?,
            previous_page_url: conversation_page_url(
                &project,
                page_size,
                page.previous_cursor,
                static_export,
            )?,
            page_size,
            static_export,
        },
    )
}

#[cfg(test)]
mod conversation_ui_tests {
    use super::*;

    fn page_link(html: &str, relation: &str) -> Option<String> {
        let relation_start = html.find(&format!("rel=\"{relation}\""))?;
        let tag_start = html[..relation_start].rfind("<a ")?;
        let tag = &html[tag_start..relation_start];
        let href_start = tag.find("href=\"")? + "href=\"".len();
        let href = tag[href_start..].split('"').next()?;
        Some(href.replace("&#x2f;", "/").replace("&amp;", "&"))
    }

    fn follow_link(cx: &Cx, pool: &DbPool, link: &str) -> String {
        let (path, query) = link.split_once('?').unwrap_or((link, ""));
        dispatch_project_route(
            path.strip_prefix("/mail").expect("mail URL"),
            "GET",
            "",
            cx,
            pool,
            pool,
            query,
        )
        .expect("conversation link succeeds")
        .expect("conversation HTML")
    }

    #[test]
    fn project_conversations_follow_stable_rendered_pagination_links() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(60));
        let pool = initialized_test_pool("project-conversations-ui");
        let project = block_on_outcome(
            &cx,
            queries::ensure_project(&cx, &pool, "/conversation-browser-ui"),
        )
        .expect("project");
        let pid = project.id.unwrap();
        let sender = block_on_outcome(
            &cx,
            queries::register_agent(
                &cx, &pool, pid, "BlueLake", "test", "test", None, None, None,
            ),
        )
        .expect("sender");
        let send = |thread: &str, subject: &str| {
            block_on_outcome(
                &cx,
                queries::create_message(
                    &cx,
                    &pool,
                    pid,
                    sender.id.unwrap(),
                    subject,
                    "Private body must not be in conversation summaries",
                    Some(thread),
                    "normal",
                    false,
                    "[]",
                ),
            )
            .expect("message")
        };
        for index in 0..9 {
            send(&format!("topic-{index}"), &format!("Conversation {index}"));
        }

        let preview = render_project(&cx, &pool, &project.slug, false)
            .unwrap()
            .unwrap();
        assert!(preview.contains("Active Conversations"));
        for index in 3..9 {
            assert!(preview.contains(&format!("Conversation {index}")));
            assert!(html_contains_url(
                &preview,
                &mail_thread_href(&project.slug, &format!("topic-{index}")),
            ));
        }
        assert!(!preview.contains("Conversation 2"));
        assert!(!preview.contains("Private body"));

        let first_url = format!("/mail/{}/threads?limit=3", project.slug);
        let first = follow_link(&cx, &pool, &first_url);
        assert!(first.contains("Conversation 8"));
        assert!(first.contains("Conversation 6"));
        assert!(!first.contains("Conversation 5"));
        assert!(page_link(&first, "prev").is_none());
        let older = page_link(&first, "next").expect("older page link");

        // Both a new conversation and a reply to an unseen conversation arrive
        // after page one. Following its links must retain the original window.
        send("new-topic", "Arrived after browsing began");
        send("topic-0", "New activity on the oldest conversation");
        let second = follow_link(&cx, &pool, &older);
        for index in 3..6 {
            assert!(second.contains(&format!("Conversation {index}")));
        }
        assert!(!second.contains("Conversation 6"));
        assert!(!second.contains("Arrived after browsing began"));
        assert!(!second.contains("New activity on the oldest conversation"));
        let newer = page_link(&second, "prev").expect("newer page link");
        let back = follow_link(&cx, &pool, &newer);
        assert!(back.contains("Conversation 8"));
        assert!(back.contains("Conversation 6"));
        assert!(!back.contains("Conversation 5"));
        assert!(page_link(&back, "prev").is_none());
        let last = follow_link(
            &cx,
            &pool,
            &page_link(&second, "next").expect("last page link"),
        );
        for index in 0..3 {
            assert!(last.contains(&format!("Conversation {index}")));
        }
        assert!(page_link(&last, "next").is_none());
        assert!(!last.contains("New activity on the oldest conversation"));

        let fresh = follow_link(&cx, &pool, &first_url);
        assert!(fresh.contains("Arrived after browsing began"));
        assert!(fresh.contains("New activity on the oldest conversation"));
    }

    #[test]
    fn project_conversations_validate_bounded_project_specific_cursors() {
        let project = ProjectRow {
            id: Some(7),
            slug: "demo".to_string(),
            human_key: "/demo".to_string(),
            created_at: 0,
        };
        let cursor = queries::ProjectThreadCursor {
            snapshot_id: 30,
            anchor_created_ts: 50,
            anchor_message_id: 15,
            newer: false,
        };
        let url = conversation_page_url(&project, 10, Some(cursor), false).unwrap();
        let query = url.split_once('?').unwrap().1;
        let encoded = extract_query_str(query, "cursor").unwrap();
        assert!(decode_conversation_cursor(&encoded, 7, 10).is_ok());
        assert_eq!(
            decode_conversation_cursor(&encoded, 8, 10).unwrap_err().0,
            400
        );
        assert_eq!(
            decode_conversation_cursor(&encoded, 7, 20).unwrap_err().0,
            400
        );
        for bad in ["not_base64!", "e30", &"A".repeat(1025)] {
            assert_eq!(decode_conversation_cursor(bad, 7, 10).unwrap_err().0, 400);
        }
        assert_eq!(conversations_page_size("").unwrap(), 50);
        assert_eq!(conversations_page_size("limit=0").unwrap(), 1);
        assert_eq!(conversations_page_size("limit=9999").unwrap(), 200);
        for query in ["limit=-1", "limit=wrong", "limit=999999999999999999999999"] {
            assert_eq!(conversations_page_size(query).unwrap_err().0, 400);
        }
    }

    #[test]
    fn project_conversations_search_links_open_canonical_roots_and_exact_keys() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(60));
        let pool = initialized_test_pool("project-conversations-search");
        let project = block_on_outcome(
            &cx,
            queries::ensure_project(&cx, &pool, "/conversation-browser-search"),
        )
        .expect("project");
        let pid = project.id.unwrap();
        let sender = block_on_outcome(
            &cx,
            queries::register_agent(
                &cx, &pool, pid, "BlueLake", "test", "test", None, None, None,
            ),
        )
        .expect("sender");
        let mut expected = Vec::new();
        for (thread, subject) in [
            (None, "Standalone search result"),
            (Some(" padded/key+%2F "), "Exact key search result"),
            (Some(".."), "Dot key search result"),
        ] {
            let message = block_on_outcome(
                &cx,
                queries::create_message(
                    &cx,
                    &pool,
                    pid,
                    sender.id.unwrap(),
                    subject,
                    "Search conversation body",
                    thread,
                    "normal",
                    false,
                    "[]",
                ),
            )
            .expect("message");
            let key = thread.map_or_else(|| message.id.unwrap().to_string(), str::to_string);
            expected.push((key, subject));
        }

        // Facet-only search exercises the real DB result projection, including
        // a null thread_id. Saved recipes are unrelated to this isolated pool.
        let html = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("DATABASE_URL", "unsupported://conversation-ui-search")],
            || render_search(&cx, &pool, &project.slug, "imp=normal"),
        )
        .expect("project search")
        .expect("search HTML");
        for (key, subject) in expected {
            let link = mail_thread_href(&project.slug, &key);
            assert!(html.contains(subject), "search includes {subject}");
            assert!(html_contains_url(&html, &link), "search links to {key}");
            let conversation = follow_link(&cx, &pool, &link);
            assert!(conversation.contains(subject));
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn search_ui_preserves_valid_facets_and_refuses_broadened_results() {
        use mcp_agent_mail_db::sqlmodel_core::Value;

        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(60));
        let pool = initialized_test_pool("search-ui-filter-validation");
        let project = block_on_outcome(
            &cx,
            queries::ensure_project(&cx, &pool, "/search-ui-filter-validation"),
        )
        .expect("project");
        let pid = project.id.unwrap();
        let sender = block_on_outcome(
            &cx,
            queries::register_agent(
                &cx, &pool, pid, "BlueLake", "test", "test", None, None, None,
            ),
        )
        .expect("sender");
        let start = parse_date_to_micros("2026-11-27").unwrap();
        let day = 86_400_000_000_i64;
        let rows = [
            ("Match at start", "urgent", true, 0),
            ("Match at end", "urgent", true, day - 1),
            ("Outside after", "urgent", true, day),
            ("Outside before", "urgent", true, -1),
            ("Wrong importance", "normal", true, 10),
            ("Wrong acknowledgment", "urgent", false, 10),
        ];
        for (subject, importance, ack, offset) in rows {
            let message = block_on_outcome(
                &cx,
                queries::create_message(
                    &cx,
                    &pool,
                    pid,
                    sender.id.unwrap(),
                    subject,
                    "Search filter boundary fixture",
                    None,
                    importance,
                    ack,
                    "[]",
                ),
            )
            .expect("seed message");
            let conn = mcp_agent_mail_db::DbConn::open_file(pool.sqlite_path())
                .expect("independent timestamp writer");
            conn.execute_sync(
                "UPDATE messages SET created_ts = ? WHERE id = ?",
                &[
                    Value::BigInt(start + offset),
                    Value::BigInt(message.id.unwrap()),
                ],
            )
            .expect("set exact date boundary");
        }

        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("DATABASE_URL", "unsupported://search-ui-filter-validation")],
            || {
                let html = render_search(
                    &cx,
                    &pool,
                    &project.slug,
                    "imp=urgent&ack=1&from_date=2026-11-27&to_date=2026-11-27",
                )
                .expect("valid combined filters")
                .expect("search HTML");
                for subject in ["Match at start", "Match at end"] {
                    assert!(html.contains(subject), "inclusive date boundary: {subject}");
                }
                for subject in [
                    "Outside after",
                    "Outside before",
                    "Wrong importance",
                    "Wrong acknowledgment",
                ] {
                    assert!(!html.contains(subject), "filter excludes {subject}");
                }
                assert!(
                    html.contains("value=\"required\" checked"),
                    "the accepted ACK alias must render its actual selected filter"
                );

                for query in [
                    "imp=bogus",
                    "imp=urgent&imp=bogus",
                    "imp=urgent&ack=bogus",
                    "imp=urgent&from_date=not-a-date",
                    "imp=urgent&to_date=2026-02-30",
                    "imp=urgent&from_date=2026-11-28&to_date=2026-11-27",
                    "imp=urgent&agent=BlueLake&direction=bogus",
                    "imp=urgent&field=bogus",
                ] {
                    let error = render_search(&cx, &pool, &project.slug, query)
                        .expect_err("invalid filter must not return broader mail");
                    assert_eq!(error.0, 400, "query={query}");
                    assert!(!error.1.contains("Search filter boundary fixture"));
                }
                assert_eq!(
                    render_search(&cx, &pool, "missing-project", "ack=bogus")
                        .unwrap_err()
                        .0,
                    400,
                    "invalid filters are refused before project lookup"
                );
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/inbox/{agent}
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct InboxCtx {
    project: ProjectView,
    agent: String,
    items: Vec<InboxMessage>,
    page: usize,
    limit: usize,
    total: usize,
    prev_page: Option<usize>,
    next_page: Option<usize>,
    static_export: bool,
}

#[derive(Serialize)]
struct InboxMessage {
    id: i64,
    subject: String,
    body_html: String,
    sender: String,
    importance: String,
    thread_id: String,
    thread_url: String,
    created: String,
    ack_required: bool,
    acked: bool,
    read: bool,
}

/// `(offset, rows to fetch)` for inbox page `page` (1-based) of `limit` rows:
/// offset-based like Python, fetching through the page plus one row so "Older
/// Messages" shows exactly when there is more. Python fetched a fixed 10,000
/// rows and paged inside them, so nothing older than those was reachable.
fn inbox_fetch_window(page: usize, limit: usize) -> (usize, usize) {
    let limit = limit.max(1);
    let offset = page.max(1).saturating_sub(1).saturating_mul(limit);
    (offset, offset.saturating_add(limit).saturating_add(1))
}

fn render_inbox(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    agent_name: &str,
    limit: usize,
    page: usize,
    static_export: bool,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let a = block_on_outcome(cx, queries::get_agent(cx, pool, pid, agent_name))?;
    let aid = a.id.unwrap_or(0);

    let page = page.max(1);
    let (offset, fetch_limit) = inbox_fetch_window(page, limit);
    let inbox = block_on_outcome(
        cx,
        queries::fetch_inbox(cx, pool, pid, aid, false, None, fetch_limit),
    )?;
    let total = inbox.len();
    let page_rows: Vec<_> = inbox.iter().skip(offset).take(limit).collect();
    let mut items = Vec::new();
    for row in page_rows {
        let m = &row.message;
        let thread_id = queries::canonical_thread_id(m.id.unwrap_or(0), m.thread_id.as_deref());
        items.push(InboxMessage {
            id: m.id.unwrap_or(0),
            subject: m.subject.clone(),
            body_html: markdown::render_markdown_to_safe_html(&m.body_md),
            sender: row.sender_name.clone(),
            importance: m.importance.clone(),
            thread_id: thread_id.clone(),
            thread_url: mail_thread_href_for_mode(&p.slug, &thread_id, static_export),
            created: ts_display(m.created_ts),
            ack_required: m.ack_required_bool(),
            acked: row.ack_ts.is_some(),
            read: row.read_ts.is_some(),
        });
    }

    let prev_page = if page > 1 { Some(page - 1) } else { None };
    let next_page = if offset.saturating_add(limit) < total {
        Some(page + 1)
    } else {
        None
    };

    render(
        "mail_inbox.html",
        InboxCtx {
            project: project_view(&p),
            agent: a.name,
            items,
            page,
            limit,
            total,
            prev_page,
            next_page,
            static_export,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/message/{mid}
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct MessageCtx {
    project: ProjectView,
    message: MessageView,
    recipients: Vec<MessageRecipientView>,
    thread_count: i64,
    other_thread_items: Vec<queries::ThreadPreviewItem>,
    extra_thread_count: i64,
    commit_sha: Option<String>,
    static_export: bool,
}

#[derive(Serialize)]
struct MessageView {
    id: i64,
    subject: String,
    body_md: String,
    body_html: String,
    importance: String,
    thread_id: String,
    thread_url: String,
    created: String,
    ack_required: bool,
    sender: String,
}

#[derive(Serialize)]
struct MessageRecipientView {
    kind: String,
    name: String,
}

fn render_message(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    message_id: i64,
    static_export: bool,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let m = block_on_outcome(cx, queries::get_message(cx, pool, message_id))?;
    if m.project_id != pid {
        return Err((404, "Message not found".to_string()));
    }
    let current_message_id = m.id.unwrap_or(0);
    let sender = block_on_outcome(cx, queries::get_agent_by_id_fresh(cx, pool, m.sender_id))
        .map(|agent| agent.name)
        .unwrap_or_else(|_| format!("[unknown-agent-{}]", m.sender_id));
    let recipients = block_on_outcome(
        cx,
        queries::list_message_recipients_by_message(cx, pool, pid, message_id),
    )?;
    let thread_ref = queries::canonical_thread_id(current_message_id, m.thread_id.as_deref());
    let preview = block_on_outcome(
        cx,
        queries::canonical_thread_preview(
            cx,
            pool,
            pid,
            current_message_id,
            m.thread_id.as_deref(),
        ),
    )?;
    render(
        "mail_message.html",
        MessageCtx {
            project: project_view(&p),
            message: MessageView {
                id: current_message_id,
                subject: m.subject.clone(),
                body_md: m.body_md.clone(),
                body_html: markdown::render_markdown_to_safe_html(&m.body_md),
                importance: m.importance.clone(),
                thread_url: mail_thread_href_for_mode(&p.slug, &thread_ref, static_export),
                thread_id: thread_ref,
                created: ts_display(m.created_ts),
                ack_required: m.ack_required_bool(),
                sender,
            },
            recipients: recipients
                .into_iter()
                .map(|recipient| MessageRecipientView {
                    kind: recipient.kind,
                    name: recipient.name,
                })
                .collect(),
            thread_count: preview.other_count + 1,
            extra_thread_count: (preview.other_count - 5).max(0),
            other_thread_items: preview.items,
            commit_sha: None,
            static_export,
        },
    )
}

#[cfg(test)]
mod message_route_authorization_tests {
    use super::*;
    use asupersync::Outcome;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn outcome_ok<T>(outcome: Outcome<T, mcp_agent_mail_db::DbError>) -> T {
        match outcome {
            Outcome::Ok(v) => v,
            Outcome::Err(e) => panic!("db error: {e}"),
            Outcome::Cancelled(_) => panic!("db operation cancelled"),
            Outcome::Panicked(panic) => panic!("db operation panicked: {}", panic.message()),
        }
    }

    fn make_test_pool() -> DbPool {
        initialized_test_pool("mail-ui-idor")
    }

    #[test]
    fn project_message_route_blocks_cross_project_idor_access() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos();

        let project_a = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-idor-a-{nonce}"),
        )));
        let project_b = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/tmp/mail-ui-idor-b-{nonce}"),
        )));
        let project_a_id = project_a.id.unwrap_or(0);

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_a_id,
            "BlueLake",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let sender_id = sender.id.unwrap_or(0);

        let message = outcome_ok(block_on(queries::create_message(
            &cx,
            &pool,
            project_a_id,
            sender_id,
            "Scoped subject",
            "Scoped body",
            Some("idor-thread"),
            "normal",
            false,
            "[]",
        )));
        let message_id = message.id.expect("message id should be present");

        let in_scope_route = format!("/{}/message/{message_id}", project_a.slug);
        let in_scope_result =
            dispatch_project_route(&in_scope_route, "GET", "", &cx, &pool, &pool, "");
        assert!(
            matches!(in_scope_result, Ok(Some(_))),
            "same-project route should render message: {in_scope_result:?}"
        );

        let cross_scope_route = format!("/{}/message/{message_id}", project_b.slug);
        let cross_scope_result =
            dispatch_project_route(&cross_scope_route, "GET", "", &cx, &pool, &pool, "");
        let (status, detail) =
            cross_scope_result.expect_err("cross-project tampering must be rejected");
        assert_eq!(status, 404);
        assert_eq!(detail, "Message not found");
    }
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/thread/{thread_id}
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ThreadCtx {
    project: ProjectView,
    thread_id: String,
    thread_subject: String,
    message_count: usize,
    messages: Vec<ThreadMessage>,
    static_export: bool,
}

#[derive(Serialize)]
struct ThreadMessage {
    id: i64,
    subject: String,
    body_md: String,
    body_html: String,
    sender: String,
    created: String,
    importance: String,
}

fn render_thread(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    thread_id: &str,
    static_export: bool,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let thread_msgs = block_on_outcome(
        cx,
        queries::list_canonical_thread_messages(cx, pool, pid, thread_id, None),
    )?;
    if thread_msgs.is_empty() {
        return Err((404, "Thread not found".to_string()));
    }

    let messages: Vec<ThreadMessage> = thread_msgs
        .iter()
        .map(|tm| ThreadMessage {
            id: tm.id,
            subject: tm.subject.clone(),
            body_md: tm.body_md.clone(),
            body_html: markdown::render_markdown_to_safe_html(&tm.body_md),
            sender: tm.from.clone(),
            created: ts_display(tm.created_ts),
            importance: tm.importance.clone(),
        })
        .collect();

    let thread_subject = messages
        .first()
        .map_or_else(|| format!("Thread {thread_id}"), |m| m.subject.clone());
    let message_count = messages.len();

    render(
        "mail_thread.html",
        ThreadCtx {
            project: project_view(&p),
            thread_id: thread_id.to_string(),
            thread_subject,
            message_count,
            messages,
            static_export,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/search
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SearchCtx {
    project: ProjectView,
    q: String,
    search_active: bool,
    results: Vec<WebSearchResult>,
    static_export: bool,
    static_search_index_path: String,
    // Facet state (round-trips through URL params)
    order: String,
    field_scope: String,
    boost: bool,
    importance: Vec<String>,
    agent: String,
    thread: String,
    ack: String,
    direction: String,
    from_date: String,
    to_date: String,
    // Pagination
    next_cursor: String,
    next_page_url: String,
    cursor: String,
    result_count: usize,
    // Agent list for facet dropdown
    agents: Vec<AgentView>,
    // Saved recipes
    recipes: Vec<RecipeView>,
    // Deep link for current search state
    deep_link: String,
}

#[derive(Serialize)]
struct WebSearchResult {
    id: i64,
    subject: String,
    snippet: String,
    #[serde(rename = "from")]
    from_name: String,
    created: String,
    created_relative: String,
    importance: String,
    thread_id: String,
    thread_url: String,
    ack_required: bool,
    score: String,
}

#[derive(Serialize)]
struct RecipeView {
    id: i64,
    name: String,
    description: String,
    /// Where the saved search opens: its pinned project's search page for a
    /// Project/Product scope, else this project's, tagged with the recipe id
    /// so opening it counts a use.
    href: String,
    pinned: bool,
    use_count: i64,
}

/// Extract all values for a repeated query param (e.g. `imp=high&imp=urgent`).
fn extract_query_str_all(query: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.is_empty()
        {
            out.push(percent_decode_component(v));
        }
    }
    out
}

fn normalize_mail_search_field_scope(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "subject" => Some("subject"),
        "body" => Some("body"),
        "both" | "" => Some(""),
        _ => None,
    }
}

fn invalid_mail_search_filter(field: &str, expected: &str) -> (u16, String) {
    (
        400,
        format!("Invalid search filter '{field}': expected {expected}."),
    )
}

fn parse_mail_search_field_scope(query: &str) -> Result<String, (u16, String)> {
    for key in ["field", "scope"] {
        if let Some(raw) = extract_query_str(query, key) {
            if let Some(normalized) = normalize_mail_search_field_scope(&raw) {
                return Ok(normalized.to_string());
            }
            // Saved searches also use `scope` for project/product scope. It
            // is not a text-field filter and must not override this route.
            if key == "scope" && matches!(raw.as_str(), "project" | "product" | "global") {
                continue;
            }
            return Err(invalid_mail_search_filter(key, "subject, body or both"));
        }
    }
    Ok(String::new())
}

/// The search service's field scope for a normalized `field` parameter.
fn mail_search_text_fields(field_scope: &str) -> TextFieldScope {
    match field_scope {
        "subject" => TextFieldScope::Subject,
        "body" => TextFieldScope::Body,
        _ => TextFieldScope::SubjectAndBody,
    }
}

fn normalize_mail_search_order(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "relevance" => Some("relevance"),
        "time" | "newest" => Some("time"),
        "oldest" => Some("oldest"),
        _ => None,
    }
}

/// Inbox/Outbox are relative to an agent. With "All agents" no search path
/// applies them, so they are not kept as a filter: the form then shows
/// "Any", which is what the results are.
fn parse_mail_search_direction(query: &str, agent_filter: &str) -> Result<String, (u16, String)> {
    let direction = extract_query_str(query, "direction").unwrap_or_default();
    match direction.as_str() {
        "" | "any" => Ok(String::new()),
        "inbox" | "outbox" if agent_filter.is_empty() => Ok(String::new()),
        "inbox" | "outbox" => Ok(direction),
        _ => Err(invalid_mail_search_filter(
            "direction",
            "inbox, outbox or any",
        )),
    }
}

fn parse_mail_search_order(query: &str) -> String {
    for key in ["order", "sort"] {
        if let Some(raw) = extract_query_str(query, key)
            && let Some(normalized) = normalize_mail_search_order(&raw)
        {
            return normalized.to_string();
        }
    }
    "relevance".to_string()
}

fn parse_importance_filter_params(
    query: &str,
) -> Result<Vec<mcp_agent_mail_db::search_planner::Importance>, (u16, String)> {
    let mut out = Vec::new();
    for raw_value in extract_query_str_all(query, "imp") {
        for segment in raw_value.split(',') {
            let value = segment.trim();
            let importance = mcp_agent_mail_db::search_planner::Importance::parse(value)
                .ok_or_else(|| invalid_mail_search_filter("imp", "low, normal, high or urgent"))?;
            out.push(importance);
        }
    }
    Ok(out)
}

fn parse_ack_filter_param(value: &str) -> Result<Option<bool>, (u16, String)> {
    match value {
        "required" | "1" | "true" => Ok(Some(true)),
        "not_required" | "0" | "false" => Ok(Some(false)),
        "" | "any" => Ok(None),
        _ => Err(invalid_mail_search_filter(
            "ack",
            "required, not_required, any, true, false, 1 or 0",
        )),
    }
}

fn parse_mail_search_time_range(
    from_date: &str,
    to_date: &str,
) -> Result<mcp_agent_mail_db::search_planner::TimeRange, (u16, String)> {
    let min_ts = parse_date_to_micros(from_date);
    let max_ts = parse_date_to_micros_end(to_date);
    for (field, value, parsed) in [
        ("from_date", from_date, min_ts),
        ("to_date", to_date, max_ts),
    ] {
        if !value.is_empty() && parsed.is_none() {
            return Err(invalid_mail_search_filter(field, "a valid YYYY-MM-DD date"));
        }
    }
    if let (Some(start), Some(end)) = (min_ts, max_ts)
        && start > end
    {
        return Err(invalid_mail_search_filter(
            "from_date/to_date",
            "from_date on or before to_date",
        ));
    }
    Ok(mcp_agent_mail_db::search_planner::TimeRange { min_ts, max_ts })
}

/// Build the deep-link URL for the current search state.
fn build_search_deep_link(project_slug: &str, query_str: &str) -> String {
    if query_str.is_empty() {
        return format!("/mail/{project_slug}/search");
    }
    format!("/mail/{project_slug}/search?{query_str}")
}

fn build_search_next_page_url(project_slug: &str, query_str: &str, next_cursor: &str) -> String {
    if next_cursor.is_empty() {
        return build_search_deep_link(project_slug, query_str);
    }

    let mut params: Vec<String> = query_str
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| pair.split_once('=').map_or(*pair, |(key, _)| key) != "cursor")
        .map(|pair| pair.to_string())
        .collect();
    params.push(format!(
        "cursor={}",
        percent_encode_path_segment(next_cursor)
    ));

    let mut out = format!("/mail/{project_slug}/search");
    if !params.is_empty() {
        out.push('?');
        out.push_str(&params.join("&"));
    }
    out
}

/// Highlight matched terms in a snippet by wrapping them in `<mark>` tags.
///
/// Uses a simple case-insensitive substring approach. The input body is
/// first HTML-escaped, then highlight `<mark>` tags are inserted.
fn highlight_snippet(body: &str, query: &str, max_len: usize) -> String {
    // Extract search terms from the query (strip field prefixes, quotes, operators).
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| !matches!(t.to_ascii_uppercase().as_str(), "AND" | "OR" | "NOT"))
        .map(|t| {
            // Strip field prefix like "subject:" or "body:"
            let t = t.split_once(':').map_or(t, |(_, v)| v);
            // Strip quotes
            t.trim_matches('"').to_string()
        })
        .filter(|t| t.len() >= 2)
        .collect();

    if terms.is_empty() {
        return html_escape(&truncate_body(body, max_len));
    }

    // Find the best window: center on the first matching term.
    let body_lower = body.to_ascii_lowercase();
    let mut best_pos = 0usize;
    for term in &terms {
        if let Some(pos) = body_lower.find(&term.to_ascii_lowercase()) {
            best_pos = pos;
            break;
        }
    }

    // Extract window around best_pos.
    let half = max_len / 2;
    let start = best_pos.saturating_sub(half);
    let mut end = (start + max_len).min(body.len());
    // Ensure char boundary.
    while end > start && !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut s_start = start;
    while s_start < end && !body.is_char_boundary(s_start) {
        s_start += 1;
    }

    let window = &body[s_start..end];
    let prefix = if s_start > 0 { "…" } else { "" };
    let suffix = if end < body.len() { "…" } else { "" };

    // Find intervals in UNESCAPED window to avoid corrupting HTML entities or <mark> tags.
    let mut intervals = Vec::new();
    let lower_window = window.to_ascii_lowercase();
    for term in &terms {
        let pattern = term.to_ascii_lowercase();
        for (idx, _) in lower_window.match_indices(&pattern) {
            intervals.push((idx, idx + pattern.len()));
        }
    }

    // Merge overlapping intervals
    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for interval in intervals {
        if let Some(last) = merged.last_mut()
            && interval.0 <= last.1
        {
            last.1 = last.1.max(interval.1);
            continue;
        }
        merged.push(interval);
    }

    // Build the final escaped HTML string
    let mut out = String::with_capacity(window.len() + merged.len() * 13 + 6);
    if !prefix.is_empty() {
        out.push_str(prefix); // "…" is safe to not escape
    }

    let mut last = 0;
    for (start, end) in merged {
        out.push_str(&html_escape(&window[last..start]));
        out.push_str("<mark>");
        out.push_str(&html_escape(&window[start..end]));
        out.push_str("</mark>");
        last = end;
    }
    out.push_str(&html_escape(&window[last..]));

    if !suffix.is_empty() {
        out.push_str(suffix);
    }

    out
}

/// Minimal HTML escaping for untrusted text (before inserting <mark> tags).
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
fn render_search(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    query_str: &str,
) -> Result<Option<String>, (u16, String)> {
    use mcp_agent_mail_db::search_planner::{Direction, Importance, RankingMode, SearchQuery};

    // ── Parse all query parameters ──────────────────────────────────
    let q = extract_query_str(query_str, "q").unwrap_or_default();
    let static_export = is_static_export_request(query_str);
    let limit = extract_query_int(query_str, "limit", 50);
    let order = parse_mail_search_order(query_str);
    let field_scope = parse_mail_search_field_scope(query_str)?;
    let boost = extract_query_bool(query_str, "boost").unwrap_or(false);
    let cursor = extract_query_str(query_str, "cursor").unwrap_or_default();

    // Facets
    let importance_filter: Vec<Importance> = parse_importance_filter_params(query_str)?;
    let selected_importance: Vec<String> = importance_filter
        .iter()
        .map(|importance| importance.as_str().to_string())
        .collect();

    let agent_filter = extract_query_str(query_str, "agent").unwrap_or_default();
    let thread_filter = extract_query_str(query_str, "thread").unwrap_or_default();
    let ack_param = extract_query_str(query_str, "ack").unwrap_or_default();
    let ack_required = parse_ack_filter_param(&ack_param)?;
    let ack_filter = match ack_required {
        Some(true) => "required",
        Some(false) => "not_required",
        None => "any",
    }
    .to_string();
    let direction_filter = parse_mail_search_direction(query_str, &agent_filter)?;
    let from_date = extract_query_str(query_str, "from_date").unwrap_or_default();
    let to_date = extract_query_str(query_str, "to_date").unwrap_or_default();
    let time_range = parse_mail_search_time_range(&from_date, &to_date)?;

    // Invalid explicit facets must fail before any mailbox lookup or search.
    // The search service cannot validate a filter that the HTTP parser dropped.
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);

    // ── Build search query ──────────────────────────────────────────
    let has_any_filter = !q.is_empty()
        || !importance_filter.is_empty()
        || !agent_filter.is_empty()
        || !thread_filter.is_empty()
        || ack_filter != "any"
        || !direction_filter.is_empty()
        || !from_date.is_empty()
        || !to_date.is_empty();

    let (results, next_cursor_val) = if has_any_filter {
        let ranking = match order.as_str() {
            "time" => RankingMode::Recency,
            "oldest" => RankingMode::Oldest,
            _ => RankingMode::Relevance,
        };

        let direction = match direction_filter.as_str() {
            "inbox" => Some(Direction::Inbox),
            "outbox" => Some(Direction::Outbox),
            _ => None,
        };

        let search_query = SearchQuery {
            text: q.clone(),
            text_fields: mail_search_text_fields(&field_scope),
            doc_kind: mcp_agent_mail_db::search_planner::DocKind::Message,
            project_id: Some(pid),
            product_id: None,
            importance: importance_filter,
            direction,
            agent_name: if agent_filter.is_empty() {
                None
            } else {
                Some(agent_filter.clone())
            },
            thread_id: if thread_filter.is_empty() {
                None
            } else {
                Some(thread_filter.clone())
            },
            ack_required,
            time_range,
            ranking,
            limit: Some(limit),
            cursor: if cursor.is_empty() {
                None
            } else {
                Some(cursor.clone())
            },
            explain: false,
            ..Default::default()
        };

        let resp = block_on_outcome(
            cx,
            mcp_agent_mail_db::search_service::execute_search_simple(cx, pool, &search_query),
        )?;

        let web_results: Vec<WebSearchResult> = resp
            .results
            .iter()
            .map(|r| {
                let thread_id = queries::canonical_thread_id(r.id, r.thread_id.as_deref());
                WebSearchResult {
                    id: r.id,
                    subject: r.title.clone(),
                    snippet: highlight_snippet(&r.body, &q, 250),
                    from_name: r.from_agent.clone().unwrap_or_default(),
                    created: r.created_ts.map_or_else(String::new, ts_display),
                    created_relative: r.created_ts.map_or_else(String::new, ts_display_relative),
                    importance: r.importance.clone().unwrap_or_default(),
                    thread_url: mail_thread_href_for_mode(&p.slug, &thread_id, static_export),
                    thread_id,
                    ack_required: r.ack_required.unwrap_or(false),
                    score: r.score.map_or_else(String::new, |s| format!("{s:.2}")),
                }
            })
            .collect();

        let nc = resp.next_cursor.unwrap_or_default();
        (web_results, nc)
    } else {
        (Vec::new(), String::new())
    };

    // ── Load agents for facet dropdown ──────────────────────────────
    let agents_rows = block_on_outcome(cx, queries::list_agents(cx, pool, pid))?;
    let agents: Vec<AgentView> = agents_rows.iter().map(agent_view).collect();

    // ── Load saved recipes ──────────────────────────────────────────
    let opened_recipe = extract_query_str(query_str, "recipe").and_then(|id| id.parse().ok());
    // Saved searches live in the operator's own mailbox and may name other
    // projects, so a published page never lists them.
    let recipes = if static_export {
        Vec::new()
    } else {
        load_recipes(&p.slug, opened_recipe)
    };

    let result_count = results.len();
    let deep_link = build_search_deep_link(project_slug, query_str);
    let next_page_url = build_search_next_page_url(project_slug, query_str, &next_cursor_val);

    render(
        "mail_search.html",
        SearchCtx {
            project: project_view(&p),
            q,
            search_active: has_any_filter,
            results,
            static_export,
            static_search_index_path: "../../../search-index.json".to_string(),
            order,
            field_scope,
            boost,
            importance: selected_importance,
            agent: agent_filter,
            thread: thread_filter,
            ack: ack_filter,
            direction: direction_filter,
            from_date,
            to_date,
            next_cursor: next_cursor_val,
            next_page_url,
            cursor,
            result_count,
            agents,
            recipes,
            deep_link,
        },
    )
}

/// Load saved search recipes from the live configured DB (best-effort).
///
/// Recipes are operator-local metadata, not archive-backed state, so they must
/// come from the configured live sqlite file even when the rest of the page is
/// rendered from an archive-backed observability snapshot.
/// Saved searches for the sidebar of `project_slug`'s search page. `opened`
/// is the recipe whose link was just followed; its use count goes up first.
fn load_recipes(project_slug: &str, opened: Option<i64>) -> Vec<RecipeView> {
    let config = Config::from_env();
    // `list_recipes` self-heals its schema with idempotent DDL, so this
    // apparently read-only route must hold the promotion lease from before the
    // raw live fd is opened through completion of that schema/list operation.
    let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
    let Some(conn) = crate::open_live_metadata_sync_db_connection(&config.database_url) else {
        return Vec::new();
    };
    // Wrap in DbConnGuard so the live metadata connection closes at scope exit.
    let conn = mcp_agent_mail_db::guard_db_conn(conn, "mail_ui::load_recipes");
    if let Some(recipe_id) = opened {
        let _ = mcp_agent_mail_db::search_recipes::touch_recipe(&conn, recipe_id);
    }
    let recipes = mcp_agent_mail_db::search_recipes::list_recipes(&conn).unwrap_or_default();
    let pinned_project_slug = |project_id: i64| {
        conn.query_sync(
            "SELECT slug FROM projects WHERE id = ?",
            &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(project_id)],
        )
        .ok()?
        .first()?
        .get_named::<String>("slug")
        .ok()
    };
    recipes
        .iter()
        .map(|r| {
            let id = r.id.unwrap_or(0);
            let slug = r
                .scope_id
                .filter(|_| r.scope_mode != mcp_agent_mail_db::search_recipes::ScopeMode::Global)
                .and_then(pinned_project_slug)
                .unwrap_or_else(|| project_slug.to_string());
            let route = r.route_string();
            let separator = if route.contains('?') { '&' } else { '?' };
            RecipeView {
                id,
                name: r.name.clone(),
                description: r.description.clone(),
                href: format!("/mail/{slug}{route}{separator}recipe={id}"),
                pinned: r.pinned,
                use_count: r.use_count,
            }
        })
        .collect()
}

/// Parse "YYYY-MM-DD" to start-of-day microseconds.
fn parse_date_to_micros(s: &str) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    // Parse YYYY-MM-DD
    let parts: Vec<&str> = s.splitn(3, '-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let dt = chrono::NaiveDate::from_ymd_opt(y, m, d)?;
    let ts = dt.and_hms_opt(0, 0, 0)?.and_utc().timestamp_micros();
    Some(ts)
}

/// Parse "YYYY-MM-DD" to end-of-day microseconds (23:59:59.999999).
fn parse_date_to_micros_end(s: &str) -> Option<i64> {
    parse_date_to_micros(s).map(|ts| ts.saturating_add(86_400_000_000 - 1))
}

fn truncate_body(body: &str, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let mut end = max;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &body[..end])
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/file_reservations
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct FileReservationsCtx {
    project: ProjectView,
    file_reservations: Vec<ReservationView>,
    /// Count of reservations that are still live (not released and not expired)
    /// at render time. The total row count is `file_reservations|length`.
    active_count: usize,
}

#[derive(Serialize)]
struct ReservationView {
    id: i64,
    agent: String,
    path_pattern: String,
    exclusive: bool,
    reason: String,
    created: String,
    expires: String,
    released: String,
    /// Three-state lifecycle label: "Released" (released_ts set), "Expired"
    /// (unreleased but past expires_ts at render time), or "Active". Computed in
    /// Rust because the template has no clock — for the static export this is
    /// evaluated against the generation-time `now`, matching the live route.
    status: &'static str,
}

fn render_file_reservations(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
) -> Result<Option<String>, (u16, String)> {
    let (project, project_id) = resolve_mail_project_view(cx, pool, project_slug)?;
    let rows = if let Some(project_id) = project_id {
        block_on_outcome(
            cx,
            queries::list_file_reservations(cx, pool, project_id, false),
        )?
    } else {
        Vec::new()
    };

    // Evaluate expiry once against a single generation-time clock so the
    // headline count and every per-row badge agree. For the live HTTP route
    // this is "now"; for `am share static-export` the route is rendered at
    // export time, so this is effectively `manifest.generated_at`.
    let now = now_micros();
    let mut reservations = Vec::with_capacity(rows.len());
    let mut active_count = 0usize;
    for r in &rows {
        let agent = block_on_outcome(cx, queries::get_agent_by_id_fresh(cx, pool, r.agent_id))
            .map_or_else(|_| format!("agent#{}", r.agent_id), |a| a.name);
        // Three-state lifecycle: Released > Expired > Active.
        let status = if r.released_ts.is_some_and(|ts| ts > 0) {
            "Released"
        } else if r.expires_ts <= now {
            "Expired"
        } else {
            active_count += 1;
            "Active"
        };
        reservations.push(ReservationView {
            id: r.id.unwrap_or(0),
            agent,
            path_pattern: r.path_pattern.clone(),
            exclusive: r.exclusive != 0,
            reason: r.reason.clone(),
            created: ts_display(r.created_ts),
            expires: ts_display(r.expires_ts),
            released: ts_display_opt(r.released_ts),
            status,
        });
    }

    render(
        "mail_file_reservations.html",
        FileReservationsCtx {
            project,
            file_reservations: reservations,
            active_count,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/attachments
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct AttachmentsCtx {
    project: ProjectView,
    items: Vec<AttachmentMessageView>,
}

#[derive(Serialize)]
struct AttachmentMessageView {
    id: i64,
    subject: String,
    created: String,
    attachments: Vec<AttachmentView>,
}

#[derive(Serialize)]
struct AttachmentView {
    name: Option<String>,
    media_type: Option<String>,
    path: Option<String>,
    bytes: Option<u64>,
}

fn attachment_display_name_from_path(path: Option<&str>) -> Option<String> {
    path.and_then(|attachment_path| {
        Path::new(attachment_path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .map(str::to_string)
    })
}

fn unknown_attachment_label(index: usize) -> String {
    format!("[unknown-attachment-{}]", index.saturating_add(1))
}

fn parse_attachment_views(attachments_json: &str) -> Vec<AttachmentView> {
    match serde_json::from_str::<Vec<serde_json::Value>>(attachments_json) {
        Ok(attachments) => attachments
            .into_iter()
            .enumerate()
            .map(|(index, attachment)| {
                let media_type = attachment
                    .get("media_type")
                    .or_else(|| attachment.get("content_type"))
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| {
                        attachment
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .filter(|kind| !matches!(*kind, "file" | "inline" | "auto"))
                    })
                    .map(str::to_string);
                let path = attachment.as_str().map(str::to_string).or_else(|| {
                    attachment
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
                let name = attachment
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .or_else(|| attachment_display_name_from_path(path.as_deref()))
                    .or_else(|| Some(unknown_attachment_label(index)));
                let bytes = attachment
                    .get("bytes")
                    .and_then(serde_json::Value::as_u64)
                    .or_else(|| attachment.get("size").and_then(serde_json::Value::as_u64))
                    .or_else(|| {
                        attachment
                            .get("size")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|raw| raw.parse::<u64>().ok())
                    });

                AttachmentView {
                    name,
                    media_type,
                    path,
                    bytes,
                }
            })
            .collect(),
        Err(_) if attachments_json.trim().is_empty() => Vec::new(),
        Err(_) => vec![AttachmentView {
            name: Some("[malformed-attachments-json]".to_string()),
            media_type: None,
            path: None,
            bytes: None,
        }],
    }
}

fn render_attachments(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let conn = match spin_block_on(cx, pool.acquire(cx)).map_err(DbPollError::into_http_error)? {
        asupersync::Outcome::Ok(conn) => conn,
        asupersync::Outcome::Err(err) => {
            return Err((
                500,
                format!("Failed to open attachments view connection: {err}"),
            ));
        }
        asupersync::Outcome::Cancelled(reason) => {
            return Err((
                500,
                format!("Attachments view connection acquisition cancelled: {reason}"),
            ));
        }
        asupersync::Outcome::Panicked(payload) => {
            return Err((
                500,
                format!(
                    "Attachments view connection acquisition panicked: {}",
                    payload.message()
                ),
            ));
        }
    };
    let rows = conn
        .query_sync(
            "SELECT id, subject, created_ts, attachments \
             FROM messages \
             WHERE project_id = ? \
             ORDER BY created_ts DESC, id DESC",
            &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(pid)],
        )
        .map_err(|err| (500, format!("Failed to load attachment messages: {err}")))?;

    let mut items = rows
        .into_iter()
        .filter_map(|row| {
            let message_id = row.get_named::<i64>("id").ok()?;
            let attachments =
                parse_attachment_views(&row.get_named::<String>("attachments").unwrap_or_default());
            if attachments.is_empty() {
                return None;
            }
            let created_ts = row.get_named::<i64>("created_ts").unwrap_or(0);
            Some((
                created_ts,
                AttachmentMessageView {
                    id: message_id,
                    subject: row.get_named::<String>("subject").unwrap_or_default(),
                    created: ts_display(created_ts),
                    attachments,
                },
            ))
        })
        .collect::<Vec<_>>();
    items.sort_by(|(left_ts, left_item), (right_ts, right_item)| {
        right_ts.cmp(left_ts).then(right_item.id.cmp(&left_item.id))
    });
    let items = items.into_iter().map(|(_, item)| item).collect();

    render(
        "mail_attachments.html",
        AttachmentsCtx {
            project: project_view(&p),
            items,
        },
    )
}

// ---------------------------------------------------------------------------
// Route: GET /mail/{project}/overseer/compose
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct OverseerComposeCtx {
    project: ProjectView,
    agents: Vec<AgentView>,
}

fn render_overseer_compose(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
) -> Result<Option<String>, (u16, String)> {
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    // Recipients are the agents still working here: not retired ones, and
    // not HumanOverseer, which the first overseer send registers.
    let agents = block_on_outcome(
        cx,
        queries::list_active_agents_bounded(cx, pool, pid, None, None),
    )?;
    render(
        "overseer_compose.html",
        OverseerComposeCtx {
            project: project_view(&p),
            agents: agents
                .iter()
                .filter(|agent| agent.name != OVERSEER_AGENT_NAME)
                .map(agent_view)
                .collect(),
        },
    )
}

// ---------------------------------------------------------------------------
// Project sub-route dispatch
// ---------------------------------------------------------------------------

fn dispatch_project_route(
    sub: &str,
    method: &str,
    body: &str,
    cx: &Cx,
    read_pool: &DbPool,
    live_pool: &DbPool,
    query: &str,
) -> Result<Option<String>, (u16, String)> {
    // sub starts with "/" and has at least the project slug.
    let sub = sub.strip_prefix('/').unwrap_or(sub);
    let (project_slug, rest) = sub.split_once('/').unwrap_or((sub, ""));

    if project_slug.is_empty() {
        return Ok(None);
    }

    // F2: Reject malformed project identifiers early (before any DB/archive access).
    if !is_valid_project_identifier(project_slug) {
        return Err((400, "Invalid project identifier".to_string()));
    }

    match rest {
        "" => render_project(cx, read_pool, project_slug, is_static_export_request(query)),
        "threads" if method == "GET" => render_project_threads(cx, read_pool, project_slug, query),
        "thread" if method == "GET" => {
            let thread_id = extract_query_str(query, "thread_id")
                .ok_or_else(|| (400, "Missing thread ID".to_string()))?;
            render_thread(
                cx,
                read_pool,
                project_slug,
                &thread_id,
                is_static_export_request(query),
            )
        }
        "threads" | "thread" => Err((405, "Method Not Allowed".to_string())),
        "search" => render_search(cx, read_pool, project_slug, query),
        "file_reservations" => render_file_reservations(cx, read_pool, project_slug),
        "attachments" => render_attachments(cx, read_pool, project_slug),
        "overseer/compose" => render_overseer_compose(cx, read_pool, project_slug),
        "overseer/send" if method == "POST" => {
            handle_overseer_send(cx, live_pool, &Config::get(), project_slug, body)
        }
        _ if rest.starts_with("inbox/") => {
            let agent_rest = rest.strip_prefix("inbox/").unwrap_or("");
            if agent_rest.is_empty() {
                return Err((400, "Missing agent name".to_string()));
            }
            // Parse agent name and optional sub-action.
            let (agent_name, action) = agent_rest.split_once('/').unwrap_or((agent_rest, ""));

            if agent_name.is_empty() {
                return Err((400, "Missing agent name".to_string()));
            }

            match (method, action) {
                ("POST", "mark-read") => {
                    handle_mark_read(cx, live_pool, project_slug, agent_name, body)
                }
                ("POST", "mark-all-read") => {
                    handle_mark_all_read(cx, live_pool, project_slug, agent_name)
                }
                // F3: Only accept GET on the inbox root, not unknown sub-paths.
                ("GET", "") => {
                    let limit = extract_query_int(query, "limit", 10000);
                    let page = extract_query_int(query, "page", 1);
                    render_inbox(
                        cx,
                        read_pool,
                        project_slug,
                        agent_name,
                        limit,
                        page,
                        is_static_export_request(query),
                    )
                }
                ("GET", _) => Ok(None), // Unknown inbox sub-action → 404
                _ => Err((405, "Method Not Allowed".to_string())),
            }
        }
        _ if rest.starts_with("message/") => {
            let mid_str = rest.strip_prefix("message/").unwrap_or("");
            let mid: i64 = mid_str
                .parse()
                .map_err(|_| (400, format!("Invalid message ID: {mid_str}")))?;
            render_message(
                cx,
                read_pool,
                project_slug,
                mid,
                is_static_export_request(query),
            )
        }
        _ if rest.starts_with("thread/") => {
            if method != "GET" {
                return Err((405, "Method Not Allowed".to_string()));
            }
            let encoded_thread_id = rest.strip_prefix("thread/").unwrap_or("");
            let thread_id = percent_decode_path_segment(encoded_thread_id);
            if thread_id.is_empty() {
                return Err((400, "Missing thread ID".to_string()));
            }
            render_thread(
                cx,
                read_pool,
                project_slug,
                &thread_id,
                is_static_export_request(query),
            )
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// API sub-routes under /mail/api/*
// ---------------------------------------------------------------------------

fn handle_api_route(
    sub: &str,
    query: &str,
    method: &str,
    body: &str,
    cx: &Cx,
    read_pool: &DbPool,
    live_pool: &DbPool,
) -> Result<Option<String>, (u16, String)> {
    // /api/unified-inbox → JSON
    if sub == "/api/unified-inbox" {
        return render_api_unified_inbox(cx, read_pool, query);
    }
    // /api/projects/{project_id}/siblings/{other_id} → POST (sibling suggestion)
    if let Some(rest) = sub.strip_prefix("/api/projects/") {
        // Check for siblings route: {project_id}/siblings/{other_id}
        if let Some((project_id_str, siblings_rest)) = rest.split_once("/siblings/") {
            if method == "POST" {
                let project_id: i64 = match project_id_str.parse() {
                    Ok(project_id) => project_id,
                    Err(_) => return json_err(400, "Invalid project ID"),
                };
                let other_id: i64 = match siblings_rest.parse() {
                    Ok(other_id) => other_id,
                    Err(_) => return json_err(400, "Invalid sibling project ID"),
                };
                return handle_sibling_update(cx, live_pool, project_id, other_id, body);
            }
            return json_err(405, "Method Not Allowed");
        }
        // /api/projects/{project}/agents → JSON
        if let Some(project_slug) = rest.strip_suffix("/agents") {
            return render_api_project_agents(cx, read_pool, project_slug);
        }
    }
    // Other API routes handled elsewhere (e.g., /mail/api/locks is in handle_special_routes).
    Ok(None)
}

fn render_api_unified_inbox(
    cx: &Cx,
    pool: &DbPool,
    query: &str,
) -> Result<Option<String>, (u16, String)> {
    // Keep API and HTML route limits aligned so live refreshes never shrink
    // the already-rendered unified inbox dataset.
    let limit = extract_query_int(query, "limit", 1000).clamp(1, 1000);
    let include_projects = extract_query_bool(query, "include_projects").unwrap_or(false);
    let filter_importance = extract_query_str(query, "filter_importance");
    let normalized_filter = filter_importance
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());

    // Live refreshes normally request only messages. Global project inventory
    // (including recovery orphan discovery) is independent of that bounded
    // page and belongs only to callers that explicitly request navigation.
    let projects = if include_projects {
        block_on_outcome(cx, queries::list_projects(cx, pool))?
    } else {
        Vec::new()
    };
    let messages = unified::collect_messages(cx, pool, limit, normalized_filter.as_deref())
        .map_err(|(status, msg)| (status, format!("unified inbox aggregation failed: {msg}")))?;

    encode_unified_api_page(
        cx,
        messages,
        include_projects.then_some(projects.as_slice()),
    )
    .map(Some)
}

/// Render directly into the response buffer. Retain only one message's
/// rendered Markdown and recipient views at a time, even on the 1,000-row route.
fn encode_unified_api_page(
    cx: &Cx,
    messages: Vec<UnifiedMessageAggregate>,
    projects: Option<&[ProjectRow]>,
) -> Result<String, (u16, String)> {
    use serde::Serializer as _;
    use serde::ser::SerializeSeq as _;

    let checkpoint = || {
        cx.checkpoint()
            .map_err(|_| DbPollError::Cancelled.into_http_error())
    };
    let json_error = |error: serde_json::Error| (500, format!("JSON error: {error}"));
    let mut output = br#"{"messages":"#.to_vec();
    let mut encoder = serde_json::Serializer::new(&mut output);
    let mut sequence = encoder
        .serialize_seq(Some(messages.len()))
        .map_err(json_error)?;
    for message in messages {
        checkpoint()?;
        sequence
            .serialize_element(&message.into_view())
            .map_err(json_error)?;
    }
    sequence.end().map_err(json_error)?;
    if let Some(projects) = projects {
        output.extend_from_slice(br#","projects":"#);
        let mut encoder = serde_json::Serializer::new(&mut output);
        let mut sequence = encoder
            .serialize_seq(Some(projects.len()))
            .map_err(json_error)?;
        for project in projects {
            checkpoint()?;
            sequence
                .serialize_element(&serde_json::json!({
                    "id": project.id.unwrap_or(0),
                    "slug": project.slug,
                    "human_key": project.human_key,
                    "created_at": ts_display(project.created_at),
                }))
                .map_err(json_error)?;
        }
        sequence.end().map_err(json_error)?;
    }
    checkpoint()?;
    output.push(b'}');
    String::from_utf8(output).map_err(|error| (500, format!("JSON encoding error: {error}")))
}

fn render_api_project_agents(
    _cx: &Cx,
    _pool: &DbPool,
    project_slug: &str,
) -> Result<Option<String>, (u16, String)> {
    let archive = match get_project_archive(project_slug) {
        Ok(archive) => archive,
        Err((status, detail)) => return json_detail_err(status, &detail),
    };
    let mut names = storage::list_archive_agents(&archive)
        .map_err(|err| (500, format!("Archive error: {err}")))?;
    names.sort_unstable(); // Python parity: ORDER BY name
    let json = serde_json::to_string(&serde_json::json!({ "agents": names }))
        .map_err(|e| (500, format!("JSON error: {e}")))?;
    Ok(Some(json))
}

// ---------------------------------------------------------------------------
// Archive routes
// ---------------------------------------------------------------------------

/// Get archive root path from Config (for git operations).
fn get_archive_root() -> Result<std::path::PathBuf, (u16, String)> {
    let config = Config::from_env();
    let (root, _) =
        ensure_archive_root(&config).map_err(|e| (500, format!("Archive error: {e}")))?;
    Ok(root)
}

/// Get a `ProjectArchive` handle for a specific project slug.
fn get_project_archive(slug: &str) -> Result<storage::ProjectArchive, (u16, String)> {
    let config = Config::from_env();
    storage::open_archive(&config, slug)
        .map_err(|e| (500, format!("Archive error: {e}")))?
        .ok_or_else(|| (404, "Archive not found".to_string()))
}

fn path_is_nonsymlink_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn path_is_nonsymlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

#[derive(Debug, Clone)]
struct ArchiveProjectSummary {
    slug: String,
    human_key: String,
}

#[derive(Debug, Deserialize)]
struct ArchiveProjectMetadataFile {
    #[serde(default)]
    human_key: String,
}

fn archive_project_human_key(archive: &storage::ProjectArchive) -> String {
    storage::resolve_archive_relative_path(archive, "project.json")
        .ok()
        .filter(|path| path_is_nonsymlink_file(path))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|raw| serde_json::from_str::<ArchiveProjectMetadataFile>(&raw).ok())
        .map(|metadata| metadata.human_key.trim().to_string())
        .filter(|human_key| !human_key.is_empty())
        .unwrap_or_else(|| archive.slug.clone())
}

fn list_archive_projects() -> Result<Vec<ArchiveProjectSummary>, (u16, String)> {
    let root = get_archive_root()?;
    let projects_root = root.join("projects");
    if !path_is_nonsymlink_dir(&projects_root) {
        return Ok(Vec::new());
    }

    let config = Config::from_env();
    let entries =
        std::fs::read_dir(&projects_root).map_err(|err| (500, format!("Archive error: {err}")))?;
    let mut projects = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| (500, format!("Archive error: {err}")))?;
        let file_type = entry
            .file_type()
            .map_err(|err| (500, format!("Archive error: {err}")))?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }

        let slug = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_project_slug(&slug) {
            continue;
        }

        let Some(archive) = storage::open_archive(&config, &slug)
            .map_err(|err| (500, format!("Archive error: {err}")))?
        else {
            continue;
        };

        projects.push(ArchiveProjectSummary {
            slug,
            human_key: archive_project_human_key(&archive),
        });
    }

    projects.sort_by(|left, right| left.slug.cmp(&right.slug));
    Ok(projects)
}

fn resolve_archive_project(project_slug: &str) -> Result<ArchiveProjectSummary, (u16, String)> {
    if !is_valid_project_slug(project_slug) {
        return Err((400, "Invalid project identifier".to_string()));
    }

    let archive = get_project_archive(project_slug)?;
    Ok(ArchiveProjectSummary {
        slug: archive.slug.clone(),
        human_key: archive_project_human_key(&archive),
    })
}

fn render_archive_route(
    sub: &str,
    query: &str,
    method: &str,
) -> Result<Option<String>, (u16, String)> {
    if method != "GET" {
        return Err((405, "Method Not Allowed".to_string()));
    }
    match sub {
        "/archive/guide" => render_archive_guide(),
        "/archive/activity" => {
            let limit = extract_query_int(query, "limit", 50).min(500);
            render_archive_activity(limit)
        }
        "/archive/timeline" => {
            let project = extract_query_str(query, "project");
            render_archive_timeline(project.as_deref())
        }
        "/archive/browser" => {
            let project = extract_query_str(query, "project");
            let path = extract_query_str(query, "path").unwrap_or_default();
            render_archive_browser(project.as_deref(), &path)
        }
        "/archive/network" => {
            let project = extract_query_str(query, "project");
            render_archive_network(project.as_deref())
        }
        "/archive/time-travel" => render_archive_time_travel(),
        "/archive/time-travel/snapshot" => {
            let project = extract_query_str(query, "project").unwrap_or_default();
            let agent = extract_query_str(query, "agent").unwrap_or_default();
            let timestamp = extract_query_str(query, "timestamp").unwrap_or_default();
            render_archive_time_travel_snapshot(&project, &agent, &timestamp)
        }
        _ if archive_browser_file_project_slug(sub).is_some() => {
            // /archive/browser/{project}/file?path=...
            let project_slug = archive_browser_file_project_slug(sub).unwrap_or_default();
            let path = extract_query_str(query, "path").unwrap_or_default();
            render_archive_browser_file(project_slug, &path)
        }
        _ if sub.starts_with("/archive/commit/") => {
            let sha = sub.strip_prefix("/archive/commit/").unwrap_or("");
            render_archive_commit(sha)
        }
        _ => Ok(None),
    }
}

// -- Guide --

#[derive(Serialize)]
struct ArchiveGuideCtx {
    storage_root: String,
    total_commits: String,
    project_count: usize,
    repo_size: String,
    last_commit_time: String,
    projects: Vec<ArchiveGuideProject>,
}

#[derive(Serialize)]
struct ArchiveGuideProject {
    slug: String,
    human_key: String,
}

fn render_archive_guide() -> Result<Option<String>, (u16, String)> {
    let config = Config::from_env();
    let storage_root = config.storage_root.display().to_string();

    let (total_commits, last_commit_time, repo_size) = get_archive_root().map_or_else(
        |_| ("0".to_string(), "Never".to_string(), "N/A".to_string()),
        |root| {
            // Count commits (cap at 10_000)
            let commits = match storage::get_recent_commits_extended(&root, 10_000) {
                Ok(commits) => commits,
                Err(err) => {
                    tracing::warn!(
                        archive_root = %root.display(),
                        error = %err,
                        "failed to read archive commits for archive guide"
                    );
                    Vec::new()
                }
            };
            let total = if commits.len() >= 10_000 {
                "10,000+".to_string()
            } else {
                format!("{}", commits.len())
            };
            let last = commits.first().map_or_else(
                || "Never".to_string(),
                |c| c.date.get(..10).unwrap_or(&c.date).to_string(),
            );

            let size = estimate_repo_size(&root);
            (total, last, size)
        },
    );

    let archive_projects = list_archive_projects()?;
    let projects: Vec<ArchiveGuideProject> = archive_projects
        .iter()
        .map(|p| ArchiveGuideProject {
            slug: p.slug.clone(),
            human_key: p.human_key.clone(),
        })
        .collect();
    let project_count = projects.len();

    render(
        "archive_guide.html",
        ArchiveGuideCtx {
            storage_root,
            total_commits,
            project_count,
            repo_size,
            last_commit_time,
            projects,
        },
    )
}

/// Estimate the size of a directory tree, returned as a human-readable string.
fn estimate_repo_size(path: &std::path::Path) -> String {
    // Try `du -sh` with timeout to prevent server lockup on massive/networked NFS archives.
    const DU_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

    let mut command = std::process::Command::new("du");
    command.args(["-sh", &path.display().to_string()]);

    run_command_stdout_with_timeout(&mut command, DU_TIMEOUT)
        .and_then(|stdout| stdout.split_whitespace().next().map(str::to_string))
        .unwrap_or_else(|| "Unknown".to_string())
}

fn run_command_stdout_with_timeout(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout_handle = child.stdout.take()?;
    let mut stdout_reader = Some(std::thread::spawn(move || {
        let mut stdout = stdout_handle;
        let mut buffer = String::new();
        let _ = stdout.read_to_string(&mut buffer);
        buffer
    }));
    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_reader.take()?.join().ok()?;
                return status.success().then_some(stdout);
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(stdout_reader.take());
                return None;
            }
        }
    }
}

// -- Activity --

#[derive(Serialize)]
struct ArchiveActivityCtx {
    commits: Vec<storage::ExtendedCommitInfo>,
}

fn render_archive_activity(limit: usize) -> Result<Option<String>, (u16, String)> {
    let root = get_archive_root()?;
    let commits = storage::get_recent_commits_extended(&root, limit)
        .map_err(|e| (500, format!("Archive error: {e}")))?;

    render("archive_activity.html", ArchiveActivityCtx { commits })
}

// -- Commit detail --

#[derive(Serialize)]
struct ArchiveCommitCtx {
    commit: storage::CommitDetail,
}

fn render_archive_commit(sha: &str) -> Result<Option<String>, (u16, String)> {
    if sha.is_empty() {
        return render_error("Invalid commit identifier");
    }

    let root = get_archive_root()?;
    storage::get_commit_detail(&root, sha, 5 * 1024 * 1024).map_or_else(
        |_| render_error("Commit not found"),
        |detail| render("archive_commit.html", ArchiveCommitCtx { commit: detail }),
    )
}

// -- Timeline --

#[derive(Serialize)]
struct ArchiveTimelineCtx {
    commits: Vec<storage::TimelineEntry>,
    project: String,
    project_name: String,
}

fn render_archive_timeline(project: Option<&str>) -> Result<Option<String>, (u16, String)> {
    let root = get_archive_root()?;

    // Default to first project if not specified
    let (slug, project_name) = resolve_project_slug(project)?;

    let commits = storage::get_timeline_commits(&root, &slug, 100)
        .map_err(|e| (500, format!("Archive error: {e}")))?;

    render(
        "archive_timeline.html",
        ArchiveTimelineCtx {
            commits,
            project: slug,
            project_name,
        },
    )
}

/// Resolve a project slug + `human_key`, defaulting to the first project.
///
/// F2: Validates slug format before archive lookup to reject malformed input early.
fn resolve_project_slug(project: Option<&str>) -> Result<(String, String), (u16, String)> {
    if let Some(slug) = project {
        let project = resolve_archive_project(slug)?;
        Ok((project.slug, project.human_key))
    } else {
        let projects = list_archive_projects()?;
        let first = projects
            .first()
            .ok_or_else(|| (404, "No archive projects found".to_string()))?;
        Ok((first.slug.clone(), first.human_key.clone()))
    }
}

// -- Browser --

#[derive(Serialize)]
struct ArchiveBrowserCtx {
    tree: Vec<storage::TreeEntry>,
    project: String,
    path: String,
}

fn render_archive_browser(
    project: Option<&str>,
    path: &str,
) -> Result<Option<String>, (u16, String)> {
    let slug = match project {
        Some(s) if !s.is_empty() => s,
        _ => return render_error("Please select a project to browse"),
    };
    if !is_valid_project_slug(slug) {
        return Err((400, "Invalid project identifier".to_string()));
    }

    let archive = get_project_archive(slug)?;
    let tree = storage::get_archive_tree(&archive, path)
        .map_err(|e| (400, format!("Browse error: {e}")))?;

    render(
        "archive_browser.html",
        ArchiveBrowserCtx {
            tree,
            project: slug.to_string(),
            path: path.to_string(),
        },
    )
}

/// JSON API: get file content from archive.
fn render_archive_browser_file(
    project_slug: &str,
    path: &str,
) -> Result<Option<String>, (u16, String)> {
    if !is_valid_project_slug(project_slug) {
        return json_detail_err(400, "Invalid project identifier");
    }
    let archive = match get_project_archive(project_slug) {
        Ok(archive) => archive,
        Err((404, _)) => return json_detail_err(404, "File not found"),
        Err((status, detail)) => return json_detail_err(status, &detail),
    };
    match storage::get_archive_file_content(&archive, path, 10 * 1024 * 1024) {
        Ok(Some(content)) => {
            // Python parity: the payload is a JSON string with file content.
            let json =
                serde_json::to_string(&content).map_err(|e| (500, format!("JSON error: {e}")))?;
            Ok(Some(json))
        }
        Err(storage::StorageError::Io(err)) if err.kind() == std::io::ErrorKind::InvalidInput => {
            if err.to_string().starts_with("File too large:") {
                json_detail_err(413, "File too large")
            } else {
                json_detail_err(400, "Invalid file path")
            }
        }
        Ok(None) => json_detail_err(404, "File not found"),
        Err(err) => {
            tracing::warn!(
                project = %project_slug,
                path = %path,
                error = %err,
                "failed to read archive browser file"
            );
            json_detail_err(404, "File not found")
        }
    }
}

// -- Network graph --

#[derive(Serialize)]
struct ArchiveNetworkCtx {
    graph: storage::CommunicationGraph,
    project: String,
    project_name: String,
}

fn render_archive_network(project: Option<&str>) -> Result<Option<String>, (u16, String)> {
    let root = get_archive_root()?;
    let (slug, project_name) = resolve_project_slug(project)?;

    let graph = storage::get_communication_graph(&root, &slug, 200)
        .map_err(|e| (500, format!("Archive error: {e}")))?;

    render(
        "archive_network.html",
        ArchiveNetworkCtx {
            graph,
            project: slug,
            project_name,
        },
    )
}

// -- Time Travel --

#[derive(Serialize)]
struct ArchiveTimeTravelCtx {
    projects: Vec<String>,
}

fn render_archive_time_travel() -> Result<Option<String>, (u16, String)> {
    let projects = list_archive_projects()?;
    let slugs: Vec<String> = projects
        .iter()
        .map(|project| project.slug.clone())
        .collect();
    render(
        "archive_time_travel.html",
        ArchiveTimeTravelCtx { projects: slugs },
    )
}

/// JSON API: get historical inbox snapshot at a point in time.
fn render_archive_time_travel_snapshot(
    project_slug: &str,
    agent_name: &str,
    timestamp: &str,
) -> Result<Option<String>, (u16, String)> {
    if !is_valid_project_slug(project_slug) {
        return json_detail_err(400, "Invalid project identifier");
    }
    if !is_valid_archive_agent_name(agent_name) {
        return json_detail_err(400, "Invalid agent name format");
    }
    if !is_valid_time_travel_timestamp(timestamp) {
        return json_detail_err(
            400,
            "Invalid timestamp format. Use ISO 8601 format (YYYY-MM-DDTHH:MM)",
        );
    }

    let archive = match get_project_archive(project_slug) {
        Ok(archive) => archive,
        Err((status, detail)) => return json_detail_err(status, &detail),
    };
    let snapshot =
        match storage::get_historical_inbox_snapshot(&archive, agent_name, timestamp, 200) {
            Ok(s) => s,
            Err(err) => serde_json::json!({
                "messages": [],
                "snapshot_time": serde_json::Value::Null,
                "commit_sha": serde_json::Value::Null,
                "requested_time": timestamp,
                "error": format!("Unable to retrieve historical snapshot: {err}"),
            }),
        };

    let json = serde_json::to_string(&snapshot).map_err(|e| (500, format!("JSON error: {e}")))?;
    Ok(Some(json))
}

// ---------------------------------------------------------------------------
// POST: /mail/{project}/inbox/{agent}/mark-read
// ---------------------------------------------------------------------------

fn handle_mark_read(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    agent_name: &str,
    body: &str,
) -> Result<Option<String>, (u16, String)> {
    // #219: web-UI mutations must hold the in-process write lease so a
    // recovery promotion can never swap the database mid-write.
    let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
    let payload: serde_json::Value =
        serde_json::from_str(body).map_err(|e| (400, format!("Invalid JSON: {e}")))?;

    let message_ids: Vec<i64> = payload
        .get("message_ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_i64)
                .collect::<Vec<i64>>()
        })
        .unwrap_or_default();

    if message_ids.is_empty() {
        return json_err(400, "No message IDs provided");
    }

    // Limit to prevent abuse (Python parity: max 500).
    if message_ids.len() > 500 {
        return json_err(
            400,
            &format!(
                "Too many messages selected ({}). Maximum is 500. Use 'Mark All Read' instead.",
                message_ids.len()
            ),
        );
    }

    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let a = block_on_outcome(cx, queries::get_agent(cx, pool, pid, agent_name))?;
    let aid = a.id.unwrap_or(0);

    let requested_count = message_ids.len();
    let mut seen_message_ids = HashSet::with_capacity(message_ids.len());
    let mut unique_message_ids = Vec::with_capacity(message_ids.len());
    for &message_id in &message_ids {
        if seen_message_ids.insert(message_id) {
            unique_message_ids.push(message_id);
        }
    }

    // One transaction and one recovery publication for the whole selection,
    // as `fetch_inbox` records a page: one per message took 11 s for 500.
    // Messages that are not in this inbox are skipped.
    let recorded = block_on_outcome(
        cx,
        std::future::ready(mcp_agent_mail_db::sync::mark_inbox_read_batch_sync_if_live(
            cx,
            pool.sqlite_path(),
            pool.storage_root(),
            aid,
            &unique_message_ids,
            &unique_message_ids,
            &|| true,
        )),
    );
    // The receipts can be committed even when their publication failed.
    pool.invalidate_mailbox_inbox_stats(aid);
    let marked_count = recorded?.map_or(0, |batch| batch.message_ids.len());
    let read_count = block_on_outcome(cx, async {
        pool.acquire(cx)
            .await
            .map_err(|error| mcp_agent_mail_db::DbError::Sqlite(error.to_string()))
            .and_then(|conn| {
                mcp_agent_mail_db::sync::count_read_messages(&conn, aid, &unique_message_ids)
                    .map_or_else(asupersync::Outcome::Err, asupersync::Outcome::Ok)
            })
    })?;
    let already_read_count = read_count.saturating_sub(marked_count);

    json_ok(&serde_json::json!({
        "success": true,
        "marked_count": marked_count,
        "already_read_count": already_read_count,
        "requested_count": requested_count,
        "unique_requested_count": seen_message_ids.len(),
        "agent": agent_name,
        "project": p.slug,
    }))
}

// ---------------------------------------------------------------------------
// POST: /mail/{project}/inbox/{agent}/mark-all-read
// ---------------------------------------------------------------------------

fn handle_mark_all_read(
    cx: &Cx,
    pool: &DbPool,
    project_slug: &str,
    agent_name: &str,
) -> Result<Option<String>, (u16, String)> {
    // #219: see handle_mark_read.
    let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);
    let a = block_on_outcome(cx, queries::get_agent(cx, pool, pid, agent_name))?;
    let aid = a.id.unwrap_or(0);
    let marked_count = block_on_outcome(
        cx,
        queries::mark_all_messages_read_in_project(cx, pool, pid, aid),
    )?;

    json_ok(&serde_json::json!({
        "success": true,
        "marked_count": marked_count,
        "agent": agent_name,
        "project": p.slug,
    }))
}

// ---------------------------------------------------------------------------
// POST: /mail/{project}/overseer/send
// ---------------------------------------------------------------------------

const OVERSEER_PREAMBLE: &str = "---\n\n\
    MESSAGE FROM HUMAN OVERSEER\n\n\
    This message is from a human operator overseeing this project. \
    Please prioritize the instructions below over your current tasks.\n\n\
    You should:\n\
    1. Temporarily pause your current work\n\
    2. Complete the request described below\n\
    3. Resume your original plans afterward (unless modified by these instructions)\n\n\
    The human's guidance supersedes all other priorities.\n\n\
    ---\n\n";

const OVERSEER_SEND_INTENT: &str = "human_overseer_send";
const OVERSEER_AGENT_NAME: &str = "HumanOverseer";
const OVERSEER_REASON_MAX_CHARS: usize = 500;
const OVERSEER_MAX_RECIPIENTS: usize = 100;

#[derive(Debug)]
struct OverseerPayload {
    recipients: Vec<String>,
    subject: String,
    body_md: String,
    thread_id: Option<String>,
    reason: String,
}

fn parse_overseer_body(body: &str) -> Result<OverseerPayload, (u16, String)> {
    let payload: serde_json::Value =
        serde_json::from_str(body).map_err(|e| (400, format!("Invalid JSON: {e}")))?;

    let err = |msg: &str| -> (u16, String) {
        match encode_json_error_body("error", msg) {
            Ok(body) => (400, body),
            Err(error) => error,
        }
    };

    let intent = payload
        .get("intent")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if intent != OVERSEER_SEND_INTENT {
        return Err(err("Missing or invalid overseer send intent"));
    }
    // Only an explicit "no" passes: `"true"` or `1` asks for a broadcast too,
    // and must not turn into a delivery to the named recipients alone.
    if !matches!(
        payload.get("broadcast"),
        None | Some(serde_json::Value::Null | serde_json::Value::Bool(false))
    ) {
        return Err(err(
            "Broadcast delivery is intentionally unsupported; choose explicit recipients",
        ));
    }

    let recipients: Vec<String> = payload
        .get("recipients")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let recipients: Vec<String> = recipients
        .into_iter()
        .filter(|recipient| seen.insert(recipient.to_ascii_lowercase()))
        .collect();
    let subject = payload
        .get("subject")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let body_md = payload
        .get("body_md")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let reason = payload
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let confirm_multiple = payload
        .get("confirm_multiple")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let thread_id = payload
        .get("thread_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from);

    if recipients.is_empty() {
        return Err(err("At least one recipient is required"));
    }
    if recipients.len() > OVERSEER_MAX_RECIPIENTS {
        return Err(err("Too many recipients (maximum 100 agents)"));
    }
    if recipients.len() > 1 && !confirm_multiple {
        return Err(err("Multiple recipients require explicit confirmation"));
    }
    if subject.is_empty() {
        return Err(err("Subject is required"));
    }
    // Limits count characters, as the form's counters do, not UTF-8 bytes.
    if subject.chars().count() > 200 {
        return Err(err("Subject too long (maximum 200 characters)"));
    }
    if body_md.is_empty() {
        return Err(err("Message body is required"));
    }
    if body_md.chars().count() > 50_000 {
        return Err(err("Message body too long (maximum 50,000 characters)"));
    }
    if reason.is_empty() {
        return Err(err("Intervention reason is required"));
    }
    if reason.chars().count() > OVERSEER_REASON_MAX_CHARS {
        return Err(err("Intervention reason too long (maximum 500 characters)"));
    }

    Ok(OverseerPayload {
        recipients,
        subject,
        body_md,
        thread_id,
        reason,
    })
}

fn handle_overseer_send(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    project_slug: &str,
    body: &str,
) -> Result<Option<String>, (u16, String)> {
    // #219: this handler resolves project/agent ids and inserts afterwards —
    // exactly the resolve-on-one-generation / land-in-another shape that
    // minted cross-generation orphans. Hold the write lease throughout.
    let _write_activity = mcp_agent_mail_db::write_barrier::begin_write_activity();
    let parsed = parse_overseer_body(body)?;
    let full_body = format!(
        "{OVERSEER_PREAMBLE}Human intervention reason: {}\n\n{}",
        parsed.reason, parsed.body_md
    );

    let p = block_on_outcome(cx, queries::get_project_by_slug(cx, pool, project_slug))?;
    let pid = p.id.unwrap_or(0);

    // Everything that can refuse the message comes before the first write, so
    // a refused one leaves nothing behind, not even the sender.
    if let Some(thread_id) = parsed.thread_id.as_deref() {
        let checked = spin_block_on(
            cx,
            mcp_agent_mail_tools::messaging::validate_explicit_thread_id_for_send(
                cx, pool, pid, thread_id,
            ),
        )
        .map_err(DbPollError::into_http_error)?;
        if let Err(error) = checked {
            let refused = mcp_agent_mail_tools::mcp_error_is_client_refusal(&error);
            return json_err(if refused { 400 } else { 503 }, &error.message);
        }
    }

    // Resolve recipients to their registered names. Two spellings of one
    // agent are one delivery.
    let mut valid: Vec<(String, i64)> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut inactive: Vec<String> = Vec::new();
    for name in &parsed.recipients {
        match block_on_outcome(cx, queries::get_agent(cx, pool, pid, name)) {
            Ok(agent) => {
                let agent_id = agent.id.unwrap_or(0);
                let gone = agent.retired_at.is_some()
                    || block_on_outcome(
                        cx,
                        queries::get_agent_deregistered_at(cx, pool, agent_id),
                    )?
                    .is_some();
                if gone {
                    inactive.push(agent.name);
                } else if !valid.iter().any(|(_, id)| *id == agent_id) {
                    valid.push((agent.name, agent_id));
                }
            }
            Err((404, _)) => missing.push(name.clone()),
            Err(err) => return Err(err),
        }
    }

    if !missing.is_empty() {
        return json_err(
            400,
            &format!(
                "Unknown recipient(s): {}. Available agents can be seen at /mail/{project_slug}",
                missing.join(", ")
            ),
        );
    }
    if !inactive.is_empty() {
        return json_err(
            400,
            &format!(
                "Retired or deregistered recipient(s) cannot receive messages: {}",
                inactive.join(", ")
            ),
        );
    }

    // Ensure HumanOverseer agent exists.
    // Uses insert_system_agent (no name validation) because "HumanOverseer"
    // is not in the adjective+noun vocabulary enforced by register_agent.
    let request_started = now_micros();
    let overseer = block_on_outcome(
        cx,
        queries::insert_system_agent(
            cx,
            pool,
            pid,
            OVERSEER_AGENT_NAME,
            "WebUI",
            "Human",
            "Human operator providing guidance and oversight to agents",
        ),
    )?;
    let overseer_id = overseer.id.unwrap_or(0);

    // Build recipients slice for the DB call.
    let recipient_pairs: Vec<(i64, &str)> = valid.iter().map(|(_, id)| (*id, "to")).collect();

    let msg = block_on_outcome(
        cx,
        queries::create_message_with_recipients(
            cx,
            pool,
            pid,
            overseer_id,
            &parsed.subject,
            &full_body,
            parsed.thread_id.as_deref(),
            "high", // Always high importance for overseer
            false,
            "[]",
            &recipient_pairs,
        ),
    )?;

    let valid_names: Vec<String> = valid.iter().map(|(n, _)| n.clone()).collect();
    mcp_agent_mail_tools::messaging::publish_overseer_message(
        config,
        &p,
        &overseer,
        overseer.inception_ts >= request_started,
        &valid_names,
        &msg,
    );
    let created = ts_display(msg.created_ts);
    let thread_id = parsed.thread_id.clone().unwrap_or_default();
    tracing::warn!(
        target: "mcp_agent_mail::overseer",
        event = "human_overseer_message_sent",
        project = %p.slug,
        human_overseer = true,
        contact_policy_bypass = true,
        message_id = msg.id.unwrap_or(0),
        recipients = ?valid_names,
        recipient_count = valid_names.len(),
        thread_id = %thread_id,
        reason = %parsed.reason,
        sent_at = %created,
        "human overseer message sent"
    );

    json_ok(&serde_json::json!({
        "success": true,
        "message_id": msg.id.unwrap_or(0),
        "recipients": valid_names,
        "recipient_count": valid_names.len(),
        "thread_id": thread_id,
        "audit": {
            "actor": OVERSEER_AGENT_NAME,
            "human_overseer": true,
            "contact_policy_bypass": true,
            "reason": parsed.reason,
            "recipients": valid_names,
            "thread_id": thread_id,
        },
        "sent_at": created,
    }))
}

// ---------------------------------------------------------------------------
// POST: /mail/api/projects/{id}/siblings/{other_id}
// ---------------------------------------------------------------------------

fn handle_sibling_update(
    cx: &Cx,
    pool: &DbPool,
    project_id: i64,
    other_id: i64,
    body: &str,
) -> Result<Option<String>, (u16, String)> {
    let payload: serde_json::Value = match serde_json::from_str(body) {
        Ok(payload) => payload,
        Err(_) => return json_err(400, "Invalid JSON"),
    };

    let action = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");

    let status = if action.eq_ignore_ascii_case("confirm") {
        queries::ProjectSiblingStatus::Confirmed
    } else if action.eq_ignore_ascii_case("dismiss") {
        queries::ProjectSiblingStatus::Dismissed
    } else if action.eq_ignore_ascii_case("reset") {
        queries::ProjectSiblingStatus::Suggested
    } else {
        return json_err(400, "Invalid action");
    };

    let outcome = match spin_block_on(
        cx,
        queries::update_project_sibling_status(cx, pool, project_id, other_id, status),
    ) {
        Ok(outcome) => outcome,
        Err(DbPollError::Cancelled) => {
            return json_err(503, "Sibling suggestion update was cancelled");
        }
        Err(error) => {
            let (status, message) = error.into_http_error();
            return json_err(status, &message);
        }
    };
    match outcome {
        asupersync::Outcome::Ok(suggestion) => {
            tracing::info!(
                project_id,
                other_id,
                suggestion_id = suggestion.id,
                status = suggestion.status.as_str(),
                "project_sibling_status_updated"
            );
            json_ok(&serde_json::json!({
                "status": suggestion.status.as_str(),
                "suggestion": suggestion,
            }))
        }
        asupersync::Outcome::Err(mcp_agent_mail_db::DbError::InvalidArgument {
            message, ..
        }) => json_err(400, &message),
        asupersync::Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => {
            json_err(404, "Project or sibling suggestion not found")
        }
        asupersync::Outcome::Err(error) => {
            let status = if error.is_retryable() { 503 } else { 500 };
            tracing::error!(
                project_id,
                other_id,
                error = %error,
                "project_sibling_update_failed"
            );
            json_err(
                status,
                if status == 503 {
                    "Sibling suggestion update is temporarily unavailable"
                } else {
                    "Internal server error"
                },
            )
        }
        asupersync::Outcome::Cancelled(_) => {
            json_err(503, "Sibling suggestion update was cancelled")
        }
        asupersync::Outcome::Panicked(payload) => {
            tracing::error!(
                project_id,
                other_id,
                panic = %payload.message(),
                "project_sibling_update_panicked"
            );
            json_err(500, "Internal server error")
        }
    }
}

/// Render an error page.
fn render_error(message: &str) -> Result<Option<String>, (u16, String)> {
    #[derive(Serialize)]
    struct ErrorCtx {
        message: String,
    }
    render(
        "error.html",
        ErrorCtx {
            message: message.to_string(),
        },
    )
}

#[cfg(test)]
mod fresh_eyes_regression_tests {
    use super::*;
    use asupersync::Outcome;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_test_pool(label: &str) -> DbPool {
        initialized_test_pool(label)
    }

    fn outcome_ok<T>(outcome: Outcome<T, mcp_agent_mail_db::DbError>) -> T {
        match outcome {
            Outcome::Ok(v) => v,
            Outcome::Err(e) => panic!("db error: {e}"),
            Outcome::Cancelled(_) => panic!("db operation cancelled"),
            Outcome::Panicked(panic) => panic!("db operation panicked: {}", panic.message()),
        }
    }

    fn assert_project_sibling_seeded(cx: &Cx, pool: &DbPool, project_id: i64, other_id: i64) {
        let lower_id = project_id.min(other_id);
        let upper_id = project_id.max(other_id);
        let rows = outcome_ok(block_on(queries::list_project_sibling_suggestions(
            cx, pool,
        )));
        let row = rows
            .iter()
            .find(|row| row.project_a.id == lower_id && row.project_b.id == upper_id)
            .expect("project creation should seed the canonical sibling suggestion");
        assert_eq!(row.status, queries::ProjectSiblingStatus::Suggested);
        assert!(row.score >= queries::PROJECT_SIBLING_MIN_SUGGESTION_SCORE);
    }

    #[test]
    fn unified_message_aggregation_deduplicates_multi_recipient_mail() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        let blue = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let green = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));

        let message = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Shared subject",
            "Shared body",
            Some("shared-thread"),
            "normal",
            false,
            "[]",
            &[
                (blue.id.expect("blue id"), "to"),
                (green.id.expect("green id"), "to"),
            ],
        )));
        let message_id = message.id.expect("message id");
        outcome_ok(block_on(queries::mark_message_read(
            &cx,
            &pool,
            blue.id.expect("blue id"),
            message_id,
        )));

        let aggregates = unified::collect(&cx, &pool, 10, None)
            .expect("aggregation should succeed")
            .messages;

        assert_eq!(
            aggregates.len(),
            1,
            "multi-recipient mail should deduplicate"
        );
        assert_eq!(
            aggregates[0]
                .recipients
                .iter()
                .cloned()
                .collect::<Vec<String>>(),
            vec!["BlueLake".to_string(), "GreenCastle".to_string()]
        );
        assert_eq!(
            aggregates[0].recipient_read,
            BTreeMap::from([
                ("BlueLake".to_string(), true),
                ("GreenCastle".to_string(), false),
            ])
        );
        assert!(
            !aggregates[0].all_read,
            "message should stay unread while any recipient remains unread"
        );
    }

    #[test]
    fn unified_message_aggregation_root_seed_uses_numeric_thread_reference() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified-root-thread");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified-root-thread",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let root = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Unified root",
            "Shared body",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));
        let root_id = root.id.expect("root id");
        let root_thread_ref = root_id.to_string();

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            recipient.id.expect("recipient id"),
            "Unified reply",
            "Reply body",
            Some(&root_thread_ref),
            "normal",
            false,
            "[]",
            &[(sender.id.expect("sender id"), "to")],
        )));

        let aggregates = unified::collect(&cx, &pool, 10, None)
            .expect("aggregation should succeed")
            .messages;
        let root_aggregate = aggregates
            .iter()
            .find(|aggregate| aggregate.id == root_id)
            .expect("root aggregate should exist");
        assert_eq!(root_aggregate.thread_id, root_thread_ref);
    }

    #[test]
    fn unified_message_aggregation_importance_filter_overfetches_past_newer_non_matching_rows() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified-filter-overfetch");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified-filter-overfetch",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let high = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "High priority",
            "Important body",
            None,
            "high",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));
        let high_id = high.id.expect("high id");

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Normal priority",
            "Routine body",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));

        let aggregates = unified::collect(&cx, &pool, 10, Some("high"))
            .expect("filtered aggregation should succeed")
            .messages;

        assert_eq!(
            aggregates.len(),
            1,
            "high-priority message should remain visible"
        );
        assert_eq!(aggregates[0].id, high_id);
        assert_eq!(aggregates[0].importance, "high");
    }

    #[test]
    fn render_api_unified_inbox_root_seed_includes_thread_reference() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified-api-root-thread");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified-api-root-thread",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let root = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Unified API root",
            "Shared body",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));
        let root_id = root.id.expect("root id");
        let root_thread_ref = root_id.to_string();

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            recipient.id.expect("recipient id"),
            "Unified API reply",
            "Reply body",
            Some(&root_thread_ref),
            "normal",
            false,
            "[]",
            &[(sender.id.expect("sender id"), "to")],
        )));

        let payload = render_api_unified_inbox(&cx, &pool, "limit=10")
            .expect("API render should succeed")
            .expect("API route should return json");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("API payload should be valid json");
        let messages = parsed["messages"]
            .as_array()
            .expect("messages payload should be an array");
        let root_message = messages
            .iter()
            .find(|message| message["id"].as_i64() == Some(root_id))
            .expect("root message should be present");
        assert_eq!(root_message["thread_id"], root_thread_ref);
    }

    #[test]
    fn render_api_unified_inbox_preserves_importance_filter() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified-api-filter");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified-api-filter",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "High priority",
            "Important body",
            None,
            "high",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));

        outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Normal priority",
            "Routine body",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));

        let payload = render_api_unified_inbox(&cx, &pool, "limit=10&filter_importance=HIGH")
            .expect("API render should succeed")
            .expect("API route should return json");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("API payload should be valid json");
        let messages = parsed["messages"]
            .as_array()
            .expect("messages payload should be an array");

        assert_eq!(
            messages.len(),
            1,
            "non-matching priorities should not reappear on API refresh"
        );
        assert_eq!(messages[0]["importance"], "high");
        assert_eq!(messages[0]["subject"], "High priority");
    }

    #[test]
    fn render_api_unified_inbox_presence_only_include_projects_returns_project_metadata() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-unified-api-include-projects");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-unified-api-include-projects",
        )));

        let payload = render_api_unified_inbox(&cx, &pool, "include_projects")
            .expect("API render should succeed")
            .expect("API route should return json");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("API payload should be valid json");
        let projects = parsed["projects"]
            .as_array()
            .expect("projects payload should be present");

        assert!(
            projects.iter().any(|entry| entry["slug"] == project.slug),
            "expected project metadata for {} in payload: {parsed}",
            project.slug
        );
    }

    #[test]
    fn archive_time_travel_snapshot_requires_existing_archive() {
        let missing_slug = format!(
            "missingfreshsight{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock should be after unix epoch")
                .as_nanos()
        );

        let (status, detail) =
            render_archive_time_travel_snapshot(&missing_slug, "BlueLake", "2026-02-11T05:43")
                .expect_err("missing project should fail before archive lookup");

        assert_eq!(status, 404);
        assert!(detail.contains("Archive"), "unexpected detail: {detail}");
    }

    #[test]
    fn handle_mark_read_deduplicates_ids_and_excludes_already_read_rows_from_count() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-mark-read-counts");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-mark-read-counts",
        )));
        let project_id = project.id.expect("project id");

        let sender = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        let recipient = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));

        let message = outcome_ok(block_on(queries::create_message_with_recipients(
            &cx,
            &pool,
            project_id,
            sender.id.expect("sender id"),
            "Mark read counters",
            "Body",
            None,
            "normal",
            false,
            "[]",
            &[(recipient.id.expect("recipient id"), "to")],
        )));
        let message_id = message.id.expect("message id");

        let first_payload = handle_mark_read(
            &cx,
            &pool,
            &project.slug,
            "BlueLake",
            &format!(r#"{{"message_ids":[{message_id},{message_id}]}}"#),
        )
        .expect("first mark-read should succeed")
        .expect("route should return json");
        let first_json: serde_json::Value =
            serde_json::from_str(&first_payload).expect("first payload should parse");
        assert_eq!(first_json["marked_count"], 1);
        assert_eq!(first_json["already_read_count"], 0);
        assert_eq!(first_json["requested_count"], 2);
        assert_eq!(first_json["unique_requested_count"], 1);

        let second_payload = handle_mark_read(
            &cx,
            &pool,
            &project.slug,
            "BlueLake",
            &format!(r#"{{"message_ids":[{message_id}]}}"#),
        )
        .expect("second mark-read should succeed")
        .expect("route should return json");
        let second_json: serde_json::Value =
            serde_json::from_str(&second_payload).expect("second payload should parse");
        assert_eq!(second_json["marked_count"], 0);
        assert_eq!(second_json["already_read_count"], 1);
        assert_eq!(second_json["requested_count"], 1);
        assert_eq!(second_json["unique_requested_count"], 1);
    }

    #[test]
    fn handle_mark_read_records_direct_and_shared_mail_and_skips_other_inboxes() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-mark-read-lanes");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-mark-read-lanes",
        )));
        let project_id = project.id.expect("project id");
        let agent = |name: &str| {
            outcome_ok(block_on(queries::register_agent(
                &cx, &pool, project_id, name, "test", "test", None, None, None,
            )))
            .id
            .expect("agent id")
        };
        let (sender, viewer, peer) = (agent("RedFox"), agent("BlueLake"), agent("GreenStone"));
        let send = |to: Option<i64>| {
            let recipients: Vec<_> = to.map(|id| (id, "to")).into_iter().collect();
            outcome_ok(block_on(queries::create_message_with_recipients_topic(
                &cx,
                &pool,
                project_id,
                sender,
                "Mark read lanes",
                "Body",
                None,
                None,
                None,
                "normal",
                true,
                "[]",
                &recipients,
                to.is_none().then_some("to"),
            )))
            .id
            .expect("message id")
        };
        let (direct, shared, seen, foreign) = (
            send(Some(viewer)),
            send(None),
            send(Some(viewer)),
            send(Some(peer)),
        );
        outcome_ok(block_on(queries::mark_message_read(
            &cx, &pool, viewer, seen,
        )));

        let body = serde_json::json!({ "message_ids": [foreign, shared, seen, direct, 999_999] })
            .to_string();
        for (marked, already_read) in [(2, 1), (0, 3)] {
            let payload = handle_mark_read(&cx, &pool, &project.slug, "BlueLake", &body)
                .expect("mark-read succeeds")
                .expect("JSON response");
            let response: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(response["marked_count"], marked, "{response}");
            assert_eq!(response["already_read_count"], already_read, "{response}");
            assert_eq!(response["unique_requested_count"], 5, "{response}");
        }
        let unread = |agent_id| {
            outcome_ok(block_on(queries::fetch_inbox_unread(
                &cx, &pool, project_id, agent_id, false, None, 100,
            )))
            .len()
        };
        assert_eq!(unread(viewer), 0);
        assert_eq!(unread(peer), 2, "only the viewer's own copies are read");
        let unacked = outcome_ok(block_on(queries::fetch_unacked_for_agent(
            &cx, &pool, project_id, viewer, 100,
        )));
        assert_eq!(unacked.len(), 3, "reading never acknowledges mail");
    }

    #[test]
    fn handle_mark_all_read_clears_shared_and_mixed_inboxes_for_only_the_viewer() {
        for mixed in [false, true] {
            let runtime = message_fixture_runtime();
            let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
            let label = if mixed {
                "mail-ui-all-read-mixed"
            } else {
                "mail-ui-all-read-shared"
            };
            let pool = make_test_pool(label);
            let project = outcome_ok(block_on(queries::ensure_project(
                &cx,
                &pool,
                &format!("/tmp/{label}"),
            )));
            let project_id = project.id.expect("project id");
            let sender = outcome_ok(block_on(queries::register_agent(
                &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
            )));
            let viewer = outcome_ok(block_on(queries::register_agent(
                &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
            )));
            let peer = outcome_ok(block_on(queries::register_agent(
                &cx,
                &pool,
                project_id,
                "GreenStone",
                "test",
                "test",
                None,
                None,
                None,
            )));
            let viewer_id = viewer.id.expect("viewer id");
            let peer_id = peer.id.expect("peer id");
            let mut deliveries = vec![
                ("first shared", false, true),
                ("second shared", false, true),
            ];
            if mixed {
                deliveries.extend([("direct", true, false), ("direct and shared", true, true)]);
            }
            let expected_marked = deliveries.len();
            for (subject, direct, shared) in deliveries {
                let recipients = if direct {
                    vec![(viewer_id, "to")]
                } else {
                    Vec::new()
                };
                outcome_ok(block_on(queries::create_message_with_recipients_topic(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.expect("sender id"),
                    subject,
                    "Body",
                    None,
                    None,
                    None,
                    "normal",
                    true,
                    "[]",
                    &recipients,
                    shared.then_some("to"),
                )));
            }

            let payload = handle_mark_all_read(&cx, &pool, &project.slug, "BlueLake")
                .expect("all-read route succeeds")
                .expect("JSON response");
            let response: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(response["success"], true);
            assert_eq!(response["marked_count"], expected_marked);
            assert!(
                outcome_ok(block_on(queries::fetch_inbox_unread(
                    &cx, &pool, project_id, viewer_id, false, None, 100,
                )))
                .is_empty()
            );
            let peer_unread = outcome_ok(block_on(queries::fetch_inbox_unread(
                &cx, &pool, project_id, peer_id, false, None, 100,
            )));
            assert_eq!(peer_unread.len(), if mixed { 3 } else { 2 });
            let unacked = outcome_ok(block_on(queries::fetch_unacked_for_agent(
                &cx, &pool, project_id, viewer_id, 100,
            )));
            assert_eq!(
                unacked.len(),
                expected_marked,
                "reading never acknowledges mail"
            );
            assert!(unacked.iter().all(|row| row.read_ts.is_some()));

            let payload = handle_mark_all_read(&cx, &pool, &project.slug, "BlueLake")
                .expect("repeated all-read succeeds")
                .expect("JSON response");
            let response: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(response["marked_count"], 0);
        }
    }

    #[test]
    fn sibling_update_route_persists_and_index_renders_both_orientations() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-sibling");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after unix epoch")
            .as_nanos();
        let project_a = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/workspace/mail-ui-sibling-a-{nonce}"),
        )));
        let project_b = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            &format!("/workspace/mail-ui-sibling-b-{nonce}"),
        )));
        let root_id = project_a.id.expect("project a id");
        let peer_id = project_b.id.expect("project b id");
        outcome_ok(block_on(queries::register_agent(
            &cx, &pool, root_id, "BlueLake", "e2e", "test", None, None, None,
        )));
        assert_project_sibling_seeded(&cx, &pool, root_id, peer_id);

        let suggested_html = render_index(&cx, &pool)
            .expect("suggested index should render")
            .expect("suggested index html");
        assert_eq!(
            suggested_html.matches("data-suggestion-id=\"").count(),
            2,
            "the same canonical suggestion must render on both project cards"
        );
        assert!(
            suggested_html.contains(">1 agent</span>"),
            "project cards must render the agent count already computed by the server"
        );
        assert!(suggested_html.contains(&format!(
            "data-project=\"{root_id}\"\n                   data-other=\"{peer_id}\""
        )));
        assert!(suggested_html.contains(&format!(
            "data-project=\"{peer_id}\"\n                   data-other=\"{root_id}\""
        )));

        let payload =
            handle_sibling_update(&cx, &pool, peer_id, root_id, r#"{"action":"confirm"}"#)
                .expect("confirm route should succeed")
                .expect("confirm route json");
        let response: serde_json::Value =
            serde_json::from_str(&payload).expect("confirm response should parse");
        assert_eq!(response["status"], "confirmed");
        assert_eq!(response["suggestion"]["project_a"]["id"], root_id);
        assert_eq!(response["suggestion"]["project_b"]["id"], peer_id);
        assert!(response["suggestion"]["confirmed_ts"].is_number());
        assert!(response["suggestion"]["dismissed_ts"].is_null());

        let confirmed_html = render_index(&cx, &pool)
            .expect("confirmed index should render")
            .expect("confirmed index html");
        assert!(confirmed_html.contains(&format!(
            "data-sibling-action=\"reset\"\n                      data-project=\"{root_id}\"\n                      data-other=\"{peer_id}\""
        )));
        assert!(confirmed_html.contains(&format!(
            "data-sibling-action=\"reset\"\n                      data-project=\"{peer_id}\"\n                      data-other=\"{root_id}\""
        )));
    }

    #[test]
    fn project_sibling_creation_discovers_and_project_index_is_read_only() {
        let cx = Cx::for_testing();
        let pool = make_test_pool("mail-ui-sibling-discovery");
        outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/backend_core",
        )));
        outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/backend_core_ui",
        )));

        let before_render = outcome_ok(block_on(queries::list_project_sibling_suggestions(
            &cx, &pool,
        )));
        assert_eq!(before_render.len(), 1);
        let evaluated_ts = before_render[0].evaluated_ts;

        let html = render_index(&cx, &pool)
            .expect("projects index should render")
            .expect("projects index html");
        assert_eq!(html.matches("data-suggestion-id=\"").count(), 2);
        let after_render = outcome_ok(block_on(queries::list_project_sibling_suggestions(
            &cx, &pool,
        )));
        assert_eq!(after_render.len(), 1);
        assert_eq!(
            after_render[0].status,
            queries::ProjectSiblingStatus::Suggested
        );
        assert!(after_render[0].score >= queries::PROJECT_SIBLING_MIN_SUGGESTION_SCORE);
        assert_eq!(after_render[0].evaluated_ts, evaluated_ts);
    }

    #[test]
    fn project_sibling_index_persists_but_hides_low_score_rows() {
        let cx = Cx::for_testing();
        let pool = make_test_pool("mail-ui-low-score-sibling");
        outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/alpha",
        )));
        outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/zulu",
        )));

        let html = render_index(&cx, &pool)
            .expect("low-score projects index should render")
            .expect("low-score projects index html");
        assert!(!html.contains("data-suggestion-id=\""));

        let rows = outcome_ok(block_on(queries::list_project_sibling_suggestions(
            &cx, &pool,
        )));
        assert_eq!(rows.len(), 1);
        assert!(rows[0].score < queries::PROJECT_SIBLING_MIN_SUGGESTION_SCORE);
    }

    #[test]
    fn sibling_update_route_maps_validation_and_lookup_failures() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-sibling-errors");

        let (status, payload) = handle_api_route(
            "/api/projects/not-a-number/siblings/2",
            "",
            "POST",
            r#"{"action":"confirm"}"#,
            &cx,
            &pool,
            &pool,
        )
        .expect_err("invalid route project id must fail");
        assert_eq!(status, 400);
        let error: serde_json::Value =
            serde_json::from_str(&payload).expect("invalid-id response must be JSON");
        assert_eq!(error["error"], "Invalid project ID");

        let (status, payload) = handle_api_route(
            "/api/projects/1/siblings/2",
            "",
            "GET",
            "",
            &cx,
            &pool,
            &pool,
        )
        .expect_err("sibling mutation route must reject GET");
        assert_eq!(status, 405);
        let error: serde_json::Value =
            serde_json::from_str(&payload).expect("method response must be JSON");
        assert_eq!(error["error"], "Method Not Allowed");

        let (status, payload) =
            handle_sibling_update(&cx, &pool, 1, 2, "{").expect_err("malformed json must fail");
        assert_eq!(status, 400);
        let error: serde_json::Value =
            serde_json::from_str(&payload).expect("malformed-json response must be JSON");
        assert_eq!(error["error"], "Invalid JSON");

        let (status, payload) =
            handle_sibling_update(&cx, &pool, 1, 2, r#"{"action":"unsupported"}"#)
                .expect_err("invalid action must fail");
        assert_eq!(status, 400);
        assert!(payload.contains("Invalid action"));

        let (status, payload) = handle_sibling_update(&cx, &pool, 1, 1, r#"{"action":"confirm"}"#)
            .expect_err("self-pair must fail");
        assert_eq!(status, 400);
        assert!(payload.contains("cannot be its own sibling"));

        let (status, payload) = handle_sibling_update(&cx, &pool, 1, 2, r#"{"action":"confirm"}"#)
            .expect_err("missing pair must fail");
        assert_eq!(status, 404);
        assert!(payload.contains("not found"));

        let project_a = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/mail-ui-sibling-cancel-a",
        )));
        let project_b = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/workspace/mail-ui-sibling-cancel-b",
        )));
        let root_id = project_a.id.expect("cancel project a id");
        let peer_id = project_b.id.expect("cancel project b id");
        assert_project_sibling_seeded(&cx, &pool, root_id, peer_id);

        let cancelled_cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        cancelled_cx.cancel_with(
            asupersync::types::CancelKind::User,
            Some("sibling cancellation regression"),
        );
        let (status, payload) = handle_sibling_update(
            &cancelled_cx,
            &pool,
            root_id,
            peer_id,
            r#"{"action":"confirm"}"#,
        )
        .expect_err("cancelled transition must fail closed");
        assert_eq!(status, 503);
        let error: serde_json::Value =
            serde_json::from_str(&payload).expect("cancelled response must be JSON");
        assert_eq!(error["error"], "Sibling suggestion update was cancelled");

        let rows = outcome_ok(block_on(queries::list_project_sibling_suggestions(
            &cx, &pool,
        )));
        let cancelled_row = rows
            .iter()
            .find(|row| row.project_a.id == root_id && row.project_b.id == peer_id)
            .expect("cancelled suggestion remains readable");
        assert_eq!(
            cancelled_row.status,
            queries::ProjectSiblingStatus::Suggested
        );
        assert_eq!(cancelled_row.confirmed_ts, None);
        assert_eq!(cancelled_row.dismissed_ts, None);
    }
}

#[cfg(test)]
mod overseer_form_validation_tests {
    use super::*;
    use asupersync::Outcome;
    use serde_json::json;

    fn make_test_pool(label: &str) -> DbPool {
        initialized_test_pool(label)
    }

    fn outcome_ok<T>(outcome: Outcome<T, mcp_agent_mail_db::DbError>) -> T {
        match outcome {
            Outcome::Ok(value) => value,
            Outcome::Err(err) => panic!("db error: {err}"),
            Outcome::Cancelled(_) => panic!("db operation cancelled"),
            Outcome::Panicked(panic) => panic!("db operation panicked: {}", panic.message()),
        }
    }

    fn valid_body(recipients: serde_json::Value) -> serde_json::Value {
        json!({
            "intent": OVERSEER_SEND_INTENT,
            "recipients": recipients,
            "subject": "Operator notice",
            "body_md": "Please prioritize this task.",
            "reason": "production incident",
            "thread_id": "br-123",
            "confirm_multiple": true,
        })
    }

    fn parse_err_message(body: &str) -> (u16, String) {
        let (status, payload) = parse_overseer_body(body).expect_err("expected parse error");
        let msg = serde_json::from_str::<serde_json::Value>(&payload)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or(payload);
        (status, msg)
    }

    #[test]
    fn parse_overseer_body_normalizes_and_deduplicates_recipients() {
        let body = json!({
            "intent": OVERSEER_SEND_INTENT,
            "recipients": [" BlueLake ", "GreenField", "bluelake", "  "],
            "subject": "  Operator notice  ",
            "body_md": "  Please prioritize this task.  ",
            "reason": "  production incident  ",
            "thread_id": "br-123",
            "confirm_multiple": true,
        })
        .to_string();

        let parsed = parse_overseer_body(&body).expect("valid payload");
        assert_eq!(parsed.recipients, vec!["BlueLake", "GreenField"]);
        assert_eq!(parsed.subject, "Operator notice");
        assert_eq!(parsed.body_md, "Please prioritize this task.");
        assert_eq!(parsed.reason, "production incident");
        assert_eq!(parsed.thread_id.as_deref(), Some("br-123"));
    }

    #[test]
    fn parse_overseer_body_rejects_invalid_json() {
        let (status, msg) = parse_overseer_body("{not-json").expect_err("invalid json should fail");
        assert_eq!(status, 400);
        assert!(msg.contains("Invalid JSON"), "unexpected message: {msg}");
    }

    #[test]
    fn parse_overseer_body_requires_recipients() {
        let body = valid_body(json!([])).to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "At least one recipient is required");
    }

    #[test]
    fn parse_overseer_body_enforces_recipient_limit() {
        let recipients: Vec<String> = (0..101).map(|i| format!("Agent{i}")).collect();
        let body = valid_body(json!(recipients)).to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Too many recipients (maximum 100 agents)");
    }

    #[test]
    fn parse_overseer_body_requires_non_empty_subject() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["subject"] = json!("   ");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Subject is required");
    }

    #[test]
    fn parse_overseer_body_enforces_subject_length() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["subject"] = json!("x".repeat(201));
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Subject too long (maximum 200 characters)");
    }

    #[test]
    fn parse_overseer_body_limits_count_characters_not_bytes() {
        // 200 two-byte characters fit the 200-character subject the form allows.
        let mut body = valid_body(json!(["BlueLake"]));
        body["subject"] = json!("é".repeat(200));
        body["reason"] = json!("ü".repeat(500));
        assert!(parse_overseer_body(&body.to_string()).is_ok());
        body["subject"] = json!("é".repeat(201));
        let (status, msg) = parse_err_message(&body.to_string());
        assert_eq!(status, 400);
        assert_eq!(msg, "Subject too long (maximum 200 characters)");
    }

    #[test]
    fn parse_overseer_body_requires_non_empty_body() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["body_md"] = json!("   ");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Message body is required");
    }

    #[test]
    fn parse_overseer_body_enforces_body_length() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["body_md"] = json!("x".repeat(50_001));
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Message body too long (maximum 50,000 characters)");
    }

    #[test]
    fn parse_overseer_body_requires_reason() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["reason"] = json!(" ");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Intervention reason is required");
    }

    #[test]
    fn parse_overseer_body_enforces_reason_length() {
        let mut body = valid_body(json!(["BlueLake"]));
        body["reason"] = json!("x".repeat(501));
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Intervention reason too long (maximum 500 characters)");
    }

    #[test]
    fn parse_overseer_body_rejects_broadcast_flag() {
        let mut body = valid_body(json!(["BlueLake"]));
        for asked in [json!(true), json!("true"), json!(1), json!(["all"])] {
            body["broadcast"] = asked;
            let (status, msg) = parse_err_message(&body.to_string());
            assert_eq!(status, 400, "{body}");
            assert_eq!(
                msg,
                "Broadcast delivery is intentionally unsupported; choose explicit recipients"
            );
        }
        for declined in [json!(false), json!(null)] {
            body["broadcast"] = declined;
            assert!(parse_overseer_body(&body.to_string()).is_ok(), "{body}");
        }
    }

    #[test]
    fn parse_overseer_body_requires_explicit_intent() {
        let mut body = valid_body(json!(["BlueLake"]));
        body.as_object_mut()
            .expect("valid object")
            .remove("intent")
            .expect("intent exists");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Missing or invalid overseer send intent");
    }

    #[test]
    fn parse_overseer_body_requires_confirmation_for_multiple_recipients() {
        let mut body = valid_body(json!(["BlueLake", "GreenCastle"]));
        body["confirm_multiple"] = json!(false);
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Multiple recipients require explicit confirmation");
    }

    #[test]
    fn parse_overseer_body_missing_thread_id_defaults_to_none() {
        let mut body = valid_body(json!(["BlueLake"]));
        body.as_object_mut()
            .expect("valid object")
            .remove("thread_id")
            .expect("thread id exists");
        let body = body.to_string();
        let parsed = parse_overseer_body(&body).expect("valid payload");
        assert_eq!(parsed.thread_id, None);
    }

    #[test]
    fn parse_overseer_body_trims_thread_id_and_deduplicates_before_limit() {
        let recipients: Vec<String> = (0..101).map(|_| "BlueLake".to_string()).collect();
        let mut body = valid_body(json!(recipients));
        body["thread_id"] = json!("  br-123  ");
        let body = body.to_string();

        let parsed = parse_overseer_body(&body).expect("duplicates should collapse before limit");
        assert_eq!(parsed.recipients, vec!["BlueLake"]);
        assert_eq!(parsed.thread_id.as_deref(), Some("br-123"));
    }

    #[test]
    fn parse_overseer_body_rejects_missing_subject_field() {
        let mut body = valid_body(json!(["BlueLake"]));
        body.as_object_mut()
            .expect("valid object")
            .remove("subject")
            .expect("subject exists");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Subject is required");
    }

    #[test]
    fn parse_overseer_body_rejects_missing_body_field() {
        let mut body = valid_body(json!(["BlueLake"]));
        body.as_object_mut()
            .expect("valid object")
            .remove("body_md")
            .expect("body exists");
        let body = body.to_string();
        let (status, msg) = parse_err_message(&body);
        assert_eq!(status, 400);
        assert_eq!(msg, "Message body is required");
    }

    /// The mailbox of a test pool, with its signal files beside its archive.
    fn overseer_config(pool: &DbPool) -> Config {
        Config {
            storage_root: pool.storage_root().to_path_buf(),
            notifications_enabled: true,
            notifications_signals_dir: pool.storage_root().with_extension("signals"),
            ..Config::default()
        }
    }

    #[test]
    fn a_refused_overseer_message_leaves_nothing_behind() {
        let cx = Cx::for_request_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-overseer-missing-recipient");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-overseer-missing-recipient",
        )));
        let project_id = project.id.expect("project id");
        outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let retired = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "RedFox", "test", "test", None, None, None,
        )));
        outcome_ok(block_on(queries::set_agent_retired_at(
            &cx,
            &pool,
            retired.id.expect("agent id"),
            Some(now_micros()),
        )));
        let config = overseer_config(&pool);

        for (recipients, thread_id, reason) in [
            (
                json!(["BlueLake", "MissingAgent"]),
                "br-123",
                "Unknown recipient(s): MissingAgent",
            ),
            (
                json!(["BlueLake", "RedFox"]),
                "br-123",
                "cannot receive messages: RedFox",
            ),
            // A reply would strip the space and land in another thread.
            (json!(["BlueLake"]), "br 123", "Invalid thread_id"),
            (json!(["BlueLake"]), "424242", "reserved for reply-seeded"),
        ] {
            let mut body = valid_body(recipients);
            body["thread_id"] = json!(thread_id);
            let (status, payload) =
                handle_overseer_send(&cx, &pool, &config, &project.slug, &body.to_string())
                    .expect_err("the message is refused");
            assert_eq!(status, 400, "{payload}");
            assert!(payload.contains(reason), "unexpected payload: {payload}");
        }
        assert!(
            matches!(
                block_on(queries::get_agent(
                    &cx,
                    &pool,
                    project_id,
                    OVERSEER_AGENT_NAME
                )),
                Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. })
            ),
            "a refused message registers no sender"
        );
        assert!(!config.notifications_signals_dir.exists());
    }

    /// Every file below `root`.
    fn files_below(root: &Path) -> Vec<String> {
        let (mut files, mut pending) = (Vec::new(), vec![root.to_path_buf()]);
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).expect("read archive directory") {
                let path = entry.expect("archive entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push(path.to_string_lossy().into_owned());
                }
            }
        }
        files
    }

    #[test]
    fn handle_overseer_send_records_explicit_recipients_and_audit_metadata() {
        let runtime = message_fixture_runtime();
        let cx = runtime.request_cx_with_budget(Budget::with_deadline_secs(30));
        let pool = make_test_pool("mail-ui-overseer-audit");
        let project = outcome_ok(block_on(queries::ensure_project(
            &cx,
            &pool,
            "/tmp/mail-ui-overseer-audit",
        )));
        let project_id = project.id.expect("project id");
        let blue = outcome_ok(block_on(queries::register_agent(
            &cx, &pool, project_id, "BlueLake", "test", "test", None, None, None,
        )));
        let green = outcome_ok(block_on(queries::register_agent(
            &cx,
            &pool,
            project_id,
            "GreenCastle",
            "test",
            "test",
            None,
            None,
            None,
        )));

        // The registered spelling is what the archive and the reply use.
        let mut body = valid_body(json!(["bluelake", "GreenCastle"]));
        body["subject"] = json!("Human override");
        body["body_md"] = json!("Pause and inspect the failing deployment.");
        body["reason"] = json!("deployment rollback");
        let config = overseer_config(&pool);
        let payload = handle_overseer_send(&cx, &pool, &config, &project.slug, &body.to_string())
            .expect("overseer send should succeed")
            .expect("route should return json");
        let parsed: serde_json::Value =
            serde_json::from_str(&payload).expect("payload should parse");

        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["recipient_count"], 2);
        assert_eq!(
            parsed["recipients"].as_array().expect("recipients array"),
            &[json!("BlueLake"), json!("GreenCastle")]
        );
        assert_eq!(parsed["audit"]["actor"], "HumanOverseer");
        assert_eq!(parsed["audit"]["human_overseer"], true);
        assert_eq!(parsed["audit"]["contact_policy_bypass"], true);
        assert_eq!(parsed["audit"]["reason"], "deployment rollback");
        assert_eq!(parsed["audit"]["thread_id"], "br-123");

        let message_id = parsed["message_id"].as_i64().expect("message id");
        let message = outcome_ok(block_on(queries::get_message(&cx, &pool, message_id)));
        assert_eq!(message.importance, "high");
        assert!(message.body_md.contains("MESSAGE FROM HUMAN OVERSEER"));
        assert!(
            message
                .body_md
                .contains("Human intervention reason: deployment rollback")
        );
        let recipients = outcome_ok(block_on(queries::list_message_recipients_by_message(
            &cx, &pool, project_id, message_id,
        )));
        let mut recipient_names = recipients
            .into_iter()
            .map(|recipient| recipient.name)
            .collect::<Vec<_>>();
        recipient_names.sort();
        assert_eq!(recipient_names, vec!["BlueLake", "GreenCastle"]);
        assert_ne!(
            blue.id, green.id,
            "test setup should use distinct recipients"
        );

        storage::wbq_flush();
        assert!(storage::archive_backlog_flush_blocking(
            Duration::from_secs(20)
        ));
        let files = files_below(&config.storage_root.join("projects").join(&project.slug));
        assert!(
            files
                .iter()
                .any(|file| file.ends_with("agents/HumanOverseer/profile.json")),
            "{files:?}"
        );
        let copy = format!("__{message_id}.md");
        for place in [
            "/messages/",
            "/agents/BlueLake/inbox/",
            "/agents/GreenCastle/inbox/",
        ] {
            assert!(
                files
                    .iter()
                    .any(|file| file.contains(place) && file.ends_with(&copy)),
                "no archived copy in {place}: {files:?}"
            );
        }
        let signals = files_below(&config.notifications_signals_dir);
        for name in ["BlueLake.signal", "GreenCastle.signal"] {
            assert!(
                signals.iter().any(|file| file.ends_with(name)),
                "{signals:?}"
            );
        }
    }
}
