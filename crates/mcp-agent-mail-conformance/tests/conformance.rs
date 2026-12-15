// Integration scenarios are long and quote user-facing strings by design;
// these pedantic style lints add nothing in a test harness.
#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::case_sensitive_file_extension_comparisons,
    clippy::match_wildcard_for_single_variants,
    clippy::literal_string_with_formatting_args
)]
// Note: unsafe required for env::set_var in Rust 2024
#![allow(unsafe_code)]

use fastmcp::legacy_2024::{LegacyContent, LegacyResourceContent};
use fastmcp::{Budget, CallToolParams, Cx, ListToolsParams, McpContext, ReadResourceParams};
use fastmcp_core::SessionState;
use mcp_agent_mail_conformance::{Case, ExpectedError, Fixtures, Normalize};
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, TestCaseError, TestRunner};
use serde::Deserialize;
use serde_json::Value;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

// Cargo unifies the feature choices of the server and the CLI dev dependency.
// Check the database actually linked into this test, including workspace runs.
#[cfg(any(feature = "portable", feature = "default"))]
#[test]
fn conformance_uses_selected_search_tier() {
    assert_eq!(
        mcp_agent_mail_db::search_service::SEMANTIC_TIER_COMPILED,
        cfg!(feature = "default"),
        "a portable-only run must exercise lexical search, and defaults must retain hybrid"
    );
}

/// Auto-increment ID field names that are non-deterministic across test runs.
///
/// Includes both a row's own `id` and foreign keys that REFERENCE an
/// autoincrement id (`message_id`, `reply_to` → messages.id; `sender_id`
/// → agents.id). agents.id and messages.id are global `AUTOINCREMENT`
/// counters, so when the fixture cases replay sequentially in a shared DB
/// the concrete value an agent/message lands on depends on how many were
/// created in earlier cases — it diverges from the value the Python
/// reference happened to record. Sender ATTRIBUTION is still verified via
/// the human-readable `from`/`sender_name` field, so nulling `sender_id`
/// loses no semantic coverage (mirrors how `id` is already nulled).
const AUTO_INCREMENT_ID_KEYS: &[&str] = &["id", "message_id", "reply_to", "sender_id"];
const TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS: &str = "3600";
const TEST_SEARCH_ENGINE: &str = "legacy";
const RUST_NATIVE_FIXTURE_DIR: &str = "tests/conformance/fixtures/rust_native";
const SUPPLEMENTAL_COMPATIBILITY_TOOLS: &[&str] = &["fetch_topic"];
const LEGACY_FIXTURE_REPO_INSTALL_PATH: &str = "/tmp/agent-mail-fixtures/repo_install";
const LEGACY_FIXTURE_REPO_UNINSTALL_PATH: &str = "/tmp/agent-mail-fixtures/repo_uninstall";

/// Tests in this file mutate process-wide environment variables (Rust has no per-test env isolation).
/// The Rust test harness runs tests in parallel by default, so serialize any env mutations and
/// `Config::from_env()` calls to avoid flakey cross-test races.
fn env_lock() -> &'static Mutex<()> {
    crate::process_env_lock()
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn conformance_fixture_root() -> PathBuf {
    crate_root().join("tests/conformance/fixtures")
}

/// The Python capture resolved this relative identity against its checkout.
/// Relocate only the expected path-derived values; keep every returned field
/// under comparison, including the complete slug and the UID digest.
fn relocate_identity_fixture(uri: &str, mut expected: Value) -> Value {
    if uri != "resource://identity/abs-path-backend" {
        return expected;
    }
    assert_eq!(
        expected["human_key"], "/data/projects/mcp_agent_mail_rust/abs-path-backend",
        "the relocation must match the recorded fixture origin"
    );
    let manifest_dir = crate_root();
    let workspace = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("conformance crate must be inside the workspace crates directory");
    let path = workspace.join("abs-path-backend");
    let path = path.to_str().expect("fixture workspace must be UTF-8");
    let slug = path
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    let digest = <sha1::Sha1 as sha1::Digest>::digest(path.as_bytes());
    let mut uid = String::with_capacity(20);
    for &byte in &digest[..10] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        uid.push(char::from(HEX[usize::from(byte >> 4)]));
        uid.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    expected["human_key"] = Value::String(path.to_string());
    expected["slug"] = Value::String(slug);
    expected["project_uid"] = Value::String(uid);
    expected
}

/// Apply only the intentional directory differences to the frozen Python
/// expectation. Keep the complete policy record and compare tools in order.
fn rust_directory_expectation(mut expected: Value) -> Value {
    let clusters = &mut expected["clusters"];
    assert_eq!(clusters[1]["name"], "Identity & Directory");
    assert_eq!(clusters[3]["name"], "Contact Governance");
    assert_eq!(clusters[6]["name"], "Workflow Macros");
    let policy = clusters[1]["tools"]
        .as_array_mut()
        .expect("recorded identity tools")
        .pop()
        .expect("recorded policy tool");
    assert_eq!(policy["name"], "set_contact_policy");
    clusters[3]["tools"]
        .as_array_mut()
        .expect("recorded contact tools")
        .push(policy);

    // All four examples opt out of credential output. The legacy registration
    // example creates a fresh identity, and ThreadHelper fails name validation.
    for (cluster, index, name) in [
        (1, 0, "register_agent"),
        (1, 1, "create_agent_identity"),
        (6, 0, "macro_start_session"),
        (6, 1, "macro_prepare_thread"),
    ] {
        let tool = &mut clusters[cluster]["tools"][index];
        assert_eq!(tool["name"], name);
        let example = &mut tool["usage_examples"][0];
        if name == "register_agent" {
            assert_eq!(example["hint"], "Resume persona");
            example["hint"] = Value::from("Register privately");
        }
        let sample = example["sample"]
            .as_str()
            .and_then(|sample| sample.strip_suffix(')'))
            .expect("recorded call example");
        let call = if name == "macro_prepare_thread" {
            let prefix = sample
                .strip_suffix("agent_name='ThreadHelper'")
                .expect("recorded invalid agent name");
            format!("{prefix}agent_name='GreenCastle'")
        } else {
            sample.to_owned()
        };
        example["sample"] = Value::String(format!("{call}, return_registration_token=false)"));
    }
    expected
}

/// Recursively null out auto-increment integer ID fields in a JSON value.
/// This handles the fact that fixture cases run sequentially in a shared DB,
/// so auto-increment IDs depend on execution order.
fn null_auto_increment_ids(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if AUTO_INCREMENT_ID_KEYS.contains(&key.as_str()) && val.is_number() {
                    *val = Value::Null;
                } else {
                    null_auto_increment_ids(val);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                null_auto_increment_ids(item);
            }
        }
        _ => {}
    }
}

/// For tooling/directory-like resources with "clusters" → "tools" arrays,
/// filter the actual response to only include tools whose names appear in
/// the expected output. This handles tools added after fixture generation.
///
/// Tool entries may also grow Rust-only examples after the Python fixture was
/// generated. Keep fixture parity focused on the examples Python knows about by
/// matching `usage_examples` on their stable `hint` labels.
fn align_cluster_tools(actual: &mut Value, expected: &Value) {
    let Some(expected_clusters) = expected.get("clusters").and_then(|c| c.as_array()) else {
        return;
    };
    let Some(actual_clusters) = actual.get_mut("clusters").and_then(|c| c.as_array_mut()) else {
        return;
    };

    // Collect all tool names from expected
    let mut expected_tool_names: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for cluster in expected_clusters {
        if let Some(tools) = cluster.get("tools").and_then(|t| t.as_array()) {
            for tool in tools {
                if let Some(name) = tool.get("name").and_then(|n| n.as_str()) {
                    expected_tool_names.insert(name.to_string());
                }
            }
        }
    }

    if expected_tool_names.is_empty() {
        return;
    }

    // Filter actual clusters: remove tools not in expected, remove extra usage
    // examples inside known tools, then remove empty clusters.
    for cluster in actual_clusters.iter_mut() {
        if let Some(tools) = cluster.get_mut("tools").and_then(|t| t.as_array_mut()) {
            tools.retain(|tool| {
                tool.get("name")
                    .and_then(|n| n.as_str())
                    .is_some_and(|name| expected_tool_names.contains(name))
            });

            for tool in tools {
                let Some(tool_name) = tool.get("name").and_then(|name| name.as_str()) else {
                    continue;
                };
                let expected_hints: std::collections::HashSet<String> = expected_clusters
                    .iter()
                    .filter_map(|cluster| cluster.get("tools").and_then(|tools| tools.as_array()))
                    .flatten()
                    .find(|expected_tool| {
                        expected_tool.get("name").and_then(|name| name.as_str()) == Some(tool_name)
                    })
                    .and_then(|expected_tool| {
                        expected_tool
                            .get("usage_examples")
                            .and_then(|examples| examples.as_array())
                    })
                    .map(|examples| {
                        examples
                            .iter()
                            .filter_map(|example| {
                                example
                                    .get("hint")
                                    .and_then(|hint| hint.as_str())
                                    .map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                if expected_hints.is_empty() {
                    continue;
                }

                if let Some(actual_examples) = tool
                    .get_mut("usage_examples")
                    .and_then(|examples| examples.as_array_mut())
                {
                    actual_examples.retain(|example| {
                        example
                            .get("hint")
                            .and_then(|hint| hint.as_str())
                            .is_some_and(|hint| expected_hints.contains(hint))
                    });
                }
            }
        }
    }
    actual_clusters.retain(|c| {
        c.get("tools")
            .and_then(|t| t.as_array())
            .is_some_and(|tools| !tools.is_empty())
    });
}

/// For tooling/metrics-like responses, filter to only tools in expected.
fn align_metrics_tools(actual: &mut Value, expected: &Value) {
    let Some(expected_tools) = expected.get("tools").and_then(|t| t.as_array()) else {
        return;
    };
    let Some(actual_tools) = actual.get_mut("tools").and_then(|t| t.as_array_mut()) else {
        return;
    };

    let expected_names: std::collections::HashSet<String> = expected_tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(String::from))
        .collect();

    if expected_names.is_empty() {
        return;
    }

    actual_tools.retain(|tool| {
        tool.get("name")
            .and_then(|n| n.as_str())
            .is_some_and(|name| expected_names.contains(name))
    });
}

fn normalize_pair(mut actual: Value, mut expected: Value, norm: &Normalize) -> (Value, Value) {
    // Always null out auto-increment IDs since they're non-deterministic
    null_auto_increment_ids(&mut actual);
    null_auto_increment_ids(&mut expected);

    // Align tool lists (handle tools added after fixture generation)
    align_cluster_tools(&mut actual, &expected);
    align_metrics_tools(&mut actual, &expected);

    for ptr in &norm.ignore_json_pointers {
        let in_expected = expected.pointer(ptr).is_some();
        if in_expected {
            // Both sides have the key — null it in both for comparison.
            if let Some(v) = actual.pointer_mut(ptr) {
                *v = Value::Null;
            }
            if let Some(v) = expected.pointer_mut(ptr) {
                *v = Value::Null;
            }
        } else {
            // Key only in actual — remove it so it doesn't cause a mismatch.
            // Supports top-level and nested keys via JSON pointer segments.
            let segments: Vec<&str> = ptr.trim_start_matches('/').split('/').collect();
            if let Some(key) = segments.last() {
                let parent_ptr = if segments.len() == 1 {
                    String::new()
                } else {
                    format!("/{}", segments[..segments.len() - 1].join("/"))
                };
                let parent = if parent_ptr.is_empty() {
                    Some(&mut actual)
                } else {
                    actual.pointer_mut(&parent_ptr)
                };
                if let Some(Value::Object(map)) = parent {
                    map.remove(*key);
                }
            }
        }
    }

    for (ptr, replacement) in &norm.replace {
        if let Some(v) = actual.pointer_mut(ptr) {
            *v = replacement.clone();
        }
        if let Some(v) = expected.pointer_mut(ptr) {
            *v = replacement.clone();
        }
    }

    (actual, expected)
}

/// Check the supported legacy JSON contract without making an obsolete
/// implementation the authority over additive Rust fields.
///
/// Objects are compared as contracts: every field recorded by the legacy
/// fixture must still exist and match recursively, while additional fields in
/// the Rust response are allowed. Arrays retain exact length and order because
/// adding or removing an item can change client-visible pagination or routing
/// semantics. Rust-native golden fixtures continue to use exact equality.
fn supported_compatibility_mismatch(
    actual: &Value,
    expected: &Value,
    path: &str,
) -> Option<String> {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            for (key, expected_value) in expected {
                let field_path = format!("{path}.{key}");
                let Some(actual_value) = actual.get(key) else {
                    return Some(format!("missing required field {field_path}"));
                };
                if let Some(mismatch) =
                    supported_compatibility_mismatch(actual_value, expected_value, &field_path)
                {
                    return Some(mismatch);
                }
            }
            None
        }
        (Value::Array(actual), Value::Array(expected)) => {
            if actual.len() != expected.len() {
                return Some(format!(
                    "array length mismatch at {path}: actual={}, expected={}",
                    actual.len(),
                    expected.len()
                ));
            }
            for (index, (actual_value, expected_value)) in actual.iter().zip(expected).enumerate() {
                let item_path = format!("{path}[{index}]");
                if let Some(mismatch) =
                    supported_compatibility_mismatch(actual_value, expected_value, &item_path)
                {
                    return Some(mismatch);
                }
            }
            None
        }
        _ if actual == expected => None,
        _ => Some(format!(
            "value mismatch at {path}: actual={actual}, expected={expected}"
        )),
    }
}

fn decode_json_from_tool_content(content: &[LegacyContent]) -> Result<Value, String> {
    if content.len() != 1 {
        return Err(format!(
            "expected exactly 1 content item, got {}",
            content.len()
        ));
    }

    match &content[0] {
        LegacyContent::Text { text, .. } => {
            Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone())))
        }
        LegacyContent::Resource { resource, .. } => {
            let text = match resource {
                LegacyResourceContent::Text { text, .. } => Some(text.as_str()),
                _ => None,
            }
            .ok_or_else(|| "tool returned Resource content without text".to_string())?;
            Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string())))
        }
        LegacyContent::Image { mime_type, .. } => Err(format!(
            "tool returned Image content (mime_type={mime_type}); JSON decode not supported yet"
        )),
    }
}

fn decode_json_from_resource_contents(
    uri: &str,
    contents: &[LegacyResourceContent],
) -> Result<Value, String> {
    if contents.len() != 1 {
        return Err(format!(
            "expected exactly 1 resource content item for {uri}, got {}",
            contents.len()
        ));
    }
    let item = &contents[0];
    let text = match item {
        LegacyResourceContent::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }
    .ok_or_else(|| format!("resource {uri} returned no text"))?;
    Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string())))
}

fn assert_expected_error(got: &str, expect: &ExpectedError) {
    if let Some(substr) = &expect.message_contains {
        assert!(
            got.contains(substr),
            "expected error message to contain {substr:?}, got {got:?}"
        );
    }
}

#[derive(Debug, Deserialize)]
struct ToolFilterFixtures {
    version: String,
    generated_at: String,
    cases: Vec<ToolFilterCase>,
}

#[derive(Debug, Deserialize)]
struct ToolFilterCase {
    name: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    expected_tools: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RustNativeToolFixtureFile {
    version: String,
    generated_at: String,
    tool: String,
    classification: String,
    cases: Vec<RustNativeCase>,
}

impl RustNativeToolFixtureFile {
    fn validate(&self) {
        assert!(
            !self.version.trim().is_empty(),
            "rust-native fixture {} must have a non-empty version",
            self.tool
        );
        assert!(
            !self.generated_at.trim().is_empty(),
            "rust-native fixture {} must have a non-empty generated_at",
            self.tool
        );
        assert_eq!(
            self.classification, "rust_native",
            "rust-native fixture {} must declare classification=rust_native",
            self.tool
        );
        assert!(
            !self.cases.is_empty(),
            "rust-native fixture {} must contain at least one case",
            self.tool
        );
        for case in &self.cases {
            case.validate(&self.tool);
        }
    }
}

#[derive(Debug, Deserialize)]
struct RustNativeCase {
    name: String,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    setup: RustNativeSetup,
    expect: RustNativeExpectation,
    #[serde(default)]
    normalize: Normalize,
}

impl RustNativeCase {
    fn validate(&self, tool_name: &str) {
        assert!(
            !self.name.trim().is_empty(),
            "rust-native fixture {tool_name} has an empty case name"
        );
        self.expect.validate(tool_name, &self.name);
    }
}

#[derive(Debug, Default, Deserialize)]
struct RustNativeSetup {
    #[serde(default)]
    tool_calls: Vec<RustNativeSetupToolCall>,
    #[serde(default)]
    identity_writes: Vec<RustNativeIdentityWrite>,
    #[serde(default)]
    tmux_list_panes_lines: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RustNativeSetupToolCall {
    name: String,
    #[serde(default)]
    input: Value,
}

#[derive(Debug, Deserialize)]
struct RustNativeIdentityWrite {
    project_key: String,
    pane_id: String,
    agent_name: String,
}

#[derive(Debug, Deserialize)]
struct RustNativeExpectation {
    #[serde(default)]
    ok_golden_output_path: Option<String>,
    #[serde(default)]
    err: Option<ExpectedError>,
}

impl RustNativeExpectation {
    fn validate(&self, tool_name: &str, case_name: &str) {
        match (&self.ok_golden_output_path, &self.err) {
            (Some(path), None) => assert!(
                !path.trim().is_empty(),
                "rust-native fixture {tool_name} case {case_name} must use a non-empty golden path"
            ),
            (None, Some(_)) => {}
            (None, None) => panic!(
                "rust-native fixture {tool_name} case {case_name} must set exactly one of ok_golden_output_path or err"
            ),
            (Some(_), Some(_)) => panic!(
                "rust-native fixture {tool_name} case {case_name} cannot set both ok_golden_output_path and err"
            ),
        }
    }
}

struct ToolFilterEnvGuard {
    previous: Vec<(String, Option<String>)>,
}

impl ToolFilterEnvGuard {
    fn apply(case_env: &BTreeMap<String, String>) -> Self {
        let keys = [
            "TOOLS_FILTER_ENABLED",
            "TOOLS_FILTER_PROFILE",
            "TOOLS_FILTER_MODE",
            "TOOLS_FILTER_CLUSTERS",
            "TOOLS_FILTER_TOOLS",
            "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS",
            "AM_SEARCH_ENGINE",
        ];

        let mut previous = Vec::new();
        for key in keys {
            let old = std::env::var(key).ok();
            previous.push((key.to_string(), old));
            if key == "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS" {
                let value = case_env
                    .get(key)
                    .map_or(TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS, String::as_str);
                unsafe {
                    std::env::set_var(key, value);
                }
            } else if key == "AM_SEARCH_ENGINE" {
                let value = case_env.get(key).map_or(TEST_SEARCH_ENGINE, String::as_str);
                unsafe {
                    std::env::set_var(key, value);
                }
            } else if let Some(value) = case_env.get(key) {
                unsafe {
                    std::env::set_var(key, value);
                }
            } else {
                unsafe {
                    std::env::remove_var(key);
                }
            }
        }

        // Reset cached config so Config::get() re-reads env vars
        mcp_agent_mail_core::Config::reset_cached();

        Self { previous }
    }
}

impl Drop for ToolFilterEnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(v) => unsafe {
                    std::env::set_var(&key, v);
                },
                None => unsafe {
                    std::env::remove_var(&key);
                },
            }
        }
        mcp_agent_mail_core::Config::reset_cached();
    }
}

