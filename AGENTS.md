# AGENTS.md — MCP Agent Mail (Rust)

> Guidelines for AI coding agents working in this Rust codebase.

---

## RULE 0 - THE FUNDAMENTAL OVERRIDE PREROGATIVE

If I tell you to do something, even if it goes against what follows below, YOU MUST LISTEN TO ME. I AM IN CHARGE, NOT YOU.

---

## RULE 0.5 - SUITE-WIDE RULES LIVE IN /data/projects/AGENTS.md

The suite-wide rules in **`/data/projects/AGENTS.md`** bind you here too. Read it. Two sections
are load-bearing for perf work and are NOT duplicated below, so they cannot drift out of sync:

- **`## Named Reward-Hacking Patterns (ALL FORBIDDEN)`** — 12 named patterns, several already
  observed in this suite: gate self-weakening (and the exact price of a legitimate gate fix),
  proof-class inflation, golden regeneration reflex, commit-stream pumping, tautological tests,
  easy-lever cherry-picking, close-pump abuse, scope-splitting, spec-editing as progress,
  conformance metastasis, dependency smuggling, bench-path hardcoding.
- **`### Work-Graph Discipline`** — JSONL is truth and `beads.db` is disposable, `br sync
  --import-only` after every pull, single-writer on graph structure, closure on cited evidence
  with blocker beads gated on their named probe, `br dep cycles` stays empty.

The three that most often decide whether a number here is real: a **self-speedup is
MAINTENANCE, not a win** — a win needs the incumbent live in the SAME invocation; **never
weaken a gate to land a change**, and if a gate is genuinely defective, meet the evidence
standard and publish the win/lose split of what the fix admits; and **reporting a loss is a
success** — one line, revert, next lever, no retraction narrative.

---

## RULE NUMBER 1: NO FILE DELETION

**YOU ARE NEVER ALLOWED TO DELETE A FILE WITHOUT EXPRESS PERMISSION.** Even a new file that you yourself created, such as a test code file. You have a horrible track record of deleting critically important files or otherwise throwing away tons of expensive work. As a result, you have permanently lost any and all rights to determine that a file or folder should be deleted.

**YOU MUST ALWAYS ASK AND RECEIVE CLEAR, WRITTEN PERMISSION BEFORE EVER DELETING A FILE OR FOLDER OF ANY KIND.**

---

## RULE NUMBER 2: NEVER ENABLE BROADCAST MESSAGING

**YOU MUST NEVER IMPLEMENT OR ENABLE BROADCAST MESSAGING IN `send_message`.** The `broadcast` parameter exists in the schema but is INTENTIONALLY NOT SUPPORTED in the code to prevent agents from spamming each other. If you see a hardcoded block returning an error when `broadcast` is true, **DO NOT REMOVE OR "FIX" IT**. It is not a bug; it is a critical safety mechanism.

---

## Irreversible Git & Filesystem Actions — DO NOT EVER BREAK GLASS

1. **Absolutely forbidden commands:** `git reset --hard`, `git clean -fd`, `rm -rf`, or any command that can delete or overwrite code/data must never be run unless the user explicitly provides the exact command and states, in the same message, that they understand and want the irreversible consequences.
2. **No guessing:** If there is any uncertainty about what a command might delete or overwrite, stop immediately and ask the user for specific approval. "I think it's safe" is never acceptable.
3. **Safer alternatives first:** When cleanup or rollbacks are needed, request permission to use non-destructive options (`git status`, `git diff`, `git stash`, copying to backups) before ever considering a destructive command.
4. **Mandatory explicit plan:** Even after explicit user authorization, restate the command verbatim, list exactly what will be affected, and wait for a confirmation that your understanding is correct. Only then may you execute it—if anything remains ambiguous, refuse and escalate.
5. **Document the confirmation:** When running any approved destructive command, record (in the session notes / final response) the exact user text that authorized it, the command actually run, and the execution time. If that record is absent, the operation did not happen.

---

## Git Branch: ONLY Use `main`, NEVER `master`

**The default branch is `main`. The `master` branch exists only for legacy URL compatibility.**

- **All work happens on `main`** — commits, PRs, feature branches all merge to `main`
- **Never reference `master` in code or docs** — if you see `master` anywhere, it's a bug that needs fixing
- **The `master` branch must stay synchronized with `main`** — after pushing to `main`, also push to `master`:
  ```bash
  git push origin main:master
  ```

**If you see `master` referenced anywhere:**
1. Update it to `main`
2. Ensure `master` is synchronized: `git push origin main:master`

### Use only the primary checkout

Use the primary checkout on `main` for all repository work. Never create or use
a linked Git worktree for this project, including for reviews, experiments,
builds, tests, release validation, or recovery. Coordinate concurrent edits
through file reservations and integrate changes on `main`.

---

## Toolchain: Rust & Cargo

We only use **Cargo** in this project, NEVER any other package manager.

- **Edition:** Rust 2024 (nightly required — see `rust-toolchain.toml`)
- **Dependency versions:** Explicit versions for stability
- **Configuration:** Cargo.toml workspace with `workspace = true` pattern
- **Unsafe code:** Forbidden (`#![forbid(unsafe_code)]` in every crate root). The `[workspace.lints]` table says `unsafe_code = "deny"` so crates can inherit it; the only permitted opt-out is `#![allow(unsafe_code)]` at the top of an integration-test file that must call `std::env::set_var`/`remove_var` (unsafe in Rust 2024). Never add such an opt-out to library or binary code.

### Async Runtime: asupersync (MANDATORY — NO TOKIO)

**This project uses [asupersync](/dp/asupersync) exclusively for all async/concurrent operations. Tokio and the entire tokio ecosystem are FORBIDDEN.**

- **Structured concurrency**: `Cx`, `Scope`, `region()` — no orphan tasks
- **Cancel-correct channels**: Two-phase `reserve()/send()` — no data loss on cancellation
- **Sync primitives**: `asupersync::sync::Mutex`, `RwLock`, `OnceCell`, `Pool` — cancel-aware
- **Deterministic testing**: `LabRuntime` with virtual time, DPOR, oracles
- **Native HTTP**: `asupersync::http::h1` for HTTP client (replaces reqwest)
- **Rayon is allowed**: For CPU-bound data parallelism. Rayon is not an async runtime.

**Forbidden crates**: `tokio`, `hyper`, `reqwest`, `axum`, `tower` (tokio adapter), `async-std`, `smol`, or any crate that transitively depends on tokio.

**Pattern**: All async functions take `&Cx` as first parameter. The `Cx` flows down from the consumer's runtime — the server does NOT create its own runtime.

### Key Dependencies

