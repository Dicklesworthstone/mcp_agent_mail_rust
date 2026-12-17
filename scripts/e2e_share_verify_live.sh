#!/usr/bin/env bash
# e2e_share_verify_live.sh - Dedicated E2E matrix for `am share deploy verify-live`
#
# Run via (authoritative):
#   am e2e run --project . share_verify_live
# Compatibility fallback:
#   AM_E2E_FORCE_LEGACY=1 ./scripts/e2e_test.sh share_verify_live
#
# Coverage:
# - Packaged loopback refusal (no connection); isolated TEST-NET-1 deployment
# - Success path with local+remote+security checks
# - Warning path (header misconfiguration) with strict/non-strict exit semantics
# - Failure matrix: partial deploy, timeout, redirect loop, connection refused
# - Fail-fast short-circuit behavior for local errors
# - Compatibility wrapper behavior (validate_deploy.sh -> native verify-live)

set -euo pipefail
umask 077

: "${AM_E2E_KEEP_TMP:=1}"

E2E_SUITE="${E2E_SUITE:-share_verify_live}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./e2e_lib.sh
source "${SCRIPT_DIR}/e2e_lib.sh"

for cmd in python3 git; do
    if ! command -v "${cmd}" >/dev/null 2>&1; then
        echo "share_verify_live requires ${cmd}" >&2
        exit 1
    fi
done

# Resolve the CLI before isolating the network. Both the generated wrapper
# and the direct invocations must exercise exactly the same executable.
AM_BIN="${AM_VERIFY_LIVE_BIN:-}"
if [[ -z "$AM_BIN" && -z "${AM_VERIFY_LIVE_SHA256:-}" ]]; then
    AM_BIN="$(e2e_ensure_binary am | tail -n 1)"