struct EnvVarGuard {
    previous: Vec<(String, Option<String>)>,
}

impl EnvVarGuard {
    fn set(vars: &[(&str, &str)]) -> Self {
        crate::settle_shared_storage();
        let mut previous = Vec::new();
        for (key, value) in vars {
            let old = std::env::var(*key).ok();
            previous.push(((*key).to_string(), old));
            unsafe {
                std::env::set_var(key, value);
            }
        }
        if !vars
            .iter()
            .any(|(key, _)| *key == "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS")
        {
            let key = "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS";
            let old = std::env::var(key).ok();
            previous.push((key.to_string(), old));
            unsafe {
                std::env::set_var(key, TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS);
            }
        }
        if !vars.iter().any(|(key, _)| *key == "AM_SEARCH_ENGINE") {
            let key = "AM_SEARCH_ENGINE";
            let old = std::env::var(key).ok();
            previous.push((key.to_string(), old));
            unsafe {
                std::env::set_var(key, TEST_SEARCH_ENGINE);
            }
        }
        if !vars
            .iter()
            .any(|(key, _)| *key == "AM_ALLOW_EPHEMERAL_PROJECT_ROOTS")
        {
            let key = "AM_ALLOW_EPHEMERAL_PROJECT_ROOTS";
            let old = std::env::var(key).ok();
            previous.push((key.to_string(), old));
            unsafe {
                std::env::set_var(key, "1");
            }
        }
        mcp_agent_mail_core::Config::reset_cached();
        Self { previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        crate::drain_shared_storage();
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(v) => unsafe {
                    std::env::set_var(&key, v);
                },
                None => unsafe {
                    std::env::remove_var(&key);
                },
            }
        }
        mcp_agent_mail_core::Config::reset_cached();
    }
}

fn load_tool_filter_fixtures() -> ToolFilterFixtures {
    let path = crate_root().join("tests/conformance/fixtures/tool_filter/cases.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let fixtures: ToolFilterFixtures = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
    assert!(
        !fixtures.version.trim().is_empty(),
        "tool filter fixtures version must be non-empty"
    );
    assert!(
        !fixtures.generated_at.trim().is_empty(),
        "tool filter fixtures generated_at must be non-empty"
    );
    fixtures
}

fn load_rust_native_tool_fixtures() -> Vec<RustNativeToolFixtureFile> {
    let fixture_dir = crate_root().join(RUST_NATIVE_FIXTURE_DIR);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&fixture_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_dir.display()))
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    assert!(
        !paths.is_empty(),
        "expected at least one rust-native fixture in {}",
        fixture_dir.display()
    );

    paths
        .into_iter()
        .map(|path| {
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let fixture: RustNativeToolFixtureFile = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
            fixture.validate();
            fixture
        })
        .collect()
}

fn rust_native_tool_names() -> BTreeSet<String> {
    load_rust_native_tool_fixtures()
        .into_iter()
        .map(|fixture| fixture.tool)
        .collect()
}

#[derive(Debug)]
struct HandwrittenToolFailureCase {
    tool_name: &'static str,
    case_name: &'static str,
    input: Value,
    expected_err: ExpectedError,
}

fn expected_error_containing(needle: &str) -> ExpectedError {
    ExpectedError {
        message_contains: Some(needle.to_string()),
        ..ExpectedError::default()
    }
}

fn handwritten_tool_failure_cases() -> Vec<HandwrittenToolFailureCase> {
    vec![
        HandwrittenToolFailureCase {
            tool_name: "health_check",
            case_name: "malformed_non_object_arguments",
            input: serde_json::json!([]),
            expected_err: expected_error_containing("expected type object"),
        },
        HandwrittenToolFailureCase {
            tool_name: "register_agent",
            case_name: "empty_program_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "program": "",
                "model": "gpt-5"
            }),
            expected_err: expected_error_containing("program cannot be empty"),
        },
        HandwrittenToolFailureCase {
            tool_name: "create_agent_identity",
            case_name: "empty_model_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "program": "codex-cli",
                "model": ""
            }),
            expected_err: expected_error_containing("model cannot be empty"),
        },
        HandwrittenToolFailureCase {
            tool_name: "request_contact",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "from_agent": "BlueLake",
                "to_agent": "GreenCastle",
                "register_if_missing": false
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "respond_contact",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "to_agent": "BlueLake",
                "from_agent": "GreenCastle",
                "accept": true
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "list_contacts",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake"
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "set_contact_policy",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "policy": "open"
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "reply_message",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "message_id": 999_999,
                "sender_name": "BlueLake",
                "body_md": "Reply"
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "fetch_inbox",
            case_name: "invalid_limit_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "agent_name": "BlueLake",
                "limit": 0
            }),
            expected_err: expected_error_containing("limit must be at least 1"),
        },
        HandwrittenToolFailureCase {
            tool_name: "fetch_topic",
            case_name: "invalid_topic_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "topic_name": "../never-stored"
            }),
            expected_err: expected_error_containing("INVALID_TOPIC"),
        },
        HandwrittenToolFailureCase {
            tool_name: "mark_message_read",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "message_id": 999_999
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "acknowledge_message",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "message_id": 999_999
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "release_file_reservations",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "paths": ["src/**"]
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "install_precommit_guard",
            case_name: "malformed_non_object_arguments",
            input: serde_json::json!([]),
            expected_err: expected_error_containing("expected type object"),
        },
        HandwrittenToolFailureCase {
            tool_name: "uninstall_precommit_guard",
            case_name: "malformed_non_object_arguments",
            input: serde_json::json!([]),
            expected_err: expected_error_containing("expected type object"),
        },
        HandwrittenToolFailureCase {
            tool_name: "list_agents",
            case_name: "project_not_found_error",
            input: serde_json::json!({ "project_key": "missing-project" }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "cleanup_pane_identities",
            case_name: "malformed_non_object_arguments",
            input: serde_json::json!([]),
            expected_err: expected_error_containing("expected type object"),
        },
        HandwrittenToolFailureCase {
            tool_name: "macro_start_session",
            case_name: "relative_human_key_error",
            input: serde_json::json!({
                "human_key": "relative-project",
                "program": "codex-cli",
                "model": "gpt-5"
            }),
            expected_err: expected_error_containing("human_key must be an absolute path"),
        },
        HandwrittenToolFailureCase {
            tool_name: "macro_prepare_thread",
            case_name: "empty_thread_id_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "thread_id": "   ",
                "program": "codex-cli",
                "model": "gpt-5"
            }),
            expected_err: expected_error_containing("thread_id must not be empty"),
        },
        HandwrittenToolFailureCase {
            tool_name: "macro_file_reservation_cycle",
            case_name: "empty_paths_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "agent_name": "BlueLake",
                "paths": []
            }),
            expected_err: expected_error_containing("paths must not be empty"),
        },
        HandwrittenToolFailureCase {
            tool_name: "macro_contact_handshake",
            case_name: "missing_requester_error",
            input: serde_json::json!({
                "project_key": "abs-path-backend",
                "to_agent": "GreenCastle"
            }),
            expected_err: expected_error_containing("requester or agent_name is required"),
        },
        HandwrittenToolFailureCase {
            tool_name: "ensure_product",
            case_name: "missing_product_key_error",
            input: serde_json::json!({}),
            expected_err: expected_error_containing("Provide product_key or name"),
        },
        HandwrittenToolFailureCase {
            tool_name: "products_link",
            case_name: "product_not_found_error",
            input: serde_json::json!({
                "product_key": "missing-product",
                "project_key": "abs-path-backend"
            }),
            expected_err: expected_error_containing("Product not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "search_messages_product",
            case_name: "product_not_found_error",
            input: serde_json::json!({
                "product_key": "missing-product",
                "query": "hello"
            }),
            expected_err: expected_error_containing("Product not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "fetch_inbox_product",
            case_name: "product_not_found_error",
            input: serde_json::json!({
                "product_key": "missing-product",
                "agent_name": "BlueLake"
            }),
            expected_err: expected_error_containing("Product not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "summarize_thread_product",
            case_name: "product_not_found_error",
            input: serde_json::json!({
                "product_key": "missing-product",
                "thread_id": "T-404"
            }),
            expected_err: expected_error_containing("Product not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "acquire_build_slot",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "slot": "build"
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "renew_build_slot",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "slot": "build"
            }),
            expected_err: expected_error_containing("not found"),
        },
        HandwrittenToolFailureCase {
            tool_name: "release_build_slot",
            case_name: "project_not_found_error",
            input: serde_json::json!({
                "project_key": "missing-project",
                "agent_name": "BlueLake",
                "slot": "build"
            }),
            expected_err: expected_error_containing("not found"),
        },
    ]
}

fn handwritten_tool_happy_case_tools() -> BTreeSet<&'static str> {
    BTreeSet::from([
        "deregister_agent",
        "fetch_topic",
        "force_release_file_reservation",
        "retire_agent",
        "revoke_agent_token",
        "rotate_agent_token",
        "unretire_agent",
    ])
}

fn rust_native_tool_case_shapes() -> BTreeMap<String, (bool, bool)> {
    let mut shapes = BTreeMap::new();
    for fixture in load_rust_native_tool_fixtures() {
        let entry = shapes.entry(fixture.tool).or_insert((false, false));
        for case in fixture.cases {
            entry.0 |= case.expect.ok_golden_output_path.is_some();
            entry.1 |= case.expect.err.is_some();
        }
    }
    shapes
}

fn generated_malformed_argument_strategy() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| Value::Number(n.into())),
        ".{0,32}".prop_map(Value::String),
        prop::collection::vec(any::<i64>(), 0..4).prop_map(|items| serde_json::json!(items)),
    ]
}

fn looks_like_argument_deserialization_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("invalid type")
        || lower.contains("tool arguments must be a json object")
        || (lower.contains("expected") && lower.contains("object"))
        || (lower.contains("expected") && lower.contains("struct"))
}

fn extract_tool_names_from_directory(value: &Value) -> Vec<String> {
    let mut names = Vec::new();
    let Some(clusters) = value.get("clusters").and_then(|v| v.as_array()) else {
        return names;
    };
    for cluster in clusters {
        let Some(tools) = cluster.get("tools").and_then(|v| v.as_array()) else {
            continue;
        };
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(|v| v.as_str()) {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn args_from_case(case: &Case, tokens: &BTreeMap<String, String>) -> Option<Value> {
    args_from_value(&resolved_value(&case.input, tokens))
}

fn args_from_value(input: &Value) -> Option<Value> {
    match input {
        Value::Null => None,
        Value::Object(map) if map.is_empty() => None,
        other => Some(other.clone()),
    }
}

fn resolve_tokens_in_string(input: &str, tokens: &BTreeMap<String, String>) -> String {
    let mut out = input.to_string();
    for (token, replacement) in tokens {
        out = out.replace(token, replacement);
    }
    out
}

fn resolve_tokens_in_value(value: &mut Value, tokens: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            *text = resolve_tokens_in_string(text, tokens);
        }
        Value::Array(items) => {
            for item in items {
                resolve_tokens_in_value(item, tokens);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                resolve_tokens_in_value(item, tokens);
            }
        }
        _ => {}
    }
}

fn resolved_value(value: &Value, tokens: &BTreeMap<String, String>) -> Value {
    let mut out = value.clone();
    resolve_tokens_in_value(&mut out, tokens);
    out
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(payload) => payload.downcast::<&'static str>().map_or_else(
            |_| "non-string panic payload".to_string(),
            |message| (*message).to_string(),
        ),
    }
}

fn load_rust_native_golden(path: &str) -> Value {
    let full_path = conformance_fixture_root().join(path);
    let raw = std::fs::read_to_string(&full_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse {} as JSON: {e}", full_path.display()))
}

fn execute_tool(
    router: &fastmcp::Router,
    cx: &Cx,
    budget: &Budget,
    req_id: &mut u64,
    tool_name: &str,
    arguments: Option<Value>,
) -> Result<Result<Value, String>, String> {
    // request budget now rides the ambient Cx (Budget::INFINITE here)
    let _ = budget;
    let params = CallToolParams {
        name: tool_name.to_string(),
        arguments,
        meta: None,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fastmcp_core::block_on(router.handle_tools_call(
            &McpContext::new(cx.clone(), *req_id),
            params,
            SessionState::new(),
            None,
            None,
        ))
    }))
    .map_err(|payload| {
        format!(
            "tool {tool_name} panicked: {}",
            panic_payload_to_string(payload)
        )
    })?
    .map_err(|e| e.message)?;
    *req_id += 1;

    if result.is_error {
        let text = result
            .content
            .first()
            .and_then(|content| match content {
                LegacyContent::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "<non-text error>".to_string());
        Ok(Err(text))
    } else {
        let decoded = decode_json_from_tool_content(&result.content)?;
        Ok(Ok(decoded))
    }
}

#[cfg(unix)]
fn write_fake_tmux_script(path: &Path, lines: &[String]) {
    let stdout = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"list-panes\" ]; then\ncat <<'EOF'\n{stdout}EOF\nexit 0\nfi\nif [ \"$1\" = \"display-message\" ]; then\nexit 1\nfi\nexit 1\n"
    );
    std::fs::write(path, script)
        .unwrap_or_else(|e| panic!("failed to write fake tmux {}: {e}", path.display()));
    let mut permissions = std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("failed to stat fake tmux {}: {e}", path.display()))
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap_or_else(|e| {
        panic!(
            "failed to set executable permissions on fake tmux {}: {e}",
            path.display()
        )
    });
}

#[cfg(not(unix))]
fn write_fake_tmux_script(_path: &Path, _lines: &[String]) {
    panic!("rust-native tmux fixture helpers require unix permissions support");
}

struct FixtureEnv {
    tmp: tempfile::TempDir,
    _env_guard: EnvVarGuard,
    fixtures: Fixtures,
    router: fastmcp::Router,
    tokens: BTreeMap<String, String>,
}

impl Drop for FixtureEnv {
    // Fields drop in declaration order, so `tmp` would be removed before
    // `_env_guard` drains; drain first so queued archive writes still find
    // their directory (br-odkc4).
    fn drop(&mut self) {
        crate::drain_shared_storage();
    }
}

fn init_fixture_repo(repo_dir: &Path) {
    std::fs::create_dir_all(repo_dir)
        .unwrap_or_else(|e| panic!("create fixture repo dir {}: {e}", repo_dir.display()));
    if repo_dir.join(".git").exists() {
        return;
    }

    let status = std::process::Command::new("git")
        .args(["init", "--quiet", "-b", "main"])
        .current_dir(repo_dir)
        .status()
        .unwrap_or_else(|e| panic!("git init {}: {e}", repo_dir.display()));
    assert!(
        status.success(),
        "git init failed for {} with status {status}",
        repo_dir.display()
    );
}

fn initialize_runtime_mailbox(database_url: &str) {
    let Some(sqlite_path) =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(database_url)
    else {
        return;
    };
    let cfg = mcp_agent_mail_db::DbPoolConfig {
        database_url: database_url.to_string(),
        min_connections: 1,
        max_connections: 1,
        run_migrations: true,
        warmup_connections: 0,
        ..Default::default()
    };
    let pool = mcp_agent_mail_db::create_pool(&cfg)
        .unwrap_or_else(|e| panic!("initialize runtime mailbox {}: {e}", sqlite_path.display()));
    let cx = Cx::for_testing();
    let rt = asupersync::runtime::RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime for mailbox initialization");
    let conn = rt
        .block_on(pool.acquire(&cx))
        .into_result()
        .unwrap_or_else(|e| panic!("acquire runtime mailbox {}: {e}", sqlite_path.display()));
    drop(conn);
    drop(pool);
}

fn insert_open_contact_test_agent(
    cx: &Cx,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    agent_name: &str,
    program: &str,
    model: &str,
    task_description: &str,
) {
    fastmcp_core::block_on(mcp_agent_mail_db::queries::insert_system_agent(
        cx,
        pool,
        project_id,
        agent_name,
        program,
        model,
        task_description,
    ))
    .into_result()
    .unwrap_or_else(|e| panic!("insert test agent {project_id}:{agent_name}: {e}"));
}

