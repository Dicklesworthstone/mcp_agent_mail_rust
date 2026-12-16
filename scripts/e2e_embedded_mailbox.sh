#!/usr/bin/env bash
# Run the real embedded consumer across fresh processes and reject a bad control.
# Usage: bash scripts/e2e_embedded_mailbox.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}" || exit 1

MAILBOX_TEST='embedded_mailbox::consumer_boundary_survives_process_restart_and_rejects_bad_control'
MAILBOX_FIXTURE='crates/mcp-agent-mail-storage/tests/embedded_mailbox.rs'
MAILBOX_OUTCOME='not_run'
MAILBOX_CARGO_EXIT='not_run'
trap 'MAILBOX_EXIT=$?; printf "embedded_mailbox outcome=%s exit_code=%s cargo_exit_code=%s\n" "$MAILBOX_OUTCOME" "$MAILBOX_EXIT" "$MAILBOX_CARGO_EXIT"' EXIT

for required in cargo rustc git tee grep mktemp; do
    if ! command -v "${required}" >/dev/null 2>&1; then
        printf 'embedded_mailbox prerequisite_missing=%s\n' "${required}" >&2
        exit 127
    fi
done

if command -v sha256sum >/dev/null 2>&1; then
    MAILBOX_HASH=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
    MAILBOX_HASH=(shasum -a 256)
else
    printf 'embedded_mailbox prerequisite_missing=sha256sum_or_shasum\n' >&2
    exit 127
fi

MAILBOX_REVISION="$(git rev-parse HEAD)"
printf 'embedded_mailbox revision=%s\n' "${MAILBOX_REVISION}"
printf 'embedded_mailbox target_selection=%s features=default extra_features=none\n' "${CARGO_BUILD_TARGET:-Cargo_configuration_or_host}"
rustc -vV
printf 'embedded_mailbox fixture_and_lock_sha256\n'
"${MAILBOX_HASH[@]}" "${MAILBOX_FIXTURE}" Cargo.lock

# Retain output even on failure. The fixture owns its disposable databases and
# archives; this runner never points it at an operator mailbox or live server.
MAILBOX_LOG="$(mktemp "${TMPDIR:-/tmp}/embedded-mailbox.XXXXXXXX")"
printf 'embedded_mailbox output_log=%s\n' "${MAILBOX_LOG}"
MAILBOX_OUTCOME='failed'
set +e
cargo test --locked -p mcp-agent-mail-storage --test it "${MAILBOX_TEST}" -- --exact --nocapture 2>&1 | tee "${MAILBOX_LOG}"
MAILBOX_PIPE_STATUS=("${PIPESTATUS[@]}")
set -e
MAILBOX_CARGO_EXIT="${MAILBOX_PIPE_STATUS[0]}"
if [[ "${MAILBOX_CARGO_EXIT}" -ne 0 ]]; then
    exit "${MAILBOX_CARGO_EXIT}"
fi
if [[ "${MAILBOX_PIPE_STATUS[1]}" -ne 0 ]]; then
    printf 'embedded_mailbox output_capture_failed\n' >&2
    exit "${MAILBOX_PIPE_STATUS[1]}"
fi

# Cargo also exits zero when an exact filter matches no tests. Require evidence
# that the parent actually ran; its own assertions verify the bad control fails.
if ! grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "${MAILBOX_LOG}"; then
    printf 'embedded_mailbox missing_successful_parent_summary\n' >&2
    exit 1
fi
if ! grep -Fq 'EMBEDDED_MAILBOX_RESULT {"passed_phases":2,"rejected_controls":1,"process_restarts":1}' "${MAILBOX_LOG}"; then
    printf 'embedded_mailbox missing_verified_process_results\n' >&2
    exit 1
fi
if ! grep -Fq 'EMBEDDED_MAILBOX_RECOVERY_RESULT {"passed_phases":3,"process_restarts":2,"ack_retries":0}' "${MAILBOX_LOG}"; then
    printf 'embedded_mailbox missing_verified_recovery_results\n' >&2
    exit 1
fi
for phase in clock-write clock-restart clock-salvage clock-archive clock-retention; do
    if [[ "$(grep -Fc "EMBEDDED_CLOCK_PHASE ${phase} " "${MAILBOX_LOG}")" != 1 ]]; then
        printf 'embedded_mailbox missing_or_repeated_phase=%s\n' "${phase}" >&2
        exit 1
    fi
done
if ! grep -Fq 'EMBEDDED_MAILBOX_CLOCK_RESULT {"passed_phases":5,"processes":6,"rejected_controls":1}' "${MAILBOX_LOG}"; then
    printf 'embedded_mailbox missing_verified_clock_results\n' >&2
    exit 1
fi
MAILBOX_OUTCOME='passed'