elif [[ "$AM_BIN" != /*/am || ! -x "$AM_BIN" || -z "${AM_VERIFY_LIVE_SHA256:-}" ]]; then
    echo "Set AM_VERIFY_LIVE_BIN to an absolute am path and AM_VERIFY_LIVE_SHA256 to its release digest" >&2
    exit 1
fi
bin_digest() {
    python3 - "$AM_BIN" <<'PY'
import hashlib, sys
with open(sys.argv[1], "rb") as f:
    h = hashlib.sha256()
    for block in iter(lambda: f.read(1024 * 1024), b""):
        h.update(block)
    print(h.hexdigest())
PY
}
AM_SHA256="$(bin_digest)"
if [[ "${AM_VERIFY_LIVE_SHA256:-$AM_SHA256}" != "$AM_SHA256" ]]; then
    echo "verify-live binary SHA-256 differs from the package pin" >&2
    exit 1
fi

# The only positive deployment is a synthetic bundle in a disconnected
# Linux network namespace. Never probe a caller-supplied host. Recheck the
# topology even when the caller already provisioned the namespace.
readonly FIXTURE_IP=192.0.2.1
isolated_network() {
    python3 - "$FIXTURE_IP" <<'PY'
import json, socket, subprocess, sys
if not sys.platform.startswith("linux") or socket.if_nameindex() != [(1, "lo")]:
    sys.exit(1)
addresses = json.loads(subprocess.check_output(["ip", "-j", "-4", "addr", "show", "dev", "lo"]))
if len(addresses) != 1 or "UP" not in addresses[0]["flags"]:
    sys.exit(1)
actual = {(a["local"], a["prefixlen"]) for a in addresses[0]["addr_info"]}
sys.exit(actual != {("127.0.0.1", 8), (sys.argv[1], 32)})
PY
}
network_ready=0
if command -v ip >/dev/null && isolated_network; then
    network_ready=1
elif [[ "${1:-}" != --isolated ]] && command -v ip >/dev/null &&
     unshare --user --map-root-user --net -- true 2>/dev/null; then
    export AM_VERIFY_LIVE_BIN="$AM_BIN" AM_VERIFY_LIVE_SHA256="$AM_SHA256" E2E_SEED E2E_TIMESTAMP
    exec unshare --user --map-root-user --net -- bash -es -- "$FIXTURE_IP" "${BASH_SOURCE[0]}" <<'BASH'
ip link set lo up
ip address add "$1/32" dev lo
exec bash "$2" --isolated
BASH
fi

e2e_init_artifacts
e2e_banner "Share Deploy Verify-Live E2E Matrix"
e2e_log "am binary: ${AM_BIN} ($AM_SHA256)"
PATH="$(dirname "${AM_BIN}"):${PATH}"
export PATH
unset AM_VERIFY_LIVE_STRICT

WORK="$(e2e_mktemp "e2e_share_verify_live")"
DB_PATH="${WORK}/storage.sqlite3"
STORAGE_ROOT="${WORK}/storage_root"
mkdir -p "${STORAGE_ROOT}" "${WORK}/home"

e2e_log "Workspace: ${WORK}"
e2e_log "DB: ${DB_PATH}"
e2e_log "Storage root: ${STORAGE_ROOT}"

am_env() {
    HOME="${WORK}/home" \
    DATABASE_URL="sqlite:///${DB_PATH}" \
    STORAGE_ROOT="${STORAGE_ROOT}" \
    "$@"
}

now_ms() {
    python3 - <<'PY'
import time
print(int(time.time() * 1000))
PY
}

parse_verify_report() {
    local case_id="$1"
    local case_dir="${E2E_ARTIFACT_DIR}/${case_id}"
    python3 - "${case_dir}/stdout.txt" "${case_dir}/report.json" "${case_dir}/summary.json" "${case_dir}/check_trace.jsonl" <<'PY'
import json
import pathlib
import sys

stdout_path = pathlib.Path(sys.argv[1])
report_path = pathlib.Path(sys.argv[2])
summary_path = pathlib.Path(sys.argv[3])
trace_path = pathlib.Path(sys.argv[4])

raw = stdout_path.read_text(encoding="utf-8", errors="replace").strip()
if not raw:
    raise SystemExit("empty verify-live stdout")

report = json.loads(raw)
if report.get("schema_version") != "1.0.0":
    raise SystemExit("unexpected verify-live schema version")

required_top = ["schema_version", "generated_at", "url", "verdict", "stages", "summary", "config"]
missing = [k for k in required_top if k not in report]
if missing:
    raise SystemExit(f"missing top-level keys: {missing}")

checks = []
for stage in ("local", "remote", "security"):
    if stage not in report["stages"]:
        raise SystemExit(f"missing stage: {stage}")
    result = report["stages"][stage]
    if not isinstance(result.get("ran"), bool) or not isinstance(result.get("checks"), list):
        raise SystemExit(f"invalid stage schema: {stage}")
    if not result["ran"] and result["checks"]:
        raise SystemExit(f"unrun stage contains checks: {stage}")
    checks.extend(result["checks"])

if not checks or len({c["id"] for c in checks}) != len(checks):
    raise SystemExit("empty or duplicate check IDs")
for check in checks:
    if not isinstance(check["passed"], bool) or check["severity"] not in ("error", "warning", "info", "skipped"):
        raise SystemExit(f"invalid result for {check['id']}")

# An informational miss counts toward total but does not fail deployment.
expected = {
    "total": len(checks),
    "passed": sum(c["passed"] for c in checks),
    "failed": sum(not c["passed"] and c["severity"] == "error" for c in checks),
    "warnings": sum(not c["passed"] and c["severity"] == "warning" for c in checks),
    "skipped": sum(c["severity"] == "skipped" for c in checks),
}
for field, count in expected.items():
    if report["summary"].get(field) != count:
        raise SystemExit(f"summary {field} disagrees with checks, expected {count}")
verdict = "fail" if expected["failed"] else "warn" if expected["warnings"] else "pass"
if report["verdict"] != verdict:
    raise SystemExit(f"verdict disagrees with checks, expected {verdict}")

report_path.write_text(json.dumps(report, indent=2, sort_keys=True), encoding="utf-8")

summary = {
    "verdict": report.get("verdict"),
    "total": report.get("summary", {}).get("total"),
    "passed": report.get("summary", {}).get("passed"),
    "failed": report.get("summary", {}).get("failed"),
    "warnings": report.get("summary", {}).get("warnings"),
    "skipped": report.get("summary", {}).get("skipped"),
    "elapsed_ms": report.get("summary", {}).get("elapsed_ms"),
}
summary_path.write_text(json.dumps(summary, indent=2, sort_keys=True), encoding="utf-8")

with trace_path.open("w", encoding="utf-8") as out:
    for stage_name in ("local", "remote", "security"):
        stage = report["stages"][stage_name]
        for check in stage.get("checks", []):
            entry = {
                "stage": stage_name,
                "id": check.get("id"),
                "severity": check.get("severity"),
                "passed": check.get("passed"),
                "message": check.get("message"),
                "elapsed_ms": check.get("elapsed_ms"),
                "http_status": check.get("http_status"),
            }
            out.write(json.dumps(entry, sort_keys=True) + "\n")
PY
}

assert_report_condition() {
    local case_id="$1"
    local label="$2"
    local expr="$3"
    local report_path="${E2E_ARTIFACT_DIR}/${case_id}/report.json"
    if python3 - "${report_path}" "${expr}" <<'PY'
import json
import sys

report = json.load(open(sys.argv[1], "r", encoding="utf-8"))
expr = sys.argv[2]
env = {
    "r": report,
    "any": any,
    "all": all,
    "len": len,
    "sum": sum,
    "str": str,
}
ok = bool(eval(expr, {"__builtins__": {}}, env))
sys.exit(0 if ok else 1)
PY
    then
        e2e_pass "${label}"
    else
        e2e_fail "${label}"
    fi
}

assert_case_output_contains() {
    local case_id="$1"
    local label="$2"
    local file_name="$3"
    local needle="$4"
    local content
    content="$(cat "${E2E_ARTIFACT_DIR}/${case_id}/${file_name}" 2>/dev/null || true)"
    e2e_assert_contains "${label}" "${content}" "${needle}"
}

run_verify_live_case() {
    local case_id="$1"
    local expected_rc="$2"
    local url="$3"
    local bundle_dir="$4"
    shift 4

    local case_dir="${E2E_ARTIFACT_DIR}/${case_id}"
    mkdir -p "${case_dir}"
    e2e_mark_case_start "${case_id}"

    local -a cmd=("${AM_BIN}" "share" "deploy" "verify-live" "${url}" "--bundle" "${bundle_dir}" "--json")
    if [ "$#" -gt 0 ]; then
        cmd+=("$@")
    fi

    printf 'HOME=%q DATABASE_URL=%q STORAGE_ROOT=%q ' "${WORK}/home" "sqlite:///${DB_PATH}" "${STORAGE_ROOT}" > "${case_dir}/command.txt"
    printf '%q ' "${cmd[@]}" >> "${case_dir}/command.txt"
    echo "" >> "${case_dir}/command.txt"

    local started_ms ended_ms elapsed_ms rc
    started_ms="$(now_ms)"
    set +e
    am_env "${cmd[@]}" > "${case_dir}/stdout.txt" 2> "${case_dir}/stderr.txt"
    rc=$?
    set -e
    ended_ms="$(now_ms)"
    elapsed_ms=$(( ended_ms - started_ms ))

    echo "${expected_rc}" > "${case_dir}/expected_exit_code.txt"
    echo "${rc}" > "${case_dir}/exit_code.txt"
    echo "${elapsed_ms}" > "${case_dir}/elapsed_ms.txt"

    cat > "${case_dir}/metadata.json" <<JSON
{
  "case_id": "${case_id}",
  "url": "${url}",
  "bundle_dir": "${bundle_dir}",
  "expected_exit_code": ${expected_rc},
  "actual_exit_code": ${rc},
  "elapsed_ms": ${elapsed_ms},
  "seed": "${E2E_SEED}",
  "clock_mode": "${E2E_CLOCK_MODE}"
}
JSON

    e2e_assert_exit_code "${case_id}: verify-live exit code" "${expected_rc}" "${rc}"

    if parse_verify_report "${case_id}" > "${case_dir}/parse_report.log" 2>&1; then
        e2e_pass "${case_id}: JSON report schema parsed"
    else
        e2e_fail "${case_id}: JSON report schema parsed"
        e2e_log "${case_id}: parse_report.log => ${case_dir}/parse_report.log"
    fi

    e2e_mark_case_end "${case_id}"
}

run_shell_case() {
    local case_id="$1"
    local expected_rc="$2"
    shift 2

    local case_dir="${E2E_ARTIFACT_DIR}/${case_id}"
    mkdir -p "${case_dir}"
    e2e_mark_case_start "${case_id}"

    printf '%q ' "$@" > "${case_dir}/command.txt"
    echo "" >> "${case_dir}/command.txt"

    local started_ms ended_ms elapsed_ms rc
    started_ms="$(now_ms)"
    set +e
    am_env "$@" > "${case_dir}/stdout.txt" 2> "${case_dir}/stderr.txt"
    rc=$?
    set -e
    ended_ms="$(now_ms)"
    elapsed_ms=$(( ended_ms - started_ms ))

    echo "${expected_rc}" > "${case_dir}/expected_exit_code.txt"
    echo "${rc}" > "${case_dir}/exit_code.txt"
    echo "${elapsed_ms}" > "${case_dir}/elapsed_ms.txt"

    e2e_assert_exit_code "${case_id}: command exit code" "${expected_rc}" "${rc}"
    e2e_mark_case_end "${case_id}"
}

FIXTURE_SERVER="${WORK}/verify_live_fixture_server.py"
cat > "${FIXTURE_SERVER}" <<'PY'
#!/usr/bin/env python3
import argparse
import functools
import pathlib
import time
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer


class FixtureServer(ThreadingHTTPServer):
    def get_request(self):
        request = super().get_request()
        print("accepted", flush=True)
        return request


class FixtureHandler(SimpleHTTPRequestHandler):
    def end_headers(self):
        profile = self.server.args.header_profile
        if profile == "full":
            self.send_header("Cross-Origin-Opener-Policy", "same-origin")
            self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
            self.send_header("Cross-Origin-Resource-Policy", "same-origin")
            self.send_header("Strict-Transport-Security", "max-age=31536000")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("X-Frame-Options", "DENY")
        super().end_headers()

    def do_GET(self):
        print("GET", self.path, flush=True)
        args = self.server.args
        if args.mode == "redirect_loop":
            self.send_response(302)
            self.send_header("Location", "/loop")
            self.end_headers()
            return

        if args.mode == "timeout":
            time.sleep(0.9)

        if args.mode == "partial_manifest" and self.path == "/manifest.json":
            self.send_error(404, "manifest intentionally missing")
            return

        if args.mode == "content_mismatch" and self.path in ("/", "/index.html"):
            body = b"<!doctype html><html><body><main>remote-mismatch</main></body></html>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        super().do_GET()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True)
    parser.add_argument("--address", required=True)
    parser.add_argument("--port-file", required=True, type=pathlib.Path)
    parser.add_argument("--mode", choices=("static", "timeout", "redirect_loop",
                                           "partial_manifest", "content_mismatch"))
    parser.add_argument("--header-profile", choices=("none", "full"))
    args = parser.parse_args()

    handler = functools.partial(FixtureHandler, directory=args.root)
    with FixtureServer((args.address, 0), handler) as server:
        server.args = args
        args.port_file.write_text(f"{server.server_port}\n", encoding="ascii")
        server.serve_forever()


if __name__ == "__main__":
    main()
PY

# Start in the parent shell so an interrupted run still owns the listener.
fixture_pid=""
cleanup_fixture() {
    if [[ -n "$fixture_pid" ]]; then
        kill "$fixture_pid" 2>/dev/null || true
        wait "$fixture_pid" 2>/dev/null || true
        fixture_pid=""
    fi
}
trap cleanup_fixture EXIT

start_fixture_server() {
    local case_id="$1" mode="$2" header_profile="$3" address="${4:-$FIXTURE_IP}"
    local case_dir="${E2E_ARTIFACT_DIR}/${case_id}"
    local port_file="${WORK}/${case_id}.port" port
    mkdir -p "${case_dir}"
    if [[ "$address" != 127.0.0.1 && ( "$address" != "$FIXTURE_IP" || "$network_ready" != 1 ) ]]; then
        echo "Refusing non-isolated fixture" >&2
        exit 1
    fi
    fixture_log="${case_dir}/fixture_server.log"
    python3 "${FIXTURE_SERVER}" --root "$BUNDLE_BASE" --address "$address" \
        --port-file "$port_file" --mode "$mode" --header-profile "$header_profile" \
        > "$fixture_log" 2>&1 &
    fixture_pid=$!
    # Do not open a readiness connection. A zero-accept negative control
    # must distinguish a refused probe from a successful TCP connection.
    local deadline=$((SECONDS + 8))
    while (( SECONDS < deadline )) && kill -0 "$fixture_pid" 2>/dev/null; do
        if [[ -s "$port_file" ]] && read -r port < "$port_file"; then
            fixture_url="http://${address}:${port}"
            return
        fi
        sleep 0.05
    done
    e2e_fail "${case_id}: fixture failed to listen, see $fixture_log"
    e2e_summary
    exit 1
}

stop_fixture_server() {
    if ! kill -0 "$fixture_pid" 2>/dev/null; then
        e2e_fail "fixture exited before the end of the case"
    fi
    cleanup_fixture
    if [[ "${1:-}" == no_connections ]]; then
        if [[ -f "$fixture_log" && ! -s "$fixture_log" ]]; then
            e2e_pass "listener accepted zero connections"
        else
            e2e_fail "unexpected listener activity in $fixture_log"
        fi
    elif grep -Fxq 'GET /' "$fixture_log" && grep -Fxq 'GET /manifest.json' "$fixture_log"; then
        e2e_pass "fixture received root and manifest requests"
    else
        e2e_fail "missing fixture requests in $fixture_log"
    fi
}

# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------

BUNDLE_BASE="${WORK}/bundle_base"
FIXTURE_PROJECT="${WORK}/fixture_project"
mkdir -p "${FIXTURE_PROJECT}"
e2e_case_banner "Export and validate the fixture mailbox"
if am_env "${AM_BIN}" macros start-session --project "${FIXTURE_PROJECT}" \
    --program e2e --model fixture --agent-name RedFox > /dev/null \
    && am_env "${AM_BIN}" share export --no-zip --scrub-preset archive --output "${BUNDLE_BASE}" \
        > "${E2E_ARTIFACT_DIR}/fixture_export.txt" \
    && am_env "${AM_BIN}" share deploy validate "${BUNDLE_BASE}" --json \
        > "${E2E_ARTIFACT_DIR}/fixture_validation.json"; then
    e2e_pass "exported fixture passes local deploy validation"
else
    e2e_fail "could not seed, export, or validate the fixture mailbox"
    e2e_summary
    exit 1
fi

# Leave the export intact. Only the local fail-fast input lacks a manifest.
BUNDLE_FAILFAST="${WORK}/bundle_failfast"
mkdir "$BUNDLE_FAILFAST"
for entry in "$BUNDLE_BASE"/* "$BUNDLE_BASE"/.nojekyll; do
    if [[ "${entry##*/}" != manifest.json ]]; then
        cp -R "$entry" "$BUNDLE_FAILFAST/"
    fi
done

# Tooling is generated at the bundle's repository root, including when TMPDIR
# is nested under the source checkout.
git -C "${WORK}" init --quiet
TOOLING_OUT="$(am_env "${AM_BIN}" share deploy tooling "${BUNDLE_BASE}" 2>&1)" || true
e2e_save_artifact "tooling_stdout.txt" "${TOOLING_OUT}"
VALIDATE_SCRIPT="${WORK}/scripts/validate_deploy.sh"
e2e_assert_file_exists "validate_deploy.sh generated" "${VALIDATE_SCRIPT}"

CASE_IDS=()
case_failures=0
finish_case() {
    if (( ${#CASE_IDS[@]} > 0 )); then
        local dir="$E2E_ARTIFACT_DIR/${CASE_IDS[-1]}"
        if (( _E2E_FAIL == case_failures )); then
            echo pass > "$dir/status.txt"
        else
            echo fail > "$dir/status.txt"
        fi
    fi
}
record_case() {
    finish_case
    case_failures=$_E2E_FAIL
    CASE_IDS+=("$1")
}

# Both controls run even where namespace creation is unavailable.
e2e_case_banner "case_00_loopback_denied: packaged CLI rejects a listening private target"
record_case case_00_loopback_denied
start_fixture_server case_00_loopback_denied static full 127.0.0.1
run_verify_live_case case_00_loopback_denied 1 "$fixture_url" "$BUNDLE_BASE" --retries 0
assert_report_condition case_00_loopback_denied "root and manifest rejected by address policy" \
    "r['verdict']=='fail' and r['stages']['remote']['ran'] and [c['id'] for c in r['stages']['remote']['checks'] if not c['passed'] and c['severity']=='error' and 'probing private/internal address 127.0.0.1 is not allowed' in c['message']] == ['remote.root', 'remote.manifest']"
assert_report_condition case_00_loopback_denied "database refusal is informational, only two fatal errors" \
    "r['summary']['failed']==2 and any(c['id']=='remote.database' and not c['passed'] and c['severity']=='info' for c in r['stages']['remote']['checks'])"
stop_fixture_server no_connections

e2e_case_banner "case_09_fail_fast_local: local error short-circuits remote stage"
record_case case_09_fail_fast_local
start_fixture_server case_09_fail_fast_local static full 127.0.0.1
run_verify_live_case case_09_fail_fast_local 1 "$fixture_url" "$BUNDLE_FAILFAST" --fail-fast --retries 0
assert_report_condition case_09_fail_fast_local "local manifest error stops before remote probes" \
    "r['verdict']=='fail' and r['stages']['local']['ran'] and not r['stages']['remote']['ran'] and not r['stages']['remote']['checks'] and any(not c['passed'] and c['severity']=='error' and 'manifest' in c['id'] for c in r['stages']['local']['checks'])"
stop_fixture_server no_connections

run_isolated_cases() {
# ---------------------------------------------------------------------------
# Case 1: Happy path (pass)
# ---------------------------------------------------------------------------

e2e_case_banner "case_01_pass: full checks pass (local + remote + security)"
record_case "case_01_pass"
start_fixture_server case_01_pass static full
run_verify_live_case "case_01_pass" 0 "$fixture_url" "${BUNDLE_BASE}" --security --retries 0
assert_report_condition "case_01_pass" "case_01_pass verdict=pass" "r['verdict'] == 'pass'"
assert_report_condition "case_01_pass" "case_01_pass security checks passed" "r['stages']['security']['ran'] and len(r['stages']['security']['checks']) >= 6 and all(c['passed'] for c in r['stages']['security']['checks'])"
assert_report_condition "case_01_pass" "case_01_pass remote.content_match passed" "any((c['id']=='remote.content_match' and c['passed']) for c in r['stages']['remote']['checks'])"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 2: Missing COOP/COEP headers (warn, non-strict)
# ---------------------------------------------------------------------------

e2e_case_banner "case_02_warn_headers: warning verdict returns exit 0 without --strict"
record_case "case_02_warn_headers"
start_fixture_server case_02_warn_headers static none
run_verify_live_case "case_02_warn_headers" 0 "$fixture_url" "${BUNDLE_BASE}" --retries 0
assert_report_condition "case_02_warn_headers" "case_02_warn_headers verdict=warn" "r['verdict'] == 'warn'"
assert_report_condition "case_02_warn_headers" "case_02_warn_headers has warning failures" "r['summary']['warnings'] >= 2"
assert_report_condition "case_02_warn_headers" "case_02_warn_headers COOP check failed" "any((c['id']=='remote.coop' and (not c['passed']) and c['severity']=='warning') for c in r['stages']['remote']['checks'])"
assert_report_condition "case_02_warn_headers" "case_02_warn_headers COEP check failed" "any((c['id']=='remote.coep' and (not c['passed']) and c['severity']=='warning') for c in r['stages']['remote']['checks'])"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 3: Missing COOP/COEP headers (warn + strict => exit 1)
# ---------------------------------------------------------------------------

e2e_case_banner "case_03_warn_headers_strict: warning verdict exits 1 with --strict"
record_case "case_03_warn_headers_strict"
start_fixture_server case_03_warn_headers_strict static none
run_verify_live_case "case_03_warn_headers_strict" 1 "$fixture_url" "${BUNDLE_BASE}" --strict --retries 0
assert_report_condition "case_03_warn_headers_strict" "case_03_warn_headers_strict verdict=warn" "r['verdict'] == 'warn'"
assert_report_condition "case_03_warn_headers_strict" "case_03_warn_headers_strict config.strict=true" "r['config']['strict'] is True"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 4: Partial deploy missing manifest (error)
# ---------------------------------------------------------------------------

e2e_case_banner "case_04_partial_missing_manifest: remote error yields exit 1"
record_case "case_04_partial_missing_manifest"
start_fixture_server case_04_partial_missing_manifest partial_manifest full
run_verify_live_case "case_04_partial_missing_manifest" 1 "$fixture_url" "${BUNDLE_BASE}" --retries 0
assert_report_condition "case_04_partial_missing_manifest" "case_04_partial_missing_manifest verdict=fail" "r['verdict'] == 'fail'"
assert_report_condition "case_04_partial_missing_manifest" "case_04_partial_missing_manifest remote.manifest failed as error" "any((c['id']=='remote.manifest' and (not c['passed']) and c['severity']=='error' and c.get('http_status')==404) for c in r['stages']['remote']['checks'])"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 5: Content mismatch (warning)
# ---------------------------------------------------------------------------

e2e_case_banner "case_05_content_mismatch: checksum mismatch produces warning"
record_case "case_05_content_mismatch"
start_fixture_server case_05_content_mismatch content_mismatch full
run_verify_live_case "case_05_content_mismatch" 0 "$fixture_url" "${BUNDLE_BASE}" --retries 0
assert_report_condition "case_05_content_mismatch" "case_05_content_mismatch verdict=warn" "r['verdict'] == 'warn'"
assert_report_condition "case_05_content_mismatch" "case_05_content_mismatch remote.content_match failed warning" "any((c['id']=='remote.content_match' and (not c['passed']) and c['severity']=='warning') for c in r['stages']['remote']['checks'])"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 6: Timeout failure
# ---------------------------------------------------------------------------

e2e_case_banner "case_06_timeout: low timeout + slow server fails probes"
record_case "case_06_timeout"
start_fixture_server case_06_timeout timeout full
run_verify_live_case "case_06_timeout" 1 "$fixture_url" "${BUNDLE_BASE}" --timeout 150 --retries 0 --retry-delay 0
assert_report_condition "case_06_timeout" "case_06_timeout verdict=fail" "r['verdict'] == 'fail'"
assert_report_condition "case_06_timeout" "case_06_timeout remote.root timeout message" "any(c['id']=='remote.root' and not c['passed'] and c['message']=='request timed out after 150ms' for c in r['stages']['remote']['checks'])"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 7: Redirect loop failure
# ---------------------------------------------------------------------------

e2e_case_banner "case_07_redirect_loop: redirect loop is surfaced as failure"
record_case "case_07_redirect_loop"
start_fixture_server case_07_redirect_loop redirect_loop none
run_verify_live_case "case_07_redirect_loop" 1 "$fixture_url" "${BUNDLE_BASE}" --retries 0
assert_report_condition "case_07_redirect_loop" "case_07_redirect_loop verdict=fail" "r['verdict'] == 'fail'"
assert_report_condition "case_07_redirect_loop" "case_07_redirect_loop remote.root shows redirect error" "any((c['id']=='remote.root' and (not c['passed']) and ('redirect' in c['message'].lower())) for c in r['stages']['remote']['checks'])"
stop_fixture_server
assert_case_output_contains case_07_redirect_loop "redirect destination was requested" fixture_server.log "GET /loop"

# ---------------------------------------------------------------------------
# Case 8: Connection refused failure
# ---------------------------------------------------------------------------

e2e_case_banner "case_08_connection_refused: unreachable host fails"
record_case "case_08_connection_refused"
# Reuse the listener just closed in this private namespace.
run_verify_live_case "case_08_connection_refused" 1 "$fixture_url" "${BUNDLE_BASE}" --timeout 200 --retries 0
assert_report_condition "case_08_connection_refused" "case_08_connection_refused verdict=fail" "r['verdict'] == 'fail'"
assert_report_condition "case_08_connection_refused" "remote.root reports TCP refusal" "any(c['id']=='remote.root' and not c['passed'] and 'connection refused' in c['message'].lower() for c in r['stages']['remote']['checks'])"

# ---------------------------------------------------------------------------
# Case 10: Compatibility wrapper delegates to native verify-live
# ---------------------------------------------------------------------------

e2e_case_banner "case_10_wrapper_delegate: validate_deploy.sh delegates to native command"
record_case "case_10_wrapper_delegate"
start_fixture_server case_10_wrapper_delegate static full
run_shell_case "case_10_wrapper_delegate" 0 bash "${VALIDATE_SCRIPT}" "${BUNDLE_BASE}" "$fixture_url"
assert_case_output_contains "case_10_wrapper_delegate" "case_10_wrapper_delegate shows delegation line" "stdout.txt" "Delegating to native command:"
assert_case_output_contains "case_10_wrapper_delegate" "case_10_wrapper_delegate invokes verify-live" "stdout.txt" "verify-live:"
stop_fixture_server

# ---------------------------------------------------------------------------
# Case 11: Compatibility wrapper strict passthrough
# ---------------------------------------------------------------------------

e2e_case_banner "case_11_wrapper_strict: AM_VERIFY_LIVE_STRICT maps to native --strict"
record_case "case_11_wrapper_strict"
start_fixture_server case_11_wrapper_strict static none
run_shell_case "case_11_wrapper_strict" 1 env AM_VERIFY_LIVE_STRICT=1 bash "${VALIDATE_SCRIPT}" "${BUNDLE_BASE}" "$fixture_url"
assert_case_output_contains "case_11_wrapper_strict" "case_11_wrapper_strict shows delegation line" "stdout.txt" "Delegating to native command:"
assert_case_output_contains "case_11_wrapper_strict" "case_11_wrapper_strict still runs verify-live" "stdout.txt" "verify-live:"
assert_case_output_contains case_11_wrapper_strict "wrapper forwards --strict" stdout.txt "--strict"
assert_case_output_contains case_11_wrapper_strict "wrapper reports actual COOP warning" stdout.txt "[WARN] remote.coop"
stop_fixture_server
}

if (( network_ready )); then
    run_isolated_cases
    finish_case
else
    finish_case
    e2e_fail "10 deployment cases unrun. Provide an isolated Linux network as in docs/SPEC-verify-live-contract.md"
fi
if [[ "$(bin_digest)" != "$AM_SHA256" ]]; then
    e2e_fail "am changed during verify-live"
fi

# ---------------------------------------------------------------------------
# Matrix summary artifact
# ---------------------------------------------------------------------------

python3 - "${E2E_ARTIFACT_DIR}" "$AM_SHA256" "$BUNDLE_BASE" "$E2E_SEED" \
    "$(git -C "$E2E_PROJECT_ROOT" rev-parse HEAD)" "${CASE_IDS[@]}" > "${E2E_ARTIFACT_DIR}/verify_live_matrix.json" <<'PY'
import hashlib
import json
import pathlib
import platform
import sys

root = pathlib.Path(sys.argv[1])
binary_digest, bundle, seed, revision = sys.argv[2:6]
cases = sys.argv[6:]
rows = []

for case_id in cases:
    case_dir = root / case_id
    row = {
        "case_id": case_id,
        "status": (case_dir / "status.txt").read_text().strip(),
        "exit_code": None,
        "expected_exit_code": None,
        "elapsed_ms": None,
        "verdict": None,
        "summary": None,
    }

    for key, name in (("exit_code", "exit_code.txt"), ("expected_exit_code", "expected_exit_code.txt"), ("elapsed_ms", "elapsed_ms.txt")):
        p = case_dir / name
        if p.exists():
            try:
                row[key] = int(p.read_text(encoding="utf-8").strip())
            except Exception:
                row[key] = p.read_text(encoding="utf-8", errors="replace").strip()

    report_path = case_dir / "report.json"
    if report_path.exists():
        try:
            report = json.loads(report_path.read_text(encoding="utf-8"))
            row["verdict"] = report.get("verdict")
            row["summary"] = report.get("summary")
        except Exception as exc:
            row["summary"] = {"parse_error": str(exc)}

    rows.append(row)

totals = {key: sum(row["status"] == key for row in rows) for key in ("pass", "fail")}
totals["unrun"] = 12 - len(set(cases))
print(json.dumps({
    "suite": "share_verify_live", "cases": rows, "totals": totals,
    "am_sha256": binary_digest, "harness_revision": revision, "seed": seed,
    "platform": platform.platform(),
    "manifest_sha256": hashlib.sha256((pathlib.Path(bundle) / "manifest.json").read_bytes()).hexdigest(),
}, indent=2, sort_keys=True))
if len(cases) != len(set(cases)) or len(cases) not in (2, 12):
    sys.exit("Incomplete or duplicate verify-live cases")
PY

e2e_summary
