// Note: unsafe required for env::set_var in Rust 2024.
#![allow(unsafe_code)]

use asupersync::Cx;
use asupersync::runtime::RuntimeBuilder;
use fastmcp::McpError;
use fastmcp::prelude::McpContext;
use mcp_agent_mail_tools::{ensure_project, register_agent, whois};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

fn test_lock() -> &'static Mutex<()> {
    crate::process_env_lock()
}
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct EnvGuard {
    previous: Vec<(String, Option<String>)>,
    _temp_dir: TempDir,
}

impl EnvGuard {
    fn new() -> Self {
        crate::settle_shared_storage();
        let temp_dir = tempfile::TempDir::new().expect("create isolated error parity tempdir");
        let db_path = temp_dir.path().join("error_code_parity.sqlite3");
        let db_url = format!("sqlite://{}", db_path.display());
        let storage_root = temp_dir.path().join("archive");
        std::fs::create_dir_all(&storage_root).expect("create isolated error parity archive root");

        let vars = vec![
            ("DATABASE_URL".to_string(), db_url),
            (
                "STORAGE_ROOT".to_string(),
                storage_root.to_string_lossy().into_owned(),
            ),
            (
                "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS".to_string(),
                "3600".to_string(),
            ),
            ("AM_SEARCH_ENGINE".to_string(), "legacy".to_string()),
            (
                "AM_ALLOW_EPHEMERAL_PROJECT_ROOTS".to_string(),
                "1".to_string(),
            ),
            ("TOOLS_FILTER_ENABLED".to_string(), "0".to_string()),
            ("TOOLS_FILTER_PROFILE".to_string(), "full".to_string()),
            (
                "AGENT_NAME_ENFORCEMENT_MODE".to_string(),
                "coerce".to_string(),
            ),
        ];

        let mut previous = Vec::new();
        for (key, value) in vars {
            previous.push((key.clone(), std::env::var(&key).ok()));
            unsafe {
                std::env::set_var(key, value);
            }
        }
        mcp_agent_mail_core::Config::reset_cached();

        Self {
            previous,
            _temp_dir: temp_dir,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        crate::drain_shared_storage();
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => unsafe {
                    std::env::set_var(key, value);
                },
                None => unsafe {
                    std::env::remove_var(key);
                },
            }
        }
        mcp_agent_mail_core::Config::reset_cached();
    }
}

const PLACEHOLDER_PATTERNS: &[&str] = &[
    "YOUR_PROJECT",
    "YOUR_PROJECT_PATH",
    "YOUR_PROJECT_KEY",
    "PLACEHOLDER",
    "<PROJECT>",
    "{PROJECT}",
    "$PROJECT",
];

fn unique_suffix() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let time_component = u64::try_from(micros).unwrap_or(u64::MAX);
    time_component.wrapping_add(TEST_COUNTER.fetch_add(1, Ordering::Relaxed))
}

fn run_serial_async<F, Fut, T>(f: F) -> T
where
    F: FnOnce(Cx) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let _lock = test_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _env = EnvGuard::new();
    let cx = Cx::for_testing();
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    rt.block_on(f(cx))
}

fn collect_legacy_error_codes_from_source(source: &str, out: &mut BTreeSet<String>) {
    let needle = "legacy_tool_error(";
    let mut start = 0usize;
    while let Some(rel) = source[start..].find(needle) {
        let call_start = start + rel + needle.len();
        let mut cursor = call_start;
        for ch in source[call_start..].chars() {
            if ch.is_whitespace() {
                cursor += ch.len_utf8();
                continue;
            }
            if ch == '"' {
                cursor += 1;
                if let Some(end_quote) = source[cursor..].find('"') {
                    let candidate = &source[cursor..cursor + end_quote];
                    if candidate
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    {
                        out.insert(candidate.to_string());
                    }
                }
            }
            break;
        }
        start = call_start;
    }
}

fn collect_declared_error_codes() -> BTreeSet<String> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tool_src = root.join("../mcp-agent-mail-tools/src");
    let files = [
        "build_slots.rs",
        "contacts.rs",
        "identity.rs",
        "lib.rs",
        "macros.rs",
        "messaging.rs",
        "products.rs",
        "reservations.rs",
        "search.rs",
    ];

    let mut codes = BTreeSet::new();
    for file in &files {
        let path = tool_src.join(file);
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
        collect_legacy_error_codes_from_source(&content, &mut codes);
        // CONTACT_BLOCKED is emitted via a dedicated payload helper.
        if content.contains("\"type\": \"CONTACT_BLOCKED\"") {
            codes.insert("CONTACT_BLOCKED".to_string());
        }
    }
    codes
}

