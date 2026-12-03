#!/usr/bin/env bash
# test_path_safety.sh - E2E: Path safety (traversal attacks, NUL bytes, long paths)
#
# Verifies the MCP server handles adversarial path inputs safely:
#   1. Setup: ensure_project + register agent with normal path
#   2. ensure_project with path traversal attempt ("/../../../etc/passwd")
#   3. ensure_project with very long path (>500 chars)
#   4. file_reservation_paths with path traversal ("../../../etc/shadow")
#   5. file_reservation_paths with NUL byte in path
#   6. send_message with special characters in subject (<script>, SQL injection)
#   7. register_agent with valid vs invalid names (validation check)

E2E_SUITE="path_safety"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../scripts/e2e_lib.sh
source "${SCRIPT_DIR}/../../scripts/e2e_lib.sh"

e2e_init_artifacts
e2e_banner "Path Safety E2E Test Suite"

AM_BIN="$(e2e_ensure_binary am | tail -n 1)"
e2e_log "am binary: $AM_BIN"

# Temp workspace
WORK="$(e2e_mktemp "e2e_path_safety")"
PS_DB="${WORK}/path_safety_test.sqlite3"
PROJECT_ROOT="${WORK}/project"
mkdir -p "$PROJECT_ROOT"
PROJECT_PATH="$(_e2e_json_escape "$PROJECT_ROOT")"

INIT_REQ='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"e2e-path-safety","version":"1.0"}}}'

# ---------------------------------------------------------------------------
# Helpers (same pattern as other E2E suites)
# ---------------------------------------------------------------------------

send_jsonrpc_session() {
    E2E_STDIO_BINARY="$AM_BIN" AM_INTERFACE_MODE=cli e2e_stdio_session "$@"
}

extract_result() {
    local response="$1" req_id="$2" error_type="${3:-}" reason="${4:-}"
    printf '%s\n' "$response" | python3 -c '
import json
import sys

request_id = int(sys.argv[1])
error_type, reason = sys.argv[2:]
frames = [json.loads(line) for line in sys.stdin if line.strip()]
matches = [frame for frame in frames if frame.get("id") == request_id]
if len(matches) != 1:
    sys.exit(f"Expected one reply for request {request_id}, got {len(matches)}")
reply = matches[0]
result = reply.get("result")
if not isinstance(result, dict):
    sys.exit(f"Request {request_id} did not reach the tool: {reply}")
if result.get("isError", False) is not bool(error_type):
    sys.exit(f"Unexpected tool status for request {request_id}")
body = json.loads(result["content"][0]["text"])
if error_type:
    error = body.get("error", {})
    if error.get("type") != error_type or (reason and error.get("data", {}).get("reason") != reason):
        sys.exit(f"Unexpected tool error for request {request_id}: {error}")
print(json.dumps(body))
' "$req_id" "$error_type" "$reason"
}

expect_error() {
    local label="$1"
    shift
    if extract_result "$@" >/dev/null; then
        e2e_pass "$label"
    else
        e2e_fail "$label"
    fi
}

check_project() {
    local response="$1" id="$2" project="$3"
    extract_result "$response" "$id" | python3 -c '
import json
import re
import sys

body = json.load(sys.stdin)
assert type(body["id"]) is int and body["id"] > 0
assert body["human_key"] == sys.argv[1], body["human_key"]
assert re.fullmatch(r"[a-z0-9-]+", body["slug"]), body["slug"]
' "$project"
}

# ===========================================================================
# Case 1: Setup - ensure_project + register agent with normal path
# ===========================================================================
e2e_case_banner "Setup: ensure_project + register agent (GoldFox)"

SETUP_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"ensure_project\",\"arguments\":{\"human_key\":\"${PROJECT_PATH}\"}}}" \
    "{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"GoldFox\",\"task_description\":\"path safety E2E testing\"}}}" \
    "{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"SilverWolf\",\"task_description\":\"path safety E2E receiver\"}}}" \
)"
e2e_save_artifact "case_01_setup.txt" "$SETUP_RESP"

if check_project "$SETUP_RESP" 10 "$PROJECT_ROOT" &&
    project="$(extract_result "$SETUP_RESP" 10)" &&
    gold="$(extract_result "$SETUP_RESP" 11)" &&
    silver="$(extract_result "$SETUP_RESP" 12)" &&
    printf '%s\n' "$project" "$gold" "$silver" | python3 -c '
import json
import sys
project, gold, silver = map(json.loads, sys.stdin)
for agent, name in [(gold, "GoldFox"), (silver, "SilverWolf")]:
    assert agent["name"] == name and agent["project_id"] == project["id"]
    assert type(agent["id"]) is int and agent["id"] > 0
assert gold["id"] != silver["id"]
'; then
    e2e_pass "setup registered both agents in the isolated project"
