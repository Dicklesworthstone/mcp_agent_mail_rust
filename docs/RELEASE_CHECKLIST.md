# Release Checklist

Gating criteria for releasing the dual-mode Agent Mail (MCP server + CLI).

**Primary Beads:** br-3vwi.12.1, br-3vwi.12.2
**Track:** br-3vwi.12 (Rollout governance, release gates, feedback loop)
**Last Updated:** 2026-11-16

## Current Release Procedure

Release builds and publication use the maintainer's DSR infrastructure with
strict RCH execution. Do not enable or dispatch GitHub Actions. The February
rollout checkboxes below are historical implementation notes, not evidence that
the current candidate passes. Start a fresh candidate record with its source
commit, dependency revisions, exact commands, binary hashes, and terminal results.

The dispatcher's `repos.d/mcp_agent_mail_rust.yaml` must opt into DSR's
`release_contract`, cover all six archives below (GNU and musl are separate
`linux/amd64` target-triple variants), and pin `minisign_public_key_file` to
the tracked `minisign.pub`. That key must match the installer trust root;
verify it against a published `SHA256SUMS.minisig` before changing the profile.
DSR quality reads `required_checks` from `repos.yaml`, so checks stored only
in the build profile do not enforce a gate. Keep both registry and profile
identities consistent. Configuration validation alone does not prove a release:
the installed native backend currently refuses `RCH_REQUIRE_REMOTE=1` with
`RCH_REQUIRED_NATIVE_UNAVAILABLE`; retain that refusal until real admission
and all native/publication evidence exist.

The active profile also requires `release_contract.raw_installer_checksum`
with `checker: acfs`, downstream repository `Dicklesworthstone/agentic_coding_flywheel_setup`,
`checksum_path: checksums.yaml`, `installer_key: mcp_agent_mail` and
`installer_path: install.sh`. The strict DSR publisher and retained-draft
finalizer verify the release-source installer blob against the canonical raw
`refs/heads/main` URL and the downstream committed public main entry before
promotion and before reporting completion. This is separate from archive
`SHA256SUMS`; a local refresh or successful push response alone is insufficient.
DSR executes ACFS's existing single-URL checker from the immutable downstream
revision, in a clean child environment with private retained downloads/output.
The checker and its logging dependency have verified Git blob identities;
failure or a different digest blocks publication without a fallback.
Use ACFS's existing refresh mechanism, review only the intended pin,
commit/push it, and let DSR re-observe public state. The gate does not perform
that downstream refresh/push automatically. Its Git/Minisign transition tests
use isolated HTTP delivery and do not replace native or public release proof;
`br-quq4r` remains open for its complete original acceptance.

The active container profile sets `container_release_from_published_assets: true`
and `container_binaries: [mcp-agent-mail, am]`. Prepare a qualified public release
as an OCI archive with:

```bash
dsr docker build mcp_agent_mail_rust "$RELEASE_TAG" --published-release \
  --repo-path /data/projects/mcp_agent_mail_rust --output /private/results/am.oci.tar
```

This requires the complete signed public inventory and source-bound build
manifest, then uses strict RCH for both GNU Linux architectures. A refused
admission, incomplete collection or local-success response is non-green.
Source builds use `source-*` tags; the retired Docker Actions path is disabled
in code. The build command exports OCI. Publish that path through:

```bash
dsr docker release mcp_agent_mail_rust "$RELEASE_TAG" --published-release \
  --certificate-identity "$IMAGE_SIGNER_IDENTITY" \
  --certificate-oidc-issuer "$IMAGE_SIGNER_ISSUER"
```

The release command requires Skopeo, Cosign and Syft. It validates all OCI
blobs, platform configs, source/version labels, layer hashes and packaged
binary bytes, uploads by digest, verifies image signatures and both platform
SBOMs, then promotes the selected tags. Public Git/release identity is checked
before upload and each tag transition. It retains each attempt and partial
tag effects; failures remain failures. `--skip-sign` is refused in this mode.
Native packaged execution, the actual production canonical transition and
public image digest/platform proof remain open on `br-p9zor`.

DSR always publishes the exact version tag on success. For a stable release
that should also advance the published aliases, pass them explicitly. With
`RELEASE_TAG=v0.3.40`, the additional arguments are `--tag 0.3.40 --tag 0.3
--tag latest`. For prereleases, omit those stable aliases.

