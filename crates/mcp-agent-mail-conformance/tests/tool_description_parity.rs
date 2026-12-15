//! Compatibility checks for the supported tool inventory and input schemas.
//!
//! The historical fixture began as a Python snapshot, but Rust owns current
//! tool prose and may revise it freely. The fixture remains useful for proving
//! that supported tools and their legacy input shapes have not been removed.

use fastmcp::legacy_2024::LegacyResourceContent;
use fastmcp::{Cx, ListToolsParams, McpContext, ReadResourceParams, Tool};
use fastmcp_core::SessionState;
use mcp_agent_mail_tools::resources::{ToolDirectory, ToolMetricsResponse};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// Serialization guard for tests that instantiate temporary server instances.
fn env_lock() -> &'static Mutex<()> {
    crate::process_env_lock()
}

/// A tool entry from the Python reference fixture.
#[derive(Debug, Deserialize)]
struct FixtureTool {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

/// Root structure of `tool_descriptions.json` fixture.
#[derive(Debug, Deserialize)]
struct ToolDescriptionsFixture {
    tools: Vec<FixtureTool>,
}

/// Python-only tools that exist in the Python server but not in Rust.
/// These are window-management tools not yet ported.
const PYTHON_ONLY_TOOLS: &[&str] = &[
    "expire_window",
    "fetch_summary",
    "list_window_identities",
    "rename_window",
    "summarize_recent",
];

/// Rust-native tools that do not have entries in the shared description fixture.
const TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE: &[&str] = &[
    "check_file_reservation_conflicts",
    "cleanup_pane_identities",
    "fetch_inbox_events",
    "get_message_delivery_receipt",
    "list_agents",
    "mark_all_read",
    "resolve_pane_identity",
    "revoke_agent_token",
    "rotate_agent_token",
];

/// Load the Python reference fixture.
fn load_fixture() -> ToolDescriptionsFixture {
    let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/fixtures/tool_descriptions.json");
    let content = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("Failed to read fixture at {}: {e}", fixture_path.display()));
    serde_json::from_str(&content).unwrap_or_else(|e| panic!("Failed to parse fixture JSON: {e}"))
}

/// Build a Rust MCP server with all features enabled and return the tool list.
fn get_rust_tools() -> Vec<Tool> {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("desc-parity.sqlite3");
    let db_url = format!("sqlite://{}", db_path.display());
    let storage = tmp.path().join("archive");

    let mut config = mcp_agent_mail_core::Config::from_env();
    config.database_url = db_url;
    config.storage_root = storage;
    config.worktrees_enabled = true;
    config.tool_filter.enabled = false;
    let router = mcp_agent_mail_server::build_server(&config).into_router();
    let cx = Cx::for_testing();

    let tools_result = router
        .handle_tools_list(&McpContext::new(cx, 1), ListToolsParams::default(), None)
        .expect("tools/list failed");

    tools_result.tools
}

fn description_matches_fixture(expected: &str, actual: &str) -> bool {
    actual == expected
        || actual
            .strip_prefix(expected)
            .is_some_and(|suffix| suffix.starts_with("\n\n"))
}

fn tool_contract_errors(tool: &Tool) -> Vec<String> {
    let mut errors = Vec::new();
    if tool
        .description
        .as_deref()
        .is_none_or(|description| description.trim().is_empty())
    {
        errors.push(format!("[{}] empty description", tool.name));
    }
    if tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
        || !tool
            .input_schema
            .get("properties")
            .is_some_and(Value::is_object)
    {
        errors.push(format!("[{}] invalid input schema", tool.name));
    }
    errors
}