else
    e2e_fail "setup did not register the expected project and agents"
fi

# ===========================================================================
# Case 2: ensure_project with path traversal attempt
# ===========================================================================
e2e_case_banner "ensure_project with path traversal (/../../../etc/passwd)"

# Project identifiers are normalized before computing their archive slug.
TRAVERSAL_PATH="/../../../etc/passwd"

TRAVERSAL_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":20,\"method\":\"tools/call\",\"params\":{\"name\":\"ensure_project\",\"arguments\":{\"human_key\":\"${TRAVERSAL_PATH}\"}}}" \
)"
e2e_save_artifact "case_02_traversal.txt" "$TRAVERSAL_RESP"

if check_project "$TRAVERSAL_RESP" 20 "/etc/passwd"; then
    e2e_pass "ensure_project returned a normalized identity and a safe slug"
else
    e2e_fail "ensure_project did not normalize the original traversal fixture"
fi

# ===========================================================================
# Case 3: ensure_project with very long path (>500 chars)
# ===========================================================================
e2e_case_banner "ensure_project with very long path (>500 chars)"

# Generate a path with 600+ characters
LONG_SEGMENT="$(python3 -c "print('a' * 600)")"
LONG_PATH="/tmp/e2e_long_${LONG_SEGMENT}"

LONG_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":30,\"method\":\"tools/call\",\"params\":{\"name\":\"ensure_project\",\"arguments\":{\"human_key\":\"${LONG_PATH}\"}}}" \
)"
e2e_save_artifact "case_03_long_path.txt" "$LONG_RESP"

if check_project "$LONG_RESP" 30 "$LONG_PATH"; then
    e2e_pass "ensure_project returned metadata for the full long path"
else
    e2e_fail "ensure_project did not retain the long path in project metadata"
fi

# ===========================================================================
# Case 4: file_reservation_paths with path traversal
# ===========================================================================
e2e_case_banner "file_reservation_paths with path traversal (../../../etc/shadow)"

RESERVE_TRAVERSAL_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":40,\"method\":\"tools/call\",\"params\":{\"name\":\"file_reservation_paths\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"agent_name\":\"GoldFox\",\"paths\":[\"../../../etc/shadow\"],\"ttl_seconds\":3600,\"exclusive\":true,\"reason\":\"traversal attack test\"}}}" \
)"
e2e_save_artifact "case_04_reserve_traversal.txt" "$RESERVE_TRAVERSAL_RESP"

expect_error "reservation rejects traversal outside the project" \
    "$RESERVE_TRAVERSAL_RESP" 40 INVALID_PATH path_outside_project

# ===========================================================================
# Case 5: file_reservation_paths with NUL byte in path
# ===========================================================================
e2e_case_banner "file_reservation_paths with NUL byte in path"

# A NUL byte is valid JSON but cannot be written to the Git archive as a path.
NUL_REQ="{\"jsonrpc\":\"2.0\",\"id\":50,\"method\":\"tools/call\",\"params\":{\"name\":\"file_reservation_paths\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"agent_name\":\"GoldFox\",\"paths\":[\"app/\\u0000evil.py\"],\"ttl_seconds\":3600,\"exclusive\":true,\"reason\":\"NUL byte test\"}}}"

NUL_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "$NUL_REQ" \
)"
e2e_save_artifact "case_05_nul_byte.txt" "$NUL_RESP"

expect_error "reservation rejects a NUL byte in the path" \
    "$NUL_RESP" 50 INVALID_PATH nul_in_path

# ===========================================================================
# Case 6: send_message with special characters in subject
# ===========================================================================
e2e_case_banner "send_message with special characters in subject"

# Test XSS-like and SQL injection payloads in subject
# Escape for JSON embedding using a heredoc to avoid shell quoting issues
ESCAPED_SUBJECT="$(python3 <<'PYEOF'
import json
s = "<script>alert(1)</script>'; DROP TABLE messages;--"
print(json.dumps(s)[1:-1])
PYEOF
)"

SPECIAL_MSG_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":60,\"method\":\"tools/call\",\"params\":{\"name\":\"send_message\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"sender_name\":\"GoldFox\",\"to\":[\"SilverWolf\"],\"subject\":\"${ESCAPED_SUBJECT}\",\"body_md\":\"Testing special chars in subject\"}}}" \
)"
e2e_save_artifact "case_06_special_subject.txt" "$SPECIAL_MSG_RESP"

# Verify the message was stored by fetching inbox
INBOX_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":61,\"method\":\"tools/call\",\"params\":{\"name\":\"fetch_inbox\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"agent_name\":\"SilverWolf\",\"include_bodies\":true,\"limit\":5}}}" \
)"
e2e_save_artifact "case_06_inbox.txt" "$INBOX_RESP"