fn next_test_message_id() -> i64 {
    static NEXT_ID: AtomicI64 = AtomicI64::new(1_000_000);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn sql_quote(raw: &str) -> String {
    raw.replace('\'', "''")
}

#[allow(clippy::too_many_arguments)]
fn insert_test_message(
    cx: &Cx,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    sender_name: &str,
    recipient_name: &str,
    subject: &str,
    body_md: &str,
    thread_id: Option<&str>,
) {
    let sender = fastmcp_core::block_on(mcp_agent_mail_db::queries::get_agent(
        cx,
        pool,
        project_id,
        sender_name,
    ))
    .into_result()
    .unwrap_or_else(|e| panic!("lookup sender {project_id}:{sender_name}: {e}"));
    let sender_id = sender
        .id
        .unwrap_or_else(|| panic!("sender {project_id}:{sender_name} missing id"));

    let recipient = fastmcp_core::block_on(mcp_agent_mail_db::queries::get_agent(
        cx,
        pool,
        project_id,
        recipient_name,
    ))
    .into_result()
    .unwrap_or_else(|e| panic!("lookup recipient {project_id}:{recipient_name}: {e}"));
    let recipient_id = recipient
        .id
        .unwrap_or_else(|| panic!("recipient {project_id}:{recipient_name} missing id"));
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|e| panic!("DATABASE_URL must be set for test message seeding: {e}"));
    let sqlite_path = mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&database_url)
        .unwrap_or_else(|| panic!("DATABASE_URL is not a sqlite file url: {database_url}"));
    let sqlite_path_str = sqlite_path.to_string_lossy().to_string();
    let conn = mcp_agent_mail_db::open_sqlite_file_with_recovery(&sqlite_path_str)
        .unwrap_or_else(|e| panic!("open sqlite {}: {e}", sqlite_path.display()));

    let message_id = next_test_message_id();
    let created_ts = mcp_agent_mail_db::now_micros();
    let recipients_json = serde_json::json!({
        "to": [recipient.name],
        "cc": [],
        "bcc": [],
    })
    .to_string();
    let thread_sql = thread_id.map_or_else(
        || "NULL".to_string(),
        |value| format!("'{}'", sql_quote(value)),
    );
    let message_sql = format!(
        "INSERT INTO messages \
         (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, recipients_json, attachments) \
         VALUES ({message_id}, {project_id}, {sender_id}, {thread_sql}, '{}', '{}', 'normal', 0, {created_ts}, '{}', '[]')",
        sql_quote(subject),
        sql_quote(body_md),
        sql_quote(&recipients_json),
    );
    conn.execute_raw(&message_sql).unwrap_or_else(|e| {
        panic!(
            "insert test message {project_id}:{sender_name}->{recipient_name}:{subject} into {}: {e}",
            sqlite_path.display()
        )
    });

    let recipient_sql = format!(
        "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) \
         VALUES ({message_id}, {recipient_id}, 'to', NULL, NULL)"
    );
    conn.execute_raw(&recipient_sql).unwrap_or_else(|e| {
        panic!(
            "insert test recipient row {project_id}:{sender_name}->{recipient_name}:{subject} into {}: {e}",
            sqlite_path.display()
        )
    });
}