| Crate | Purpose |
|-------|---------|
| `asupersync` (`=0.5.0`, Git revision `2946438a5d2bd164c9aee73a5ea079afe0c13907`) | Structured async runtime (channels, sync, regions, HTTP, testing); immutable 0.5 repair returns HTTP errors for malformed request heads and includes the resume-factory Send fix, without splitting the shared runtime type graph |
| `fastmcp-rust` (`0.13.0`, crates.io; imported as `fastmcp`) | MCP protocol implementation; `Cargo.lock` selects the 0.13.0 registry family on Asupersync 0.5 |
| `sqlmodel` (`=0.5.1`, crates.io) + `sqlmodel-frankensqlite` | SQLite ORM; core/pool/FrankenSQLite driver use immutable revision `ca959f89` for cancellation-safe acquisition, bounded teardown and synchronous driver retirement. Runtime `DbConn` uses FrankenSQLite `=0.4.13` with `fsqlite-core` patched to immutable Git revision `66b5e651` (package version 0.4.14) for transaction-bound archive headers, bounded zero-filled WAL certificate recovery with validated enclosing records, one `busy_timeout` per refused COMMIT, a COMMIT wait that does not block the lock owner, a commit count that stays exact across checkpoints and compiled programs that survive a connection's own COMMIT, `fsqlite-vfs` patched to `b3f0e53f` (0.4.13 plus the truncated `-shm` SIGBUS fix), `fsqlite-btree` patched to `d5938125` (0.4.13 plus the stale index freeblock fix), `fsqlite-pager` patched to `0e0d7fb2` (0.4.13 plus the stale free-page list fixes and its half of the exact commit count; move it together with `fsqlite-core`) and `fsqlite-vdbe` patched to `5afea745` (0.4.13 without the 25 MB of empty cursor places per connection); its other 15 engine packages remain registry 0.4.13 |
| `sqlmodel-sqlite` (`=0.5.1`, bundles C SQLite statically) | `CanonicalDbConn` handles verification and recovery cross-checks (doctor double-probe, reconstruct, legacy import) and the separate live ATC telemetry sidecar `atc.sqlite3`. Runtime mail reads and writes use FrankenSQLite. |
| `ftui` / `ftui-*` (`0.7.0`, FrankenTUI) | TUI rendering for operations console; facade defaults disabled, platform-specific backends selected by the server |
| `frankensearch` (`0.6.1`, git revision `616c9a7a6bdada97d81f760808996911ba3be294`, aligned with dist.yml's `FRANKENSEARCH_COMMIT`) | Optional `hybrid` integration for semantic retrieval and reranking; portable lexical Search V3 uses the local `TantivyBridge`. Cargo uses the immutable revision directly; no sibling checkout is required. Its reranker shares the Asupersync 0.5 caller context, and its rustix 1.1.5 requirement agrees with FastMCP |
| `br` (installed external CLI) | Issue tracking integration; database-free directory discovery through `br --no-db config path --json`, then workspace-pinned read-only queries. No embedded Beads storage engine |
| `franken-agent-detection` (`0.3.7`) | Installed coding-agent detection for setup/doctor |
| `serde` + `serde_json` | JSON serialization for MCP protocol |
| `chrono` | Timestamp handling (i64 microseconds since epoch) |
| `thiserror` | Ergonomic error type derivation |
| `tracing` | Structured logging and diagnostics |
| `globset` | Glob pattern matching for file reservations and the pre-commit guard |

### Release Profile

The workspace `Cargo.toml` overrides the number of codegen units for the server to limit peak compiler memory.

```toml
[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 1
panic = "unwind"
strip = "symbols"

[profile.release.package."mcp-agent-mail-server"]
codegen-units = 16
```

### Release Coordination

Explicit `install.sh --from-source` and release builds use Cargo.lock directly,
without sibling checkouts. Source-install receipts bind its SHA-256 alongside
the exact tag, source commit and both binary hashes; the lockfile must stay
unchanged through the locked build. Full Cargo metadata must show that every
local path dependency resolves inside the tagged checkout, including through
symlinks; Python 3 or Perl with JSON::PP performs that verification.

Whenever the `mcp_agent_mail_rust` version changes, you must also refresh the pinned installer checksums in `/dp/agentic_coding_flywheel_setup`, even if you expect the `mcp_agent_mail` hash to stay the same.

```bash
cd /dp/agentic_coding_flywheel_setup
./scripts/lib/security.sh --update-checksums > checksums.yaml
```

ACFS verifies the raw installer script at `https://raw.githubusercontent.com/Dicklesworthstone/mcp_agent_mail_rust/main/install.sh` against `/dp/agentic_coding_flywheel_setup/checksums.yaml`. This is separate from the GitHub release asset `SHA256SUMS`. If `checksums.yaml` changes, keep the ACFS repo in sync as part of the same release workflow.

---

## Code Editing Discipline

### No Script-Based Changes

**NEVER** run a script that processes/changes code files in this repo. Brittle regex-based transformations create far more problems than they solve.

- **Always make code changes manually**, even when there are many instances
- For many simple changes: use parallel subagents
- For subtle/complex changes: do them methodically yourself

### No File Proliferation

If you want to change something or add a feature, **revise existing code files in place**.

**NEVER** create variations like:
- `mainV2.rs`
- `main_improved.rs`
- `main_enhanced.rs`

New files are reserved for **genuinely new functionality** that makes zero sense to include in any existing file. The bar for creating new files is **incredibly high**.

---

## Backwards Compatibility

We do not care about backwards compatibility—we're in early development with no users. We want to do things the **RIGHT** way with **NO TECH DEBT**.

- Never create "compatibility shims"
- Never create wrapper functions for deprecated APIs
- Just fix the code directly

---

## Compiler Checks (CRITICAL)

**After any substantive code changes, you MUST verify no errors were introduced:**

```bash
# Check for compiler errors and warnings (workspace-wide)
cargo check --workspace --all-targets

# Check the PRODUCTION feature graph (no dev-dependencies). `--all-targets`
# unifies dev-only features (e.g. asupersync `test-internals`) into the
# library build and can hide code that does not compile for release/install
# builds (br-kp1in.31: main was unshippable for 6 days with every gate green).
cargo check --workspace --lib --bins

# Check for clippy lints (pedantic + nursery are enabled)
cargo clippy --workspace --all-targets -- -D warnings

# Verify formatting
cargo fmt --check
```

If you see errors, **carefully understand and resolve each issue**. Read sufficient context to fix them the RIGHT way.

---

## Testing

### Testing Policy

Every component crate includes inline `#[cfg(test)]` unit tests alongside the implementation. Tests must cover:
- Happy path
- Edge cases (empty input, max values, boundary conditions)
- Error conditions

Cross-component integration tests live in the workspace `tests/` directory. E2E tests live in `tests/e2e/`.

Use `docs/VERIFICATION_COVERAGE_LEDGER.md` as the canonical realism/closure policy:
- `R0` / `R1` can support closure claims when the decisive dependency path is real.
- `R2` / `R3` substitutes are second-best evidence and must cite compensating real-path coverage.
- Do not claim a stub-only lane closes a user-facing, transport, persistence, installer/update, search/LLM, or crypto/share path.

### Unit Tests

```bash
# Run all tests across the workspace
cargo test --workspace

# Run with output
cargo test --workspace -- --nocapture

# Run tests for a specific crate
cargo test -p mcp-agent-mail-db
cargo test -p mcp-agent-mail-tools
cargo test -p mcp-agent-mail-server
cargo test -p mcp-agent-mail-core
cargo test -p mcp-agent-mail-storage
cargo test -p mcp-agent-mail-guard
cargo test -p mcp-agent-mail-share

# Compatibility and Rust-native conformance tests
cargo test -p mcp-agent-mail-conformance

# Run with all features enabled
cargo test --workspace --all-features
```

#### Orphan-safe runner (`cargo nextest run`)

Prefer `cargo nextest run` for long or interruptible CI/fleet runs. `.config/nextest.toml`
sets a per-test `slow-timeout` with `terminate-after`, so any test that wedges is SIGTERM→SIGKILL'd
(by process group) after a few minutes instead of surviving as a multi-day PPID=1 orphan when the
parent `cargo`/runner is killed (br-fec3r). Plain `cargo test` ignores this file and has no
equivalent timeout knob, so a hung test under bare `cargo test` can still orphan — use nextest where
that matters.

```bash
cargo nextest run --workspace            # default profile (4-min hard kill per test)
cargo nextest run --profile ci           # CI profile (1 retry, shorter slow-warning cadence)
cargo nextest run -p mcp-agent-mail-tools
```

### End-to-End Tests

```bash
# Authoritative native entrypoint:
am e2e list
am e2e run --project /abs/path
am e2e run --project /abs/path stdio http

# Compatibility-only shim (deprecated as primary entrypoint):
# AM_E2E_FORCE_LEGACY=1 enables rollback to legacy in-script execution.
./scripts/e2e_test.sh stdio

# Direct suite scripts (still supported):
tests/e2e/test_stdio.sh       # MCP stdio transport (17 assertions)
tests/e2e/test_http.sh        # HTTP transport (47 assertions)
tests/e2e/test_guard.sh       # Pre-commit guard (32 assertions)
tests/e2e/test_macros.sh      # Macro tools (20 assertions)
tests/e2e/test_share.sh       # Share/export (44 assertions)
tests/e2e/test_dual_mode.sh   # Mode switching (84+ assertions)
tests/e2e/test_jwt.sh         # JWT authentication
scripts/e2e_cli.sh            # CLI integration (99 assertions)
```

### Test Categories

| Crate / Area | Focus Areas |
|--------------|-------------|
| `mcp-agent-mail-core` | Config parsing, models, agent name validation, metrics, error types, timestamps |
| `mcp-agent-mail-db` | SQL queries, pool, cache coherency, FTS sanitization, stress tests (concurrent ops, pool exhaustion) |
| `mcp-agent-mail-storage` | Git archive, commit coalescer, notification signals |
| `mcp-agent-mail-guard` | Pre-commit reservation enforcement, symmetric fnmatch, archive reading, rename handling |
| `mcp-agent-mail-tools` | 47 MCP tool implementations via conformance fixtures |
| `mcp-agent-mail-share` | Snapshot, scrub, bundle, crypto pipeline |
| `mcp-agent-mail-server` | HTTP handler, dispatch, TUI widgets, property tests |
| `mcp-agent-mail-cli` | 40+ CLI commands, dual-mode matrix |
| `mcp-agent-mail-conformance` | Supported Python compatibility (38 tools) plus 9 Rust-native tools and 25 resources |
| `tests/e2e/` | Cross-component E2E via stdio/HTTP transport |

### Test Fixtures

Conformance tests use Python-generated fixtures in `tests/conformance/fixtures/` to protect supported wire compatibility across 37 captured behavior tools and 25 resources. `fetch_topic` is the 38th compatibility tool and has retained schema/description plus topic-bearing router coverage; 9 additional Rust-native tools are tested separately. These fixtures do not overrule Rust-native reliability or architecture decisions.

---

## Third-Party Library Usage

If you aren't 100% sure how to use a third-party library, **SEARCH ONLINE** to find the latest documentation and current best practices.

---

## `am doctor` — World-Class Self-Healing Surface

`am doctor` diagnoses and (with `--fix`) repairs Agent Mail's mailbox state. The world-class surface (added in commit `641990d8`, hardened in pass-2) provides reversible, hash-witnessed, agent-ergonomic remediation with strict scope isolation.

### Verbs (28 verbs; counts drift fast — `am doctor fixers` / `am doctor capabilities --format json` are authoritative)

`am doctor` itself takes no flags: every option lives on a verb (`am doctor check --json`, `am doctor fix --dry-run`, ...). The table below uses the exact syntax the binary accepts.

| Verb | Mutates? | Default exit |
|------|----------|--------------|
| `am doctor check` (`--json`, `--verbose`, `[PROJECT]`) | No | Table: 0 healthy / 1 findings; JSON/TOON: 0 report produced (inspect `healthy`) |
| `am doctor drain` | No (read-only) | 0 |
| `am doctor locks` (`--json`) | No (read-only owner intelligence — D1) | 0 |
| `am doctor fix --yes` | Yes (via `mutate()`) | 0 / 2 / 3 / 4 |
| `am doctor fix --dry-run` | No | 0 |
| `am doctor fix --only <fm-id>` | Yes (via `mutate()`) | 0 / 1 / 2 / 3 / 4 / 64 (exit equals the envelope's `exit_code`: 1 = findings remain, nothing mutated; 2 = partial fix) |
| `am doctor fix --only <fm-id> --list` | No | 0 |
| `am doctor fix --list` | No | 0 |
| `am doctor undo <run-id>` | Yes (restore-only) | 0 / 3 |
| `am doctor reclaim` | Yes (consolidates stale debris) | 0 |
| `am doctor capabilities --format json` (`--json` also accepted on main) | No | 0 |
| `am doctor fixers` | No | 0 |
| `am doctor explain <id>` | No | 0 / 64 |
| `am doctor robot-docs` | No | 0 |
| `am doctor health` | No | 0 / 1 |
| `am doctor ls` | No | 0 |
| `am doctor triage` | No | 0 |
| `am doctor selftest` | No | 0 / 1 |
| `am doctor mcp-selftest` | No (live MCP probe — C2) | 0 / 1 |
| `am doctor write-selftest` | No (write-path probe — C3) | 0 / 1 |
| `am doctor support-bundle` (`--json`) | Writes a sanitized support bundle only (N2) | 0 |
| `am doctor artifacts` | No (read-only run inventory) | 0 |
| `am doctor archive-verify` | No (archive vs SQLite tamper cross-check) | see `--help` |
| `am doctor vacuum` | Yes (in-place VACUUM/ANALYZE; supervised-owner protocol; `--dry-run` is read-only) | see `--help` |

Legacy verbs preserved for backward compat: `repair`, `backups`, `restore`, `reconstruct`, `archive-scan`, `archive-normalize`, `fix` (without `--only`, runs the legacy multi-detector flow), `fix-orphan-refs`, `pack-archive`. New work should prefer the per-FM verbs above.

**Supervised-owner guard (br-bvq1x.4.4 / D4):** `am doctor repair` and `am doctor reconstruct` now REFUSE (exit 3) when a live mailbox owner is present (owner class `live`/`wedged`/`unsafe-to-touch` from `am doctor locks`). They never ask you to kill `am`. The safe path: gracefully drain/stop the owner via your supervisor (`am service restart`, `systemctl --user stop ...`), confirm with `am doctor drain` (reports `safe_to_mutate`), then re-run — or pass `--allow-live-owner` if you have already drained it. Startup self-heal passes `--allow-live-owner` internally so boot behavior is unchanged.

**Reclaimable-owner takeover (br-z41ij):** A wedged owner PID running a *deleted* binary can hold the mailbox lock for days while every agent correctly refuses `--allow-live-owner` on a shared resource — corruption then persists until a human intervenes (the worst multi-agent outcome). `am doctor locks` now adds owner class **`reclaimable`**: a zombie, or a deleted-executable owner that is *unresponsive* (its HTTP port answers no connect) and *idle past the threshold* (`RECLAIMABLE_OWNER_MIN_IDLE_SECS`, 10 min). For a `reclaimable` owner only, `am doctor repair --take-ownership` (and `reconstruct --take-ownership`) performs a **supervised takeover**: it wins a per-mailbox election lock (`<storage_root>/doctor/reclaim.lock`), re-verifies the owner is still dead, quarantines its stale activity-lock files into `<storage_root>/doctor/reclaimed-locks/<ts>/` (moved, never deleted — RULE 1) with a `takeover.json` witness, then repairs. It NEVER signals or kills `am`. Unlike `--allow-live-owner`, `--take-ownership` is NOT a blanket override — on a `live`/`wedged`(non-reclaimable)/`unsafe-to-touch` owner it refuses (exit 3) and points at the supervised drain. Canonical repair-owner election: the FIRST agent to run the takeover wins; the rest re-scan, see a `stale`/safe mailbox, and proceed or defer — so N agents never all defer forever. A healthy in-place-upgraded server (also a deleted-executable owner, but *responsive*) is never classified reclaimable.

### Per-FM registry

**The registry is the source of truth — these counts drift fast.**
`am doctor fixers --format json` enumerates the live registry; for an
exact current count run a quick scan of `op_pattern` / `auto_fixable`
over `crates/mcp-agent-mail-cli/src/doctor/fixers/mod.rs`. As of
2026-09-01 the registry holds **65 FMs, of which 27 are auto-fixable**
(38 remain detect-only by design — they need operator-supplied truth,
an authoritative-side policy decision, or a source fix).

Illustrative auto-fix entries (one per Op variant):

| FM id | Severity | Op | Subsystem |
|-------|----------|----|-----------|
| `fm-archive-state-files-missing-doctor-gitignore-entry` | P2 | `Op::AppendFile` | archive_state_files |
| `fm-archive-state-files-stale-archive-lock-from-dead-pid` | P1 | `Op::Rename` | archive_state_files |
| `fm-archive-state-files-unexpected-symlink-in-archive` | P1 | `Op::Rename` (symlink quarantine) | archive_state_files |
| `fm-db-state-files-world-readable-storage-db` | P0 | `Op::Chmod` | db_state_files |
| `fm-db-state-files-legacy-fts-residue` | P2 | `Op::DbExec` | db_state_files |
| `fm-doctor-state-files-dangling-latest-symlink` | P2 | `Op::SymlinkAtomic` | doctor_state_files |
| `fm-mcp-config-files-wrong-http-url-or-scheme` | P1 | `Op::WriteFile` | mcp_config_files |
| `fm-db-state-files-reservation-db-archive-parity` | P1 | `Op::DbExec`/`Op::WriteFile`/`Op::Rename` (reconcile #112 holder+release drift; collision quarantine; path/exclusive/thread/unresolved-holder stay detect-only) | db_state_files |

Op coverage across the 27 auto-fix FMs (2026-09-01): single-op
`Op::WriteFile`×7, `Op::Chmod`×5, `Op::Rename`×7 (incl. directory-tree,
symlink, and stale duplicate reservation-artifact quarantine),
`Op::DbExec`×4, `Op::AppendFile`×1, `Op::SymlinkAtomic`×1, plus two
compound-op FMs (`fm-archive-state-files-reservation-artifact-generation-normalize`
= WriteFile + Rename; `fm-db-state-files-reservation-db-archive-parity`
= DbExec + WriteFile + Rename).
`Op::DbExec` is live (e.g. dependency-ordered DROP of legacy FTS
residue); `Op::DbMigrate` remains a bookkeeping marker (migration SQL
runs via paired `Op::DbExec`). `Op::Rename` now quarantines whole
directory trees and individual symlinks (the link is moved, never
dereferenced), both hash-witnessed and `undo`-reversible.

### When to run `am doctor`

- **Before any session work touching the mailbox**: `am doctor health` (cheap; one line; exit 0/1)
- **When agents report unexpected state** (stale locks, missing config, runtime issues): `am doctor check --json` to see structured findings
- **Before non-trivial repairs**: `am doctor fix --dry-run` to preview the plan; then `am doctor fix --yes` to apply
- **If `fix` went wrong**: `am doctor undo latest` (restores from `<repo>/.doctor/runs/<id>/backups/`)
- **When you need to discover the doctor's contract programmatically**: `am doctor capabilities --format json | jq`

### Hard guarantees

- **Detect-then-fix.** Detectors are pure; nothing writes without `--fix`.
- **Single chokepoint.** Every disk write under `--fix` flows through `mutate()` in `crates/mcp-agent-mail-cli/src/doctor/mutate.rs`. The 7 canonical `Op` variants are the only writes allowed.
- **No deletion.** Per RULE 1, doctor never deletes. `Op::Rename` to `<run-dir>/quarantine/<rel>` is the only "delete-equivalent" operation. `am doctor undo` restores from quarantine.
- **Verbatim backups.** Before every mutation, the live file is byte-copied to `<run-dir>/backups/<rel>` and verified with `cmp_strict`. Hash-witnessed in `actions.jsonl`.
- **Atomic writes.** All mutations use write-tmp-then-rename (or DB transactions). No in-place truncation. No half-written files visible to readers.
- **Reversible.** `am doctor undo <run-id>` reads `actions.jsonl` in reverse and restores byte-identical from `backups/`. Verifies post-restore SHA-256 matches `before_hash`. Refuses to clobber files the user modified after the fix (post-restore `after_hash` check).
- **Idempotent.** `--fix` then `--fix` → second run reports `actions_taken: 0`. `undo <run-id>` then `undo <run-id>` → second is a no-op via the `undo_complete` sentinel.
- **Concurrency-safe.** Per-path advisory lock (`fs2::FileExt::try_lock_exclusive`) prevents concurrent writers stepping on each other. Per-run-id `undo.lock` prevents concurrent undo invocations from racing.
- **Symlink-safe.** `mutate()` sets permissions on the tempfile fd before persist (defeats symlink-swap chmod attack). `undo` refuses to follow symlinks at the target (defeats symlink-redirect overwrite attack).
- **Scope-bounded.** All writes refuse if path is outside `capabilities.write_scopes` (exit 4). `--dry-run` plan checks scopes before printing — never lies about would-be exit-4 refusals.
- **Read-only by default.** Bare `am doctor` never mutates state.
- **Stable JSON schema.** `--json` output always includes `schema_version`. `doctor_contract_version` documented in `am doctor capabilities --format json`.
- **Stdout = data, stderr = progress.** `am doctor check --json | jq` is always safe.
- **No file deletion.** Per RULE 1. Quarantine via `Op::Rename`.
- **No destructive shell.** Per "Irreversible Git & Filesystem Actions" — no `rm -rf`, `git reset --hard`, `git clean -fd`.

### Per-run artifacts

Every `--fix` run creates `<repo>/.doctor/runs/<ISO>__<run-id>/`:

```
.doctor/runs/2026-05-09T16-30-15Z__abc123/
├── report.json           # findings + summary; same shape as `--json` output
├── report.md             # human-readable narrative
├── actions.jsonl         # one line per mutate() call (before/after hashes)
├── backups/              # verbatim per-file copies (preserves perms, mtime)
├── stderr.log
├── stdout.json
└── undo.sh               # idempotent shell script wrapping `am doctor undo`
```

`<repo>/.doctor/latest` is an atomic symlink to the most recent run.

`<repo>/.doctor/scorecard_history.jsonl` is the per-run trend timeseries.

`.doctor/` is added to `.gitignore` automatically on first run.

### Common workflows for agents

```bash
# Startup health probe (CI-safe; cheap)
am doctor health

# Full diagnose (offline by default; --json exits 0, so branch on .healthy)
am doctor check --json | jq '.checks[] | select(.status != "ok")'
am doctor fix --list --json | jq '.per_fm[] | select(.findings_count > 0 and .severity == "P0")'

# Plan-then-fix
am doctor fix --dry-run
am doctor fix --yes

# Reverse a fix that went wrong
am doctor undo latest                           # most recent
am doctor ls                                    # see all runs
am doctor undo 2026-05-09T16-30-15Z__abc123     # specific run

# Discover the contract programmatically
am doctor capabilities --format json | jq '.detectors | length'
am doctor capabilities --format json | jq '.fm_fixers | map(.id)'      # per-FM registry
am doctor capabilities --format json | jq '.exit_codes | keys'
```

### Per-FM workflow (recommended for agents — passes 14-28)

The legacy `am doctor fix` (no `--only`) runs every detector + fixer in a single pass; the per-FM verbs let an agent target one failure mode at a time with full chokepoint guarantees.

```bash
# Enumerate the registry
am doctor fixers --format json | jq '.fixers[] | {id, severity, op_pattern}'

# Single round-trip: every registered FM's detector, aggregated
am doctor fix --list --json | jq '{total: .total_findings, per_fm: .per_fm, skipped: .skipped}'

# Cheap pre-flight for one FM (no chokepoint, no run-dir)
am doctor fix --only fm-archive-state-files-stale-archive-lock-from-dead-pid --list --json

# Rehearse through the chokepoint (run-dir + actions.jsonl recorded; no exec)
am doctor fix --only <fm-id> --dry-run

# Apply one FM through the chokepoint (full backup + hash-witnessed + reversible)
am doctor fix --only <fm-id> --yes

# Drill into a finding or the registry's static contract for one FM
am doctor explain <fm-id-or-finding-id>        # falls back to registry if no recent run

# Verify the chokepoint primitives on this machine
am doctor selftest --format json
```

The `--list` (without `--only`) returns `{mode: "list_all", per_fm: [...], skipped: [...]}`. The `skipped[]` array carries FMs whose detector requires inputs not currently available (e.g., `known-bad-git` skipped when `git` isn't on PATH, `wrong-mcp-url` skipped when no canonical URL can be resolved) — agents decide whether the missing input is recoverable.

### Pre-commit hook integration (recommended; not auto-installed)

```bash
# .git/hooks/pre-commit
#!/bin/sh
am doctor health || {
    echo "am doctor reports findings. Run: am doctor check --json | jq" >&2
    exit 1
}
```

### Decision support

The standalone `mcp_agent_mail_rust__doctor_workspace/` planning
directory (taxonomy / dependency-graph / repair-specs that drove the
original FM scaffolding) no longer exists. The live registry is now
self-describing — derive everything from the code + the doctor's own
reflection surface:

- `am doctor fixers --format json` — the live FM registry (id,
  severity, op_pattern, auto_fixable, one_line_description).
- `am doctor capabilities --format json` — write/read scopes, exit codes,
  the canonical `Op` set, contract version.
- `am doctor explain <fm-id>` — per-FM detector + fixer + remediation
  envelope (the in-code successor to the old `repair_specs/fm-*.md`).
- `crates/mcp-agent-mail-cli/src/doctor/fixers/mod.rs` — the
  `registry()` table (severity / subsystem / op_pattern) plus the
  `dispatch_only` + `detect_only` wiring each FM needs.

---

## MCP Agent Mail — This Project

**This is the project you're working on.** MCP Agent Mail is a mail-like coordination layer for coding agents, providing an MCP server with 47 tools and 25 resources, Git-backed archive, SQLite indexing, and an interactive TUI operations console.

### What It Does

Provides asynchronous multi-agent coordination via a mail metaphor: identities, inbox/outbox, searchable threads, advisory file reservations (leases), and build slots — all backed by Git for human-auditable artifacts and SQLite for fast indexing.

### Documentation

- Operator cookbook with canonical copy-paste recipes:
  `docs/OPERATOR_COOKBOOK.md`
- Deferred browser parity reference: `docs/SPEC-browser-parity-contract-deferred.md`
- Threat model and security posture reference: `docs/SPEC-threat-model.md`
- Parked prototype: `experimental/mcp-agent-mail-wasm/` is deferred prior art, not
  an active workspace crate or shipped browser surface

### Architecture

```
MCP Client (agent) ──── stdio/HTTP ────► mcp-agent-mail-server
                                              │
                                    ┌─────────┼─────────┐
                                    ▼         ▼         ▼
                               47 Tools   25 Resources   TUI
                                    │         │
                              mcp-agent-mail-tools
                                    │
                         ┌──────────┼──────────┐
                         ▼          ▼          ▼
                    mcp-agent-mail-db   mcp-agent-mail-storage
                    (SQLite index)      (Git archive)
                         │
                    mcp-agent-mail-core
                    (config, models, errors, metrics)
```

### Workspace Structure

```
mcp_agent_mail_rust/
├── Cargo.toml                              # Workspace root (12 member crates; experimental surfaces and dashboard-wasm excluded)
├── crates/
│   ├── mcp-agent-mail-core/                # Zero-dep: config, models, errors, metrics
│   ├── mcp-agent-mail-db/                  # SQLite schema, queries, pool, cache, Search V3 integration
│   ├── mcp-agent-mail-storage/             # Git archive, commit coalescer
│   ├── mcp-agent-mail-search-core/         # Pluggable search traits
│   ├── mcp-agent-mail-guard/               # Pre-commit guard, reservation enforcement
│   ├── mcp-agent-mail-share/               # Snapshot, scrub, bundle, crypto, export
│   ├── mcp-agent-mail-tools/               # 47 MCP tool implementations
│   ├── mcp-agent-mail-server/              # HTTP/MCP runtime, dispatch, TUI
│   ├── mcp-agent-mail/                     # Server binary (mcp-agent-mail)
│   ├── mcp-agent-mail-cli/                 # CLI binary (am)
│   ├── mcp-agent-mail-test-helpers/        # Shared test scaffolding
│   ├── mcp-agent-mail-dashboard-wasm/      # Public WASM dashboard replay (excluded from the workspace; built standalone)
│   └── mcp-agent-mail-conformance/         # Python compatibility + Rust-native conformance tests
├── experimental/
│   └── mcp-agent-mail-wasm/                # Parked standalone WASM/browser prototype
├── tests/e2e/                              # End-to-end test scripts
├── scripts/                                # CLI integration tests, utilities
└── rust-toolchain.toml                     # Nightly toolchain requirement
```

### Key Files by Crate

| Crate | Key Files | Purpose |
|-------|-----------|---------|
| `mcp-agent-mail-core` | `src/config.rs` | 100+ environment variables |
| `mcp-agent-mail-core` | `src/models.rs` | Core data models (Project, Agent, Message, Thread, etc.) |
| `mcp-agent-mail-core` | `src/timestamps.rs` | i64 microsecond conversion helpers |
| `mcp-agent-mail-core` | `src/evidence_ledger.rs` | Structured event logging |
| `mcp-agent-mail-db` | `src/queries.rs` | All SQL queries (instrumented with query tracking) |
| `mcp-agent-mail-db` | `src/cache.rs` | Write-behind read cache with dual indexing |
| `mcp-agent-mail-db` | `src/pool.rs` | SQLite connection pool with WAL hardening |
| `mcp-agent-mail-storage` | `src/archive.rs` | Git-backed message archive |
| `mcp-agent-mail-storage` | `src/coalesce.rs` | Async git commit coalescer (WBQ) |
| `mcp-agent-mail-guard` | `src/lib.rs` | Pre-commit hook, reservation conflict detection |
| `mcp-agent-mail-share` | `src/` | 8 modules: snapshot, scrub, bundle, crypto, finalize, hosting, scope |
| `mcp-agent-mail-tools` | `src/` | 47 MCP tool implementations across 9 clusters |
| `mcp-agent-mail-server` | `src/lib.rs` | Server dispatch, HTTP handler |
| `mcp-agent-mail-server` | `src/tui_*.rs` | TUI operations console (16 screens) |
| `mcp-agent-mail` | `src/main.rs` | Server binary entry point (dual-mode) |
| `mcp-agent-mail-cli` | `src/main.rs` | CLI binary (`am`) entry point |

### 47 MCP Tools (9 Clusters)

| Cluster | Count | Tools |
|---------|-------|-------|
| Infrastructure | 4 | health_check, ensure_project, install_precommit_guard, uninstall_precommit_guard |
| Identity | 11 | register_agent, create_agent_identity, rotate_agent_token, revoke_agent_token, retire_agent, unretire_agent, deregister_agent, whois, resolve_pane_identity, cleanup_pane_identities, list_agents |
| Messaging | 9 | send_message, reply_message, fetch_inbox, fetch_topic, fetch_inbox_events, get_message_delivery_receipt, acknowledge_message, mark_message_read, mark_all_read |
| Contacts | 4 | request_contact, respond_contact, list_contacts, set_contact_policy |
| File Reservations | 5 | check_file_reservation_conflicts, file_reservation_paths, renew_file_reservations, release_file_reservations, force_release_file_reservation |
| Search | 2 | search_messages, summarize_thread |
| Macros | 4 | macro_start_session, macro_prepare_thread, macro_contact_handshake, macro_file_reservation_cycle |
| Product Bus | 5 | ensure_product, products_link, search_messages_product, fetch_inbox_product, summarize_thread_product |
| Build Slots | 3 | acquire_build_slot, renew_build_slot, release_build_slot |

### 16-Screen TUI

| # | Screen | Shows |
|---|--------|-------|
| 1 | Dashboard | Real-time event stream with sparkline and Braille heatmap |
| 2 | Messages | Message browser with search and filtering |
| 3 | Threads | Thread view with correlation |
| 4 | Agents | Registered agents with activity indicators |
| 5 | Search | Query bar + facets + results + preview |
| 6 | Reservations | File reservations with TTL countdowns |
| 7 | Tool Metrics | Per-tool latency and call counts |
| 8 | SystemHealth | Connection probes, ATC operator status, anomaly cards |
| 9 | Timeline | Chronological event timeline with inspector |
| 10 | Projects | Project list and routing helpers |
| 11 | Contacts | Contact graph and policy surface |
| 12 | Explorer | Unified inbox/outbox explorer with direction and ack filters |
| 13 | Analytics | Anomaly insight feed with confidence scoring |
| 14 | Attachments | Attachment browser with preview and provenance |
| 15 | Archive Browser | Two-pane Git archive browser and file preview |
| 16 | ATC | Air Traffic Controller decision engine status and transparency cards |

Key bindings: `?` help, `Ctrl+P`/`:` command palette, `/` the screen's own filter (global search on screens without one), `.` action menu, `Ctrl+N` compose overlay, `Ctrl+Y` toast focus, `Ctrl+T`/`Shift+T` cycle theme, `m` toggle MCP/API, `q` quit.
Webapp-parity keys: Messages `g` (Local/Global inbox), Messages `s` (show/hide system messages — file reservations, contact requests, etc.; hidden by default), Threads `e/c` (expand/collapse all), Timeline `V` (Events/Commits/Combined/Log), Contacts `n` (Table/Graph/Matrix).

### Dual-Mode Interface

This project intentionally keeps **MCP server** and **CLI** command surfaces separate:

- **MCP server binary:** `mcp-agent-mail` (default: MCP stdio; `serve` for HTTP; `config` for debugging)
- **CLI binary:** `am` (built by the `mcp-agent-mail-cli` crate)

| Mode | Behavior |
|------|----------|
| MCP (default) | CLI-only commands produce deterministic denial on stderr, exit code `2` |
| CLI (`AM_INTERFACE_MODE=cli`) | MCP-only commands denied with guidance pointing to MCP mode |

### Core Types Quick Reference

| Type | Purpose |
|------|---------|
| `Project` | Project identity (slug, path, created_at) |
| `Agent` | Agent registration (name, program, model, capabilities) |
| `Message` | Envelope (from, to, cc, bcc, subject, thread_id, ack_required) |
| `Thread` | Thread metadata (digest, message count, participants) |
| `FileReservation` | Advisory file lock (paths, ttl, exclusive flag) |
| `BuildSlot` | Worktree build slot lease (slot, agent, expires_ts) |
| `ToolMetrics` | Per-tool latency percentiles and call counts |
| `McpError` | Unified MCP error type across all crates |

### Configuration

All configuration via environment variables. Key variables:

| Variable | Default | Description |
|----------|---------|-------------|
| `AM_INTERFACE_MODE` | (unset = MCP) | `mcp` or `cli` (ADR-002) |
| `HTTP_HOST` | `127.0.0.1` | Bind address |
| `HTTP_PORT` | `8765` | Bind port |
| `HTTP_PATH` | `/mcp/` | MCP base path |
| `HTTP_BEARER_TOKEN` | (from `.env` file) | Auth token |
| `DATABASE_URL` | `<STORAGE_ROOT>/storage.sqlite3` (the legacy `sqlite+aiosqlite:///./storage.sqlite3` default is re-derived inside `STORAGE_ROOT`; explicit relative paths resolve against the working directory) | SQLite connection URL |
| `STORAGE_ROOT` | XDG-aware (legacy fallback to `~/.mcp_agent_mail_git_mailbox_repo`) | Archive root directory |
| `ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE` | `false` | Permit `/tmp`-style project roots in the default global mailbox archive. Prefer an isolated `STORAGE_ROOT` for test/repro runs. |
| `TUI_ENABLED` | `true` | Interactive TUI toggle |
| `TUI_HIGH_CONTRAST` | `false` | Accessibility mode |
| `AM_TUI_TOAST_ENABLED` | `true` | Enable toast notifications |
| `AM_TUI_TOAST_SEVERITY` | `info` | Minimum toast level (`info`/`warning`/`error`/`off`) |
| `AM_TUI_TOAST_POSITION` | `top-right` | Toast stack placement |
| `AM_TUI_TOAST_MAX_VISIBLE` | `3` | Max simultaneous visible toasts |
| `AM_TUI_TOAST_INFO_DISMISS_SECS` | `5` | Auto-dismiss for info toasts |
| `AM_TUI_TOAST_WARN_DISMISS_SECS` | `8` | Auto-dismiss for warning toasts |
| `AM_TUI_TOAST_ERROR_DISMISS_SECS` | `15` | Auto-dismiss for error toasts |
| `AM_TUI_THREAD_PAGE_SIZE` | `20` | Thread conversation page size in Threads screen |
| `AM_TUI_THREAD_GUIDES` | `rounded` (theme default) | Thread tree guide style (`ascii`/`unicode`/`bold`/`double`/`rounded`) |
| `AM_TUI_COACH_HINTS_ENABLED` | `true` | Enable contextual coach-hint toasts |
| `AM_TUI_EFFECTS` | `true` | Enable ambient text/render effects |
| `AM_TUI_AMBIENT` | `subtle` | Ambient effects level (`off`/`subtle`/`full`) |
| `AM_IDEMPOTENCY_RETENTION_SECS` | `86400` | Retention window (seconds) for `file_reservation_paths` retry keys; invalid or non-positive values fall back to 24h |
| `WORKTREES_ENABLED` | `false` | Build slots feature flag |

For the full list of 100+ env vars, see `crates/mcp-agent-mail-core/src/config.rs`.

The Air Traffic Control surface (`AM_ATC_*`, 19 variables: `AM_ATC_ENABLED`,
`AM_ATC_EXECUTOR_MODE`, `AM_ATC_WRITE_MODE`, cadences, calibration thresholds,
population hydration bounds, policy/canary paths) is registered in
`crates/mcp-agent-mail-core/src/flags.rs` and documented in the README table
"Air Traffic Control (ATC) configuration" and `docs/FLAGS_REGISTRY.md`. Inspect
effective values with `am config atc` / `am flags list --subsystem atc`; a unit
test fails if code reads an `AM_ATC_*` variable that is not registered and
documented (GH#290).

For claims about ATC decisions, check the method ledger in
`crates/mcp-agent-mail-core/src/atc_transparency.rs`. It marks empirical
Bayes shrinkage, regret-bounded adaptation, survival analysis and
value-of-information scheduling inactive in the learning loop.
`atc_assumptions.rs` lists the sequential probability ratio test for
liveness as a placeholder.

### Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | Runtime error (DB unreachable, tool failure, etc.) |
| `2` | Usage error (wrong interface mode, invalid flags) |

### Key Design Decisions

- **Git-backed archive** — all messages stored as files in Git for human auditability
- **SQLite indexing** — WAL mode, PRAGMA tuning, connection pooling for fast queries
- **Write-behind cache** — dual-indexed ReadCache with deferred touch batching (30s flush)
- **Async git commit coalescer** — batches writes to avoid commit storms
- **i64 microseconds** for all timestamps — no chrono NaiveDateTime in storage layer
- **Search V3** — portable lexical retrieval uses the local `TantivyBridge`; release binaries (dist.yml, Dockerfiles) use `--features portable`. Optional FrankenSearch semantic retrieval and hybrid fusion require the `hybrid` feature (enabled in default-feature source builds such as `install-local.sh`) and the runtime opt-in `AM_SEARCH_SEMANTIC_ENABLED=true`.
- **Compatibility testing** against intentionally retained Python wire contracts,
  plus Rust-native durability and behavior fixtures. The Rust implementation is
  authoritative; legacy parity never overrides reliability, security, bounded
  work, or structured-concurrency invariants.
- **Dual-mode interface** — MCP server and CLI share tools but enforce surface separation
- **Per-transport lifecycle authorization** — `retire_agent`, `unretire_agent`
  and `deregister_agent` authorize by `registration_token` on every transport.
  A tmux pane bound to the agent stands in for the token **over stdio only**
  (the caller is a same-user process). Over `am serve-http` the pane context
  (`X-Tmux-Pane` / `X-Tmux-Socket`, or a body `pane_id`) is a client assertion,
  so the daemon stamps the transport-owned `call_transport = "http"` argument and
  the tools apply `LifecycleAuthPolicy::TokenRequired`; the refusal is
  `AUTHENTICATION_REQUIRED` with `reason: token_required` and names where the
  token came from (the `registration_token` field of the register_agent /
  create_agent_identity / macro_start_session response). Agents must keep that
  token if they intend to retire or deregister themselves over HTTP.
- **Advisory file reservations** — symmetric fnmatch with archive reading and rename handling
- **Pre-commit guard** — enforces reservation compliance at `git commit` time
- **Query-only reads** — direct reads use an existing live SQLite pool and do not wait for archive reconstruction or write-behind coalescing
- **Honest timeout diagnostics** — timeout replies and health data name the measured bottleneck (or explicit lack of attribution) with p99 latency evidence
- **asupersync exclusively** — NO tokio/reqwest/hyper. All async via `Cx` + structured concurrency
- **Structured tracing** throughout — every tool call emits spans with latency
- **Port discipline** — `127.0.0.1:8765` is canonical for supported clients;
  preserve that wire contract independently of legacy implementation details

### Quick Start

```bash
am                                        # Start server + TUI (keeps client configs; `am setup run` configures them)
am serve-http --path api                  # Use /api/ transport instead of /mcp/
am serve-http --no-auth                   # Skip authentication (local dev)
mcp-agent-mail serve --no-tui             # Headless server (no interactive TUI)
mcp-agent-mail                            # stdio transport (for MCP client integration)
am --help                                 # Full operator CLI
```

When an interactive `am` finds a healthy Agent Mail service already serving the
configured endpoint, it defaults to an attach/takeover/quit prompt
(`AM_ATTACH_MODE=ask`). Enter chooses a read-only `/mail/ws-state` attachment;
it takes no mutation lock, leaves the service running, and exits with `Ctrl-C`.
Set `AM_ATTACH_MODE=attach` to select it without prompting. Choosing takeover,
running `am serve-http --takeover`, or setting `AM_ATTACH_MODE=takeover` can
stop the current server. A managed service is restored when the local
session ends. If this decision runs without interactive stdin, the default is
read-only attachment.

HTTP authentication depends on configured bearer/JWT credentials. With neither
configured, auth is off for trusted-local operation; an explicit localhost bypass
is a separate option when auth is configured. Configure auth before network
exposure, and retain the trusted-local identity boundary in
[`SECURITY.md`](SECURITY.md); transport auth does not isolate hostile clients
sharing the same OS account or bearer credential.

### Robot Mode (`am robot`)

`am robot` is the non-interactive, agent-first CLI surface for TUI-equivalent situational awareness.
Use it when you need structured snapshots quickly (especially in automated loops and when tokens matter).

#### Command Reference (19 subcommands)

| Command | Purpose | Key flags |
|---------|---------|----------|
| `am robot status` | Dashboard synthesis across health, inbox, activity, reservations, top threads | `--format`, `--project`, `--agent` |
| `am robot inbox` | Actionable inbox with urgency/ack synthesis | `--urgent`, `--ack-overdue`, `--unread`, `--all`, `--limit`, `--include-bodies` |
| `am robot timeline` | Project event stream (last 24h unless `--since`) | `--since`, `--kind`, `--source` |
| `am robot overview` | Cross-project summary of actionable state (every project; `--project`/`--agent` do not scope it) | `--format`, `--counts` |
| `am robot thread <id>` | Full thread rendering | `--limit`, `--since`, `--format`, `--server` |
| `am robot search <query>` | Full-text search with facets/relevance | `--kind`, `--importance`, `--since`, `--limit`, `--cursor`, `--format` |
| `am robot message <id>` | Single-message deep view with context | `--format`, `--project`, `--server` |
| `am robot navigate <resource://...>` | Resolve resources into robot-formatted output | `--format`, `--project`, `--agent`, `--server` (reservation resources only) |
| `am robot reservations` | Reservation view with conflict/expiry awareness | `--all`, `--conflicts`, `--expiring`, `--agent`, `--server` |
| `am robot metrics` | Tool call rates, failures, latency percentiles (server-wide) | `--format` |
| `am robot health` | Runtime/system diagnostics synthesis (server-wide) | `--format`, `--include-host` |
| `am robot analytics` | Anomaly and remediation summary | `--format`, `--project`, `--agent` |
| `am robot agents` | Agent roster, activity and optional health grades | `--active`, `--sort`, `--health` (optional agent name), `--threshold` (grade or worse) |
| `am robot contacts` | Contact graph (incoming cross-project requests included) and policy surface | `--format`, `--project`, `--agent` (links on either side) |
| `am robot projects` | Per-project aggregate stats (every project) | `--format` |
| `am robot attachments` | Attachment inventory | `--format`, `--project` |
| `am robot atc` | Live ATC snapshot over `/mail/ws-state` with local SQLite fallback | `--since`, `--stratum`, `--summary-only`, `--limit` |
| `am robot handoff` | Read-only stale bead ownership and handoff dashboard | `--stale-minutes`, `--active-minutes`, `--fresh-comment-minutes`, `--include-fresh`, `--limit`, `--max-seconds`, `--dry-run` |
| `am robot tui-dump` (alias of `am tui-dump`) | TUI freeze escape hatch: the live situational snapshot the TUI renders, never interactive | `--format` |

#### Output Formats

- `toon` (default at TTY): token-efficient, compact, optimized for agent parsing.
- `json` (default when piped): strict machine-readable envelope with `_meta`, `_alerts`, `_actions`; the command's fields sit beside them at the top level.
- `md` (`thread` and `message` only, and their default even when piped): human-readable narrative output for deep context. Pass `--format json` to pipe them into `jq`.

Example (`am robot status`, `toon`, truncated; from `tests/golden/cli/robot/status/`):
```text
_meta:
  command: robot status
  format: toon
  project: /workspace/project-alpha
  agent: RedFox
_actions[1]: am robot inbox --urgent
health: ok
unread: 2
urgent: 1
ack_required: 1
ack_overdue: 0
active_reservations: 1
```

Example (same, `json`, truncated):
```json
{
  "_meta": { "command": "robot status", "format": "json", "agent": "RedFox" },
  "_actions": ["am robot inbox --urgent"],
  "health": "ok",
  "unread": 2,
  "urgent": 1,
  "ack_overdue": 0
}
```

Example (`am robot thread`, `md`):
```markdown
# Thread: robot thread br-robot-golden

## [1] BlueLake → RedFox (3m)
**Start robot golden thread**
```

#### Agent Workflow Recipes

1. Startup triage:
   `am robot status --project /abs/path --agent <AgentName>`
2. Immediate urgency pass:
   `am robot inbox --project /abs/path --agent <AgentName> --urgent --format json`
3. Incremental monitoring loop:
   `am robot timeline --project /abs/path --agent <AgentName> --since <iso8601>`
4. Deep thread drill-down:
   `am robot thread <thread_id> --project /abs/path --agent <AgentName> --format md`
5. Reservation safety check before edits:
   `am robot reservations --project /abs/path --agent <AgentName> --conflicts --expiring 30`

#### Validation & Diagnostics

Use these reproducible checks after docs changes:

```bash
# Section and command discoverability
rg -n '^### Robot Mode \(`am robot`\)$' AGENTS.md
rg -n 'am robot (status|inbox|timeline|overview|thread|search|message|navigate|reservations|metrics|health|analytics|agents|contacts|projects|attachments|atc|handoff|tui-dump)' AGENTS.md

# CLI command surface validation
AM_INTERFACE_MODE=cli am robot --help
for c in status inbox timeline overview thread search message navigate reservations metrics health analytics agents contacts projects attachments atc handoff tui-dump; do
  AM_INTERFACE_MODE=cli am robot "$c" --help >/dev/null
done

# Integration/E2E contract validation
bash tests/e2e/test_robot.sh
```

Expected diagnostics:
- `tests/e2e/test_robot.sh` summary with pass/fail counts and artifact path under `tests/artifacts/robot/...`
- command help output confirming all subcommands and key flags remain available

### File Reservations for Multi-Agent Editing

Before editing, agents should reserve file paths to avoid conflicts:

| Area | Reserve glob |
|------|-------------|
| Core types/config | `crates/mcp-agent-mail-core/src/**` |
| SQLite layer | `crates/mcp-agent-mail-db/src/**` |
| Git archive | `crates/mcp-agent-mail-storage/src/**` |
| Tool implementations | `crates/mcp-agent-mail-tools/src/**` |
| TUI | `crates/mcp-agent-mail-server/src/tui_*.rs` |
| CLI/launcher | `crates/mcp-agent-mail-cli/src/**` |

Reservation artifacts from a seeded database use
`id-<reservation-id>-g<db-generation>.json` and carry `db_generation` in the
JSON. The generation makes a re-created database's reused row IDs distinct from
older artifacts. Legacy `id-<reservation-id>.json` artifacts remain readable;
foreign stamped generations are visible for cleanup but are not current parity
drift.

The pre-commit guard is deliberately narrow: `.beads/**` is exempt so shared
task metadata remains committable, and a holder's own lease does not conflict
with that holder. It still blocks source paths under another agent's active
exclusive reservation. If no matching archive exists, it warns and allows
rather than making missing mailbox state a universal commit gate.

---

## MCP Agent Mail — Multi-Agent Coordination

A mail-like layer that lets coding agents coordinate asynchronously via MCP tools and resources. Provides identities, inbox/outbox, searchable threads, and advisory file reservations with human-auditable artifacts in Git.

### Why It's Useful

- **Prevents conflicts:** Explicit file reservations (leases) for files/globs
- **Token-efficient:** Messages stored in per-project archive, not in context
- **Quick reads:** `resource://inbox/...`, `resource://thread/...`

### Same Repository Workflow

1. **Register identity:**
   ```
   ensure_project(project_key=<abs-path>)
   register_agent(project_key, program, model)
   ```

2. **Reserve files before editing:**
   ```
   file_reservation_paths(project_key, agent_name, ["src/**"], ttl_seconds=3600, exclusive=true)
   ```
   For an exact retry after a timeout, `file_reservation_paths`, `send_message`,
   `reply_message` and `acknowledge_message` accept a stable optional
   `idempotency_key`. Reusing that key with the same normalized request replays
   the original result with `idempotent_replay: true`; different arguments
   return `IDEMPOTENCY_KEY_CONFLICT`. Keys are scoped to `(project, tool)` and
   retained for `AM_IDEMPOTENCY_RETENTION_SECS` (24h by default). Other
   mutating tools do not expose this key.

3. **Communicate with threads:**
   ```
   send_message(..., thread_id="FEAT-123")
   fetch_inbox(project_key, agent_name)
   acknowledge_message(project_key, agent_name, message_id)
   ```

4. **Quick reads:**
   ```
   resource://inbox/{Agent}?project=<abs-path>&limit=20
   resource://thread/{id}?project=<abs-path>&include_bodies=true
   ```
   For restart-safe monitoring, use `fetch_inbox_events` or
   `am inbox-events --project <abs-path> --agent <Agent> --after <cursor>`.
   Events are body-free and oldest-first. Persist `next_cursor` only after
   handling its page; `after` is a delivery cursor, never a message ID.

### Macros vs Granular Tools

- **Prefer macros for speed:** `macro_start_session`, `macro_prepare_thread`, `macro_file_reservation_cycle`, `macro_contact_handshake`
- **Use granular tools for control:** `register_agent`, `file_reservation_paths`, `send_message`, `fetch_inbox`, `acknowledge_message`

### Common Pitfalls

- `"from_agent not registered"`: Always `register_agent` in the correct `project_key` first
- `"FILE_RESERVATION_CONFLICT"`: Adjust patterns, wait for expiry, or use non-exclusive reservation
- `CURSOR_EXPIRED` / `CURSOR_AHEAD` (tool) or `cursor_expired` / `cursor_ahead` (`am inbox-events`): Use `oldest_available_cursor` or `tail_cursor` from the error; never replace a delivery cursor with a message ID
- **Auth errors:** If JWT+JWKS enabled, include bearer token with matching `kid`

### Shared Mailbox Lifecycle and Read Safety

- A `Resource is temporarily busy` activity-lock error names the owner PID and
  age (plus mode, subject, and executable when available) and tells you to run
  `am doctor locks --json`. That command is read-only; never remove lock files.
- Stale activity-lock metadata is reaped only after an exclusive-lock probe
  proves the kernel lock is free. The lock record retains observed PID and
  executable-liveness evidence rather than treating old metadata as authority
  to break a live lock.
- Concurrent server starts share a per-mailbox restart mutex and use bounded
  PID-jittered backoff while probing for a healthy peer. Do not add external
  restart loops that fight that coordination.
- Direct state reads take a query-only live SQLite lane: they do not wait for
  archive reconstruction or write-behind coalescing, and they do not create a
  missing project. `fetch_inbox` performs its optional read receipt separately
  after the read.
- Timeout replies and health output expose `contended_path`, whether it reached
  the client deadline, p99 pool/database/archive timings, and blocking-dispatch
  occupancy. Treat an explicitly unattributed timeout as unattributed; do not
  label it a database failure without evidence.

---

## Beads (br) — Dependency-Aware Issue Tracking

Beads provides a lightweight, dependency-aware issue database and CLI (`br` - beads_rust) for selecting "ready work," setting priorities, and tracking status. It complements MCP Agent Mail's messaging and file reservations.

**Important:** `br` is non-invasive—it NEVER runs git commands automatically. You must manually commit changes after `br sync --flush-only`.

### Conventions

- **Single source of truth:** Beads for task status/priority/dependencies; Agent Mail for conversation and audit
- **Shared identifiers:** Use Beads issue ID (e.g., `br-123`) as Mail `thread_id` and prefix subjects with `[br-123]`
- **Reservations:** When starting a task, call `file_reservation_paths()` with the issue ID in `reason`

### Typical Agent Flow

1. **Pick ready work (Beads):**
   ```bash
   br ready --json  # Choose highest priority, no blockers
   ```

2. **Reserve edit surface (Mail):**
   ```
   file_reservation_paths(project_key, agent_name, ["src/**"], ttl_seconds=3600, exclusive=true, reason="br-123")
   ```

3. **Announce start (Mail):**
   ```
   send_message(..., thread_id="br-123", subject="[br-123] Start: <title>", ack_required=true)
   ```

4. **Work and update:** Reply in-thread with progress

5. **Complete and release:**
   ```bash
   br close 123 --reason "Completed"
   br sync --flush-only  # Export to JSONL (no git operations)
   ```
   ```
   release_file_reservations(project_key, agent_name, paths=["src/**"])
   ```
   Final Mail reply: `[br-123] Completed` with summary

### Mapping Cheat Sheet

| Concept | Value |
|---------|-------|
| Mail `thread_id` | `br-###` |
| Mail subject | `[br-###] ...` |
| File reservation `reason` | `br-###` |
| Commit messages | Include `br-###` for traceability |

---

## bv — Graph-Aware Triage Engine

bv is a graph-aware triage engine for Beads projects (`.beads/beads.jsonl`). It computes PageRank, betweenness, critical path, cycles, HITS, eigenvector, and k-core metrics deterministically.

**Scope boundary:** bv handles *what to work on* (triage, priority, planning). For agent-to-agent coordination (messaging, work claiming, file reservations), use MCP Agent Mail.

**CRITICAL: Use ONLY `--robot-*` flags. Bare `bv` launches an interactive TUI that blocks your session.**

### The Workflow: Start With Triage

**`bv --robot-triage` is your single entry point.** It returns:
- `quick_ref`: at-a-glance counts + top 3 picks
- `recommendations`: ranked actionable items with scores, reasons, unblock info
- `quick_wins`: low-effort high-impact items
- `blockers_to_clear`: items that unblock the most downstream work
- `project_health`: status/type/priority distributions, graph metrics
- `commands`: copy-paste shell commands for next steps

```bash
bv --robot-triage        # THE MEGA-COMMAND: start here
bv --robot-next          # Minimal: just the single top pick + claim command
```

### Command Reference

**Planning:**
| Command | Returns |
|---------|---------|
| `--robot-plan` | Parallel execution tracks with `unblocks` lists |
| `--robot-priority` | Priority misalignment detection with confidence |

**Graph Analysis:**
| Command | Returns |
|---------|---------|
| `--robot-insights` | Full metrics: PageRank, betweenness, HITS, eigenvector, critical path, cycles, k-core, articulation points, slack |
| `--robot-label-health` | Per-label health: `health_level`, `velocity_score`, `staleness`, `blocked_count` |
| `--robot-label-flow` | Cross-label dependency: `flow_matrix`, `dependencies`, `bottleneck_labels` |
| `--robot-label-attention [--attention-limit=N]` | Attention-ranked labels |

**History & Change Tracking:**
| Command | Returns |
|---------|---------|
| `--robot-history` | Bead-to-commit correlations |
| `--robot-diff --diff-since <ref>` | Changes since ref: new/closed/modified issues, cycles |

**Other:**
| Command | Returns |
|---------|---------|
| `--robot-burndown <sprint>` | Sprint burndown, scope changes, at-risk items |
| `--robot-forecast <id\|all>` | ETA predictions with dependency-aware scheduling |
| `--robot-alerts` | Stale issues, blocking cascades, priority mismatches |
| `--robot-suggest` | Hygiene: duplicates, missing deps, label suggestions |
| `--robot-graph [--graph-format=json\|dot\|mermaid]` | Dependency graph export |
| `--export-graph <file.html>` | Interactive HTML visualization |

### Scoping & Filtering

```bash
bv --robot-plan --label backend              # Scope to label's subgraph
bv --robot-insights --as-of HEAD~30          # Historical point-in-time
bv --recipe actionable --robot-plan          # Pre-filter: ready to work
bv --recipe high-impact --robot-triage       # Pre-filter: top PageRank
bv --robot-triage --robot-triage-by-track    # Group by parallel work streams
bv --robot-triage --robot-triage-by-label    # Group by domain
```

### Understanding Robot Output

**All robot JSON includes:**
- `data_hash` — Fingerprint of source beads.jsonl
- `status` — Per-metric state: `computed|approx|timeout|skipped` + elapsed ms
- `as_of` / `as_of_commit` — Present when using `--as-of`

**Two-phase analysis:**
- **Phase 1 (instant):** degree, topo sort, density
- **Phase 2 (async, 500ms timeout):** PageRank, betweenness, HITS, eigenvector, cycles

### jq Quick Reference

```bash
bv --robot-triage | jq '.quick_ref'                        # At-a-glance summary
bv --robot-triage | jq '.recommendations[0]'               # Top recommendation
bv --robot-plan | jq '.plan.summary.highest_impact'        # Best unblock target
bv --robot-insights | jq '.status'                         # Check metric readiness
bv --robot-insights | jq '.Cycles'                         # Circular deps (must fix!)
```

---

## UBS — Ultimate Bug Scanner

**Golden Rule:** `ubs <changed-files>` before every commit. Exit 0 = safe. Exit >0 = fix & re-run.

### Commands

```bash
ubs file.rs file2.rs                    # Specific files (< 1s) — USE THIS
ubs $(git diff --name-only --cached)    # Staged files — before commit
ubs --only=rust,toml src/               # Language filter (3-5x faster)
ubs --ci --fail-on-warning .            # CI mode — before PR
ubs .                                   # Whole project (ignores target/, Cargo.lock)
```

### Output Format

```
⚠️  Category (N errors)
    file.rs:42:5 – Issue description
    💡 Suggested fix
Exit code: 1
```

Parse: `file:line:col` → location | 💡 → how to fix | Exit 0/1 → pass/fail

### Fix Workflow

1. Read finding → category + fix suggestion
2. Navigate `file:line:col` → view context
3. Verify real issue (not false positive)
4. Fix root cause (not symptom)
5. Re-run `ubs <file>` → exit 0
6. Commit

### Bug Severity

- **Critical (always fix):** Memory safety, use-after-free, data races, SQL injection
- **Important (production):** Unwrap panics, resource leaks, overflow checks
- **Contextual (judgment):** TODO/FIXME, println! debugging

---

## RCH — Remote Compilation Helper

RCH offloads `cargo build`, `cargo test`, `cargo clippy`, and other compilation commands to a fleet of 8 remote Contabo VPS workers instead of building locally. This prevents compilation storms from overwhelming csd when many agents run simultaneously.

**RCH is installed at `~/.local/bin/rch` and is hooked into Claude Code's PreToolUse automatically.** Most of the time you don't need to do anything if you are Claude Code — builds are intercepted and offloaded transparently.

To manually offload a build:
```bash
rch exec -- cargo build --release
rch exec -- cargo test
rch exec -- cargo clippy
```

Quick commands:
```bash
rch doctor                    # Health check
rch workers probe --all       # Test connectivity to all 8 workers
rch status                    # Overview of current state
rch queue                     # See active/waiting builds
```

If rch or its workers are unavailable, it fails open — builds run locally as normal.

**Note for Codex/GPT-5.2:** Codex does not have the automatic PreToolUse hook, but you can (and should) still manually offload compute-intensive compilation commands using `rch exec -- <command>`. This avoids local resource contention when multiple agents are building simultaneously.

---

## ast-grep vs ripgrep

**Use `ast-grep` when structure matters.** It parses code and matches AST nodes, ignoring comments/strings, and can **safely rewrite** code.

- Refactors/codemods: rename APIs, change import forms
- Policy checks: enforce patterns across a repo
- Editor/automation: LSP mode, `--json` output

**Use `ripgrep` when text is enough.** Fastest way to grep literals/regex.

- Recon: find strings, TODOs, log lines, config values
- Pre-filter: narrow candidate files before ast-grep

### Rule of Thumb

- Need correctness or **applying changes** → `ast-grep`
- Need raw speed or **hunting text** → `rg`
- Often combine: `rg` to shortlist files, then `ast-grep` to match/modify

### Rust Examples

```bash
# Find structured code (ignores comments)
ast-grep run -l Rust -p 'fn $NAME($$ARGS) -> $RET { $$BODY }'

# Find all unwrap() calls
ast-grep run -l Rust -p '$EXPR.unwrap()'

# Quick textual hunt
rg -n 'println!' -t rust

# Combine speed + precision
rg -l -t rust 'unwrap\(' | xargs ast-grep run -l Rust -p '$X.unwrap()' --json
```

---

## Morph Warp Grep — AI-Powered Code Search

**Use `mcp__morph-mcp__warp_grep` for exploratory "how does X work?" questions.** An AI agent expands your query, greps the codebase, reads relevant files, and returns precise line ranges with full context.

**Use `ripgrep` for targeted searches.** When you know exactly what you're looking for.

**Use `ast-grep` for structural patterns.** When you need AST precision for matching/rewriting.

### When to Use What

| Scenario | Tool | Why |
|----------|------|-----|
| "How does the file reservation system work?" | `warp_grep` | Exploratory; don't know where to start |
| "Where is the commit coalescer implemented?" | `warp_grep` | Need to understand architecture |
| "Find all uses of `Regex::new`" | `ripgrep` | Targeted literal search |
| "Find files with `println!`" | `ripgrep` | Simple pattern |
| "Replace all `unwrap()` with `expect()`" | `ast-grep` | Structural refactor |

### warp_grep Usage

```
mcp__morph-mcp__warp_grep(
  repoPath: "/data/projects/mcp_agent_mail_rust",
  query: "How does the file reservation system work?"
)
```

Returns structured results with file paths, line ranges, and extracted code snippets.

### Anti-Patterns

- **Don't** use `warp_grep` to find a specific function name → use `ripgrep`
- **Don't** use `ripgrep` to understand "how does X work" → wastes time with manual reads
- **Don't** use `ripgrep` for codemods → risks collateral edits

<!-- bv-agent-instructions-v1 -->

---

## Beads Workflow Integration

This project uses [beads_rust](https://github.com/Dicklesworthstone/beads_rust) (`br`) for issue tracking. Issues are stored in `.beads/` and tracked in git.

**Important:** `br` is non-invasive—it NEVER executes git commands. After `br sync --flush-only`, you must manually run `git add .beads/ && git commit`.

### Essential Commands

```bash
# View issues (launches TUI - avoid in automated sessions)
bv

# CLI commands for agents (use these instead)
br ready              # Show issues ready to work (no blockers)
br list --status=open # All open issues
br show <id>          # Full issue details with dependencies
br create --title="..." --type=task --priority=2
br update <id> --status=in_progress
br close <id> --reason "Completed"
br close <id1> <id2>  # Close multiple issues at once
br sync --flush-only  # Export to JSONL (NO git operations)
```

### Workflow Pattern

1. **Start**: Run `br ready` to find actionable work
2. **Claim**: Use `br update <id> --status=in_progress`
3. **Work**: Implement the task
4. **Complete**: Use `br close <id>`
5. **Sync**: Run `br sync --flush-only` then manually commit

### Key Concepts

- **Dependencies**: Issues can block other issues. `br ready` shows only unblocked work.
- **Priority**: P0=critical, P1=high, P2=medium, P3=low, P4=backlog (use numbers, not words)
- **Types**: task, bug, feature, epic, question, docs
- **Blocking**: `br dep add <issue> <depends-on>` to add dependencies

### Session Protocol

**Before ending any session, run this checklist:**

```bash
git status              # Check what changed
git add <files>         # Stage code changes
br sync --flush-only    # Export beads to JSONL
git add .beads/         # Stage beads changes
git commit -m "..."     # Commit everything together
git push                # Push to remote
```

### Best Practices

- Check `br ready` at session start to find available work
- Update status as you work (in_progress → closed)
- Create new issues with `br create` when you discover tasks
- Use descriptive titles and set appropriate priority/type
- Always `br sync --flush-only && git add .beads/` before ending session

<!-- end-bv-agent-instructions -->

## Landing the Plane (Session Completion)

**When ending a work session**, you MUST complete ALL steps below.

**MANDATORY WORKFLOW:**

1. **File issues for remaining work** - Create issues for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Sync beads** - `br sync --flush-only` to export to JSONL
5. **Hand off** - Provide context for next session


---

## cass — Cross-Agent Session Search

`cass` indexes prior agent conversations (Claude Code, Codex, Cursor, Gemini, ChatGPT, etc.) so we can reuse solved problems.

**Rules:** Never run bare `cass` (TUI). Always use `--robot` or `--json`.

### Examples

```bash
cass health
cass search "async runtime" --robot --limit 5
cass view /path/to/session.jsonl -n 42 --json
cass expand /path/to/session.jsonl -n 42 -C 3 --json
cass capabilities --json
cass robot-docs guide
```

### Tips

- Use `--fields minimal` for lean output
- Filter by agent with `--agent`
- Use `--days N` to limit to recent history

stdout is data-only, stderr is diagnostics; exit code 0 means success.

Treat cass as a way to avoid re-solving problems other agents already handled.

---

Note for Codex/GPT-5.2:

You constantly bother me and stop working with concerned questions that look similar to this:

```
Unexpected changes (need guidance)

- Working tree still shows edits I did not make in Cargo.toml, Cargo.lock, src/cli/commands/upgrade.rs, src/storage/sqlite.rs, tests/conformance.rs, tests/storage_deps.rs. Please advise whether to keep/commit/revert these before any further work. I did not touch them.

Next steps (pick one)

1. Decide how to handle the unrelated modified files above so we can resume cleanly.
2. Triage beads_rust-orko (clippy/cargo warnings) and beads_rust-ydqr (rustfmt failures).
3. If you want a full suite run later, fix conformance/clippy blockers and re‑run cargo test --all.
```

NEVER EVER DO THAT AGAIN. The answer is literally ALWAYS the same: those are changes created by the potentially dozen of other agents working on the project at the same time. This is not only a common occurence, it happens multiple times PER MINUTE. The way to deal with it is simple: you NEVER, under ANY CIRCUMSTANCE, stash, revert, overwrite, or otherwise disturb in ANY way the work of other agents. Just treat those changes identically to changes that you yourself made. Just fool yourself into thinking YOU made the changes and simply don't recall it for some reason.

---

## Note on Built-in TODO Functionality

Also, if I ask you to explicitly use your built-in TODO functionality, don't complain about this and say you need to use beads. You can use built-in TODOs if I tell you specifically to do so. Always comply with such orders.

For any web requests you must make with curl or otherwise, identify yourself honestly: use a User-Agent that names this project, e.g. "mcp_agent_mail_rust-agent (+https://github.com/Dicklesworthstone/mcp_agent_mail_rust)". Never borrow another product's or company's crawler or client User-Agent, and never spoof a client to get past a block.