fn tool_surface_errors(
    config: &mcp_agent_mail_core::Config,
    tools: &[Tool],
    directory: &ToolDirectory,
    metrics: &ToolMetricsResponse,
) -> Vec<String> {
    let expected: BTreeSet<&str> = mcp_agent_mail_tools::TOOL_SPECS
        .iter()
        .filter(|spec| config.should_expose_tool(spec.name, spec.cluster))
        .map(|spec| spec.name)
        .collect();
    let registered: BTreeSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let mut errors = Vec::new();
    if registered != expected || registered.len() != tools.len() {
        errors.push("registered tools differ from the canonical filtered inventory".to_string());
    }
    for tool in tools {
        errors.extend(tool_contract_errors(tool));
    }
    let metric_names: BTreeSet<&str> = metrics
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    if metric_names != registered || metric_names.len() != metrics.tools.len() {
        errors.push("metric inventory differs from registered tools".to_string());
    }
    for metric in &metrics.tools {
        let Some(spec) = mcp_agent_mail_tools::tool_spec(&metric.name) else {
            errors.push(format!("[{}] unknown metric tool", metric.name));
            continue;
        };
        if metric.cluster != spec.cluster
            || metric.complexity != spec.metadata.complexity
            || !metric.capabilities.iter().map(String::as_str).eq(spec
                .metadata
                .capabilities
                .iter()
                .copied())
        {
            errors.push(format!("[{}] incorrect metric metadata", metric.name));
        }
    }
    let mut directory_names = BTreeSet::new();
    for cluster in &directory.clusters {
        for tool in &cluster.tools {
            for name in &tool.related {
                if !registered.contains(name.as_str()) {
                    errors.push(format!("[{}] unavailable related tool {name}", tool.name));
                }
            }
            if !directory_names.insert(tool.name.as_str()) {
                errors.push(format!("[{}] duplicated directory entry", tool.name));
            }
            if mcp_agent_mail_tools::tool_spec(&tool.name)
                .is_none_or(|spec| spec.directory_section != cluster.name)
            {
                errors.push(format!("[{}] incorrect directory section", tool.name));
            }
        }
    }
    if directory_names != registered {
        errors.push("directory inventory differs from registered tools".to_string());
    }
    for book in &directory.playbooks {
        for name in &book.sequence {
            if !registered.contains(name.as_str()) {
                errors.push(format!(
                    "[{}] unavailable playbook step {name}",
                    book.workflow
                ));
            }
        }
    }
    errors
}

fn normalized_required(schema: &Value) -> BTreeSet<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|name| *name != "format")
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn normalized_property_names(schema: &Value) -> BTreeSet<String> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.keys()
                .filter(|name| name.as_str() != "format")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Normalize a JSON Schema property to its non-null base type.