/// Set up env vars, run all tool fixtures, and return the environment for further assertions.
fn setup_fixture_env() -> FixtureEnv {
    let tmp = tempfile::TempDir::new().expect("failed to create tempdir");
    let db_path = tmp.path().join("db.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage_root = tmp.path().join("archive");
    let fixture_repos_root = tmp.path().join("agent-mail-fixtures");
    let repo_install_dir = fixture_repos_root.join("repo_install");
    let repo_uninstall_dir = fixture_repos_root.join("repo_uninstall");
    let storage_root_str = storage_root
        .to_str()
        .expect("storage_root must be valid UTF-8");
    // Ensure fixtures run deterministically regardless of developer shell env.
    // Also explicitly disable tool filtering (otherwise tools may not be registered).
    let env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("WORKTREES_ENABLED", "1"),
        ("STORAGE_ROOT", storage_root_str),
        ("TOOLS_FILTER_ENABLED", "0"),
        // Deterministic LLM paths for llm_mode=true conformance fixtures.
        ("LLM_ENABLED", "1"),
        ("LLM_DEFAULT_MODEL", "conformance-stub"),
        ("MCP_AGENT_MAIL_LLM_STUB", "1"),
        // The fixture switch is honored only inside a declared test harness.
        ("AM_TEST_MODE", "1"),
        ("TOOLS_FILTER_PROFILE", "full"),
        ("TOOLS_FILTER_MODE", "include"),
        ("TOOLS_FILTER_CLUSTERS", ""),
        ("TOOLS_FILTER_TOOLS", ""),
        (
            "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS",
            TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS,
        ),
        ("AM_SEARCH_ENGINE", TEST_SEARCH_ENGINE),
        ("MCP_AGENT_MAIL_OUTPUT_FORMAT", ""),
        ("TOON_DEFAULT_FORMAT", ""),
        ("TOON_BIN", ""),
        ("TOON_TRU_BIN", ""),
        ("TOON_STATS", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);

    init_fixture_repo(&repo_install_dir);
    init_fixture_repo(&repo_uninstall_dir);
    initialize_runtime_mailbox(&db_url);

    let fixtures = Fixtures::load_default().expect("failed to load fixtures");
    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let tokens = BTreeMap::from([
        (
            LEGACY_FIXTURE_REPO_INSTALL_PATH.to_string(),
            repo_install_dir.to_string_lossy().to_string(),
        ),
        (
            LEGACY_FIXTURE_REPO_UNINSTALL_PATH.to_string(),
            repo_uninstall_dir.to_string_lossy().to_string(),
        ),
    ]);

    FixtureEnv {
        tmp,
        _env_guard: env_guard,
        fixtures,
        router,
        tokens,
    }
}

/// Parse frontmatter from a message markdown file.
/// Returns the JSON value from the `---json ... ---` block.
fn parse_frontmatter(content: &str) -> Option<Value> {
    let content = content.trim();
    if !content.starts_with("---json") {
        return None;
    }
    let after_start = &content["---json".len()..];
    let end_idx = after_start.find("\n---")?;
    let json_str = &after_start[..end_idx];
    serde_json::from_str(json_str.trim()).ok()
}

#[test]
fn load_and_validate_fixture_schema() {
    let fixtures = Fixtures::load_default().expect("failed to load fixtures");
    assert!(
        fixtures.tools.contains_key("health_check"),
        "fixtures should include at least health_check"
    );
    assert!(
        fixtures
            .resources
            .contains_key("resource://config/environment"),
        "fixtures should include resource://config/environment"
    );
}

#[test]
fn null_auto_increment_ids_nulls_sender_id_but_keeps_attribution() {
    // Regression for br-zbqrq: a fetch_inbox message carries `sender_id`
    // (FK -> agents.id, a global AUTOINCREMENT) whose concrete value depends
    // on how many agents earlier shared-DB cases registered. It must be
    // nulled like `id`/`message_id`/`reply_to`, while the human-readable
    // sender attribution (`from`) and the user-supplied `thread_id` (a
    // deterministic string) must survive so parity coverage isn't lost.
    let mut value = serde_json::json!([
        {
            "id": 4,
            "sender_id": 2,
            "message_id": 9,
            "reply_to": 7,
            "thread_id": "T-2",
            "from": "BlueLake",
            "subject": "LLM Thread T-2"
        }
    ]);
    null_auto_increment_ids(&mut value);
    let msg = &value[0];
    assert!(msg["id"].is_null(), "id must be nulled");
    assert!(msg["sender_id"].is_null(), "sender_id must be nulled");
    assert!(msg["message_id"].is_null(), "message_id must be nulled");
    assert!(msg["reply_to"].is_null(), "reply_to must be nulled");
    // Semantic fields preserved.
    assert_eq!(msg["thread_id"], "T-2", "user thread_id must survive");
    assert_eq!(msg["from"], "BlueLake", "sender attribution must survive");
    assert_eq!(msg["subject"], "LLM Thread T-2");
}

#[test]
/// The compatibility lane protects supported clients without giving the frozen
/// legacy implementation authority over additive Rust response evolution.
fn supported_legacy_contract_allows_additive_fields_but_not_semantic_drift() {
    let expected = serde_json::json!({
        "status": "ok",
        "items": [{"id": null, "subject": "hello"}]
    });
    let additive = serde_json::json!({
        "status": "ok",
        "health_level": "green",
        "items": [{"id": null, "subject": "hello", "topic": "br-123"}]
    });
    assert_eq!(
        supported_compatibility_mismatch(&additive, &expected, "$"),
        None,
        "additive Rust object fields are backwards-compatible"
    );

    let missing = serde_json::json!({"items": [{"id": null, "subject": "hello"}]});
    assert!(
        supported_compatibility_mismatch(&missing, &expected, "$")
            .is_some_and(|mismatch| mismatch.contains("$.status")),
        "removing a supported legacy field must fail"
    );

    let changed = serde_json::json!({
        "status": "degraded",
        "items": [{"id": null, "subject": "hello"}]
    });
    assert!(
        supported_compatibility_mismatch(&changed, &expected, "$")
            .is_some_and(|mismatch| mismatch.contains("$.status")),
        "changing a supported legacy value must fail"
    );

    let extra_item = serde_json::json!({
        "status": "ok",
        "items": [
            {"id": null, "subject": "hello"},
            {"id": null, "subject": "unexpected"}
        ]
    });
    assert!(
        supported_compatibility_mismatch(&extra_item, &expected, "$")
            .is_some_and(|mismatch| mismatch.contains("array length mismatch")),
        "array cardinality remains an exact compatibility contract"
    );

    let actual_health = serde_json::json!({"status": "error", "health_level": "red"});
    let legacy_health = serde_json::json!({"status": "ok"});
    assert!(
        supported_compatibility_mismatch(&actual_health, &legacy_health, "$").is_some(),
        "semantic divergence must be explicit"
    );
    let normalization = Normalize {
        ignore_json_pointers: vec!["/status".to_string()],
        replace: BTreeMap::new(),
    };
    let (actual_health, legacy_health) =
        normalize_pair(actual_health, legacy_health, &normalization);
    assert_eq!(
        supported_compatibility_mismatch(&actual_health, &legacy_health, "$"),
        None,
        "a documented normalization transfers authority for that field to Rust-native tests"
    );
}

#[test]
fn directory_contract_rejects_misplaced_policy_and_unsafe_examples() {
    let fixtures = Fixtures::load_default().expect("load recorded resources");
    let case = &fixtures.resources["resource://tooling/directory"].cases[0];
    let legacy = case.expect.ok.as_ref().expect("recorded directory");
    let expected = rust_directory_expectation(legacy.clone());
    let reject = |actual| {
        let (actual, expected) = normalize_pair(actual, expected.clone(), &case.normalize);
        assert!(supported_compatibility_mismatch(&actual, &expected, "$").is_some());
    };
    let mut misplaced = expected.clone();
    let policy = misplaced["clusters"][3]["tools"]
        .as_array_mut()
        .expect("contact tools")
        .pop()
        .expect("policy");
    assert_eq!(policy["name"], "set_contact_policy");
    misplaced["clusters"][1]["tools"]
        .as_array_mut()
        .expect("identity tools")
        .push(policy);
    reject(misplaced);
    for (cluster, index) in [(1, 0), (1, 1), (6, 0), (6, 1)] {
        let mut unsafe_example = expected.clone();
        let sample =
            &mut unsafe_example["clusters"][cluster]["tools"][index]["usage_examples"][0]["sample"];
        let call = sample
            .as_str()
            .expect("native call")
            .strip_suffix(", return_registration_token=false)")
            .expect("credential suppression in each native example");
        *sample = Value::String(format!("{call})"));
        reject(unsafe_example);
    }
}

#[test]
fn resolved_value_rewrites_legacy_fixture_repo_paths() {
    let value = serde_json::json!({
        "install": LEGACY_FIXTURE_REPO_INSTALL_PATH,
        "nested": {
            "uninstall": LEGACY_FIXTURE_REPO_UNINSTALL_PATH,
        }
    });
    let tokens = BTreeMap::from([
        (
            LEGACY_FIXTURE_REPO_INSTALL_PATH.to_string(),
            "/tmp/test-install".to_string(),
        ),
        (
            LEGACY_FIXTURE_REPO_UNINSTALL_PATH.to_string(),
            "/tmp/test-uninstall".to_string(),
        ),
    ]);

    let resolved = resolved_value(&value, &tokens);
    assert_eq!(resolved["install"], "/tmp/test-install");
    assert_eq!(resolved["nested"]["uninstall"], "/tmp/test-uninstall");
}

#[test]
fn run_fixtures_against_rust_server_router() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let storage_root = env.tmp.path().join("archive");
    let fixtures = &env.fixtures;
    let router = &env.router;

    // Tool metrics are tracked in a global registry; reset so this test's
    // `resource://tooling/metrics` assertion is deterministic.
    mcp_agent_mail_tools::reset_tool_metrics();

    let cx = Cx::for_testing();
    let mut req_id: u64 = 1;

    for (tool_name, tool_fixture) in &fixtures.tools {
        if tool_name.starts_with("search_") || tool_name == "products_search" {
            // Search indexing is async. Give the background updater a moment to catch up
            // with the messages created by earlier fixture cases.
            std::thread::sleep(std::time::Duration::from_millis(600));
        }

        for case in &tool_fixture.cases {
            let params = CallToolParams {
                name: tool_name.clone(),
                arguments: args_from_case(case, &env.tokens),
                meta: None,
            };

            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fastmcp_core::block_on(router.handle_tools_call(
                    &McpContext::new(cx.clone(), req_id),
                    params,
                    SessionState::new(),
                    None,
                    None,
                ))
            }))
            .unwrap_or_else(|payload| {
                panic!(
                    "tool {tool_name} case {} panicked: {}",
                    case.name,
                    panic_payload_to_string(payload)
                )
            });
            req_id += 1;

            match (&case.expect.ok, &case.expect.err) {
                (Some(expected_ok), None) => {
                    let call_result = result.unwrap_or_else(|e| {
                        panic!(
                            "tool {tool_name} case {}: unexpected router error: {e}",
                            case.name
                        )
                    });
                    if call_result.is_error {
                        // Print error content for debugging
                        let err_text = call_result
                            .content
                            .first()
                            .and_then(|c| match c {
                                LegacyContent::Text { text, .. } => Some(text.clone()),
                                _ => None,
                            })
                            .unwrap_or_default();
                        panic!(
                            "tool {tool_name} case {}: expected ok, got error: {err_text}",
                            case.name
                        );
                    }

                    let actual = decode_json_from_tool_content(&call_result.content)
                        .unwrap_or_else(|e| panic!("tool {tool_name} case {}: {e}", case.name));
                    let (actual, expected) =
                        normalize_pair(actual, expected_ok.clone(), &case.normalize);
                    if let Some(mismatch) =
                        supported_compatibility_mismatch(&actual, &expected, "$")
                    {
                        panic!(
                            "tool {tool_name} case {}: supported compatibility mismatch: {mismatch}",
                            case.name
                        );
                    }
                }
                (None, Some(expected_err)) => match result {
                    Ok(call_result) => {
                        assert!(
                            call_result.is_error,
                            "tool {tool_name} case {}: expected error, got ok",
                            case.name
                        );
                        let got = match &call_result.content.first() {
                            Some(LegacyContent::Text { text, .. }) => text.as_str(),
                            _ => "<non-text error>",
                        };
                        assert_expected_error(got, expected_err);
                    }
                    Err(e) => {
                        assert_expected_error(&e.message, expected_err);
                    }
                },
                _ => panic!(
                    "tool {tool_name} case {}: invalid fixture expectation (must contain exactly one of ok/err)",
                    case.name
                ),
            }
        }
    }

    // Resource fixtures describe the completed tool operations, including an
    // idle archive-lock inventory. Drain both asynchronous write layers before
    // taking that snapshot so a transient Git index lock cannot race the read.
    mcp_agent_mail_storage::wbq_flush();
    mcp_agent_mail_storage::flush_async_commits();

    for (uri, resource_fixture) in &fixtures.resources {
        for case in &resource_fixture.cases {
            let params = ReadResourceParams {
                uri: uri.clone(),
                meta: None,
            };
            let result = fastmcp_core::block_on(router.handle_resources_read(
                &McpContext::new(cx.clone(), req_id),
                &params,
                SessionState::new(),
                None,
                None,
            ));
            req_id += 1;

            match (&case.expect.ok, &case.expect.err) {
                (Some(expected_ok), None) => {
                    let read_result = result.unwrap_or_else(|e| {
                        panic!(
                            "resource {uri} case {}: unexpected router error: {e}",
                            case.name
                        )
                    });
                    let actual = decode_json_from_resource_contents(uri, &read_result.contents)
                        .unwrap_or_else(|e| panic!("resource {uri} case {}: {e}", case.name));
                    let expected = match uri.as_str() {
                        "resource://tooling/directory"
                        | "resource://tooling/directory?format=json" => {
                            rust_directory_expectation(expected_ok.clone())
                        }
                        _ => relocate_identity_fixture(uri, expected_ok.clone()),
                    };
                    let (actual, expected) = normalize_pair(actual, expected, &case.normalize);
                    if let Some(mismatch) =
                        supported_compatibility_mismatch(&actual, &expected, "$")
                    {
                        panic!(
                            "resource {uri} case {}: supported compatibility mismatch: {mismatch}; actual={actual}; archive lock inventory={:?}",
                            case.name,
                            mcp_agent_mail_storage::collect_lock_status(
                                &mcp_agent_mail_core::Config::get()
                            )
                        );
                    }
                }
                (None, Some(expected_err)) => match result {
                    Ok(read_result) => {
                        let got = read_result
                            .contents
                            .first()
                            .and_then(|c| match c {
                                LegacyResourceContent::Text { text, .. } => Some(text.as_str()),
                                _ => None,
                            })
                            .unwrap_or("<non-text error>");
                        assert_expected_error(got, expected_err);
                    }
                    Err(e) => {
                        assert_expected_error(&e.message, expected_err);
                    }
                },
                _ => panic!(
                    "resource {uri} case {}: invalid fixture expectation (must contain exactly one of ok/err)",
                    case.name
                ),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Archive artifact assertions (run in same test to avoid env var races)
    // -----------------------------------------------------------------------
    // Reservation/message/profile writes are queued through WBQ and async git
    // commit coalescing. Flush both layers before asserting on-disk artifacts.
    mcp_agent_mail_storage::wbq_flush();
    mcp_agent_mail_storage::flush_async_commits();
    let files = collect_archive_files(&storage_root);

    // --- .gitattributes ---
    assert!(
        storage_root.join(".gitattributes").exists(),
        "expected .gitattributes at archive root, found {} files: {:?}",
        files.len(),
        files
    );

    // --- Agent profiles ---
    let expected_profiles = [
        "projects/abs-path-backend/agents/BlueLake/profile.json",
        "projects/abs-path-backend/agents/GreenCastle/profile.json",
        "projects/abs-path-backend/agents/OrangeFox/profile.json",
    ];
    for profile_rel in &expected_profiles {
        assert!(
            files.iter().any(|f| f == profile_rel),
            "expected agent profile at {profile_rel}"
        );
        let content = std::fs::read_to_string(storage_root.join(profile_rel))
            .unwrap_or_else(|e| panic!("failed to read {profile_rel}: {e}"));
        let parsed: Value = serde_json::from_str(&content)
            .unwrap_or_else(|e| panic!("failed to parse JSON in {profile_rel}: {e}"));
        assert!(parsed.get("name").and_then(Value::as_str).is_some());
        assert!(parsed.get("program").and_then(Value::as_str).is_some());
        assert!(parsed.get("model").and_then(Value::as_str).is_some());
    }

    // --- Canonical message files ---
    let message_files: Vec<&String> = files
        .iter()
        .filter(|f| {
            f.starts_with("projects/")
                && f.contains("/messages/")
                && f.ends_with(".md")
                && !f.contains("/threads/")
        })
        .collect();
    assert!(
        message_files.len() >= 2,
        "expected at least 2 canonical message files, found {}: {:?}",
        message_files.len(),
        message_files
    );

    for msg_rel in &message_files {
        let content = std::fs::read_to_string(storage_root.join(msg_rel))
            .unwrap_or_else(|e| panic!("failed to read {msg_rel}: {e}"));
        let fm = parse_frontmatter(&content)
            .unwrap_or_else(|| panic!("message {msg_rel} has no valid ---json frontmatter"));
        assert!(fm.get("from").and_then(Value::as_str).is_some());
        assert!(fm.get("subject").and_then(Value::as_str).is_some());
        assert!(fm.get("to").and_then(Value::as_array).is_some());
        assert!(fm.get("id").is_some());
    }

    // --- Inbox/outbox copies ---
    let inbox_files: Vec<&String> = files
        .iter()
        .filter(|f| f.contains("/inbox/") && f.ends_with(".md"))
        .collect();
    let outbox_files: Vec<&String> = files
        .iter()
        .filter(|f| f.contains("/outbox/") && f.ends_with(".md"))
        .collect();
    assert!(!inbox_files.is_empty(), "expected at least one inbox copy");
    assert!(
        !outbox_files.is_empty(),
        "expected at least one outbox copy"
    );

    // --- File reservation artifacts ---
    let reservation_files: Vec<&String> = files
        .iter()
        .filter(|f| f.contains("/file_reservations/") && f.ends_with(".json"))
        .collect();
    assert!(
        !reservation_files.is_empty(),
        "expected at least one file reservation JSON artifact"
    );

    // -----------------------------------------------------------------------
    // Enhanced archive artifact assertions (legacy format parity)
    // -----------------------------------------------------------------------

    // --- Agent profile full schema validation ---
    // Core fields that both Python and Rust implementations write.
    // Python also writes "id" and "project_id"; the Rust tools layer currently
    // omits those (parity gap tracked separately).
    let required_profile_fields = [
        "name",
        "program",
        "model",
        "attachments_policy",
        "inception_ts",
        "last_active_ts",
        "task_description",
    ];
    for profile_rel in &expected_profiles {
        let content = std::fs::read_to_string(storage_root.join(profile_rel))
            .unwrap_or_else(|e| panic!("read {profile_rel}: {e}"));
        let parsed: Value =
            serde_json::from_str(&content).unwrap_or_else(|e| panic!("parse {profile_rel}: {e}"));
        let obj = parsed
            .as_object()
            .unwrap_or_else(|| panic!("{profile_rel} is not a JSON object"));
        for field in &required_profile_fields {
            assert!(
                obj.contains_key(*field),
                "profile {profile_rel} missing required field: {field}"
            );
        }
        // Validate types: name/program/model must be strings, id/project_id must be numbers
        assert!(
            obj["name"].is_string(),
            "{profile_rel}: name must be string"
        );
        assert!(
            obj["program"].is_string(),
            "{profile_rel}: program must be string"
        );
        assert!(
            obj["model"].is_string(),
            "{profile_rel}: model must be string"
        );
        assert!(
            obj["attachments_policy"].is_string(),
            "{profile_rel}: attachments_policy must be string"
        );
        // JSON must be pretty-printed (contains newlines + indentation)
        assert!(
            content.contains('\n') && content.contains("  "),
            "{profile_rel}: JSON must be pretty-printed"
        );
    }

    // --- Canonical message frontmatter: full schema + format ---
    let required_fm_fields = [
        "id",
        "from",
        "to",
        "cc",
        "bcc",
        "subject",
        "importance",
        "created",
        "ack_required",
        "thread_id",
        "project",
        "project_slug",
        "attachments",
    ];
    for msg_rel in &message_files {
        let content = std::fs::read_to_string(storage_root.join(msg_rel))
            .unwrap_or_else(|e| panic!("read {msg_rel}: {e}"));
        // Must start with ---json marker
        assert!(
            content.trim_start().starts_with("---json"),
            "message {msg_rel} must start with ---json frontmatter marker"
        );
        let fm = parse_frontmatter(&content)
            .expect("message {msg_rel} has no valid ---json frontmatter");
        let fm_obj = fm
            .as_object()
            .unwrap_or_else(|| panic!("{msg_rel} frontmatter is not a JSON object"));

        for field in &required_fm_fields {
            assert!(
                fm_obj.contains_key(*field),
                "message {msg_rel} frontmatter missing field: {field}"
            );
        }

        // Type assertions
        assert!(fm_obj["from"].is_string(), "{msg_rel}: from must be string");
        assert!(fm_obj["to"].is_array(), "{msg_rel}: to must be array");
        assert!(fm_obj["cc"].is_array(), "{msg_rel}: cc must be array");
        assert!(fm_obj["bcc"].is_array(), "{msg_rel}: bcc must be array");
        assert!(
            fm_obj["subject"].is_string(),
            "{msg_rel}: subject must be string"
        );
        assert!(
            fm_obj["importance"].is_string(),
            "{msg_rel}: importance must be string"
        );
        assert!(
            fm_obj["created"].is_string(),
            "{msg_rel}: created must be string"
        );
        assert!(
            fm_obj["ack_required"].is_boolean(),
            "{msg_rel}: ack_required must be boolean"
        );
        assert!(
            fm_obj["project"].is_string(),
            "{msg_rel}: project must be string"
        );
        assert!(
            fm_obj["project_slug"].is_string(),
            "{msg_rel}: project_slug must be string"
        );
        assert!(
            fm_obj["attachments"].is_array(),
            "{msg_rel}: attachments must be array"
        );

        // Body content: after the closing --- there should be body text
        let after_close = content
            .split("\n---\n")
            .nth(1)
            .unwrap_or_else(|| panic!("{msg_rel}: missing closing --- delimiter"));
        assert!(
            !after_close.trim().is_empty(),
            "message {msg_rel} body should not be empty"
        );

        // Frontmatter JSON must be pretty-printed
        let fm_section =
            &content[content.find("---json").unwrap() + 7..content.find("\n---").unwrap()];
        assert!(
            fm_section.contains('\n') && fm_section.contains("  "),
            "{msg_rel}: frontmatter JSON must be pretty-printed"
        );
    }

    // --- Filename pattern validation ---
    // Message filenames should follow: {ISO-timestamp}__{slug}__{id}.md
    let filename_re =
        regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}Z__[a-z0-9._-]+__\d+\.md$")
            .expect("valid regex");
    for msg_rel in &message_files {
        let filename = std::path::Path::new(msg_rel.as_str())
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        assert!(
            filename_re.is_match(filename),
            "message filename does not match legacy pattern: {filename}"
        );
    }

    // --- Inbox/outbox content must match canonical ---
    for msg_rel in &message_files {
        let canonical = std::fs::read_to_string(storage_root.join(msg_rel))
            .unwrap_or_else(|e| panic!("read canonical {msg_rel}: {e}"));
        let canonical_fm = parse_frontmatter(&canonical).expect("canonical has frontmatter");
        let msg_id = canonical_fm.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let filename = std::path::Path::new(msg_rel.as_str())
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");

        // Find matching inbox and outbox copies by filename
        for inbox_rel in &inbox_files {
            if inbox_rel.ends_with(filename) {
                let inbox_content = std::fs::read_to_string(storage_root.join(inbox_rel))
                    .unwrap_or_else(|e| panic!("read inbox {inbox_rel}: {e}"));
                let inbox_fm = parse_frontmatter(&inbox_content)
                    .unwrap_or_else(|| panic!("inbox {inbox_rel} has no frontmatter"));
                let inbox_id = inbox_fm.get("id").and_then(Value::as_i64).unwrap_or(-2);
                if inbox_id == msg_id {
                    assert_eq!(
                        canonical.trim(),
                        inbox_content.trim(),
                        "inbox copy {inbox_rel} must match canonical {msg_rel}"
                    );
                }
            }
        }
        for outbox_rel in &outbox_files {
            if outbox_rel.ends_with(filename) {
                let outbox_content = std::fs::read_to_string(storage_root.join(outbox_rel))
                    .unwrap_or_else(|e| panic!("read outbox {outbox_rel}: {e}"));
                let outbox_fm = parse_frontmatter(&outbox_content)
                    .unwrap_or_else(|| panic!("outbox {outbox_rel} has no frontmatter"));
                let outbox_id = outbox_fm.get("id").and_then(Value::as_i64).unwrap_or(-2);
                if outbox_id == msg_id {
                    assert_eq!(
                        canonical.trim(),
                        outbox_content.trim(),
                        "outbox copy {outbox_rel} must match canonical {msg_rel}"
                    );
                }
            }
        }
    }

    // --- File reservation artifact full schema validation ---
    // Core fields written by the Rust tools layer.
    // Python also writes "created_ts", "released_ts", "project"; those are
    // parity gaps tracked separately.
    let required_res_fields = [
        "id",
        "agent",
        "path_pattern",
        "exclusive",
        "reason",
        "expires_ts",
    ];
    let mut has_sha1_named = false;
    let mut has_id_named = false;
    for res_rel in &reservation_files {
        let content = std::fs::read_to_string(storage_root.join(res_rel))
            .unwrap_or_else(|e| panic!("read {res_rel}: {e}"));
        let parsed: Value =
            serde_json::from_str(&content).unwrap_or_else(|e| panic!("parse {res_rel}: {e}"));
        let obj = parsed
            .as_object()
            .unwrap_or_else(|| panic!("{res_rel} is not a JSON object"));

        for field in &required_res_fields {
            assert!(
                obj.contains_key(*field),
                "reservation {res_rel} missing required field: {field}"
            );
        }

        // Type assertions
        assert!(obj["agent"].is_string(), "{res_rel}: agent must be string");
        assert!(
            obj["path_pattern"].is_string(),
            "{res_rel}: path_pattern must be string"
        );
        assert!(
            obj["exclusive"].is_boolean(),
            "{res_rel}: exclusive must be boolean"
        );

        // Must NOT have legacy "path" key (only "path_pattern")
        assert!(
            !obj.contains_key("path"),
            "{res_rel}: should use 'path_pattern' not 'path'"
        );

        // JSON must be pretty-printed
        assert!(
            content.contains('\n') && content.contains("  "),
            "{res_rel}: JSON must be pretty-printed"
        );

        // Track naming patterns
        let filename = std::path::Path::new(res_rel.as_str())
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        if filename.starts_with("id-") {
            has_id_named = true;
        } else if filename.len() == 45 && filename.ends_with(".json") {
            // SHA1 hex (40 chars) + .json (5 chars) = 45
            has_sha1_named = true;
        }
    }
    assert!(
        has_id_named,
        "expected at least one id-<N>.json reservation file"
    );
    assert!(
        has_sha1_named,
        "expected at least one SHA1-named reservation file"
    );

    // --- Paired SHA1 + stable-id files: SHA1 file reflects the latest reservation ---
    let res_dir_prefix = "projects/abs-path-backend/file_reservations/";
    let res_in_dir: Vec<&str> = reservation_files
        .iter()
        .filter(|f| f.starts_with(res_dir_prefix))
        .map(|f| f.as_str())
        .collect();
    let id_files_in_dir: Vec<&str> = res_in_dir
        .iter()
        .copied()
        .filter(|f| {
            std::path::Path::new(f)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("id-"))
        })
        .collect();
    // For each id file, verify its SHA1-named sibling exists and has the same path_pattern.
    for id_file in &id_files_in_dir {
        let id_content = std::fs::read_to_string(storage_root.join(id_file))
            .unwrap_or_else(|e| panic!("read {id_file}: {e}"));
        let id_parsed: Value =
            serde_json::from_str(&id_content).unwrap_or_else(|e| panic!("parse {id_file}: {e}"));
        let path_pattern = id_parsed
            .get("path_pattern")
            .and_then(Value::as_str)
            .unwrap_or("");
        if path_pattern.is_empty() {
            continue;
        }
        // Compute SHA1 of path_pattern and verify the SHA1 file exists
        let mut hasher = <sha1::Sha1 as sha1::Digest>::new();
        sha1::Digest::update(&mut hasher, path_pattern.as_bytes());
        let digest = sha1::Digest::finalize(hasher);
        let digest_bytes: &[u8] = digest.as_ref();
        let mut sha1_hex = String::with_capacity(digest.len() * 2);
        for &byte in digest_bytes {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            sha1_hex.push(char::from(HEX[usize::from(byte >> 4)]));
            sha1_hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        let sha1_file = format!("{res_dir_prefix}{sha1_hex}.json");
        assert!(
            res_in_dir.iter().any(|f| *f == sha1_file),
            "SHA1 file {sha1_file} must exist for path_pattern '{path_pattern}' (from {id_file})"
        );
        // The SHA1 file contains the LATEST reservation for this path_pattern
        // (may differ from this specific id file if multiple reservations share the pattern).
        let sha1_content = std::fs::read_to_string(storage_root.join(&sha1_file))
            .unwrap_or_else(|e| panic!("read {sha1_file}: {e}"));
        let sha1_parsed: Value = serde_json::from_str(&sha1_content)
            .unwrap_or_else(|e| panic!("parse {sha1_file}: {e}"));
        assert_eq!(
            sha1_parsed.get("path_pattern").and_then(Value::as_str),
            Some(path_pattern),
            "SHA1 file {sha1_file} must have same path_pattern as {id_file}"
        );
    }

    // --- Thread digest format validation ---
    let thread_files: Vec<&String> = files
        .iter()
        .filter(|f| f.contains("/messages/threads/") && f.ends_with(".md"))
        .collect();
    for thread_rel in &thread_files {
        let content = std::fs::read_to_string(storage_root.join(thread_rel))
            .unwrap_or_else(|e| panic!("read {thread_rel}: {e}"));
        // Thread digest must start with "# Thread "
        assert!(
            content.starts_with("# Thread "),
            "thread digest {thread_rel} must start with '# Thread ' header"
        );
        // Must contain at least one entry separator
        assert!(
            content.contains("---"),
            "thread digest {thread_rel} must contain --- entry separator"
        );
        // Must contain a canonical link
        assert!(
            content.contains("[View canonical]"),
            "thread digest {thread_rel} must contain [View canonical] link"
        );
        // Must contain sender→recipient arrow
        assert!(
            content.contains('→') || content.contains("→"),
            "thread digest {thread_rel} must contain sender → recipient arrow"
        );
    }

    // --- .gitattributes content ---
    let gitattrs = std::fs::read_to_string(storage_root.join(".gitattributes"))
        .unwrap_or_else(|e| panic!("read .gitattributes: {e}"));
    assert!(
        gitattrs.contains("*.json") && gitattrs.contains("*.md"),
        ".gitattributes must declare *.json and *.md as text"
    );

    // --- Notification signal assertions (tool flow) ---
    let notif_tmp = tempfile::TempDir::new().expect("failed to create notifications tempdir");
    let notif_db_path = notif_tmp.path().join("db.sqlite3");
    let notif_db_url = format!("sqlite://{}", notif_db_path.display());
    let notif_storage_root = notif_tmp.path().join("archive");
    let notif_signals_dir = notif_tmp.path().join("signals");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", notif_db_url.as_str()),
        (
            "STORAGE_ROOT",
            notif_storage_root
                .to_str()
                .expect("storage_root must be valid UTF-8"),
        ),
        ("NOTIFICATIONS_ENABLED", "1"),
        ("NOTIFICATIONS_DEBOUNCE_MS", "0"),
        ("NOTIFICATIONS_INCLUDE_METADATA", "1"),
        (
            "NOTIFICATIONS_SIGNALS_DIR",
            notif_signals_dir
                .to_str()
                .expect("signals_dir must be valid UTF-8"),
        ),
    ]);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();

    let project_dir = notif_tmp.path().join("project");
    std::fs::create_dir_all(&project_dir).expect("create notification project dir");
    let project_key = project_dir.to_string_lossy().to_string();
    let project_slug = mcp_agent_mail_core::compute_project_slug(&project_key);

    let ensure_params = CallToolParams {
        name: "ensure_project".to_string(),
        arguments: Some(serde_json::json!({ "human_key": project_key })),
        meta: None,
    };
    let ensure_result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        ensure_params,
        SessionState::new(),
        None,
        None,
    ))
    .unwrap_or_else(|e| panic!("ensure_project failed: {e}"));
    req_id += 1;
    assert!(!ensure_result.is_error, "ensure_project returned error");

    for name in ["BoldCastle", "CalmRiver", "QuietMeadow", "SilverPeak"] {
        let register_params = CallToolParams {
            name: "register_agent".to_string(),
            arguments: Some(serde_json::json!({
                "project_key": project_key.clone(),
                "program": "test",
                "model": "gpt-5",
                "name": name,
            })),
            meta: None,
        };
        let register_result = fastmcp_core::block_on(router.handle_tools_call(
            &McpContext::new(cx.clone(), req_id),
            register_params,
            SessionState::new(),
            None,
            None,
        ))
        .unwrap_or_else(|e| panic!("register_agent failed for {name}: {e}"));
        req_id += 1;
        assert!(
            !register_result.is_error,
            "register_agent returned error for {name}: {:?}",
            register_result.content
        );
    }

    let send_params = CallToolParams {
        name: "send_message".to_string(),
        arguments: Some(serde_json::json!({
            "project_key": project_key,
            "sender_name": "BoldCastle",
            "to": ["CalmRiver"],
            "cc": ["QuietMeadow"],
            "bcc": ["SilverPeak"],
            "subject": "Signal test",
            "body_md": "Hello from notifications test.",
            "importance": "high",
        })),
        meta: None,
    };
    let send_result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        send_params,
        SessionState::new(),
        None,
        None,
    ))
    .unwrap_or_else(|e| panic!("send_message failed: {e}"));
    req_id += 1;
    assert!(
        !send_result.is_error,
        "send_message returned error: {:?}",
        send_result.content
    );

    let send_json = decode_json_from_tool_content(&send_result.content)
        .expect("failed to decode send_message response");
    let message_id = send_json
        .pointer("/deliveries/0/payload/id")
        .and_then(Value::as_i64)
        .expect("send_message response missing deliveries[0].payload.id");

    let signal_root = notif_signals_dir
        .join("projects")
        .join(&project_slug)
        .join("agents");
    let to_signal = signal_root.join("CalmRiver.signal");
    let cc_signal = signal_root.join("QuietMeadow.signal");
    let bcc_signal = signal_root.join("SilverPeak.signal");

    // Flush write-behind queue so notification signals are written to disk
    mcp_agent_mail_storage::wbq_flush();

    assert!(to_signal.exists(), "expected CalmRiver signal file");
    assert!(cc_signal.exists(), "expected QuietMeadow signal file");
    assert!(
        !bcc_signal.exists(),
        "did not expect SilverPeak signal file"
    );

    let to_payload: Value = serde_json::from_str(
        &std::fs::read_to_string(&to_signal).expect("failed to read CalmRiver signal"),
    )
    .expect("failed to parse CalmRiver signal JSON");
    assert_eq!(to_payload["project"], project_slug);
    assert_eq!(to_payload["agent"], "CalmRiver");
    assert_eq!(to_payload["message"]["id"], message_id);
    assert_eq!(to_payload["message"]["from"], "BoldCastle");
    assert_eq!(to_payload["message"]["subject"], "Signal test");
    assert_eq!(to_payload["message"]["importance"], "high");

    let fetch_params = CallToolParams {
        name: "fetch_inbox".to_string(),
        arguments: Some(serde_json::json!({
            "project_key": project_key,
            "agent_name": "CalmRiver",
        })),
        meta: None,
    };
    let fetch_result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx, req_id),
        fetch_params,
        SessionState::new(),
        None,
        None,
    ))
    .unwrap_or_else(|e| panic!("fetch_inbox failed: {e}"));
    assert!(!fetch_result.is_error, "fetch_inbox returned error");

    assert!(
        !to_signal.exists(),
        "expected CalmRiver signal to be cleared after fetch_inbox"
    );
    assert!(cc_signal.exists(), "expected QuietMeadow signal to remain");
}

