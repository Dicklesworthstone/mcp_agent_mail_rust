#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct WebUiParityContract {
    schema_version: u32,
    rows: Vec<WebUiParityRow>,
}

#[derive(Debug, Deserialize)]
struct WebUiParityRow {
    id: String,
    category: String,
    method: String,
    python_path: String,
    rust_path: Option<String>,
    policy: String,
    status: String,
    owner_beads: Vec<String>,
    evidence: Vec<String>,
    notes: String,
}

const START_MARKER: &str = "<!-- WEB_UI_PARITY_CONTRACT_JSON_START -->";
const END_MARKER: &str = "<!-- WEB_UI_PARITY_CONTRACT_JSON_END -->";

/// The routes the contract has to list, each exactly once.
const CONTRACT_ROUTES: [&str; 30] = [
    "GET /mail",
    "GET /mail/api/locks",
    "GET /mail/api/projects/{project}/agents",
    "GET /mail/api/unified-inbox",
    "GET /mail/archive/activity",
    "GET /mail/archive/browser",
    "GET /mail/archive/browser/{project}/file",
    "GET /mail/archive/commit/{sha}",
    "GET /mail/archive/guide",
    "GET /mail/archive/network",
    "GET /mail/archive/time-travel",
    "GET /mail/archive/time-travel/snapshot",
    "GET /mail/archive/timeline",
    "GET /mail/projects",
    "GET /mail/unified-inbox",
    "GET /mail/{project}",
    "GET /mail/{project}/attachments",
    "GET /mail/{project}/file_reservations",
    "GET /mail/{project}/inbox/{agent}",
    "GET /mail/{project}/message/{mid}",
    "GET /mail/{project}/overseer/compose",
    "GET /mail/{project}/search",
    "GET /mail/{project}/search?q=<script>...",
    "GET /mail/{project}/thread/{thread_id}",
    "GET /mail/{project}/threads",
    "N/A http://127.0.0.1:8765/mcp/",
    "POST /mail/api/projects/{project_id}/siblings/{other_id}",
    "POST /mail/{project}/inbox/{agent}/mark-all-read",
    "POST /mail/{project}/inbox/{agent}/mark-read",
    "POST /mail/{project}/overseer/send",
];

/// The only route that may differ from the Python server.
const APPROVED_DIFFERENCE: &str = "GET /mail/{project}";

fn repo_root_from_manifest_dir() -> PathBuf {
    // crates/mcp-agent-mail-server -> crates -> repo root
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("CARGO_MANIFEST_DIR should be <repo>/crates/mcp-agent-mail-server")
        .to_path_buf()
}

fn extract_json_block(markdown: &str) -> String {
    let start = markdown
        .find(START_MARKER)
        .expect("missing START_MARKER for web UI parity contract JSON block");
    let end = markdown
        .find(END_MARKER)
        .expect("missing END_MARKER for web UI parity contract JSON block");
    assert!(
        start < end,
        "web UI parity contract markers are out of order"
    );

    let slice = &markdown[start..end];

    let fence_open = slice
        .find("```json")
        .expect("missing ```json fence inside parity contract markers");
    let after_open = &slice[fence_open + "```json".len()..];
    let after_open = after_open
        .strip_prefix('\n')
        .or_else(|| after_open.strip_prefix("\r\n"))
        .unwrap_or(after_open);

    let fence_close = after_open
        .find("```")
        .expect("missing closing ``` fence for parity contract JSON block");
    after_open[..fence_close].trim().to_string()
}

