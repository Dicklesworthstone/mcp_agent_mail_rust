#!/usr/bin/env bash
# GH#417 paired fetch_inbox qualification on Linux (br-kp1in.113).
# @tags: slow, release, perf
#
# Requires Python 3.11+, strace with seccomp and --kill-on-exit, and minisign.
# Keep SHA256SUMS, SHA256SUMS.minisig and the original Linux tar.xz beside
# the extracted signed v0.3.41 am. Use the digest from the candidate build.
#
# AM_INBOX_BURST_CONTROL_BIN=/path/to/signed/am \
# AM_INBOX_BURST_BIN=/path/to/candidate/am \
# AM_INBOX_BURST_SHA256="$release_sha256" \
#   am e2e run --project . --timeout 2400 inbox_burst

set -euo pipefail
umask 077
E2E_SUITE=inbox_burst
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../scripts/e2e_lib.sh
source "${SCRIPT_DIR}/../../scripts/e2e_lib.sh"

e2e_init_artifacts
e2e_banner "GH#417 signed control and candidate inbox bursts"
control="${AM_INBOX_BURST_CONTROL_BIN:-}"
candidate="${AM_INBOX_BURST_BIN:-}"
pin="${AM_INBOX_BURST_SHA256:-}"
out="${E2E_ARTIFACT_DIR}/inbox_burst"
if [[ -z "$control$candidate$pin" ]]; then
    e2e_skip "No release pair configured. No GH#417 verdict."
elif [[ -z "$control" || -z "$candidate" || -z "$pin" ]]; then
    e2e_fail "Set AM_INBOX_BURST_CONTROL_BIN, AM_INBOX_BURST_BIN and AM_INBOX_BURST_SHA256 together"
elif python3 -Bu "${SCRIPT_DIR}/lib/inbox_burst.py" --control-bin "$control" \
        --bin "$candidate" --candidate-sha256 "$pin" --out "$out" && [[ -s "$out/receipt.json" ]]; then
    e2e_pass "Paired inbox burst passed. See $out/receipt.json"
else
    e2e_fail "Paired inbox burst did not qualify. Inspect $out"
fi
e2e_summary