fn error_object(err: &McpError, scenario: &str) -> serde_json::Map<String, Value> {
    err.data
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|root| root.get("error"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| panic!("{scenario}: expected root.error object payload"))
}

fn assert_error_envelope(
    err: &McpError,
    scenario: &str,
    expected_type: &str,
    expected_recoverable: bool,
) -> serde_json::Map<String, Value> {
    let payload = error_object(err, scenario);
    let keys: BTreeSet<String> = payload.keys().cloned().collect();
    let expected_keys: BTreeSet<String> = ["data", "message", "recoverable", "type"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(
        keys, expected_keys,
        "{scenario}: payload keys mismatch; expected {expected_keys:?}, got {keys:?}"
    );
    assert_eq!(
        payload.get("type").and_then(Value::as_str),
        Some(expected_type),
        "{scenario}: error.type mismatch"
    );
    assert_eq!(
        payload.get("recoverable").and_then(Value::as_bool),
        Some(expected_recoverable),
        "{scenario}: error.recoverable mismatch"
    );
    assert_eq!(
        payload.get("message").and_then(Value::as_str),
        Some(err.message.as_str()),
        "{scenario}: top-level message should match payload error.message"
    );
    payload
}

fn extract_slug_from_ensure_project_response(project_json: &str) -> String {
    let value: Value =
        serde_json::from_str(project_json).expect("ensure_project should return valid JSON");
    // ProjectWithIdentityResponse uses #[serde(flatten)] on identity,
    // so slug is at top level, not under "identity".
    value
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[test]
fn error_code_catalog_is_stable() {
    let actual = collect_declared_error_codes();
    let expected: BTreeSet<String> = [
        "ACK_INTENT_WRITE_FAILED",
        // GH#255 lifecycle tools (retire/unretire/deregister) refuse with
        // typed codes so agents never mistake a retired identity for a typo.
        "AGENT_DEREGISTERED",
        "AGENT_NOT_FOUND",
        "AGENT_RETIRED",
        "ARCHIVE_ERROR",
        "AUTHENTICATION_REQUIRED",
        "BROADCAST_DISABLED",
        // Build-slot acquisition distinguishes contention from invalid
        // persisted state; both retain the common typed error envelope.
        "BUILD_SLOT_BUSY",
        "BUILD_SLOT_STATE_INVALID",
        "CONFIGURATION_ERROR",
        "CONFLICT",
        "CONTACT_BLOCKED",
        "CONTACT_REQUIRED",
        // br-kp1in.15: send_message refuses a recipient that exists only in
        // another project instead of minting a same-name local placeholder.
        "CROSS_PROJECT_RECIPIENT",
        "CURSOR_AHEAD",
        "CURSOR_EXPIRED",
        "DATABASE_CORRUPTION",
        "DATABASE_ERROR",
        "DATABASE_POOL_EXHAUSTED",
        "DISK_FULL",
        "DURABILITY_DEGRADED",
        "EMPTY_AGENT_NAME",
        "EMPTY_MODEL",
        "EMPTY_PATHS",
        "EMPTY_PROGRAM",
        "FEATURE_DISABLED",
        "IDENTITY_NOT_FOUND",
        "INCONSISTENT_STATE",
        "INVALID_AGENT_NAME",
        "INVALID_ARGUMENT",
        "INVALID_LIMIT",
        "INVALID_PATH",
        "INVALID_PATHS",
        "INVALID_PATH_PATTERN",
        "INVALID_PROJECT_KEY",
        "INVALID_THREAD_ID",
        "INVALID_TIMESTAMP",
        // GH#310 caller tmux server: a present-but-malformed
        // `tmux_socket_path` argument is a typed argument refusal.
        "INVALID_TMUX_SOCKET_PATH",
        // GH#259 durable message topics: malformed `topic` values are a
        // typed argument refusal.
        "INVALID_TOPIC",
        "MALFORMED_ACTIVE_RESERVATION",
        "MISSING_FIELD",
        "MISSING_PANE_ID",
        "NOT_FOUND",
        "PATH_TOO_LONG",
        "PAYLOAD_TOO_LARGE",
        // #404: a new link to a product whose row is gone is refused for good,
        // typed so agents do not retry it as a transient database error.
        "PRODUCT_DELETED",
        "RECIPIENT_NOT_FOUND",
        // GH#404: a committed receipt whose recovery-state publication
        // failed must not claim archive-only recovery is complete.
        "RECOVERY_STATE_UNAVAILABLE",
        "RELEASE_INTENT_WRITE_FAILED",
        "RESERVATION_ACTIVE",
        // fdece065: acquire and renew fail closed when the guard-visible
        // archive artifact cannot be confirmed after the DB lease committed.
        "RESERVATION_ARCHIVE_UNAVAILABLE",
        "RESERVATION_SNAPSHOT_TOO_LARGE",
        "RESOURCE_BUSY",
        "SENDER_TOKEN_MISMATCH",
        "SENDER_TOKEN_REQUIRED",
        "SENDER_TOKEN_UNAVAILABLE",
        // 8ede5ec7: a session bound to an agent incarnation that has since
        // changed is refused with a typed code instead of a generic argument
        // error.
        "SESSION_IDENTITY_MISMATCH",
        "SNAPSHOT_TIMEOUT",
        "SUSPICIOUS_PATTERN",
        "TOO_MANY_PATHS",
        "TYPE_ERROR",
        "UNHANDLED_EXCEPTION",
        "UNRESOLVED_RESERVATION_HOLDER",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    eprintln!(
        "Error code parity catalog: expected_count={}, actual_count={}",
        expected.len(),
        actual.len()
    );
    assert_eq!(
        actual, expected,
        "Declared legacy error-code set drifted from parity baseline"
    );
}

#[test]
fn validation_and_lookup_errors_have_expected_envelope_shape() {
    run_serial_async(|cx| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        let project_key = format!("/tmp/error-code-parity-{}", unique_suffix());
        let scenario_prefix = "validation_lookup_envelope";

        eprintln!("[{scenario_prefix}] scenario=relative_human_key_invalid_argument start");
        let relative_project_err = ensure_project(&ctx, "relative/path".to_string(), None)
            .await
            .expect_err("relative path must fail");
        let payload = assert_error_envelope(
            &relative_project_err,
            "relative_human_key_invalid_argument",
            "INVALID_ARGUMENT",
            true,
        );
        assert_eq!(
            payload
                .get("data")
                .and_then(Value::as_object)
                .and_then(|d| d.get("field"))
                .and_then(Value::as_str),
            Some("human_key"),
            "relative_human_key_invalid_argument: expected data.field=human_key"
        );

        ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project should succeed");

        eprintln!("[{scenario_prefix}] scenario=empty_program start");
        let empty_program_err = register_agent(
            &ctx,
            project_key.clone(),
            String::new(),
            "gpt-5".to_string(),
            Some("BlueLake".to_string()),
            Some("error code parity".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("empty program must fail");
        assert_error_envelope(&empty_program_err, "empty_program", "EMPTY_PROGRAM", true);

        eprintln!("[{scenario_prefix}] scenario=empty_model start");
        let empty_model_err = register_agent(
            &ctx,
            project_key.clone(),
            "codex-cli".to_string(),
            String::new(),
            Some("BlueLake".to_string()),
            Some("error code parity".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("empty model must fail");
        assert_error_envelope(&empty_model_err, "empty_model", "EMPTY_MODEL", true);

        eprintln!("[{scenario_prefix}] scenario=empty_project_key start");
        let empty_project_key_err =
            whois(&ctx, "   ".to_string(), "BlueLake".to_string(), None, None)
                .await
                .expect_err("empty project key must fail");
        assert_error_envelope(
            &empty_project_key_err,
            "empty_project_key",
            "INVALID_ARGUMENT",
            true,
        );
    });
}

#[test]
fn placeholder_patterns_emit_configuration_error_with_detected_placeholder() {
    run_serial_async(|cx| async move {
        let ctx = McpContext::new(cx.clone(), 1);

        for placeholder in PLACEHOLDER_PATTERNS {
            eprintln!("[placeholder_detection] scenario=placeholder_{placeholder} start");
            let err = whois(
                &ctx,
                (*placeholder).to_string(),
                "BlueLake".to_string(),
                None,
                None,
            )
            .await
            .expect_err("placeholder project key must fail");
            let payload =
                assert_error_envelope(&err, "placeholder_detection", "CONFIGURATION_ERROR", true);
            let data = payload
                .get("data")
                .and_then(Value::as_object)
                .expect("placeholder_detection: expected error.data object");
            assert_eq!(
                data.get("detected_placeholder").and_then(Value::as_str),
                Some(*placeholder),
                "placeholder_detection: detected_placeholder mismatch"
            );
        }
    });
}

#[test]
fn project_not_found_with_suggestions_has_expected_shape() {
    run_serial_async(|cx| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        let base = format!("/tmp/error-parity-project-alpha-{}", unique_suffix());

        let project_json = ensure_project(&ctx, base.clone(), None)
            .await
            .expect("ensure_project should succeed");
        let slug = extract_slug_from_ensure_project_response(&project_json);
        let typo = format!("{slug}-x");

        eprintln!("[not_found_suggestions] scenario=project_typo key={typo}");
        let err = whois(&ctx, typo, "BlueLake".to_string(), None, None)
            .await
            .expect_err("project typo should fail with NOT_FOUND");
        let payload = assert_error_envelope(
            &err,
            "project_not_found_with_suggestions",
            "NOT_FOUND",
            true,
        );
        assert!(
            err.message.contains("Did you mean:"),
            "project_not_found_with_suggestions: message should include Did you mean"
        );

        let data = payload
            .get("data")
            .and_then(Value::as_object)
            .expect("project_not_found_with_suggestions: expected error.data object");
        let suggestions = data
            .get("suggestions")
            .and_then(Value::as_array)
            .expect("project_not_found_with_suggestions: expected suggestions array");
        assert!(
            !suggestions.is_empty(),
            "project_not_found_with_suggestions: expected at least one suggestion"
        );
        for item in suggestions {
            let suggestion = item
                .as_object()
                .expect("project_not_found_with_suggestions: suggestion must be object");
            let score = suggestion
                .get("score")
                .and_then(Value::as_f64)
                .expect("project_not_found_with_suggestions: suggestion.score should be numeric");
            let two_decimal_steps = score * 100.0;
            assert!(
                (two_decimal_steps.round() - two_decimal_steps).abs() < f64::EPSILON,
                "project_not_found_with_suggestions: expected score rounded to 2 decimals, got {score}"
            );
            assert!(
                suggestion.get("slug").and_then(Value::as_str).is_some(),
                "project_not_found_with_suggestions: suggestion.slug missing"
            );
            assert!(
                suggestion
                    .get("human_key")
                    .and_then(Value::as_str)
                    .is_some(),
                "project_not_found_with_suggestions: suggestion.human_key missing"
            );
        }
    });
}

#[test]
fn not_found_without_suggestions_and_missing_agent_have_expected_payload_fields() {
    run_serial_async(|cx| async move {
        let ctx = McpContext::new(cx.clone(), 1);
        let project_key = format!("/tmp/error-parity-agent-{}", unique_suffix());
        let random_key = format!("qzxw-unrelated-project-{}", unique_suffix());

        let project_json = ensure_project(&ctx, project_key.clone(), None)
            .await
            .expect("ensure_project should succeed");
        let project_slug = extract_slug_from_ensure_project_response(&project_json);
        register_agent(
            &ctx,
            project_key.clone(),
            "codex-cli".to_string(),
            "gpt-5".to_string(),
            Some("BlueLake".to_string()),
            Some("error code parity".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("register_agent should succeed");

        eprintln!("[not_found_without_suggestions] scenario=unrelated_project");
        let unrelated_project_err =
            whois(&ctx, random_key.clone(), "BlueLake".to_string(), None, None)
                .await
                .expect_err("unrelated project should fail");
        let payload = assert_error_envelope(
            &unrelated_project_err,
            "project_without_suggestions",
            "NOT_FOUND",
            true,
        );
        // Message may contain "no similar projects exist" OR "Did you mean"
        // depending on whether the shared test DB has fuzzy matches.
        let msg = &unrelated_project_err.message;
        assert!(
            msg.contains("not found"),
            "project_without_suggestions: message should include 'not found', got: {msg}"
        );
        let data = payload
            .get("data")
            .and_then(Value::as_object)
            .expect("project_without_suggestions: expected error.data object");
        assert_eq!(
            data.get("identifier").and_then(Value::as_str),
            Some(random_key.as_str()),
            "project_without_suggestions: expected data.identifier to match missing identifier"
        );

        eprintln!("[not_found_without_suggestions] scenario=missing_agent");
        let missing_agent_err = whois(
            &ctx,
            project_key.clone(),
            "UnknownAgent".to_string(),
            None,
            None,
        )
        .await
        .expect_err("missing agent should fail");
        let payload =
            assert_error_envelope(&missing_agent_err, "missing_agent", "AGENT_NOT_FOUND", true);
        let data = payload
            .get("data")
            .and_then(Value::as_object)
            .expect("missing_agent: expected error.data object");
        assert_eq!(
            data.get("agent_name").and_then(Value::as_str),
            Some("UnknownAgent"),
            "missing_agent: expected data.agent_name=UnknownAgent"
        );
        assert_eq!(
            data.get("project").and_then(Value::as_str),
            Some(project_slug.as_str()),
            "missing_agent: expected data.project to match resolved slug"
        );
    });
}