///
/// Nullable parameters have two legal spellings and both must map to the
/// same base type:
///
/// - `{"anyOf": [{"type": "integer"}, {"type": "null"}]}`
/// - `{"type": ["integer", "null"]}` — what fastmcp >= 0.7.1 publishes for
///   `Option<T>` tool parameters so callers may spell "omitted" as an
///   explicit JSON `null` (CHANGELOG v0.3.31, GH#255). This is the intended
///   wire contract, not a regression: the base type is still asserted
///   against the Python fixture, only the `null` widening is normalized away.
///
/// A property with no non-null type at all still returns `None` so a real
/// type regression keeps failing the comparison.
fn normalized_property_type(prop: &Value) -> Option<String> {
    if let Some(kind) = prop.get("type").and_then(Value::as_str) {
        return Some(kind.to_string());
    }
    let mut non_null: Vec<String> = prop
        .get("type")
        .and_then(Value::as_array)
        .map(|types| {
            types
                .iter()
                .filter_map(Value::as_str)
                .filter(|kind| *kind != "null")
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if non_null.is_empty() {
        non_null = prop
            .get("anyOf")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|branch| branch.get("type").and_then(Value::as_str))
                    .filter(|kind| *kind != "null")
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
    }
    if non_null.is_empty() {
        return None;
    }
    non_null.sort_unstable();
    non_null.dedup();
    Some(non_null.join("|"))
}

#[test]
fn registration_tools_advertise_optional_boolean_suppression_individually() {
    let _guard = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tools = get_rust_tools();
    for name in [
        "register_agent",
        "create_agent_identity",
        "macro_start_session",
        "macro_prepare_thread",
        "rotate_agent_token",
    ] {
        let tool = tools.iter().find(|tool| tool.name == name).unwrap();
        let option = "return_registration_token";
        assert_eq!(
            normalized_property_type(&tool.input_schema["properties"][option]).as_deref(),
            Some("boolean"),
            "{name}"
        );
        assert!(!normalized_required(&tool.input_schema).contains(option));
    }
}

#[test]
fn normalized_property_type_reads_nullable_type_arrays_as_base_type() {
    assert_eq!(
        normalized_property_type(&serde_json::json!({"type": ["integer", "null"]})),
        Some("integer".to_string()),
        "fastmcp >= 0.7.1 nullable spelling must normalize to the base type"
    );
    assert_eq!(
        normalized_property_type(
            &serde_json::json!({"type": ["array", "null"], "items": {"type": "string"}})
        ),
        Some("array".to_string())
    );
    assert_eq!(
        normalized_property_type(
            &serde_json::json!({"anyOf": [{"type": "boolean"}, {"type": "null"}]})
        ),
        Some("boolean".to_string()),
        "the anyOf nullable spelling must keep normalizing"
    );
    assert_eq!(
        normalized_property_type(&serde_json::json!({"type": "string"})),
        Some("string".to_string())
    );
}

#[test]
fn normalized_property_type_still_rejects_typeless_properties() {
    assert_eq!(
        normalized_property_type(&serde_json::json!({"description": "no type at all"})),
        None,
        "a property with no type must not be normalized into a passing value"
    );
    assert_eq!(
        normalized_property_type(&serde_json::json!({"type": ["null"]})),
        None,
        "null-only type arrays carry no base type"
    );
    assert_eq!(
        normalized_property_type(&serde_json::json!({"anyOf": [{"type": "null"}]})),
        None
    );
}

/// Compare the supported input-schema contract.
fn compare_input_schemas(tool_name: &str, expected: &Value, actual: &Value) -> Vec<String> {
    let mut errors = Vec::new();

    // Compare required arrays
    let expected_required = normalized_required(expected);
    let actual_required = normalized_required(actual);

    let relaxed: Vec<_> = expected_required.difference(&actual_required).collect();
    let newly_required: Vec<_> = actual_required.difference(&expected_required).collect();
    if !newly_required.is_empty() {
        errors.push(format!(
            "[{tool_name}] new required inputs break existing clients: {newly_required:?}"
        ));
    } else if !relaxed.is_empty() {
        eprintln!(
            "[{tool_name}] note: formerly required inputs are now optional (ok): {relaxed:?}"
        );
    }

    // Compare property names
    let expected_props = normalized_property_names(expected);
    let actual_props = normalized_property_names(actual);

    let missing_props: Vec<_> = expected_props.difference(&actual_props).collect();
    let extra_props: Vec<_> = actual_props.difference(&expected_props).collect();
    // Only flag missing properties as errors (backwards compatibility).
    // Extra properties are allowed — the Rust implementation may extend
    // beyond the Python baseline (e.g. Search V3 filter parameters).
    if !missing_props.is_empty() {
        errors.push(format!(
            "[{tool_name}] property mismatch: missing={missing_props:?}, extra={extra_props:?}"
        ));
    } else if !extra_props.is_empty() {
        eprintln!("[{tool_name}] note: extra properties (ok): {extra_props:?}");
    }

    // Compare property types for shared properties
    if let (Some(exp_obj), Some(act_obj)) = (
        expected.get("properties").and_then(|p| p.as_object()),
        actual.get("properties").and_then(|p| p.as_object()),
    ) {
        for prop_name in expected_props.intersection(&actual_props) {
            if let (Some(exp_prop), Some(act_prop)) =
                (exp_obj.get(prop_name), act_obj.get(prop_name))
            {
                // Compare type field
                let exp_type = normalized_property_type(exp_prop);
                let act_type = normalized_property_type(act_prop);
                if exp_type != act_type {
                    errors.push(format!(
                        "[{tool_name}].{prop_name} type mismatch: expected={exp_type:?}, actual={act_type:?}"
                    ));
                }
            }
        }
    }

    errors
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

/// Every supported fixture tool remains registered with a useful Rust-owned
/// description. Historical wording is diagnostic only, not product authority.
#[test]
fn supported_tools_have_rust_owned_descriptions() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let fixture = load_fixture();
    let rust_tools = get_rust_tools();

    // Build lookup maps
    let fixture_by_name: BTreeMap<&str, &FixtureTool> =
        fixture.tools.iter().map(|t| (t.name.as_str(), t)).collect();
    let rust_by_name: BTreeMap<String, &Tool> =
        rust_tools.iter().map(|t| (t.name.clone(), t)).collect();

    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut failures: Vec<String> = Vec::new();

    // Check each Python tool that should exist in Rust
    for fixture_tool in &fixture.tools {
        if PYTHON_ONLY_TOOLS.contains(&fixture_tool.name.as_str()) {
            eprintln!("SKIP: {} (Python-only)", fixture_tool.name);
            continue;
        }

        eprint!("Checking tool: {}... ", fixture_tool.name);

        let Some(rust_tool) = rust_by_name.get(&fixture_tool.name) else {
            eprintln!("FAIL: missing in Rust");
            failed += 1;
            failures.push(format!(
                "[{}] MISSING: tool not registered in Rust server",
                fixture_tool.name
            ));
            continue;
        };

        let rust_desc = rust_tool.description.as_deref().unwrap_or("");
        let historical_desc = &fixture_tool.description;

        if rust_desc.trim().is_empty() {
            eprintln!("FAIL: empty Rust description");
            failures.push(format!("[{}] EMPTY DESCRIPTION", fixture_tool.name));
            failed += 1;
        } else {
            if description_matches_fixture(historical_desc, rust_desc) {
                eprintln!("PASS");
            } else {
                // Not a parity check: the Rust wording is allowed to differ from the
                // Python fixture on purpose, so this branch only proves the tool has a
                // non-empty description. Drift in the Rust text is not detected here.
                eprintln!("PASS (non-empty; wording differs from the Python fixture by design)");
            }
            passed += 1;
        }
    }

    // Check for extra Rust tools not in Python
    let fixture_names: BTreeSet<&str> = fixture_by_name.keys().copied().collect();
    for rust_name in rust_by_name.keys() {
        if !fixture_names.contains(rust_name.as_str()) {
            if TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE.contains(&rust_name.as_str()) {
                let errors = tool_contract_errors(rust_by_name[rust_name]);
                if errors.is_empty() {
                    eprintln!("RUST-NATIVE: {rust_name} (description and schema verified)");
                    passed += 1;
                } else {
                    failures.extend(errors);
                    failed += 1;
                }
                continue;
            }
            eprintln!("EXTRA: {rust_name} (unexpected Rust-only tool)");
            failures.push(format!(
                "[{rust_name}] EXTRA: registered in Rust but not declared Rust-native"
            ));
            failed += 1;
        }
    }

    let total = passed + failed;
    eprintln!("\nSupported tool descriptions: {passed}/{total} tools passed");

    if !failures.is_empty() {
        let failure_report = failures.join("\n\n");
        panic!("Supported tool description check failed ({failed} failures):\n\n{failure_report}");
    }
}

/// Test that all shared tools have matching inputSchema property names and required arrays.
#[test]
fn tool_input_schemas_preserve_supported_compatibility() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let fixture = load_fixture();
    let rust_tools = get_rust_tools();

    let rust_by_name: BTreeMap<String, &Tool> =
        rust_tools.iter().map(|t| (t.name.clone(), t)).collect();

    let mut all_errors: Vec<String> = Vec::new();
    let mut passed = 0u32;
    let mut checked = 0u32;

    for fixture_tool in &fixture.tools {
        if PYTHON_ONLY_TOOLS.contains(&fixture_tool.name.as_str()) {
            continue;
        }

        let Some(rust_tool) = rust_by_name.get(&fixture_tool.name) else {
            continue; // Missing tools are caught by the description test
        };

        checked += 1;
        eprint!("Checking schema: {}... ", fixture_tool.name);

        let errors = compare_input_schemas(
            &fixture_tool.name,
            &fixture_tool.input_schema,
            &rust_tool.input_schema,
        );

        if errors.is_empty() {
            eprintln!("PASS");
            passed += 1;
        } else {
            eprintln!("FAIL ({} issues)", errors.len());
            all_errors.extend(errors);
        }
    }

    eprintln!("\nSchema parity: {passed}/{checked} tools passed");

    if !all_errors.is_empty() {
        let report = all_errors.join("\n");
        panic!(
            "Input schema parity check failed ({} issues):\n\n{report}",
            all_errors.len()
        );
    }
}