- [ ] Resolve release-blocking bugs and run workspace check, strict Clippy,
  formatting, full nextest, and the real transport/recovery/installer gates.
  A build refusal, skipped dependency, or interrupted run is not a pass. The
  default-feature `cargo nextest run --locked --workspace` fits one 64-core host
  (one integration-test binary per crate, br-kp1in.28: ~26 GB of target, ~35 min),
  so an unavailable build fleet is not a reason to substitute selected suites.
- [ ] Run the 100-agent endurance test, which the default suite skips, in the
  release profile (br-kp1in.30; its throughput, latency and memory limits are
  calibrated for that profile):
  `cargo nextest run --locked --release -p mcp-agent-mail-storage --test it --run-ignored only -E 'test(stress_sustained_100_agents_60s)'`.
- [ ] On the nextest execution host, verify real `age`, `age-keygen`, `python3`,
  and `sqlite3` (or the prepared `test_db` substitute). Build both candidate
  executables and put their target directory first on that host's `PATH`.
  Set `AM_E2E_HTTP_REQUIRE_PASS=1` and `AM_E2E_TUI_REQUIRE_PASS=1` on the
  execution host. The native share test always checks the shell suite's exit
  status and requires passing assertions in its own run directory.
- [ ] Build both `am` and `mcp-agent-mail` for Linux x86_64 GNU, Linux aarch64
  GNU, Linux x86_64 musl, macOS aarch64, macOS x86_64, and Windows x86_64 MSVC.
  Retain native execution receipts; cross-compilation alone is not native proof.
- [ ] Run the bounded black-box release smoke (br-kp1in.14; about 20 minutes
  per arm since the 60-agent swarm phase, br-kp1in.34) on the exact packaged
  Linux x86_64 `am` the installer serves (the glibc archive on hosts with glibc
  2.28 or newer, the static musl archive elsewhere), with the previous release
  as the same-invocation control:
  `AM_RELEASE_SMOKE_BIN=<candidate am> AM_RELEASE_SMOKE_CONTROL_BIN=<previous am> tests/e2e/test_release_smoke.sh`.
  Attach `release_smoke_receipt.json` to the candidate record. Tag only when
  `candidate_verdict` is `PASS` at the default (release) bounds and the
  receipt's `server_exe_sha256` equals the candidate's SHA-256.
- [ ] Update the changelog from verified commits and synchronize the version
  only after the candidate gates pass. Keep the gated sibling dependency revision.
- [ ] Verify archive contents, checksums, `SHA256SUMS`, `SHA256SUMS.minisig`
  (verified against the embedded minisign public key), and installation using
  the actual packaged binaries.
- [ ] Publish and verify the GitHub assets, Homebrew formula, and applicable
  container images. Workspace crates currently declare `publish = false`;
  crates.io publication is inapplicable unless that product decision changes.
- [ ] Refresh ACFS's raw-installer checksums when the version changes, separately
  from release-archive checksums; synchronize the ACFS repository if they change.
- [ ] Push the release source to `main` and synchronize the legacy branch as
  required by `AGENTS.md`. Verify public downloads and installation after publishing.
  The release is blocked until both branch names resolve to the release commit:
  `git ls-remote origin refs/heads/main refs/heads/master` must print one SHA
  twice, and that SHA is the one recorded for the release.

The runtime router, `TOOL_CLUSTER_MAP`, `ALL_SCREEN_IDS`, the Clap command tree,
and Cargo workspace membership are the inventory authorities. Run the existing
`docs_drift_ci` conformance tests (`cargo test -p mcp-agent-mail-conformance --test it docs_drift_ci::`)
against the candidate rather than relying on
literal counts in an old release checklist. `am robot tui-dump` and the top-level
`am tui-dump` route share the same implementation; the alias is not another robot verb.

---

## Historical February Rollout Gate Matrix

- [ ] Phase 0 packet complete: CI + local validation evidence attached
- [ ] Phase 1 packet complete: 24-48h canary metrics + incident log review attached
- [ ] Phase 2 packet complete: 25%/50%/100% ring promotions each signed separately
- [ ] Phase 3 packet complete: GA sign-off + ongoing monitoring owners recorded
- [ ] Kill-switch owner for each V2 surface is named and on-call reachable
- [ ] Rollback communication template reviewed and ready for use

### Measurable Promotion Criteria (All phases)