#[test]
fn tool_filter_profiles_match_fixtures() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fixtures = load_tool_filter_fixtures();

    for case in fixtures.cases {
        let _env_guard = ToolFilterEnvGuard::apply(&case.env);
        let config = mcp_agent_mail_core::Config::from_env();
        let router = mcp_agent_mail_server::build_server(&config).into_router();

        let cx = Cx::for_testing();

        // tools/list
        let tools_result = router
            .handle_tools_list(
                &McpContext::new(cx.clone(), 1),
                ListToolsParams::default(),
                None,
            )
            .expect("tools/list failed");
        let mut actual_tools: Vec<String> =
            tools_result.tools.into_iter().map(|t| t.name).collect();
        actual_tools.sort();

        let mut expected_tools = case.expected_tools.clone();
        expected_tools.sort();

        assert_eq!(
            actual_tools, expected_tools,
            "tools/list mismatch for case {}",
            case.name
        );

        // tooling directory
        let params = ReadResourceParams {
            uri: "resource://tooling/directory".to_string(),
            meta: None,
        };
        let result = fastmcp_core::block_on(router.handle_resources_read(
            &McpContext::new(cx.clone(), 1),
            &params,
            SessionState::new(),
            None,
            None,
        ))
        .expect("tooling directory read failed");
        let dir_json = decode_json_from_resource_contents(&params.uri, &result.contents)
            .expect("tooling directory JSON decode failed");
        let mut directory_tools = extract_tool_names_from_directory(&dir_json);
        directory_tools.sort();

        assert_eq!(
            directory_tools, expected_tools,
            "tooling/directory mismatch for case {}",
            case.name
        );
    }
}

#[test]
fn rust_native_fixture_coverage_matches_classification() {
    let actual = rust_native_tool_names();
    let expected: BTreeSet<String> = [
        "check_file_reservation_conflicts",
        "cleanup_pane_identities",
        "fetch_inbox_events",
        "get_message_delivery_receipt",
        "list_agents",
        "mark_all_read",
        "resolve_pane_identity",
        "revoke_agent_token",
        "rotate_agent_token",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    assert_eq!(
        actual, expected,
        "rust-native fixture coverage drifted from the conformance classification matrix"
    );
}

#[test]
fn run_rust_native_fixtures_against_rust_server_router() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let fixtures = load_rust_native_tool_fixtures();
    let router = &env.router;
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id: u64 = 50_000;
    let pool = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig::from_env())
        .expect("create rust-native conformance pool");

    for fixture in fixtures {
        for case in fixture.cases {
            let case_root = env
                .tmp
                .path()
                .join("rust-native")
                .join(&fixture.tool)
                .join(&case.name);
            let xdg_config_home = case_root.join("xdg");
            let home_dir = case_root.join("home");
            let tmux_bin_dir = case_root.join("bin");
            std::fs::create_dir_all(&xdg_config_home)
                .unwrap_or_else(|e| panic!("create {}: {e}", xdg_config_home.display()));
            std::fs::create_dir_all(&home_dir)
                .unwrap_or_else(|e| panic!("create {}: {e}", home_dir.display()));
            std::fs::create_dir_all(&tmux_bin_dir)
                .unwrap_or_else(|e| panic!("create {}: {e}", tmux_bin_dir.display()));
            write_fake_tmux_script(
                &tmux_bin_dir.join("tmux"),
                &case.setup.tmux_list_panes_lines,
            );

            let mut tokens = BTreeMap::new();
            tokens.insert(
                "__FIXTURE_ROOT__".to_string(),
                case_root.to_string_lossy().to_string(),
            );
            tokens.insert(
                "__XDG_CONFIG_HOME__".to_string(),
                xdg_config_home.to_string_lossy().to_string(),
            );
            tokens.insert(
                "__HOME__".to_string(),
                home_dir.to_string_lossy().to_string(),
            );

            let existing_path = std::env::var("PATH").unwrap_or_default();
            let path_env = if existing_path.is_empty() {
                tmux_bin_dir.to_string_lossy().to_string()
            } else {
                format!("{}:{existing_path}", tmux_bin_dir.to_string_lossy())
            };
            let xdg_config_home_str = xdg_config_home.to_string_lossy().to_string();
            let home_dir_str = home_dir.to_string_lossy().to_string();
            let _case_env = EnvVarGuard::set(&[
                ("XDG_CONFIG_HOME", &xdg_config_home_str),
                ("HOME", &home_dir_str),
                ("PATH", &path_env),
            ]);

            for identity in &case.setup.identity_writes {
                let project_key = resolve_tokens_in_string(&identity.project_key, &tokens);
                let pane_id = resolve_tokens_in_string(&identity.pane_id, &tokens);
                let agent_name = resolve_tokens_in_string(&identity.agent_name, &tokens);
                mcp_agent_mail_core::write_identity(&project_key, &pane_id, &agent_name)
                    .unwrap_or_else(|e| {
                        panic!(
                            "rust-native tool {} case {} failed writing identity ({project_key}, {pane_id}, {agent_name}): {e}",
                            fixture.tool, case.name
                        )
                    });
            }

            for tool_call in &case.setup.tool_calls {
                let resolved_input = resolved_value(&tool_call.input, &tokens);
                if tool_call.name == "register_agent" && fixture.tool != "list_agents" {
                    let project_key = resolved_input
                        .get("project_key")
                        .and_then(Value::as_str)
                        .unwrap_or_else(|| {
                            panic!(
                                "rust-native tool {} case {} setup register_agent missing project_key",
                                fixture.tool, case.name
                            )
                        });
                    let project = fastmcp_core::block_on(
                        mcp_agent_mail_db::queries::get_project_by_human_key(
                            &cx,
                            &pool,
                            project_key,
                        ),
                    )
                    .into_result()
                    .unwrap_or_else(|e| {
                        panic!(
                            "rust-native tool {} case {} setup register_agent project lookup failed for {}: {e}",
                            fixture.tool, case.name, project_key
                        )
                    });
                    let project_id = project.id.unwrap_or_else(|| {
                        panic!(
                            "rust-native tool {} case {} setup register_agent project {} missing id",
                            fixture.tool, case.name, project_key
                        )
                    });
                    let agent_name = resolved_input
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_else(|| {
                            panic!(
                                "rust-native tool {} case {} setup register_agent missing name",
                                fixture.tool, case.name
                            )
                        });
                    let program = resolved_input
                        .get("program")
                        .and_then(Value::as_str)
                        .unwrap_or("test");
                    let model = resolved_input
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("test-model");
                    let task_description = resolved_input
                        .get("task_description")
                        .and_then(Value::as_str)
                        .unwrap_or("Rust-native fixture register_agent setup");
                    insert_open_contact_test_agent(
                        &cx,
                        &pool,
                        project_id,
                        agent_name,
                        program,
                        model,
                        task_description,
                    );
                    continue;
                }

                let arguments = args_from_value(&resolved_input);
                match execute_tool(
                    router,
                    &cx,
                    &budget,
                    &mut req_id,
                    &tool_call.name,
                    arguments,
                ) {
                    Ok(Ok(_)) => {}
                    Ok(Err(err_text)) => panic!(
                        "rust-native tool {} case {} setup call {} returned error: {err_text}",
                        fixture.tool, case.name, tool_call.name
                    ),
                    Err(err_text) => panic!(
                        "rust-native tool {} case {} setup call {} hit router error: {err_text}",
                        fixture.tool, case.name, tool_call.name
                    ),
                }
            }

            let arguments = args_from_value(&resolved_value(&case.input, &tokens));
            match (&case.expect.ok_golden_output_path, &case.expect.err) {
                (Some(golden_path), None) => {
                    let actual = match execute_tool(
                        router,
                        &cx,
                        &budget,
                        &mut req_id,
                        &fixture.tool,
                        arguments,
                    ) {
                        Ok(Ok(value)) => value,
                        Ok(Err(err_text)) => panic!(
                            "rust-native tool {} case {} expected ok, got error: {err_text}",
                            fixture.tool, case.name
                        ),
                        Err(err_text) => panic!(
                            "rust-native tool {} case {} router error: {err_text}",
                            fixture.tool, case.name
                        ),
                    };
                    let expected = load_rust_native_golden(golden_path);
                    let (actual, expected) = normalize_pair(actual, expected, &case.normalize);
                    assert_eq!(
                        actual, expected,
                        "Rust-native golden mismatch for tool {} case {}",
                        fixture.tool, case.name
                    );
                }
                (None, Some(expected_err)) => {
                    match execute_tool(router, &cx, &budget, &mut req_id, &fixture.tool, arguments)
                    {
                        Ok(Ok(value)) => panic!(
                            "rust-native tool {} case {} expected error, got ok: {value}",
                            fixture.tool, case.name
                        ),
                        Ok(Err(err_text)) | Err(err_text) => {
                            assert_expected_error(&err_text, expected_err);
                        }
                    }
                }
                _ => unreachable!("rust-native fixture validation enforces one expectation shape"),
            }
        }
    }
}

fn assert_self_contact_router_rejection(tool_name: &str) {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let project_path = env.tmp.path().join("self-contact-project");
    std::fs::create_dir_all(&project_path).expect("create self-contact fixture project");
    let project_key = project_path.to_string_lossy().into_owned();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id = 20_000;
    let invoke = |tool: &str, input: Value, req_id: &mut u64| {
        execute_tool(
            &env.router,
            &cx,
            &budget,
            req_id,
            tool,
            args_from_value(&input),
        )
        .unwrap_or_else(|error| panic!("{tool} router failure: {error}"))
    };
    let project = invoke(
        "ensure_project",
        serde_json::json!({ "human_key": &project_key }),
        &mut req_id,
    )
    .expect("create self-contact project through router");
    let slug = project["slug"].as_str().expect("project slug");
    let canonical_key = project["human_key"].as_str().expect("project human key");
    let agent = invoke(
        "register_agent",
        serde_json::json!({
            "project_key": &project_key,
            "program": "conformance",
            "model": "contact-contract",
            "name": "BlueLake"
        }),
        &mut req_id,
    )
    .expect("register real self-contact participant");
    assert_eq!(agent["name"], "BlueLake");

    // Project aliases and name normalization must resolve identity before the
    // refusal. Literal input equality would miss these same-identity calls.
    let mut inputs = vec![match tool_name {
        "request_contact" => serde_json::json!({
            "project_key": &project_key,
            "from_agent": "bluelake",
            "to_agent": "BlueLake",
            "to_project": slug
        }),
        "respond_contact" => serde_json::json!({
            "project_key": slug,
            "from_project": &project_key,
            "from_agent": "BlueLake",
            "to_agent": "bluelake",
            "accept": true
        }),
        "macro_contact_handshake" => serde_json::json!({
            "project_key": &project_key,
            "requester": "bluelake",
            "target": "BlueLake",
            "to_project": slug,
            "auto_accept": true,
            "welcome_subject": "Must not deliver a self-contact welcome",
            "welcome_body": "A refused handshake must have no durable side effects."
        }),
        _ => panic!("unexpected contact contract tool: {tool_name}"),
    }];
    if tool_name == "macro_contact_handshake" {
        inputs.push(serde_json::json!({
            "project_key": &project_key,
            "agent_name": "BlueLake",
            "to_agent": format!("project:{slug}#BlueLake"),
            "auto_accept": true,
            "welcome_subject": "Must not deliver an aliased self-contact welcome",
            "welcome_body": "Alias parameters preserve the same refusal contract."
        }));
    }

    for input in inputs {
        let error_text = invoke(tool_name, input, &mut req_id)
            .expect_err("same-project self-contact must be a tool error");
        let error: Value = serde_json::from_str(&error_text)
            .unwrap_or_else(|error| panic!("structured contact error: {error}: {error_text}"));
        assert_eq!(error["error"]["type"], "INVALID_ARGUMENT", "{error}");
        assert_eq!(error["error"]["recoverable"], true, "{error}");
        assert_eq!(
            error["error"]["data"],
            serde_json::json!({ "project_key": canonical_key, "agent_name": "BlueLake" }),
            "{error}"
        );
        let contacts = invoke(
            "list_contacts",
            serde_json::json!({ "project_key": &project_key, "agent_name": "BlueLake" }),
            &mut req_id,
        )
        .expect("read real contact links after refusal");
        assert_eq!(
            contacts,
            serde_json::json!([]),
            "{tool_name} created a link"
        );
        let inbox = invoke(
            "fetch_inbox",
            serde_json::json!({
                "project_key": &project_key,
                "agent_name": "BlueLake",
                "include_bodies": true
            }),
            &mut req_id,
        )
        .expect("read real inbox after refusal");
        assert_eq!(inbox, serde_json::json!([]), "{tool_name} emitted a notice");
    }
    crate::drain_shared_storage();
    let archive_files = collect_archive_files(&env.tmp.path().join("archive"));
    assert!(
        archive_files
            .iter()
            .any(|path| path.ends_with("/profile.json")),
        "real registration must produce an archive profile: {archive_files:?}"
    );
    assert!(
        archive_files.iter().all(|path| {
            !path.contains("/messages/") && !path.contains("/inbox/") && !path.contains("/outbox/")
        }),
        "{tool_name} archived a notice despite refusing self-contact: {archive_files:?}"
    );
}

#[test]
fn self_contact_request_is_typed_and_side_effect_free() {
    assert_self_contact_router_rejection("request_contact");
}

#[test]
fn self_contact_response_is_typed_and_side_effect_free() {
    assert_self_contact_router_rejection("respond_contact");
}

#[test]
fn self_contact_macro_and_aliases_are_typed_and_side_effect_free() {
    assert_self_contact_router_rejection("macro_contact_handshake");
}