/// Verify the fixture itself is well-formed and non-empty.
#[test]
fn fixture_is_valid() {
    let fixture = load_fixture();
    assert!(
        fixture.tools.len() >= 37,
        "Fixture should have at least 37 tools, got {}",
        fixture.tools.len()
    );

    // Every tool should have a name
    for tool in &fixture.tools {
        assert!(!tool.name.is_empty(), "Tool name must not be empty");
        assert!(
            tool.input_schema.get("properties").is_some()
                || tool.input_schema.get("type").is_some(),
            "Tool {} must have inputSchema with properties or type",
            tool.name
        );
    }

    // No duplicate tool names
    let names: BTreeSet<&str> = fixture.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names.len(),
        fixture.tools.len(),
        "Fixture contains duplicate tool names"
    );
}

#[test]
fn description_change_classifier_distinguishes_append_only_from_revised_wording() {
    let fixture = "alpha beta gamma";

    assert!(description_matches_fixture(fixture, fixture));
    assert!(description_matches_fixture(
        fixture,
        "alpha beta gamma\n\nRust-only extension"
    ));
    assert!(!description_matches_fixture(fixture, "alpha beta delta"));
    assert!(!description_matches_fixture(
        fixture,
        "alpha beta gamma Rust-only extension"
    ));
}