| Gate family | Hard threshold (promotion blocker) | Machine-check source | Artifact evidence |
|-------------|------------------------------------|----------------------|-------------------|
| Unit + integration correctness | Pass rate = `100%` (`fail=0`) | `cargo test --workspace` and CI gate entry `Unit + integration tests=status:pass` | CI logs + gate report JSON |
| Dual-mode E2E correctness | Pass rate = `100%` (`fail=0`) for `E2E dual-mode` and `E2E mode matrix` | `am e2e run --project . dual_mode`, `am e2e run --project . mode_matrix`, and CI gate report | `tests/artifacts/dual_mode/*/run_summary.json` |
| Security/privacy | Pass rate = `100%` (`fail=0`) for `E2E security/privacy` | `am e2e run --project . security_privacy` and CI gate report | `tests/artifacts/security_privacy/*/*` |
| Accessibility | Pass rate = `100%` (`fail=0`) for `E2E TUI accessibility` | `am e2e run --project . tui_a11y` and CI gate report | `tests/artifacts/tui_a11y/*/*` |
| Cross-platform native command portability | Pass rate = `100%` (`fail=0`) for native command matrix on Linux/macOS/Windows | Native command matrix executed on admitted RCH workers | `tests/artifacts/cli/native_command_matrix/<os>/summary.json` |
| Performance budgets | `perf_security_regressions=status:pass` + `perf_guardrails=status:pass` with no budget/delta violations | `cargo test -p mcp-agent-mail-cli --test it perf_security_regressions:: -- --nocapture`, `cargo test -p mcp-agent-mail-cli --test it perf_guardrails:: -- --nocapture`, and CI gate report | `tests/artifacts/cli/perf_security/*`, `tests/artifacts/cli/perf_guardrails/*`, benchmark artifacts |
| Determinism | Golden/export checks report zero mismatches | `am golden verify` and static export tests | `benches/golden/checksums.sha256`, `tests/artifacts/share/*/*` |
| Reliability incident-corpus regression | `release_ready=true` in `release_scorecard.json` (every reliability suite `fail=0` AND every historical incident class pass with fresh corpus evidence) | `am e2e run --project . --tag reliability --release-scorecard` | `tests/artifacts/release_scorecard/<ts>/release_scorecard.json`, `tests/artifacts/incident_corpus/<ts>/scorecard.json` |
| Automation/governance | CI report has `decision=\"go\"`, `release_eligible=true`, unified release health has `decision=\"go\"` or explicitly waived blockers, and sign-off row completed | `am ci --report tests/artifacts/ci/gate_report.json`, then `am release health --report tests/artifacts/release/health.json ...` | `tests/artifacts/ci/gate_report.json`, `tests/artifacts/release/health.json`, sign-off ledger row |

### Unified Release Health Verdict

Release owners should publish one operator-readable verdict after the component evidence exists:

```bash
am ci --report tests/artifacts/ci/gate_report.json
am doctor check --json > tests/artifacts/release/doctor.json
am robot health --format json > tests/artifacts/release/robot_health.json
# Produce installer/checksum/provenance evidence from the manual DSR release.
am release health \
  --ci-report tests/artifacts/ci/gate_report.json \
  --doctor-report tests/artifacts/release/doctor.json \
  --robot-health-report tests/artifacts/release/robot_health.json \
  --installer-report tests/artifacts/release/installer_provenance.json \
  --report tests/artifacts/release/health.json
```

The verdict composes doctor, robot health, E2E, performance, installer/provenance, schema/conformance, and checklist evidence. Missing files, skipped CI gates, and offline-only omissions are non-green and block release unless a release owner records an explicit `--waive component=reason` entry in the command and sign-off ledger.

### Gate-to-Bead Evidence Map

| Gate family | Required bead outputs | Evidence path |
|-------------|------------------------|---------------|
| Unit/integration + harness coverage | `br-3vwi.10` track outputs (`mode_matrix_harness`, `semantic_conformance`) | CI logs + `tests/artifacts/dual_mode/*` |
| Security/privacy | `br-3vwi.10.14` security/privacy E2E suite | `tests/artifacts/security_privacy/*` |
| Accessibility | `br-3vwi.10.13` keyboard/focus/contrast suite | `tests/artifacts/tui_a11y/*` |
| Cross-platform portability | `br-3lc7f` native command matrix evidence | `tests/artifacts/cli/native_command_matrix/<os>/summary.json` |
| Performance | `br-3vwi.10.11` perf regression script pack | perf regression logs and trend artifacts |
| Deterministic replay/export | `br-3vwi.10.19` + `br-3vwi.10.22` | replay artifacts + share/export artifacts |
| Rollout governance + operator readiness | `br-3vwi.11.1` + `br-3vwi.12.1` + `br-3vwi.12.2` | `docs/ROLLOUT_PLAYBOOK.md`, `docs/RELEASE_CHECKLIST.md`, CI gate report |
| Reliability incident-corpus regression | `br-bvq1x.12.4` (L4 harness) + `br-bvq1x.14.13` (N13 aggregate gate) | `tests/artifacts/release_scorecard/<ts>/release_scorecard.json` |