#[test]
fn self_contact_guard_preserves_same_name_cross_project_contacts_and_self_messaging() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id = 30_000;
    let invoke = |tool: &str, input: Value, req_id: &mut u64| {
        execute_tool(
            &env.router,
            &cx,
            &budget,
            req_id,
            tool,
            args_from_value(&input),
        )
        .unwrap_or_else(|error| panic!("{tool} router failure: {error}"))
        .unwrap_or_else(|error| panic!("{tool} tool failure: {error}"))
    };
    let mut projects = Vec::new();
    let mut agent_ids = Vec::new();
    for directory in ["contact-source", "contact-target"] {
        let path = env.tmp.path().join(directory);
        std::fs::create_dir_all(&path).expect("create cross-project contact fixture");
        let project = invoke(
            "ensure_project",
            serde_json::json!({ "human_key": path.to_string_lossy() }),
            &mut req_id,
        );
        let agent = invoke(
            "register_agent",
            serde_json::json!({
                "project_key": &project["human_key"],
                "program": "conformance",
                "model": "contact-contract",
                "name": "BlueLake"
            }),
            &mut req_id,
        );
        assert_eq!(agent["name"], "BlueLake");
        agent_ids.push(agent["id"].as_i64().expect("real registered agent id"));
        projects.push(project);
    }
    assert_ne!(
        agent_ids[0], agent_ids[1],
        "same names are distinct identities"
    );
    let source = &projects[0];
    let target = &projects[1];
    let requested = invoke(
        "request_contact",
        serde_json::json!({
            "project_key": &source["human_key"],
            "from_agent": "BlueLake",
            "to_agent": "BlueLake",
            "to_project": &target["slug"]
        }),
        &mut req_id,
    );
    assert_eq!(requested["from_project"], source["human_key"]);
    assert_eq!(requested["to_project"], target["human_key"]);
    assert_eq!(requested["status"], "pending");
    let approved = invoke(
        "respond_contact",
        serde_json::json!({
            "project_key": &target["human_key"],
            "from_project": &source["slug"],
            "from_agent": "BlueLake",
            "to_agent": "BlueLake",
            "accept": true
        }),
        &mut req_id,
    );
    assert_eq!(approved["approved"], true);
    let handshake = invoke(
        "macro_contact_handshake",
        serde_json::json!({
            "project_key": &target["human_key"],
            "requester": "BlueLake",
            "target": "BlueLake",
            "to_project": &source["slug"],
            "auto_accept": true,
            "welcome_subject": "Same-name cross-project welcome",
            "welcome_body": "The project distinguishes these two identities."
        }),
        &mut req_id,
    );
    assert_eq!(handshake["response"]["approved"], true);
    assert_eq!(
        handshake["welcome_message"]["deliveries"][0]["payload"]["project_id"],
        source["id"]
    );
    let self_message = invoke(
        "send_message",
        serde_json::json!({
            "project_key": &source["human_key"],
            "sender_name": "BlueLake",
            "to": ["BlueLake"],
            "subject": "Ordinary self-message",
            "body_md": "Self-messaging needs no self-contact link."
        }),
        &mut req_id,
    );
    assert_eq!(self_message["count"], 1);
    let self_message_id = self_message["deliveries"][0]["payload"]["id"]
        .as_i64()
        .expect("real self-message id");
    let inbox = invoke(
        "fetch_inbox",
        serde_json::json!({
            "project_key": &source["human_key"],
            "agent_name": "BlueLake",
            "include_bodies": true
        }),
        &mut req_id,
    );
    assert!(
        inbox
            .as_array()
            .expect("real source inbox")
            .iter()
            .any(|message| {
                message["id"].as_i64() == Some(self_message_id)
                    && message["subject"] == "Ordinary self-message"
                    && message["body_md"] == "Self-messaging needs no self-contact link."
            }),
        "self-message must reach its own inbox: {inbox}"
    );
    crate::drain_shared_storage();
    assert!(
        collect_archive_files(&env.tmp.path().join("archive"))
            .iter()
            .any(|path| path.contains("/messages/") && path.ends_with(".md")),
        "positive contact and message paths must write real archive messages"
    );
}