#[test]
fn schema_compatibility_allows_relaxed_requirements_but_rejects_new_ones() {
    let expected = serde_json::json!({
        "type": "object",
        "required": ["project_key"],
        "properties": {
            "project_key": {"type": "string", "description": "legacy wording"}
        }
    });
    let relaxed = serde_json::json!({
        "type": "object",
        "required": [],
        "properties": {
            "project_key": {"type": "string", "description": "clearer Rust wording"},
            "include_health": {"type": "boolean"}
        }
    });
    assert!(
        compare_input_schemas("example", &expected, &relaxed).is_empty(),
        "optionalizing an input, adding an optional input, and improving prose are compatible"
    );

    let newly_required = serde_json::json!({
        "type": "object",
        "required": ["project_key", "include_health"],
        "properties": {
            "project_key": {"type": "string"},
            "include_health": {"type": "boolean"}
        }
    });
    assert!(
        compare_input_schemas("example", &expected, &newly_required)
            .iter()
            .any(|error| error.contains("new required inputs")),
        "a new mandatory input would break existing clients"
    );
}

/// Verify the Rust tool count matches expected shared tool count.
#[test]
fn rust_tool_count_matches_expected() {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let rust_tools = get_rust_tools();
    let fixture = load_fixture();

    let supported_fixture_count = fixture
        .tools
        .iter()
        .filter(|t| !PYTHON_ONLY_TOOLS.contains(&t.name.as_str()))
        .count();

    let expected_rust_count =
        supported_fixture_count + TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE.len();

    // Rust should have the supported shared-contract tools plus declared
    // Rust-native tools. This is an inventory check, not a design-authority
    // handoff to the legacy implementation.
    assert_eq!(
        rust_tools.len(),
        expected_rust_count,
        "Rust has {} tools, expected {} ({} supported fixture tools + {} Rust-native tools without shared descriptions, excluding {} Python-only). \
         Rust tools: {:?}",
        rust_tools.len(),
        expected_rust_count,
        supported_fixture_count,
        TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE.len(),
        PYTHON_ONLY_TOOLS.len(),
        rust_tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );

    let rust_names: BTreeSet<&str> = rust_tools.iter().map(|tool| tool.name.as_str()).collect();
    for rust_native_tool in TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE {
        assert!(
            rust_names.contains(rust_native_tool),
            "declared Rust-native tool is not registered: {rust_native_tool}"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Per-cluster tests for granular reporting
// ──────────────────────────────────────────────────────────────────────────────

pub(crate) const NATIVE_RESOURCE_URIS: [&str; 2] = [
    "resource://tooling/metrics_core",
    "resource://tooling/diagnostics",
];

// These are live counters. Assert wire types and relationships rather than
// comparing an uptime, latency or a pressure reading to a golden number.
fn check_native_resources(read: impl Fn(&str) -> Value, tools: &[Tool]) {
    let [core_uri, diagnostics_uri] = NATIVE_RESOURCE_URIS;
    let core = read(core_uri);
    assert_eq!(core.get("generated_at"), Some(&Value::Null));
    assert!(matches!(
        core["health_level"].as_str(),
        Some("green" | "yellow" | "red")
    ));
    for key in ["http", "tools", "db", "storage", "system", "search"] {
        assert!(core["metrics"][key].is_object(), "{core_uri}: {key}");
    }
    assert!(core["lock_contention"].is_array());
    assert!(core["read_cache"]["metrics"]["inbox_stats_hits"].is_u64());
    assert!(core["read_cache"]["entry_counts"]["inbox_stats"].is_u64());
    assert!(core.get("window_seconds").is_none());
    let window = read(&format!("{core_uri}?window=60"));
    assert_eq!(window["window_seconds"], 60);
    assert_eq!(window["window_applied"], false);
    let note = window["window_note"].as_str().expect("window note");
    assert!(note.contains("cumulative"));

    for report in [
        read(diagnostics_uri),
        read(&format!("{diagnostics_uri}?format=json")),
    ] {
        assert!(report["generated_at"].is_string());
        assert!(report["system"]["uptime_secs"].is_u64());
        assert!(report["system"]["cpu_count"].as_u64().unwrap() > 0);
        assert!(matches!(
            report["health"]["level"].as_str(),
            Some("green" | "yellow" | "red")
        ));
        assert!(report["health"]["signals"].is_object());
        for key in ["http", "database", "storage", "tools_aggregate", "search"] {
            assert!(report[key].is_object(), "{diagnostics_uri}: {key}");
        }
        assert!(report["locks"].is_array());
        assert!(report["recommendations"].is_array());
        let detail = report["tools_detail"].as_array().expect("tools_detail");
        let slow = report["slow_tools"].as_array().expect("slow_tools");
        for row in detail {
            let name = row["name"].as_str().unwrap();
            assert!(tools.iter().any(|tool| tool.name == name), "{name} hidden");
            assert!(row["calls"].as_u64().unwrap() > 0);
        }
        let expected: Vec<_> = detail
            .iter()
            .filter(|row| row["latency"]["is_slow"] == true)
            .collect();
        assert!(slow.iter().eq(expected), "slow tools differ from detail");
        for name in ["rotate_agent_token", "set_contact_policy"] {
            assert_eq!(
                slow.iter().any(|row| row["name"] == name),
                tools.iter().any(|tool| tool.name == name),
                "sampled slow tool {name} must follow tools/list"
            );
        }
    }
}

/// Read registered resources and tools/list under the same configuration,
/// including both sides of custom cluster filtering.
#[test]
#[allow(clippy::too_many_lines)]
fn router_tool_inventory_metrics_and_directory_agree_across_profiles() {
    // Isolate the process-global latency samples from every other fixture,
    // including under cargo test where all modules share one executable.
    const CHILD: &str = "AM_CONFORMANCE_TOOLING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tool_description_parity::router_tool_inventory_metrics_and_directory_agree_across_profiles",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated tooling fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{stderr}");
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated tooling fixture failed: {stdout}"
        );
        return;
    }
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = tempfile::tempdir().expect("private tooling resource fixture");
    let database_url = format!("sqlite://{}", temp.path().join("mail.sqlite3").display());
    let storage_root = temp.path().join("archive").display().to_string();
    for name in ["rotate_agent_token", "set_contact_policy"] {
        mcp_agent_mail_tools::metrics::record_call(name);
        mcp_agent_mail_tools::metrics::record_latency(name, 2_000_000);
    }
    for (profile, mode, clusters, selected_tools) in [
        ("full", "include", "", ""),
        ("core", "include", "", ""),
        ("minimal", "include", "", ""),
        ("messaging", "include", "", ""),
        ("custom", "include", "identity", "search_messages"),
        ("custom", "include", "contact", ""),
        ("custom", "exclude", "identity", "mark_all_read"),
    ] {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &database_url),
                ("STORAGE_ROOT", &storage_root),
                ("WORKTREES_ENABLED", "true"),
                ("TOOLS_FILTER_ENABLED", "true"),
                ("TOOLS_FILTER_PROFILE", profile),
                ("TOOLS_FILTER_MODE", mode),
                ("TOOLS_FILTER_CLUSTERS", clusters),
                ("TOOLS_FILTER_TOOLS", selected_tools),
            ],
            || {
                let config = mcp_agent_mail_core::Config::get();
                let router = mcp_agent_mail_server::build_server(&config).into_router();
                let context = McpContext::new(Cx::for_testing(), 1);
                let tools = router
                    .handle_tools_list(&context, ListToolsParams::default(), None)
                    .expect("list filtered tools")
                    .tools;
                let read = |uri: &str| {
                    fastmcp_core::block_on(router.handle_resources_read(
                        &context,
                        &ReadResourceParams {
                            uri: uri.to_string(),
                            meta: None,
                        },
                        SessionState::new(),
                        None,
                        None,
                    ))
                };
                if profile == "full" {
                    for (uri, reason) in [
                        (
                            "resource://tooling/metrics_core?window=0",
                            "positive integer",
                        ),
                        (
                            "resource://tooling/diagnostics?window=60",
                            "does not accept",
                        ),
                    ] {
                        let error = read(uri).expect_err("unsupported query succeeded");
                        assert!(error.message.contains(reason), "{uri}: {error}");
                    }
                }
                let read_resource = |uri: &str| -> Value {
                    let result = read(uri).unwrap_or_else(|error| panic!("{uri}: {error}"));
                    assert_eq!(result.contents.len(), 1, "{uri}");
                    let LegacyResourceContent::Text { text, .. } = &result.contents[0] else {
                        panic!("{uri}: expected JSON text");
                    };
                    serde_json::from_str(text).expect("tooling resource JSON")
                };
                let directory: ToolDirectory =
                    serde_json::from_value(read_resource("resource://tooling/directory"))
                        .expect("directory wire shape");
                let metrics: ToolMetricsResponse =
                    serde_json::from_value(read_resource("resource://tooling/metrics"))
                        .expect("metrics wire shape");
                check_native_resources(read_resource, &tools);
                let errors = tool_surface_errors(&config, &tools, &directory, &metrics);
                assert!(
                    errors.is_empty(),
                    "profile={profile} mode={mode} clusters={clusters}: {errors:?}"
                );
                eprintln!(
                    "tooling profile={profile} mode={mode} clusters={clusters} tools={} verified",
                    tools.len()
                );

                if profile == "full" {
                    assert_eq!(tools.len(), 47);
                    assert_eq!(directory.playbooks.len(), 5);
                    let rotation = directory
                        .clusters
                        .iter()
                        .flat_map(|cluster| &cluster.tools)
                        .find(|tool| tool.name == "rotate_agent_token")
                        .unwrap();
                    assert!(
                        rotation
                            .related
                            .iter()
                            .any(|name| name == "revoke_agent_token")
                    );
                    let mut missing_metadata = metrics.clone();
                    missing_metadata
                        .tools
                        .retain(|tool| tool.name != "rotate_agent_token");
                    assert!(
                        tool_surface_errors(&config, &tools, &directory, &missing_metadata)
                            .iter()
                            .any(|error| error.contains("metric inventory"))
                    );

                    let mut misplaced = directory.clone();
                    let contacts = misplaced
                        .clusters
                        .iter_mut()
                        .find(|cluster| cluster.name == "Contact Governance")
                        .unwrap();
                    let policy_index = contacts
                        .tools
                        .iter()
                        .position(|tool| tool.name == "set_contact_policy")
                        .unwrap();
                    let policy = contacts.tools.remove(policy_index);
                    misplaced
                        .clusters
                        .iter_mut()
                        .find(|cluster| cluster.name == "Identity & Directory")
                        .unwrap()
                        .tools
                        .push(policy);
                    assert!(
                        tool_surface_errors(&config, &tools, &misplaced, &metrics)
                            .iter()
                            .any(|error| error.contains("set_contact_policy] incorrect directory"))
                    );

                    let mut undocumented = tools.clone();
                    let credential = undocumented
                        .iter_mut()
                        .find(|tool| tool.name == "revoke_agent_token")
                        .unwrap();
                    credential.description = Some("  ".to_string());
                    credential.input_schema = serde_json::json!({"type": "string"});
                    let errors = tool_surface_errors(&config, &undocumented, &directory, &metrics);
                    assert!(
                        errors
                            .iter()
                            .any(|error| error.contains("empty description"))
                    );
                    assert!(
                        errors
                            .iter()
                            .any(|error| error.contains("invalid input schema"))
                    );
                }
            },
        );
    }
}