### Reliability Incident-Corpus Gate (N13)

Every historical failure shape from the session-history analysis is a
release gate. One command runs the full reliability e2e suite roster
(every suite tagged `reliability`, including the L4 `incident_corpus`
harness) and writes the aggregated release scorecard:

```bash
am e2e run --project . --tag reliability --release-scorecard
jq '.release_ready, .problems' tests/artifacts/release_scorecard/*/release_scorecard.json
```

- `am e2e list --tag reliability` enumerates the current gate roster;
  suites opt in via their `# @tags:` header, so the roster needs no
  central list to maintain.
- `release_scorecard.json` carries one row per suite (joined with its
  track tags and description) plus one row per incident class with the
  originating session-history anchor, lifted from the `incident_corpus`
  suite's `scorecard.json`.
- `release_ready` is true only when every suite passed AND the
  incident-class scorecard is fresh (produced by this run) and itself
  release-ready. A run that omits the incident corpus can never report
  `release_ready=true`.
- **A release must not be cut while `release_ready` is false** unless a
  release owner records an explicit waiver in the sign-off ledger.

## Functional Readiness

- [x] `am serve-http` starts server + TUI with one command
- [x] `mcp-agent-mail serve --no-tui` runs headless server
- [x] `am serve-http --path api` / `am serve-http --path mcp` switches transport modes
- [x] `am serve-http --no-auth` disables authentication for local dev
- [x] Auth token auto-discovered from `~/.mcp_agent_mail/.env`
- [ ] Every tool registered by the candidate router passes conformance and real transport checks
- [x] All 25 MCP resources return correct data
- [x] Startup probes catch and report common failures (port, storage, DB)
- [x] Graceful shutdown flushes commit queue
- [x] Native deploy verification path available: `am share deploy verify-live <url> --bundle <bundle_dir>`

## Dual-Mode Interface (ADR-001, amended by ADR-002)

- [x] MCP binary (`mcp-agent-mail`) denies CLI-only commands with exit 2
- [x] CLI binary (`am`) accepts all 22+ command families
- [x] Denial message includes command name, allowed commands, and remediation hint
- [ ] Default MCP mode denies CLI-only commands; explicit `AM_INTERFACE_MODE=cli` selects the CLI surface, as required by accepted ADR-002
- [x] Case variants of allowed commands are denied (e.g., `Serve`, `CONFIG`)
- [x] `mcp-agent-mail serve --help` exits 0
- [x] `mcp-agent-mail config` exits 0
- [x] All CLI parity commands implemented (messaging, contacts, reservations, agents, tooling)

## TUI Screens

- [x] Dashboard: event stream, sparkline, counters
- [x] Messages: browse, search, filter
- [x] Threads: correlation, drill-down
- [x] Agents: roster with recency indicators
- [x] Reservations: TTL countdowns, status
- [x] Tool Metrics: per-tool latency, call counts
- [x] System Health: connection probes, disk/memory
- [x] Command palette (Ctrl+P) with all actions
- [x] Help overlay (?) with screen-specific keybindings
- [x] Theme cycling (Shift+T) across 5 themes
- [x] MCP/API mode toggle (m)

## Tests

- [x] Workspace tests pass (`cargo test` — 1000+ tests)
- [x] Conformance tests pass (`cargo test -p mcp-agent-mail-conformance`)
- [x] Clippy clean: `cargo clippy --workspace -- -D warnings`
- [x] Format clean: `cargo fmt --all -- --check`
- [x] No keybinding conflicts (automated test)
- [x] E2E: `am` starts and reaches ready state
- [x] E2E: TUI interaction flows (search, timeline, palette)
- [x] E2E: MCP/API mode switching
- [x] E2E: stdio transport
- [x] E2E: CLI commands
- [x] E2E: verify-live failure matrix + compatibility-wrapper delegation checks
- [x] Stress tests pass (concurrent agents, pool exhaustion)