#[test]
fn lifecycle_tools_preserve_authorization_roster_and_permanent_deregistration_contract() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let project_path = env.tmp.path().join("lifecycle-project");
    std::fs::create_dir_all(&project_path).expect("create lifecycle fixture project");
    let project_key = project_path.to_string_lossy().into_owned();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id = 10_000;

    let invoke = |tool: &str, input: Value, req_id: &mut u64| {
        execute_tool(
            &env.router,
            &cx,
            &budget,
            req_id,
            tool,
            args_from_value(&input),
        )
        .unwrap_or_else(|error| panic!("{tool} router failure: {error}"))
    };

    invoke(
        "ensure_project",
        serde_json::json!({ "human_key": &project_key }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("ensure_project failed: {error}"));
    let registered = invoke(
        "register_agent",
        serde_json::json!({
            "project_key": &project_key,
            "program": "codex-cli",
            "model": "gpt-5",
            "name": "SilverLake",
            "task_description": "lifecycle conformance"
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("register_agent failed: {error}"));
    let token = registered
        .get("registration_token")
        .and_then(Value::as_str)
        .expect("registration returns authorization token")
        .to_string();

    let retire = invoke(
        "retire_agent",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "SilverLake",
            "registration_token": &token
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("retire_agent failed: {error}"));
    assert_eq!(retire["status"], "retired");
    assert!(retire["retired_at"].is_string());

    let retired_roster = invoke(
        "list_agents",
        serde_json::json!({ "project_key": &project_key }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("list_agents after retire failed: {error}"));
    assert!(
        retired_roster
            .as_array()
            .is_some_and(|agents| agents.iter().all(|agent| agent["name"] != "SilverLake")),
        "retired identity must be absent from the active roster: {retired_roster}"
    );

    let unretire = invoke(
        "unretire_agent",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "SilverLake",
            "registration_token": &token
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("unretire_agent failed: {error}"));
    assert_eq!(unretire["status"], "active");

    let active_roster = invoke(
        "list_agents",
        serde_json::json!({ "project_key": &project_key }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("list_agents after unretire failed: {error}"));
    assert!(
        active_roster
            .as_array()
            .is_some_and(|agents| agents.iter().any(|agent| agent["name"] == "SilverLake")),
        "unretired identity must return to the active roster: {active_roster}"
    );

    let deregistered = invoke(
        "deregister_agent",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "SilverLake",
            "registration_token": &token
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("deregister_agent failed: {error}"));
    assert_eq!(deregistered["status"], "deregistered");
    let first_deregistered_at = deregistered["deregistered_at"].clone();
    assert!(first_deregistered_at.is_string());

    let retry = invoke(
        "deregister_agent",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "SilverLake",
            "registration_token": &token
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("deregister_agent retry failed: {error}"));
    assert_eq!(
        retry["deregistered_at"], first_deregistered_at,
        "idempotent retry must retain the first durable event timestamp"
    );

    let unretire_error = invoke(
        "unretire_agent",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "SilverLake",
            "registration_token": &token
        }),
        &mut req_id,
    )
    .expect_err("deregistered identity cannot be unretired");
    assert!(
        unretire_error.contains("AGENT_DEREGISTERED"),
        "expected typed permanent-lifecycle error, got: {unretire_error}"
    );
}

#[test]
fn credential_tools_rotate_and_revoke_through_the_router_without_exposing_secrets() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let project_path = env.tmp.path().join("credential-project");
    std::fs::create_dir_all(&project_path).expect("create credential fixture project");
    let project_key = project_path.to_string_lossy().into_owned();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id = 15_000;
    let invoke = |tool: &str, input: Value, req_id: &mut u64| {
        execute_tool(
            &env.router,
            &cx,
            &budget,
            req_id,
            tool,
            args_from_value(&input),
        )
        .unwrap_or_else(|error| panic!("{tool} router failure: {error}"))
    };
    invoke(
        "ensure_project",
        serde_json::json!({ "human_key": &project_key }),
        &mut req_id,
    )
    .expect("create credential project");

    for (agent_name, return_token) in [("SilverLake", true), ("GreenStone", false)] {
        let registered = invoke(
            "register_agent",
            serde_json::json!({
                "project_key": &project_key,
                "program": "codex-cli",
                "model": "gpt-5",
                "name": agent_name,
                "task_description": "credential conformance",
                "return_registration_token": true
            }),
            &mut req_id,
        )
        .expect("register credential owner");
        let original_token = registered["registration_token"]
            .as_str()
            .expect("registration returns requested credential");
        let lookup = serde_json::json!({
            "project_key": &project_key,
            "agent_name": agent_name,
            "include_recent_commits": false
        });
        let before = invoke("whois", lookup.clone(), &mut req_id).expect("public identity");
        assert!(before.get("registration_token").is_none());

        let mut rotate = serde_json::json!({
            "project_key": &project_key,
            "agent_name": agent_name,
            "registration_token": original_token
        });
        if return_token {
            rotate["return_registration_token"] = serde_json::json!(true);
        }
        let rotated = invoke("rotate_agent_token", rotate, &mut req_id)
            .expect("current credential authorizes rotation");
        assert_eq!(rotated["agent_id"], registered["id"]);
        assert_eq!(rotated["project_id"], registered["project_id"]);
        assert_eq!(rotated["name"], agent_name);
        assert_eq!(rotated["token_status"], "rotated");
        assert_eq!(rotated["registration_token_returned"], return_token);
        for tool in ["rotate_agent_token", "revoke_agent_token"] {
            let failure = invoke(
                tool,
                serde_json::json!({
                    "project_key": &project_key,
                    "agent_name": agent_name,
                    "registration_token": original_token
                }),
                &mut req_id,
            )
            .expect_err("a rotated credential must not authorize another change");
            assert!(failure.contains("AUTHENTICATION_REQUIRED"), "{failure}");
            assert!(
                !failure.contains(original_token),
                "errors must not echo credentials"
            );
        }

        if return_token {
            let replacement = rotated["registration_token"]
                .as_str()
                .expect("explicit opt-in returns replacement");
            assert_ne!(replacement, "");
            assert_ne!(replacement, original_token);
            let revoked = invoke(
                "revoke_agent_token",
                serde_json::json!({
                    "project_key": &project_key,
                    "agent_name": agent_name,
                    "registration_token": replacement
                }),
                &mut req_id,
            )
            .expect("replacement credential authorizes revocation");
            assert_eq!(revoked["agent_id"], registered["id"]);
            assert_eq!(revoked["project_id"], registered["project_id"]);
            assert_eq!(revoked["name"], agent_name);
            assert_eq!(revoked["token_status"], "revoked");
            assert_eq!(revoked["registration_token_returned"], false);
            assert!(revoked.get("registration_token").is_none());
            for tool in ["rotate_agent_token", "revoke_agent_token"] {
                let failure = invoke(
                    tool,
                    serde_json::json!({
                        "project_key": &project_key,
                        "agent_name": agent_name,
                        "registration_token": replacement
                    }),
                    &mut req_id,
                )
                .expect_err("a revoked credential must not authorize another change");
                assert!(failure.contains("AUTHENTICATION_REQUIRED"), "{failure}");
                assert!(
                    !failure.contains(replacement),
                    "errors must not echo credentials"
                );
            }
        } else {
            assert!(
                rotated.get("registration_token").is_none(),
                "rotation must omit the replacement credential by default"
            );
        }

        let after = invoke("whois", lookup, &mut req_id).expect("public identity survives");
        assert_eq!(
            after, before,
            "credential changes must preserve public identity"
        );
    }
}

#[test]
fn topic_tools_persist_filter_and_inherit_topics_through_the_router() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let project_path = env.tmp.path().join("topic-project");
    std::fs::create_dir_all(&project_path).expect("create topic fixture project");
    let project_key = project_path.to_string_lossy().into_owned();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id = 20_000;

    let invoke = |tool: &str, input: Value, req_id: &mut u64| {
        execute_tool(
            &env.router,
            &cx,
            &budget,
            req_id,
            tool,
            args_from_value(&input),
        )
        .unwrap_or_else(|error| panic!("{tool} router failure: {error}"))
    };

    invoke(
        "ensure_project",
        serde_json::json!({ "human_key": &project_key }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("ensure_project failed: {error}"));
    let sender = invoke(
        "register_agent",
        serde_json::json!({
            "project_key": &project_key,
            "program": "codex-cli",
            "model": "gpt-5",
            "name": "GreenStone",
            "task_description": "topic sender"
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("register sender failed: {error}"));
    let sender_token = sender["registration_token"]
        .as_str()
        .expect("sender registration token")
        .to_string();
    let recipient = invoke(
        "register_agent",
        serde_json::json!({
            "project_key": &project_key,
            "program": "codex-cli",
            "model": "gpt-5",
            "name": "BlueLake",
            "task_description": "topic recipient"
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("register recipient failed: {error}"));
    let recipient_token = recipient["registration_token"]
        .as_str()
        .expect("recipient registration token")
        .to_string();

    let sent = invoke(
        "send_message",
        serde_json::json!({
            "project_key": &project_key,
            "sender_name": "GreenStone",
            "sender_token": &sender_token,
            "to": ["BlueLake"],
            "subject": "Topic witness",
            "body_md": "topic body",
            "topic": "release.v31"
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("send_message failed: {error}"));
    let message_id = sent["deliveries"][0]["payload"]["id"]
        .as_i64()
        .expect("sent message id");
    assert_eq!(sent["deliveries"][0]["payload"]["topic"], "release.v31");

    let inbox = invoke(
        "fetch_inbox",
        serde_json::json!({
            "project_key": &project_key,
            "agent_name": "BlueLake",
            "topic": "RELEASE.V31",
            "include_bodies": true,
            "mark_read": false
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("fetch_inbox topic filter failed: {error}"));
    assert_eq!(inbox.as_array().map(Vec::len), Some(1));
    assert_eq!(inbox[0]["id"].as_i64(), Some(message_id));
    assert_eq!(inbox[0]["body_md"], "topic body");

    let reply = invoke(
        "reply_message",
        serde_json::json!({
            "project_key": &project_key,
            "message_id": message_id,
            "sender_name": "BlueLake",
            "sender_token": &recipient_token,
            "body_md": "topic reply"
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("reply_message failed: {error}"));
    assert_eq!(reply["topic"], "release.v31");

    let topic_messages = invoke(
        "fetch_topic",
        serde_json::json!({
            "project_key": &project_key,
            "topic_name": "Release.V31",
            "include_bodies": true,
            "limit": 10
        }),
        &mut req_id,
    )
    .unwrap_or_else(|error| panic!("fetch_topic failed: {error}"));
    let topic_messages = topic_messages.as_array().expect("fetch_topic array");
    assert_eq!(topic_messages.len(), 2);
    assert!(
        topic_messages
            .iter()
            .all(|message| message["topic"] == "release.v31")
    );
    assert!(
        topic_messages
            .iter()
            .any(|message| message["body_md"] == "topic reply")
    );

    let invalid_topic = invoke(
        "fetch_topic",
        serde_json::json!({
            "project_key": &project_key,
            "topic_name": "../never-stored"
        }),
        &mut req_id,
    )
    .expect_err("invalid topic lookup must fail before querying");
    assert!(
        invalid_topic.contains("INVALID_TOPIC"),
        "expected typed invalid-topic error, got: {invalid_topic}"
    );

    let blank_topic = invoke(
        "fetch_topic",
        serde_json::json!({
            "project_key": &project_key,
            "topic_name": "   "
        }),
        &mut req_id,
    )
    .expect_err("blank required topic lookup must fail");
    assert!(
        blank_topic.contains("INVALID_ARGUMENT"),
        "expected typed blank-topic error, got: {blank_topic}"
    );
}

#[test]
fn backpressure_shedding_rejects_only_shedable_tools_when_enabled() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("backpressure-shedding.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("WORKTREES_ENABLED", "1"),
        ("TOOLS_FILTER_ENABLED", "0"),
        ("BACKPRESSURE_SHEDDING_ENABLED", "1"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);

    let config = mcp_agent_mail_core::Config::from_env();
    assert!(
        config.backpressure_shedding_enabled,
        "test precondition: shedding must be enabled via env"
    );

    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();
    let mut req_id: u64 = 1;

    // Save and restore global metric state because backpressure cache/metrics are process-wide.
    let metrics = mcp_agent_mail_core::metrics::global_metrics();
    let original_pool_total = metrics.db.pool_total_connections.load();
    let original_pool_active = metrics.db.pool_active_connections.load();
    let original_pool_idle = metrics.db.pool_idle_connections.load();
    let original_pool_utilization = metrics.db.pool_utilization_pct.load();
    let original_shedding_enabled = mcp_agent_mail_core::shedding_enabled();

    // Force a deterministic Red level via pool utilization threshold.
    metrics.db.pool_total_connections.set(100);
    metrics.db.pool_active_connections.set(95);
    metrics.db.pool_idle_connections.set(5);
    metrics.db.pool_utilization_pct.set(95);
    let (level, _) = mcp_agent_mail_core::refresh_health_level();
    assert_eq!(
        level,
        mcp_agent_mail_core::HealthLevel::Red,
        "test precondition: forced metrics should classify as Red"
    );

    // Shedable tool should be rejected before tool-specific argument parsing.
    let shedable_params = CallToolParams {
        name: "whois".to_string(),
        arguments: Some(serde_json::json!({
            "project_key": "/tmp/nonexistent-project-for-shedding-test",
            "agent_name": "NoSuchAgent",
        })),
        meta: None,
    };
    let shedable_result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        shedable_params,
        SessionState::new(),
        None,
        None,
    ));
    req_id += 1;
    match shedable_result {
        Ok(call_result) => {
            assert!(call_result.is_error, "expected whois to be shed");
            let text = call_result
                .content
                .first()
                .and_then(|c| match c {
                    LegacyContent::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap_or("<non-text error>");
            assert!(
                text.contains("Server overloaded") && text.contains("whois"),
                "unexpected shed error content: {text}"
            );
        }
        Err(err) => {
            assert!(
                err.message.contains("Server overloaded") && err.message.contains("whois"),
                "unexpected shed router error: {}",
                err.message
            );
        }
    }

    // Non-shedable critical tool should still execute under Red.
    let critical_params = CallToolParams {
        name: "health_check".to_string(),
        arguments: Some(serde_json::json!({})),
        meta: None,
    };
    let critical_result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx, req_id),
        critical_params,
        SessionState::new(),
        None,
        None,
    ))
    .unwrap_or_else(|e| panic!("health_check should not be shed: {e}"));
    assert!(
        !critical_result.is_error,
        "health_check must remain available even under Red"
    );

    // Restore process-global state for other tests.
    metrics.db.pool_total_connections.set(original_pool_total);
    metrics.db.pool_active_connections.set(original_pool_active);
    metrics.db.pool_idle_connections.set(original_pool_idle);
    metrics
        .db
        .pool_utilization_pct
        .set(original_pool_utilization);
    mcp_agent_mail_core::set_shedding_enabled(original_shedding_enabled);
    let _ = mcp_agent_mail_core::refresh_health_level();
}

#[test]
fn product_bus_tools_end_to_end_across_linked_projects() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("product-bus-e2e.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("WORKTREES_ENABLED", "1"),
        ("TOOLS_FILTER_ENABLED", "0"),
        (
            "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS",
            TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS,
        ),
        ("AM_SEARCH_ENGINE", TEST_SEARCH_ENGINE),
        ("LLM_ENABLED", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);
    initialize_runtime_mailbox(&db_url);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();
    let mut req_id: u64 = 1;

    let mut call_tool_json = |name: &str, arguments: Value| -> Value {
        let params = CallToolParams {
            name: name.to_string(),
            arguments: Some(arguments),
            meta: None,
        };
        let result = fastmcp_core::block_on(router.handle_tools_call(
            &McpContext::new(cx.clone(), req_id),
            params,
            SessionState::new(),
            None,
            None,
        ))
        .unwrap_or_else(|e| panic!("{name} failed: {e}"));
        req_id += 1;
        assert!(
            !result.is_error,
            "{name} returned error: {:?}",
            result.content
        );
        decode_json_from_tool_content(&result.content)
            .unwrap_or_else(|e| panic!("{name} returned non-JSON content: {e}"))
    };

    let project_a_dir = tmp.path().join("project-alpha");
    let project_b_dir = tmp.path().join("project-beta");
    let project_c_dir = tmp.path().join("project-gamma-unlinked");
    std::fs::create_dir_all(&project_a_dir).expect("create project alpha dir");
    std::fs::create_dir_all(&project_b_dir).expect("create project beta dir");
    std::fs::create_dir_all(&project_c_dir).expect("create project gamma dir");
    let project_a_key = project_a_dir.to_string_lossy().to_string();
    let project_b_key = project_b_dir.to_string_lossy().to_string();
    let project_c_key = project_c_dir.to_string_lossy().to_string();

    let project_a = call_tool_json(
        "ensure_project",
        serde_json::json!({ "human_key": project_a_key }),
    );
    let project_b = call_tool_json(
        "ensure_project",
        serde_json::json!({ "human_key": project_b_key }),
    );
    let project_c = call_tool_json(
        "ensure_project",
        serde_json::json!({ "human_key": project_c_key }),
    );
    let project_a_id = project_a
        .get("id")
        .and_then(Value::as_i64)
        .expect("ensure_project alpha should include numeric id");
    let project_b_id = project_b
        .get("id")
        .and_then(Value::as_i64)
        .expect("ensure_project beta should include numeric id");
    let project_c_id = project_c
        .get("id")
        .and_then(Value::as_i64)
        .expect("ensure_project gamma should include numeric id");

    let pool = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig::from_env())
        .expect("create conformance product_bus pool");
    for (project_id, agent_name) in [
        (project_a_id, "BlueLake"),
        (project_a_id, "GreenCastle"),
        (project_b_id, "BlueLake"),
        (project_b_id, "RedHarbor"),
        (project_c_id, "BlueLake"),
        (project_c_id, "PurpleBear"),
    ] {
        insert_open_contact_test_agent(
            &cx,
            &pool,
            project_id,
            agent_name,
            "test",
            "test-model",
            "Product bus conformance fixture",
        );
    }

    let shared_thread = "product-bus-thread-e2e";
    insert_test_message(
        &cx,
        &pool,
        project_a_id,
        "GreenCastle",
        "BlueLake",
        "product-bus-e2e alpha",
        "- [ ] ACTION alpha follow-up",
        Some(shared_thread),
    );
    insert_test_message(
        &cx,
        &pool,
        project_b_id,
        "RedHarbor",
        "BlueLake",
        "product-bus-e2e beta",
        "- [ ] ACTION beta follow-up",
        Some(shared_thread),
    );
    insert_test_message(
        &cx,
        &pool,
        project_c_id,
        "PurpleBear",
        "BlueLake",
        "product-bus-e2e gamma unlinked",
        "- [ ] ACTION gamma follow-up",
        Some(shared_thread),
    );

    let product_key = "a1b2c3d4e5f6a7b8c9d0";
    let ensured = call_tool_json(
        "ensure_product",
        serde_json::json!({
            "product_key": product_key,
            "name": "ProductBusE2E"
        }),
    );
    assert_eq!(
        ensured.get("product_uid").and_then(Value::as_str),
        Some(product_key),
        "ensure_product should keep explicit hex product key"
    );

    let _ = call_tool_json(
        "products_link",
        serde_json::json!({
            "product_key": product_key,
            "project_key": project_a_key
        }),
    );
    let _ = call_tool_json(
        "products_link",
        serde_json::json!({
            "product_key": product_key,
            "project_key": project_b_key
        }),
    );

    let search = call_tool_json(
        "search_messages_product",
        serde_json::json!({
            "product_key": product_key,
            "query": "product-bus-e2e",
            "limit": 20
        }),
    );
    let search_rows = search
        .get("result")
        .and_then(Value::as_array)
        .expect("search_messages_product response must include result array");
    assert!(
        search_rows.len() >= 2,
        "expected at least two linked-project hits, got {search_rows:?}"
    );
    let mut search_project_ids = BTreeSet::new();
    for row in search_rows {
        if let Some(project_id) = row.get("project_id").and_then(Value::as_i64) {
            search_project_ids.insert(project_id);
        }
    }
    assert!(search_project_ids.contains(&project_a_id));
    assert!(search_project_ids.contains(&project_b_id));
    assert!(
        !search_project_ids.contains(&project_c_id),
        "unlinked project should not be included in product search"
    );

    let inbox = call_tool_json(
        "fetch_inbox_product",
        serde_json::json!({
            "product_key": product_key,
            "agent_name": "BlueLake",
            "limit": 20,
            "include_bodies": true
        }),
    );
    let inbox_rows = inbox
        .as_array()
        .expect("fetch_inbox_product should return array response");
    assert!(
        inbox_rows.len() >= 2,
        "expected at least two inbox rows from linked projects"
    );
    let mut inbox_project_ids = BTreeSet::new();
    for row in inbox_rows {
        if let Some(project_id) = row.get("project_id").and_then(Value::as_i64) {
            inbox_project_ids.insert(project_id);
        }
    }
    assert!(inbox_project_ids.contains(&project_a_id));
    assert!(inbox_project_ids.contains(&project_b_id));
    assert!(
        !inbox_project_ids.contains(&project_c_id),
        "unlinked project should not be included in product inbox"
    );

    let summary = call_tool_json(
        "summarize_thread_product",
        serde_json::json!({
            "product_key": product_key,
            "thread_id": shared_thread,
            "include_examples": true,
            "llm_mode": false
        }),
    );
    assert_eq!(
        summary.get("thread_id").and_then(Value::as_str),
        Some(shared_thread)
    );
    let participants = summary
        .pointer("/summary/participants")
        .and_then(Value::as_array)
        .expect("summary.participants must be an array");
    let participant_names: BTreeSet<&str> = participants.iter().filter_map(Value::as_str).collect();
    assert!(participant_names.contains("GreenCastle"));
    assert!(participant_names.contains("RedHarbor"));
    assert!(
        !participant_names.contains("PurpleBear"),
        "unlinked project participant should not appear in summary"
    );
    let examples = summary
        .get("examples")
        .and_then(Value::as_array)
        .expect("summary examples must be an array");
    assert!(
        examples.len() >= 2,
        "expected examples from linked projects in thread summary"
    );
}

// ---------------------------------------------------------------------------
// Archive artifact conformance tests
// ---------------------------------------------------------------------------

/// Collect all files under a directory (excluding .git), returning paths relative to root.
fn collect_archive_files(root: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    collect_files_recursive(root, root, &mut files);
    files.sort();
    files
}

fn collect_files_recursive(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" {
            continue;
        }
        if path.is_dir() {
            collect_files_recursive(base, &path, out);
        } else if let Ok(rel) = path.strip_prefix(base) {
            out.push(rel.to_string_lossy().to_string());
        }
    }
}

// Archive artifact conformance assertions are now embedded at the end of
// `run_fixtures_against_rust_server_router` to avoid parallel env var races.

// ---------------------------------------------------------------------------
// Fixture schema drift guard
// ---------------------------------------------------------------------------

#[test]
fn fixture_schema_drift_guard() {
    let fixtures = Fixtures::load_default().expect("failed to load fixtures");
    let rust_native_tools = rust_native_tool_names();

    // Every registered tool must be covered by the captured Python fixture, a
    // focused supplemental compatibility test, or an exact Rust-native golden.
    let tool_names: BTreeSet<&str> = mcp_agent_mail_tools::TOOL_CLUSTER_MAP
        .iter()
        .map(|(name, _)| *name)
        .collect();
    for tool_name in &tool_names {
        let python_fixture = fixtures.tools.get(*tool_name);
        let supplemental_fixture = SUPPLEMENTAL_COMPATIBILITY_TOOLS.contains(tool_name);
        let rust_native_fixture = rust_native_tools.contains(*tool_name);
        assert!(
            python_fixture.is_some() || supplemental_fixture || rust_native_fixture,
            "tool {tool_name} is registered in TOOL_CLUSTER_MAP but has no captured, supplemental-compatibility, or Rust-native fixture"
        );
        if let Some(fixture) = python_fixture {
            assert!(
                !fixture.cases.is_empty(),
                "tool {tool_name} Python-parity fixture has zero cases"
            );
        }
    }

    // Every fixture tool must be in TOOL_CLUSTER_MAP (no stale fixtures).
    for tool_name in fixtures.tools.keys() {
        assert!(
            tool_names.contains(tool_name.as_str()),
            "fixture tool {tool_name} is not in TOOL_CLUSTER_MAP (stale fixture?)"
        );
    }
    for tool_name in &rust_native_tools {
        assert!(
            tool_names.contains(tool_name.as_str()),
            "rust-native fixture tool {tool_name} is not in TOOL_CLUSTER_MAP (stale fixture?)"
        );
    }
    for tool_name in SUPPLEMENTAL_COMPATIBILITY_TOOLS {
        assert!(
            tool_names.contains(tool_name),
            "supplemental compatibility tool {tool_name} is not in TOOL_CLUSTER_MAP (stale classification?)"
        );
        assert!(
            !fixtures.tools.contains_key(*tool_name) && !rust_native_tools.contains(*tool_name),
            "supplemental compatibility tool {tool_name} must have exactly one conformance classification"
        );
    }

    // Every fixture case must have either ok or err expectation (already validated by load,
    // but belt-and-suspenders).
    for (tool_name, fixture) in &fixtures.tools {
        for case in &fixture.cases {
            assert!(
                case.expect.ok.is_some() || case.expect.err.is_some(),
                "tool {tool_name} case {} has neither ok nor err expectation",
                case.name
            );
        }
    }
    for (uri, fixture) in &fixtures.resources {
        for case in &fixture.cases {
            assert!(
                case.expect.ok.is_some() || case.expect.err.is_some(),
                "resource {uri} case {} has neither ok nor err expectation",
                case.name
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Coverage completeness assertions
// ---------------------------------------------------------------------------

#[test]
fn fixture_tool_error_case_coverage() {
    let fixtures = Fixtures::load_default().expect("failed to load fixtures");

    // These tools MUST have at least one error case (they have well-defined error paths).
    let tools_requiring_error_cases = [
        "ensure_project",                 // relative path -> error
        "file_reservation_paths",         // empty paths -> error
        "force_release_file_reservation", // force release missing -> error
        "search_messages",                // empty query -> error
        "summarize_thread",               // empty thread_id -> error
        "whois",                          // non-existent agent -> error
        "renew_file_reservations",        // insufficient seconds -> error
        "send_message",                   // non-existent sender -> error
    ];

    for tool_name in &tools_requiring_error_cases {
        let fixture = fixtures
            .tools
            .get(*tool_name)
            .unwrap_or_else(|| panic!("fixture missing for {tool_name}"));
        let has_error_case = fixture.cases.iter().any(|c| c.expect.err.is_some());
        assert!(
            has_error_case,
            "tool {tool_name} should have at least one error case fixture"
        );
    }
}

#[test]
fn fixture_tool_happy_and_failure_shape_coverage() {
    let fixtures = Fixtures::load_default().expect("failed to load fixtures");
    let rust_native_shapes = rust_native_tool_case_shapes();
    let handwritten_failure_tools: BTreeSet<&str> = handwritten_tool_failure_cases()
        .into_iter()
        .map(|case| case.tool_name)
        .collect();
    let handwritten_happy_tools = handwritten_tool_happy_case_tools();

    for &(tool_name, _) in mcp_agent_mail_tools::TOOL_CLUSTER_MAP {
        let python_fixture = fixtures.tools.get(tool_name);
        let python_has_ok = python_fixture
            .is_some_and(|fixture| fixture.cases.iter().any(|case| case.expect.ok.is_some()));
        let python_has_err = python_fixture
            .is_some_and(|fixture| fixture.cases.iter().any(|case| case.expect.err.is_some()));
        let (rust_has_ok, rust_has_err) = rust_native_shapes
            .get(tool_name)
            .copied()
            .unwrap_or((false, false));
        let handwritten_has_ok = handwritten_happy_tools.contains(tool_name);
        let handwritten_has_err = handwritten_failure_tools.contains(tool_name);

        assert!(
            python_has_ok || rust_has_ok || handwritten_has_ok,
            "tool {tool_name} must have at least one happy-path conformance case"
        );
        assert!(
            python_has_err || rust_has_err || handwritten_has_err,
            "tool {tool_name} must have at least one failure-shape conformance case"
        );
    }
}

#[test]
fn handwritten_tool_failure_cases_match_rust_router() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id: u64 = 1;

    for case in handwritten_tool_failure_cases() {
        match execute_tool(
            &env.router,
            &cx,
            &budget,
            &mut req_id,
            case.tool_name,
            Some(case.input),
        ) {
            Ok(Ok(value)) => panic!(
                "tool {} case {} expected error, got ok: {value}",
                case.tool_name, case.case_name
            ),
            Ok(Err(err_text)) | Err(err_text) => {
                assert_expected_error(&err_text, &case.expected_err);
            }
        }
    }
}

#[test]
fn force_release_file_reservation_happy_path_is_covered() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("force-release-happy.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    // Unexpired leases require complete workspace activity evidence. A
    // missing directory is an unknown signal, never proof of inactivity.
    let project_path = tmp.path().join("force-release-project");
    init_fixture_repo(&project_path);
    let history = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Conformance",
            "-c",
            "user.email=conformance@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "conformance: known inactive workspace history",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .current_dir(&project_path)
        .status()
        .expect("create physical workspace history");
    assert!(
        history.success(),
        "create physical workspace history: {history}"
    );
    let project_key = project_path.to_string_lossy().into_owned();
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("TOOLS_FILTER_ENABLED", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
        ("FILE_RESERVATION_INACTIVITY_SECONDS", "0"),
        ("FILE_RESERVATION_ACTIVITY_GRACE_SECONDS", "0"),
    ]);
    initialize_runtime_mailbox(&db_url);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let mut req_id: u64 = 1;

    execute_tool(
        &router,
        &cx,
        &budget,
        &mut req_id,
        "ensure_project",
        Some(serde_json::json!({ "human_key": project_key.as_str() })),
    )
    .expect("ensure_project router")
    .expect("ensure_project ok");

    for name in ["BlueLake", "GreenCastle"] {
        execute_tool(
            &router,
            &cx,
            &budget,
            &mut req_id,
            "register_agent",
            Some(serde_json::json!({
                "project_key": project_key.as_str(),
                "program": "codex-cli",
                "model": "gpt-5",
                "name": name
            })),
        )
        .unwrap_or_else(|err| panic!("register_agent router error for {name}: {err}"))
        .unwrap_or_else(|err| panic!("register_agent tool error for {name}: {err}"));
    }

    let reservation = execute_tool(
        &router,
        &cx,
        &budget,
        &mut req_id,
        "file_reservation_paths",
        Some(serde_json::json!({
            "project_key": project_key.as_str(),
            "agent_name": "BlueLake",
            "paths": ["nonexistent-force-release-path.rs"],
            "ttl_seconds": 3600,
            "exclusive": true,
            "reason": "conformance-force-release"
        })),
    )
    .expect("file_reservation_paths router")
    .expect("file_reservation_paths ok");
    let reservation_id = reservation
        .pointer("/granted/0/id")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| panic!("reservation response missing granted[0].id: {reservation}"));

    let released = execute_tool(
        &router,
        &cx,
        &budget,
        &mut req_id,
        "force_release_file_reservation",
        Some(serde_json::json!({
            "project_key": project_key.as_str(),
            "agent_name": "GreenCastle",
            "file_reservation_id": reservation_id,
            "note": "conformance happy path",
            "notify_previous": false
        })),
    )
    .expect("force_release_file_reservation router")
    .expect("force_release_file_reservation ok");

    assert_eq!(released["released"], 1);
    assert_eq!(released["reservation"]["id"], reservation_id);
    assert_eq!(released["reservation"]["agent"], "BlueLake");
    assert_eq!(
        released["reservation"]["path_pattern"],
        "nonexistent-force-release-path.rs"
    );
    assert_eq!(released["reservation"]["notified"], false);
    let reasons = released["reservation"]["stale_reasons"]
        .as_array()
        .expect("release includes the observed activity evidence");
    assert!(
        reasons
            .iter()
            .any(|reason| reason == "path_pattern_unmatched")
    );
    for refused in [
        "workspace_unavailable",
        "filesystem_activity_unknown",
        "git_activity_unknown",
        "lease_expired",
    ] {
        assert!(
            reasons.iter().all(|reason| reason != refused),
            "the unexpired happy path requires complete inactivity evidence: {reasons:?}"
        );
    }
}

#[test]
fn generated_non_object_arguments_are_rejected_for_every_tool() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup_fixture_env();
    let cx = Cx::for_testing();
    let budget = Budget::INFINITE;
    let req_id = Cell::new(1_u64);
    let tool_names: Vec<&'static str> = mcp_agent_mail_tools::TOOL_CLUSTER_MAP
        .iter()
        .map(|(name, _)| *name)
        .collect();
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 16,
        ..ProptestConfig::default()
    });

    runner
        .run(&generated_malformed_argument_strategy(), |input| {
            for tool_name in &tool_names {
                let mut next_req_id = req_id.get();
                let result = execute_tool(
                    &env.router,
                    &cx,
                    &budget,
                    &mut next_req_id,
                    tool_name,
                    Some(input.clone()),
                );
                req_id.set(next_req_id);

                let err_text = match result {
                    Ok(Ok(value)) => {
                        return Err(TestCaseError::fail(format!(
                            "tool {tool_name} accepted malformed non-object arguments {input}: {value}"
                        )));
                    }
                    Ok(Err(err_text)) | Err(err_text) => err_text,
                };
                prop_assert!(
                    looks_like_argument_deserialization_error(&err_text),
                    "tool {} returned non-parser error for malformed non-object arguments {}: {}",
                    tool_name,
                    input,
                    err_text
                );
            }
            Ok(())
        })
        .expect("non-object argument parser property should hold for every tool");
}

#[test]
fn fixture_resource_identity_coverage() {
    let fixtures = Fixtures::load_default().expect("failed to load fixtures");

    // resource://identity/{project} must be covered.
    let has_identity = fixtures
        .resources
        .keys()
        .any(|uri| uri.starts_with("resource://identity/"));
    assert!(
        has_identity,
        "fixtures must include at least one resource://identity/{{project}} case"
    );
}

// ---------------------------------------------------------------------------
// Resource query routing edge cases (fastmcp matching behavior)
// ---------------------------------------------------------------------------

#[test]
fn resource_query_router_projects_limit_and_contains_are_honored() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("projects-query-routing.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("TOOLS_FILTER_ENABLED", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();
    let mut req_id: u64 = 1;

    // Seed multiple projects so filtering/limits are observable.
    let project_keys = [
        "/tmp/router-query-alpha",
        "/tmp/router-query-mail-one",
        "/tmp/router-query-mail-two",
    ];
    for human_key in project_keys {
        let params = CallToolParams {
            name: "ensure_project".to_string(),
            arguments: Some(serde_json::json!({ "human_key": human_key })),
            meta: None,
        };
        let result = fastmcp_core::block_on(router.handle_tools_call(
            &McpContext::new(cx.clone(), req_id),
            params,
            SessionState::new(),
            None,
            None,
        ));
        req_id += 1;
        let call_result = result.unwrap_or_else(|e| panic!("ensure_project failed: {e}"));
        assert!(!call_result.is_error, "ensure_project returned error");
    }

    // Critical assertion: query URI must route to query-aware resource behavior.
    let params = ReadResourceParams {
        uri: "resource://projects?contains=mail&limit=1".to_string(),
        meta: None,
    };
    let result = fastmcp_core::block_on(router.handle_resources_read(
        &McpContext::new(cx.clone(), req_id),
        &params,
        SessionState::new(),
        None,
        None,
    ));
    let read_result = result.expect("projects query read should succeed");
    let json = decode_json_from_resource_contents(&params.uri, &read_result.contents)
        .expect("projects query response should decode");
    let projects = json
        .as_array()
        .unwrap_or_else(|| panic!("expected projects array, got: {json}"));
    assert_eq!(
        projects.len(),
        1,
        "expected limit=1 to be honored for resource://projects query route"
    );

    let first = &projects[0];
    let slug_has_mail = first
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("mail"));
    let human_key_has_mail = first
        .get("human_key")
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("mail"));
    assert!(
        slug_has_mail || human_key_has_mail,
        "expected contains=mail filter to be honored, got row: {first}"
    );

    let zero_params = ReadResourceParams {
        uri: "resource://projects?limit=0".to_string(),
        meta: None,
    };
    let zero_result = fastmcp_core::block_on(router.handle_resources_read(
        &McpContext::new(cx, 1),
        &zero_params,
        SessionState::new(),
        None,
        None,
    ))
    .expect("projects limit=0 read should succeed");
    let zero_json = decode_json_from_resource_contents(&zero_params.uri, &zero_result.contents)
        .expect("projects limit=0 response should decode");
    let zero_projects = zero_json
        .as_array()
        .unwrap_or_else(|| panic!("expected projects array, got: {zero_json}"));
    assert!(
        zero_projects.is_empty(),
        "expected limit=0 to return empty list, got: {zero_json}"
    );
}

#[test]
fn resource_query_router_projects_invalid_query_values_surface_errors() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("projects-query-errors.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("TOOLS_FILTER_ENABLED", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();

    let invalid_cases = [
        ("resource://projects?limit=NaN", "Invalid limit"),
        (
            "resource://projects?format=xml",
            "Unsupported projects format",
        ),
    ];

    for (idx, (uri, expected_substr)) in invalid_cases.into_iter().enumerate() {
        let params = ReadResourceParams {
            uri: uri.to_string(),
            meta: None,
        };
        let result = fastmcp_core::block_on(router.handle_resources_read(
            &McpContext::new(cx.clone(), u64::try_from(idx + 1).expect("request id")),
            &params,
            SessionState::new(),
            None,
            None,
        ));

        match result {
            Err(err) => {
                assert!(
                    err.message.contains(expected_substr),
                    "expected router error to contain {:?}, got {:?} for URI {}",
                    expected_substr,
                    err.message,
                    uri
                );
            }
            Ok(read_result) => {
                let text = read_result
                    .contents
                    .first()
                    .and_then(|c| match c {
                        LegacyResourceContent::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .unwrap_or("<non-text>");
                assert!(
                    text.contains(expected_substr),
                    "expected query validation error containing {expected_substr:?}, got successful content {text:?} for URI {uri}"
                );
            }
        }
    }
}

#[test]
fn resource_router_error_cases_missing_projects_invalid_uris_and_bad_params() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("resource-error-cases.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap_or_default()),
        ("TOOLS_FILTER_ENABLED", "0"),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();

    let cases: [(&str, &[&str]); 4] = [
        (
            "resource://project/does-not-exist",
            &["Project not found", "project not found"],
        ),
        (
            "resource://message/not-a-number",
            &["Invalid message ID", "invalid message id"],
        ),
        (
            "resource://message/1",
            &["project query parameter is required"],
        ),
        (
            "resource://definitely-not-real/123",
            &["Unknown resource", "unknown resource", "not found"],
        ),
    ];

    for (idx, (uri, expected_any)) in cases.into_iter().enumerate() {
        let params = ReadResourceParams {
            uri: uri.to_string(),
            meta: None,
        };
        let result = fastmcp_core::block_on(router.handle_resources_read(
            &McpContext::new(cx.clone(), u64::try_from(idx + 1).expect("request id")),
            &params,
            SessionState::new(),
            None,
            None,
        ));

        let contains_any = |text: &str| -> bool {
            let lower = text.to_ascii_lowercase();
            expected_any
                .iter()
                .any(|needle| text.contains(needle) || lower.contains(&needle.to_ascii_lowercase()))
        };

        match result {
            Err(err) => {
                assert!(
                    contains_any(&err.message),
                    "expected one of {:?}, got error {:?} for URI {}",
                    expected_any,
                    err.message,
                    uri
                );
            }
            Ok(read_result) => {
                let text = read_result
                    .contents
                    .first()
                    .and_then(|c| match c {
                        LegacyResourceContent::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .unwrap_or("<non-text>");
                assert!(
                    contains_any(text),
                    "expected one of {expected_any:?}, got successful content {text:?} for URI {uri}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TOON format parameter handling
// ---------------------------------------------------------------------------

#[test]
fn toon_format_resolution_json_fallback() {
    // When TOON_BIN is empty (no encoder available), format requests should
    // resolve to JSON or produce a TOON envelope with fallback data.
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("toon-test.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap()),
        ("TOOLS_FILTER_ENABLED", "0"),
        (
            "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS",
            TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS,
        ),
        ("AM_SEARCH_ENGINE", TEST_SEARCH_ENGINE),
        ("TOON_BIN", ""),
        ("TOON_TRU_BIN", ""),
        ("MCP_AGENT_MAIL_OUTPUT_FORMAT", ""),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
    ]);
    initialize_runtime_mailbox(&db_url);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();

    // Call health_check - should work regardless of TOON config.
    let params = CallToolParams {
        name: "health_check".to_string(),
        arguments: None,
        meta: None,
    };
    let result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx, 1),
        params,
        SessionState::new(),
        None,
        None,
    ));
    let call_result = result.expect("health_check should not fail");
    assert!(!call_result.is_error, "health_check should succeed");

    let json = decode_json_from_tool_content(&call_result.content)
        .expect("health_check should return JSON");
    assert_eq!(
        json.get("status").and_then(|v| v.as_str()),
        Some("ok"),
        "health_check must return status=ok: {json}"
    );
}

// ---------------------------------------------------------------------------
// LLM mode parameter acceptance
// ---------------------------------------------------------------------------

#[test]
fn llm_mode_parameter_accepted_by_tools() {
    // Verify that tools accepting llm_mode parameter don't reject it.
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("llm-test.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");
    let _env_guard = EnvVarGuard::set(&[
        ("DATABASE_URL", &db_url),
        ("STORAGE_ROOT", storage.to_str().unwrap()),
        ("TOOLS_FILTER_ENABLED", "0"),
        (
            "AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS",
            TEST_STARTUP_SEARCH_BACKFILL_DELAY_SECS,
        ),
        ("AM_SEARCH_ENGINE", TEST_SEARCH_ENGINE),
        ("TOON_BIN", ""),
        ("TOON_TRU_BIN", ""),
        ("MCP_AGENT_MAIL_OUTPUT_FORMAT", ""),
        ("AGENT_NAME_ENFORCEMENT_MODE", "coerce"),
        // The conformance fixture switch, as the fixture runner sets it.
        ("LLM_ENABLED", "1"),
        ("LLM_DEFAULT_MODEL", "conformance-stub"),
        ("MCP_AGENT_MAIL_LLM_STUB", "1"),
        ("AM_TEST_MODE", "1"),
        // The product bus (summarize_thread_product) is gated on worktrees.
        ("WORKTREES_ENABLED", "1"),
    ]);
    initialize_runtime_mailbox(&db_url);

    let config = mcp_agent_mail_core::Config::from_env();
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();
    let mut req_id: u64 = 1;
    let project_key = tmp
        .path()
        .join("llm-mode-test-project")
        .to_string_lossy()
        .to_string();

    // Set up project + agents + message for summarize_thread.
    let params = CallToolParams {
        name: "ensure_project".to_string(),
        arguments: Some(serde_json::json!({ "human_key": project_key.as_str() })),
        meta: None,
    };
    let result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        params,
        SessionState::new(),
        None,
        None,
    ));
    req_id += 1;
    let call_result = result.unwrap_or_else(|e| panic!("ensure_project setup failed: {e}"));
    assert!(!call_result.is_error, "ensure_project setup returned error");
    let ensure_project_json = decode_json_from_tool_content(&call_result.content)
        .expect("ensure_project should return JSON");
    let project_id = ensure_project_json
        .get("id")
        .and_then(Value::as_i64)
        .expect("ensure_project should return numeric id");

    let pool = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig::from_env())
        .expect("create conformance llm_mode pool");
    for agent_name in ["BlueLake", "GreenCastle"] {
        insert_open_contact_test_agent(
            &cx,
            &pool,
            project_id,
            agent_name,
            "test",
            "test-model",
            "LLM mode conformance fixture",
        );
    }

    insert_test_message(
        &cx,
        &pool,
        project_id,
        "BlueLake",
        "GreenCastle",
        "LLM mode test",
        "Testing llm_mode=false parameter.",
        Some("llm-test-thread"),
    );
    insert_test_message(
        &cx,
        &pool,
        project_id,
        "GreenCastle",
        "BlueLake",
        "LLM mode second thread",
        "A second thread for the multi-thread digest.",
        Some("llm-test-thread-2"),
    );

    // summarize_thread with llm_mode=false should succeed (no LLM call attempted).
    let params = CallToolParams {
        name: "summarize_thread".to_string(),
        arguments: Some(serde_json::json!({
            "project_key": project_key.as_str(),
            "thread_id": "llm-test-thread",
            "llm_mode": false
        })),
        meta: None,
    };
    let result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        params,
        SessionState::new(),
        None,
        None,
    ));
    req_id += 1;
    let call_result = result.expect("summarize_thread should not fail with llm_mode=false");
    assert!(
        !call_result.is_error,
        "summarize_thread should succeed with llm_mode=false"
    );
    let json = decode_json_from_tool_content(&call_result.content)
        .expect("summarize_thread should return JSON");
    assert_eq!(
        json.get("thread_id").and_then(|v| v.as_str()),
        Some("llm-test-thread"),
        "thread_id should match"
    );
    // br-kp1in.21 negative: the fixture switch is on, but llm_mode=false never
    // reaches it, so the heuristic summary carries neither marker nor canned text.
    assert!(json.get("llm_stub").is_none(), "{json}");
    assert!(!json.to_string().contains(LLM_FIXTURE_KEY_POINT), "{json}");

    // macro_prepare_thread with llm_mode=false should succeed.
    let params = CallToolParams {
        name: "macro_prepare_thread".to_string(),
        arguments: Some(serde_json::json!({
            "project_key": project_key.as_str(),
            "agent_name": "GreenCastle",
            "thread_id": "llm-test-thread",
            "program": "test",
            "model": "test-model",
            "register_if_missing": false,
            "llm_mode": false
        })),
        meta: None,
    };
    let result = fastmcp_core::block_on(router.handle_tools_call(
        &McpContext::new(cx.clone(), req_id),
        params,
        SessionState::new(),
        None,
        None,
    ));
    req_id += 1;
    let call_result = result.expect("macro_prepare_thread should not fail with llm_mode=false");
    assert!(
        !call_result.is_error,
        "macro_prepare_thread should succeed with llm_mode=false: {:?}",
        call_result.content
    );
    let json = decode_json_from_tool_content(&call_result.content)
        .expect("macro_prepare_thread should return JSON");
    assert!(json["thread"].get("llm_stub").is_none(), "{json}");

    // br-kp1in.21: every response refined with the fixture's canned text says
    // so, on each LLM-refined path, next to the canned text itself.
    let call = |name: &str, arguments: Value, id: u64| -> Value {
        let result = fastmcp_core::block_on(router.handle_tools_call(
            &McpContext::new(cx.clone(), id),
            CallToolParams {
                name: name.to_string(),
                arguments: Some(arguments),
                meta: None,
            },
            SessionState::new(),
            None,
            None,
        ));
        let call_result = result.unwrap_or_else(|e| panic!("{name} failed: {e}"));
        assert!(
            !call_result.is_error,
            "{name} returned an error: {:?}",
            call_result.content
        );
        decode_json_from_tool_content(&call_result.content)
            .unwrap_or_else(|e| panic!("{name} should return JSON: {e}"))
    };

    let single = call(
        "summarize_thread",
        serde_json::json!({
            "project_key": project_key.as_str(),
            "thread_id": "llm-test-thread",
            "llm_mode": true
        }),
        req_id,
    );
    assert!(
        single.to_string().contains(LLM_FIXTURE_KEY_POINT),
        "{single}"
    );
    assert_eq!(single["llm_stub"], Value::Bool(true), "{single}");

    let multi = call(
        "summarize_thread",
        serde_json::json!({
            "project_key": project_key.as_str(),
            "thread_id": "llm-test-thread,llm-test-thread-2",
            "llm_mode": true
        }),
        req_id + 1,
    );
    assert!(
        multi.to_string().contains(LLM_FIXTURE_DIGEST_KEY_POINT),
        "{multi}"
    );
    assert_eq!(multi["llm_stub"], Value::Bool(true), "{multi}");

    let prepared = call(
        "macro_prepare_thread",
        serde_json::json!({
            "project_key": project_key.as_str(),
            "agent_name": "GreenCastle",
            "thread_id": "llm-test-thread",
            "program": "test",
            "model": "test-model",
            "register_if_missing": false,
            "llm_mode": true
        }),
        req_id + 2,
    );
    assert!(
        prepared.to_string().contains(LLM_FIXTURE_KEY_POINT),
        "{prepared}"
    );
    assert_eq!(
        prepared["thread"]["llm_stub"],
        Value::Bool(true),
        "{prepared}"
    );

    let product_key = "0123456789abcdef0123";
    call(
        "ensure_product",
        serde_json::json!({ "product_key": product_key, "name": "LlmStubBus" }),
        req_id + 3,
    );
    call(
        "products_link",
        serde_json::json!({ "product_key": product_key, "project_key": project_key.as_str() }),
        req_id + 4,
    );
    let product = call(
        "summarize_thread_product",
        serde_json::json!({
            "product_key": product_key,
            "thread_id": "llm-test-thread",
            "llm_mode": true
        }),
        req_id + 5,
    );
    assert!(
        product.to_string().contains(LLM_FIXTURE_KEY_POINT),
        "{product}"
    );
    assert_eq!(product["llm_stub"], Value::Bool(true), "{product}");
}

/// Key points that only the conformance fixture completion produces
/// (`mcp_agent_mail_tools::llm`'s fixture text for single-thread summaries and
/// multi-thread digests).
const LLM_FIXTURE_KEY_POINT: &str = "API migration planned for next sprint";
const LLM_FIXTURE_DIGEST_KEY_POINT: &str =
    "API schema and DB migration are the two main workstreams";