#[test]
fn web_ui_parity_contract_has_owners_and_known_status() {
    let repo_root = repo_root_from_manifest_dir();
    let contract_path = repo_root.join("docs/SPEC-web-ui-parity-contract.md");
    let markdown = fs::read_to_string(&contract_path).expect("read parity contract markdown");

    let json_str = extract_json_block(&markdown);
    let contract: WebUiParityContract =
        serde_json::from_str(&json_str).expect("parse parity contract JSON");

    assert_eq!(
        contract.schema_version, 1,
        "unexpected schema_version for web parity contract"
    );
    assert!(
        !contract.rows.is_empty(),
        "web parity contract must contain at least 1 row"
    );

    let allowed_policies: HashSet<&'static str> =
        HashSet::from(["must_match", "approved_difference"]);
    let allowed_statuses: HashSet<&'static str> =
        HashSet::from(["implemented", "partial", "gap", "waived", "pending_review"]);

    let mut seen_ids: HashSet<String> = HashSet::new();
    for row in &contract.rows {
        assert!(
            seen_ids.insert(row.id.clone()),
            "duplicate row id in parity contract: {}",
            row.id
        );

        assert!(
            !row.category.trim().is_empty(),
            "row {}: category must be non-empty",
            row.id
        );
        assert!(
            !row.method.trim().is_empty(),
            "row {}: method must be non-empty",
            row.id
        );
        assert!(
            !row.python_path.trim().is_empty(),
            "row {}: python_path must be non-empty",
            row.id
        );

        assert!(
            allowed_policies.contains(row.policy.as_str()),
            "row {}: unknown policy: {}",
            row.id,
            row.policy
        );

        assert_ne!(
            row.status.as_str(),
            "unknown",
            "row {}: status must not be 'unknown'",
            row.id
        );
        assert!(
            allowed_statuses.contains(row.status.as_str()),
            "row {}: unknown status: {}",
            row.id,
            row.status
        );

        if row.status == "waived" {
            assert_eq!(
                row.policy, "approved_difference",
                "row {}: status=waived requires policy=approved_difference",
                row.id
            );
        }

        assert!(
            !row.owner_beads.is_empty(),
            "row {}: owner_beads must be non-empty",
            row.id
        );

        // Evidence and notes are required to keep the contract actionable.
        assert!(
            !row.evidence.is_empty(),
            "row {}: evidence must be non-empty",
            row.id
        );
        assert!(
            !row.notes.trim().is_empty(),
            "row {}: notes must be non-empty",
            row.id
        );

        if row.policy == "must_match" && row.status == "implemented" {
            let normalized_notes = row.notes.to_ascii_lowercase();
            assert!(
                !normalized_notes.contains("stub returns")
                    && !normalized_notes.contains("not implemented"),
                "row {}: implemented must-match behavior cannot be described as a stub or unimplemented",
                row.id
            );
        }

        // rust_path may be null for gaps, but if present it should not be empty.
        if let Some(rust_path) = row.rust_path.as_deref() {
            assert!(
                !rust_path.trim().is_empty(),
                "row {}: rust_path must not be empty when present",
                row.id
            );
        }
    }
}

#[test]
fn web_ui_parity_contract_lists_every_route_once() {
    let contract_path = repo_root_from_manifest_dir().join("docs/SPEC-web-ui-parity-contract.md");
    let markdown = fs::read_to_string(&contract_path).expect("read parity contract markdown");
    let contract: WebUiParityContract =
        serde_json::from_str(&extract_json_block(&markdown)).expect("parse parity contract JSON");

    let mut listed: Vec<String> = contract
        .rows
        .iter()
        .map(|row| format!("{} {}", row.method, row.python_path))
        .collect();
    listed.sort_unstable();
    assert_eq!(
        listed, CONTRACT_ROUTES,
        "the contract omits, repeats or adds a route"
    );

    for row in &contract.rows {
        let route = format!("{} {}", row.method, row.python_path);
        let expected = if route == APPROVED_DIFFERENCE {
            "approved_difference"
        } else {
            "must_match"
        };
        assert_eq!(row.policy, expected, "policy of {route}");
        assert_eq!(
            row.status, "implemented",
            "{route} went back to an unfinished state"
        );
    }
}

#[test]
fn project_sibling_must_match_row_cannot_regress_to_route_stub() {
    let repo_root = repo_root_from_manifest_dir();
    let contract_path = repo_root.join("docs/SPEC-web-ui-parity-contract.md");
    let markdown = fs::read_to_string(&contract_path).expect("read parity contract markdown");
    let contract: WebUiParityContract =
        serde_json::from_str(&extract_json_block(&markdown)).expect("parse parity contract JSON");
    let row = contract
        .rows
        .iter()
        .find(|row| row.id == "mail_projects_siblings_post")
        .expect("project-sibling parity row");
    assert_eq!(row.policy, "must_match");
    assert_eq!(row.status, "implemented");

    let source_path = repo_root.join("crates/mcp-agent-mail-server/src/mail_ui.rs");
    let source = fs::read_to_string(&source_path).expect("read mail UI source");
    let handler_start = source
        .find("fn handle_sibling_update(")
        .expect("project-sibling handler");
    let handler_tail = &source[handler_start..];
    let handler_end = handler_tail
        .find("/// Render an error page.")
        .expect("project-sibling handler end marker");
    let handler = &handler_tail[..handler_end];

    assert!(
        handler.contains("queries::update_project_sibling_status"),
        "implemented project-sibling parity must call the persisted DB transition"
    );
    let normalized_handler = handler.to_ascii_lowercase();
    assert!(
        !handler.contains("501") && !normalized_handler.contains("not implemented"),
        "implemented project-sibling parity cannot return a route-shaped stub"
    );
    assert!(
        row.evidence
            .iter()
            .any(|entry| entry.contains("scripts/e2e_http.sh")),
        "the parity row must retain real HTTP/restart evidence"
    );
}