### Dual-Mode Test Suites

- [x] Mode matrix harness: 22 CLI-allow + 16 MCP-deny + 2 MCP-allow
  ```bash
  RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked -p mcp-agent-mail-cli -E 'binary_id(mcp-agent-mail-cli::it) & test(/^mode_matrix_harness::/)'
  ```
- [x] Semantic conformance: 10 SC tests (DB parity, validation, drift report)
  ```bash
  RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked -p mcp-agent-mail-cli -E 'binary_id(mcp-agent-mail-cli::it) & test(/^semantic_conformance::/)'
  ```
- [x] Perf/security regressions: 13 tests (latency budgets, bypass attempts)
  ```bash
  RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked -p mcp-agent-mail-cli -E 'binary_id(mcp-agent-mail-cli::it) & test(/^perf_security_regressions::/)'
  ```
- [x] Perf migration guardrails: native-vs-legacy budgets + unavailable rationale capture
  ```bash
  RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked -p mcp-agent-mail-cli -E 'binary_id(mcp-agent-mail-cli::it) & test(/^perf_guardrails::/)'
  ```
- [x] Help snapshots match golden fixtures
  ```bash
  RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked -p mcp-agent-mail-cli -E 'binary_id(mcp-agent-mail-cli::it) & test(/^help_snapshots::/)'
  ```
- [x] E2E dual-mode: 84+ assertions (7 sections)
  ```bash
  am e2e run --project . dual_mode
  ```
- [x] E2E mode matrix: 42+ assertions
  ```bash
  am e2e run --project . mode_matrix
  ```

## Performance

- [x] Startup probes complete in <2 seconds
- [x] Event ring buffer bounded (no memory leak under load)
- [x] Commit coalescer batches effectively under load
- [x] DB pool sized appropriately (25 + 75 overflow)
- [x] No sustained lock contention at steady state

## Documentation

- [x] README includes dual-mode interface section
- [x] Operator runbook: startup, controls, troubleshooting, diagnostics
- [x] Developer guide: adding screens, actions, keybindings, tests
- [x] Recovery runbook: SQLite corruption, archive rebuild
- [x] ADR-001: dual-mode invariants documented
- [x] Migration guide: before/after command mappings
- [x] Legacy script shim deprecation/rollback policy documented (`docs/SPEC-script-migration-matrix.md`, T10.5)
- [x] Rollout playbook: phased plan + kill-switch procedure
- [x] AGENTS.md: dual-mode reminder for agents
- [x] Verify-live contract + compatibility strategy documented (`docs/SPEC-verify-live-contract.md`)

## Artifact Sanity Checks

Before release, verify test artifacts are consistent and complete:

```bash
# 1. Dual-mode E2E artifacts exist and show 0 failures
ls tests/artifacts/dual_mode/*/run_summary.json
cat tests/artifacts/dual_mode/*/run_summary.json
# e2e_fail must be 0, e2e_pass >= 84

# 2. No failure bundles generated
ls tests/artifacts/dual_mode/*/failures/
# Should be empty (no fail_*.json files)

# 3. Per-step structured logs exist
ls tests/artifacts/dual_mode/*/steps/step_*.json | wc -l
# Should be >= 42 (one per test step)

# 4. Golden snapshot checksums are current
am golden verify
# All checksums must match

# 4b. Native check-inbox command is available
am check-inbox --help
# Compatibility shim fallback (only for native regressions):
# PATH="target/release:$PATH" legacy/hooks/check_inbox.sh --help

# 5. Verify-live E2E artifacts exist (native path authoritative)
am e2e run --project . share_verify_live
ls tests/artifacts/share_verify_live/*/case_*/command.txt
ls tests/artifacts/share_verify_live/*/case_*/check_trace.jsonl
# If command unavailable in current binary, suite emits deterministic SKIP with reason

# 6. Golden denial fixtures exist
ls tests/fixtures/golden_snapshots/mcp_deny_*.txt
# At least 5 files (share, guard, doctor, archive, migrate)

# 7. Machine-readable gate report exists and is release-eligible
am ci --report tests/artifacts/ci/gate_report.json
jq '.decision, .release_eligible, .thresholds, (.gates | length)' tests/artifacts/ci/gate_report.json
# decision must be "go", release_eligible must be true, thresholds must have zero failed_gates

# 8. Lag/flash incident gates emit complete artifacts + triage digest
am e2e run --project . tui_full_traversal
LATEST_TUI_RUN="$(ls -td tests/artifacts/tui_full_traversal/*/ | head -1)"
test -f "${LATEST_TUI_RUN}/traversal_gate_verdict.json"
test -f "${LATEST_TUI_RUN}/flash_detection_report.json"
test -f "${LATEST_TUI_RUN}/soak_regression_report.json"
test -f "${LATEST_TUI_RUN}/lag_flash_gate_triage.md"
jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/traversal_gate_verdict.json"
jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/flash_detection_report.json"
jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/soak_regression_report.json"
cat "${LATEST_TUI_RUN}/lag_flash_gate_triage.md"

# 9. Soak harness trend artifact exists
am e2e run --project . soak_harness
SOAK_TREND="$(find tests/artifacts/perf/soak_harness -type f -name 'perf_timeseries.jsonl' -print -quit)"
test -n "${SOAK_TREND}"
wc -l "${SOAK_TREND}"
```