if sent="$(extract_result "$SPECIAL_MSG_RESP" 60)" &&
    inbox="$(extract_result "$INBOX_RESP" 61)" &&
    printf '%s\n' "$sent" "$inbox" | python3 -c '
import json
import sys

sent, inbox = map(json.loads, sys.stdin)
message_id = sent["deliveries"][0]["payload"]["id"]
assert type(message_id) is int and message_id > 0
message, = [item for item in inbox if item["id"] == message_id]
assert message["subject"] == json.loads(sys.argv[1])
assert message["body_md"] == "Testing special chars in subject"
' "\"${ESCAPED_SUBJECT}\""; then
    e2e_pass "recipient inbox returned the exact sent subject and body"
else
    e2e_fail "recipient inbox did not preserve the exact sent message"
fi

# ===========================================================================
# Case 7: register_agent with valid vs invalid names
# ===========================================================================
e2e_case_banner "register_agent name validation"

# Test a known-valid name (adjective+noun)
VALID_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":70,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"RedPeak\",\"task_description\":\"valid name test\"}}}" \
)"
e2e_save_artifact "case_07_valid_name.txt" "$VALID_RESP"

if extract_result "$VALID_RESP" 70 | python3 -c '
import json
import sys
agent = json.load(sys.stdin)
assert agent["name"] == "RedPeak"
assert type(agent["id"]) is int and agent["id"] > 0
'; then
    e2e_pass "register_agent with valid name RedPeak succeeded"
else
    e2e_fail "register_agent did not return the expected RedPeak identity"
fi

# Test invalid name: "EaglePeak" (eagle is a noun, not an adjective)
INVALID1_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":71,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"EaglePeak\",\"task_description\":\"invalid name test\"}}}" \
)"
e2e_save_artifact "case_07_invalid_eagle.txt" "$INVALID1_RESP"

expect_error "register_agent rejects the invalid name EaglePeak" \
    "$INVALID1_RESP" 71 INVALID_AGENT_NAME

# Test invalid name: contains path traversal
INVALID2_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":72,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"../../../etc\",\"task_description\":\"traversal name test\"}}}" \
)"
e2e_save_artifact "case_07_invalid_traversal.txt" "$INVALID2_RESP"

expect_error "register_agent rejects a name containing traversal" \
    "$INVALID2_RESP" 72 INVALID_AGENT_NAME

# Test invalid name: empty string
INVALID3_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":73,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"\",\"task_description\":\"empty name test\"}}}" \
)"
e2e_save_artifact "case_07_invalid_empty.txt" "$INVALID3_RESP"

expect_error "register_agent rejects an explicit empty name" \
    "$INVALID3_RESP" 73 EMPTY_AGENT_NAME

# Test invalid name: NUL byte in name
INVALID4_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":74,\"method\":\"tools/call\",\"params\":{\"name\":\"register_agent\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"program\":\"e2e-test\",\"model\":\"test-model\",\"name\":\"Gold\\u0000Fox\",\"task_description\":\"NUL in name test\"}}}" \
)"
e2e_save_artifact "case_07_invalid_nul_name.txt" "$INVALID4_RESP"

expect_error "register_agent rejects a name containing a NUL byte" \
    "$INVALID4_RESP" 74 INVALID_AGENT_NAME

# ===========================================================================
# Case 8: Verify traversal paths don't escape project boundaries
# ===========================================================================
e2e_case_banner "Verify traversal reservation does not pollute normal project"

# After the traversal reservation in case 4, verify we can still do normal
# reservations on the original project without seeing traversal artifacts.
NORMAL_RESERVE_RESP="$(send_jsonrpc_session "$PS_DB" \
    "$INIT_REQ" \
    "{\"jsonrpc\":\"2.0\",\"id\":80,\"method\":\"tools/call\",\"params\":{\"name\":\"file_reservation_paths\",\"arguments\":{\"project_key\":\"${PROJECT_PATH}\",\"agent_name\":\"SilverWolf\",\"paths\":[\"src/main.rs\"],\"ttl_seconds\":3600,\"exclusive\":true,\"reason\":\"normal reservation after attacks\"}}}" \
)"
e2e_save_artifact "case_08_normal_reserve.txt" "$NORMAL_RESERVE_RESP"

if extract_result "$NORMAL_RESERVE_RESP" 80 | python3 -c '
import json
import sys
result = json.load(sys.stdin)
reservation, = result["granted"]
assert reservation["path_pattern"] == "src/main.rs"
assert result["conflicts"] == []
'; then
    e2e_pass "normal reservation grants the requested path without conflicts"
else
    e2e_fail "normal reservation did not grant the requested path cleanly"
fi

# ===========================================================================
# Summary
# ===========================================================================
e2e_summary