#[test]
fn cluster_infrastructure_descriptions() {
    check_cluster_descriptions("infrastructure", 4);
}

#[test]
fn cluster_identity_descriptions() {
    check_cluster_descriptions("identity", 11);
}

#[test]
fn cluster_messaging_descriptions() {
    check_cluster_descriptions("messaging", 9);
}

#[test]
fn cluster_contacts_descriptions() {
    check_cluster_descriptions("contact", 4);
}

#[test]
fn cluster_file_reservations_descriptions() {
    check_cluster_descriptions("file_reservations", 5);
}

#[test]
fn cluster_search_descriptions() {
    check_cluster_descriptions("search", 2);
}

#[test]
fn cluster_macros_descriptions() {
    check_cluster_descriptions("workflow_macros", 4);
}

#[test]
fn cluster_product_bus_descriptions() {
    check_cluster_descriptions("product_bus", 5);
}

#[test]
fn cluster_build_slots_descriptions() {
    check_cluster_descriptions("build_slots", 3);
}

fn check_cluster_descriptions(cluster: &str, expected_count: usize) {
    let _lock = env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tool_names: BTreeSet<_> = mcp_agent_mail_tools::TOOL_CLUSTER_MAP
        .iter()
        .filter_map(|&(name, group)| (group == cluster).then_some(name))
        .collect();
    assert_eq!(
        tool_names.len(),
        expected_count,
        "{cluster}: {tool_names:?}"
    );
    let fixture = load_fixture();
    let rust_tools = get_rust_tools();

    let fixture_by_name: BTreeMap<&str, &FixtureTool> =
        fixture.tools.iter().map(|t| (t.name.as_str(), t)).collect();
    let rust_by_name: BTreeMap<String, &Tool> =
        rust_tools.iter().map(|t| (t.name.clone(), t)).collect();

    let mut failures: Vec<String> = Vec::new();

    for name in tool_names {
        if !TOOLS_WITHOUT_SHARED_DESCRIPTION_FIXTURE.contains(&name)
            && !fixture_by_name.contains_key(name)
        {
            failures.push(format!("[{name}] not found in supported fixture"));
            continue;
        }
        let Some(rust_tool) = rust_by_name.get(name) else {
            failures.push(format!("[{name}] not registered in Rust server"));
            continue;
        };

        failures.extend(tool_contract_errors(rust_tool));
    }

    assert!(
        failures.is_empty(),
        "Cluster description coverage failures:\n\n{}",
        failures.join("\n\n")
    );
}