## Rollout Validation

### Before promoting

1. Run the full CI suite (includes all dual-mode gates):
   ```bash
   am ci --report tests/artifacts/ci/gate_report.json
   ```

   Confirm gate report decision:
   ```bash
   jq '.decision' tests/artifacts/ci/gate_report.json
   # "go" required for promotion
   ```

2. Or run individual gates:
   ```bash
   RCH_REQUIRE_REMOTE=1 rch exec -- cargo check --locked --workspace --all-targets
   # Production feature graph (no dev-dependencies): --all-targets can mask
   # code that only compiles with dev-only features (br-kp1in.31).
   RCH_REQUIRE_REMOTE=1 rch exec -- cargo check --locked --workspace --lib --bins
   RCH_REQUIRE_REMOTE=1 rch exec -- cargo clippy --locked --workspace --all-targets -- -D warnings
   RCH_REQUIRE_REMOTE=1 rch exec -- cargo nextest run --locked --workspace
   cargo fmt --check
   AM_RELEASE_SMOKE_BIN=/path/to/candidate/am \
     AM_RELEASE_SMOKE_CONTROL_BIN=/path/to/previous/am tests/e2e/test_release_smoke.sh
   am e2e run --project . dual_mode
   am e2e run --project . mode_matrix
   am e2e run --project . security_privacy
   am e2e run --project . tui_a11y
   am e2e run --project . soak_harness
   am e2e run --project . tui_full_traversal
   ```

   Incident-gate triage on failure:
   ```bash
   LATEST_TUI_RUN="$(ls -td tests/artifacts/tui_full_traversal/*/ | head -1)"
   cat "${LATEST_TUI_RUN}/lag_flash_gate_triage.md"
   jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/traversal_gate_verdict.json"
   jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/flash_detection_report.json"
   jq '.all_within_budget, .failing_samples' "${LATEST_TUI_RUN}/soak_regression_report.json"
   ```

3. Manual smoke test:
   ```bash
   # Explicit MCP mode denies CLI-only commands:
   AM_INTERFACE_MODE=mcp mcp-agent-mail share 2>&1  # Exit 2

   # CLI accepts all commands:
   am share --help                  # Should exit 0
   am doctor check --json | jq -e .healthy   # --json always exits 0; .healthy is the verdict

   # Native deployment validation path:
   am share deploy verify-live https://example.github.io/agent-mail --bundle /tmp/agent-mail-bundle --json > /tmp/verify-live.json
   jq '.verdict, .summary' /tmp/verify-live.json

   # Cloudflare Pages tooling + validation path:
   am share deploy tooling /tmp/agent-mail-bundle
   test -f /tmp/agent-mail-bundle/.github/workflows/deploy-cf-pages.yml
   test -f /tmp/agent-mail-bundle/wrangler.toml.template
   am share deploy verify-live https://example.pages.dev --bundle /tmp/agent-mail-bundle --json > /tmp/verify-live-cf.json
   jq '.verdict, .summary' /tmp/verify-live-cf.json

   # MCP server starts:
   mcp-agent-mail serve --help      # Should exit 0
   ```

4. Start `am` and verify TUI:
   - TUI renders correctly (all 16 screens load)
   - Keybindings respond (Tab, 1-8, ?, q)
   - Command palette opens (Ctrl+P)
   - System Health shows green status

5. Test headless mode:
   ```bash
   # Use an isolated candidate server; retain its PID for supervised shutdown.
   AM_INTERFACE_MODE=mcp mcp-agent-mail serve --no-tui &
   candidate_pid=$!
   curl --fail-with-body -sS http://127.0.0.1:8765/mcp/ \
     -H 'Content-Type: application/json' \
     -H "Authorization: Bearer $HTTP_BEARER_TOKEN" \
     -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' \
     | jq -e '.result.tools | map(.name) | index("send_message") != null'
   # Full inventory parity is checked by docs_drift_ci against the live registry.
   # Stop only the candidate process started above when the smoke test is done.
   kill -TERM "$candidate_pid"
   wait "$candidate_pid"
   ```

---

## Post-Release Monitoring

### Signals to Watch (First 24-48 Hours)

| Signal | How to check | Expected range | Action if abnormal |
|--------|-------------|---------------|-------------------|
| MCP denial rate | `grep "not an MCP server command" <logs>` | 0 from agents | Investigate agent config |
| CLI exit codes | Operator workflow logs | Exit 0 for all commands | Check migration guide |
| DB lock contention | `resource://tooling/locks` | No increase from baseline | Check pool sizing |
| Tool latency p95 | `resource://tooling/metrics` | Within baseline SLOs | Profile hot path |
| Disk usage growth | `du -sh ~/.mcp_agent_mail/` | Stable growth rate | Check archive retention |
| Error rate | Application logs | No new error classes | Triage by error type |

### Error Classes to Monitor

| Error class | Severity | Likely cause | Runbook action |
|-------------|----------|-------------|----------------|
| Exit code 2 from agent sessions | High | Agent invoking CLI command on MCP binary | Fix agent config |
| "not an MCP server command" in MCP logs | Medium | Misrouted command | Check binary path in config |
| "database is locked" spike | Medium | Pool exhaustion under new load | Increase pool size |
| Panic/backtrace in denial stderr | Critical | Bug in denial gate | Activate kill-switch |
| CLI command succeeds with explicit `AM_INTERFACE_MODE=mcp` | Critical | Denial gate bypass | Investigate and stop promotion; CLI opt-in success is expected |

### Escalation Path

1. **Non-critical:** File a bead, fix in next release
2. **Medium:** Fix within 24 hours, deploy hotfix
3. **High/Critical:** Execute [kill-switch procedure](ROLLOUT_PLAYBOOK.md#4-kill-switch-procedure)

### Monitoring Dashboard Queries

```bash
# Count denial gate hits in last hour
grep -c "not an MCP server command" /var/log/mcp-agent-mail/*.log

# Check for any panics
grep -i "panic\|backtrace" /var/log/mcp-agent-mail/*.log

# Tool latency percentiles (via MCP resource)
curl -s http://127.0.0.1:8765/mcp/ \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $HTTP_BEARER_TOKEN" \
  -d '{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"resource://tooling/metrics"}}' \
  | jq '.result.contents[0].text | fromjson | .tools[] | {name, call_count, p95_ms}'

# Active locks
curl -s http://127.0.0.1:8765/mcp/ \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $HTTP_BEARER_TOKEN" \
  -d '{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"resource://tooling/locks"}}' \
  | jq '.result.contents[0].text | fromjson | .summary'
```

## V2 Surface Ownership and Kill-Switch Mapping

| Surface | Activation boundary | Kill-switch action | Primary owner | Secondary owner |
|---------|---------------------|--------------------|---------------|-----------------|
| MCP interface mode | `AM_INTERFACE_MODE` policy + binary separation | Clear CLI mode env and redeploy MCP binary | Runtime owner | Release owner |
| CLI workflows (`am`) | CLI binary rollout ring | Roll back `am` to last-known-good release | CLI owner | Runtime owner |
| TUI console | `TUI_ENABLED=true` and launch profile | Restart with `--no-tui` | TUI owner | Runtime owner |
| Static export pipeline | publish workflow gates | Disable publish jobs and hold exports | Docs/release owner | CLI owner |
| Build slots/worktrees | `WORKTREES_ENABLED=true` only after canary | Set `WORKTREES_ENABLED=false` and restart | Runtime owner | Storage owner |
| Local auth posture | bearer/JWT policy | Re-enable strict auth (`HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED=0`) | Security owner | Runtime owner |

## Incident Rollback Timelines and Communication Paths

| Milestone | Target timeline | Channel | Required payload |
|-----------|-----------------|---------|------------------|
| Incident acknowledged | <= 5 minutes | on-call chat | incident ID, suspected surface, owner |
| Kill-switch decision | <= 10 minutes | incident bridge | go/no-go with rationale |
| Rollback executed | <= 15 minutes | deployment channel | command/runbook step + env scope |
| Operator notice | <= 20 minutes | operator channel + thread | user impact + workaround |
| Evidence bundle posted | <= 60 minutes | bead thread + incident doc | logs, artifacts, reproduction |

## Release Sign-Off Ledger (Required)

Fill one row per phase promotion decision.

### Sign-Off Workflow (Required For Every Promotion)

1. Run full gates and emit report: `am ci --report tests/artifacts/ci/gate_report.json`.
2. Confirm report fields: `decision == "go"` and `release_eligible == true`.
3. Attach at least one artifact link per gate family (correctness, security/privacy, accessibility, performance, determinism).
4. Record owner, UTC timestamp, and rationale in the ledger row for the phase transition.
5. If any threshold fails, mark decision `no-go`, document blocker bead IDs, and do not promote.

### Non-Quick Candidate Cadence (br-3vwi.12.3.3)

Run a **non-quick** gate report at least once every 24 hours during active rollout and within 12 hours before any promotion decision.

```bash
run_ts="$(date -u +%Y%m%d_%H%M%S)"
am ci --report "tests/artifacts/ci/${run_ts}/case_02_report.json"
jq '.decision, .release_eligible, .summary' "tests/artifacts/ci/${run_ts}/case_02_report.json"
```

Historical non-quick artifact snapshot (February 13, not a current candidate gate):
- `tests/artifacts/ci/20260213_031050/case_02_report.json`
- `decision="no-go"`, `release_eligible=false`, `summary={total:13, pass:4, fail:9, skip:0}`

Owner rotation (weekly, Monday 00:00 UTC handoff):
| Primary owner | Backup owner | Responsibility |
|---------------|--------------|----------------|
| Release owner | CI maintainer | Run non-quick report, update docs with latest artifact path + verdict, record ledger evidence links |
| CI maintainer | Agent integration lead | Verify report schema/completeness and flag stale artifact age (>24h) |
| Agent integration lead | On-call operator | Confirm rollout thread + bead updates reference latest artifact before promotion |

| Phase | Decision (`go`/`no-go`) | Owner | UTC timestamp | Rationale | Evidence links |
|------|--------------------------|-------|---------------|-----------|----------------|
| Phase 0 -> Phase 1 |  |  |  |  |  |
| Phase 1 -> Phase 2 |  |  |  |  |  |
| Phase 2 (25% -> 50%) |  |  |  |  |  |
| Phase 2 (50% -> 100%) |  |  |  |  |  |
| Phase 3 (GA confirmation) |  |  |  |  |  |

## Historical February Post-Launch Telemetry Feedback Loop (br-3vwi.12.3)

- [x] Latest release-candidate gate artifact is non-quick and stored at `tests/artifacts/ci/20260213_031050/case_02_report.json`
- [x] Current reference non-quick artifact reviewed: `tests/artifacts/ci/20260213_031050/case_02_report.json` (mode=`full`, reviewed 2026-02-13T03:17Z)
- [ ] Gate decision is `go` and `release_eligible` is `true`
- [x] Projected-vs-observed summary is updated in `docs/ROLLOUT_PLAYBOOK.md` Section 9
- [ ] Follow-up bead set is reviewed and triaged:
  - `br-3vwi.12.3.1` (SearchScope compile blockers)
  - `br-3vwi.12.3.2` (clippy rate-limiter lint blockers)
  - `br-3vwi.12.3.3` (non-quick gate cadence + artifact publication)
- [ ] Owner and timestamp recorded in the sign-off ledger row for this phase

---

## Reference

- [ADR-001: Dual-Mode Invariants](ADR-001-dual-mode-invariants.md)
- [Migration Guide](MIGRATION_GUIDE.md)
- [Rollout Playbook](ROLLOUT_PLAYBOOK.md)
- [Operator Runbook](OPERATOR_RUNBOOK.md)
- [Parity Matrix](SPEC-parity-matrix.md)
