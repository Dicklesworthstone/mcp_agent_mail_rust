# AgentMailTUI Operator Runbook

Practical guidance for starting, operating, troubleshooting, and recovering
the AgentMailTUI interactive operations console.

For copy-paste CLI workflows, see
[`docs/OPERATOR_COOKBOOK.md`](OPERATOR_COOKBOOK.md).
For release sequencing across multiple bead tracks, see
[`docs/RELEASE_TRAIN_PLAN.md`](RELEASE_TRAIN_PLAN.md). For the per-release
promotion packet, start from
[`docs/RELEASE_READINESS_TEMPLATE.md`](RELEASE_READINESS_TEMPLATE.md).

---

## 1. Quick Start

```bash
# Default: MCP transport, localhost:8765, TUI enabled
am serve-http

# API transport mode
am serve-http --path api

# Custom host/port
am serve-http --host 0.0.0.0 --port 9000

# Headless (server only, no TUI)
mcp-agent-mail serve --no-tui

# Skip authentication
am serve-http --no-auth
```

The `am serve-http` command sets `LOG_RICH_ENABLED=true` and auto-discovers
`HTTP_BEARER_TOKEN` from the user env file. Resolution order:
`$XDG_CONFIG_HOME/mcp-agent-mail/config.env`, then
`$XDG_CONFIG_HOME/mcp-agent-mail/.env`, then `~/.mcp_agent_mail/.env`
(fallback: `~/mcp_agent_mail/.env`).

### CLI vs Server Binaries (Dual-Mode)

This repo intentionally keeps **MCP server** and **CLI** command surfaces separate:

- MCP server: `mcp-agent-mail` (default: MCP stdio; `serve` for HTTP; `config` for debugging)
- CLI: `am` (built from the `mcp-agent-mail-cli` crate)

The most common mistake is trying to run CLI-only commands through the MCP server binary.
In that case, `mcp-agent-mail` should deny on `stderr` and exit with code `2` (usage error).

Examples:

```bash
# Wrong binary (denied, exit 2)
cargo run -p mcp-agent-mail -- share deploy verify-live https://example.github.io/agent-mail

# Correct binary (CLI)
cargo run -p mcp-agent-mail-cli -- --help   # runs `am`
```

Note: `am serve-http` is the native CLI command for starting the HTTP server with TUI. It is distinct from the `am` CLI subcommands used for operator tasks.

## 2. Pre-Flight Checklist

Before starting, verify:

| Check           | How to verify                                              |
|-----------------|------------------------------------------------------------|
| Port ownership  | `ss -tlnp \| grep 8765` (reuse existing Agent Mail if live) |
| Storage dir     | `ls -la $STORAGE_ROOT` or `ls -la ~/.local/share/mcp-agent-mail/` (writable) |
| Database URL    | `echo $DATABASE_URL` (defaults to `sqlite+aiosqlite:///./storage.sqlite3`) |
| Auth token      | Check `$XDG_CONFIG_HOME/mcp-agent-mail/config.env` or `~/.mcp_agent_mail/.env` |
| Disk space      | `df -h .` (>100 MB free)                                   |

If port `8765` is already used by Agent Mail, reuse it instead of force-killing.
Use a different port only when intentionally running an isolated second server.

The server runs startup probes automatically. If any fail, it prints
remediation hints and exits. Probes check:

- **http-path**: Must start and end with `/` (e.g., `/mcp/`)
- **port**: Must be bindable (not in use, not privileged without root)
- **storage**: Directory must exist and be writable
- **database**: URL must be valid and database reachable
- **sqlite-integrity**: `PRAGMA quick_check` must pass

## 3. Keyboard Controls

### Global (always active)

| Key | Action | Notes |
|-----|--------|-------|
| `1`-`9` | Jump to screens 1-9 | Suppressed during text input |
| `0` | Jump to screen 10 | Projects screen |
| `! @ # $ % ^` | Jump to screens 11-16 | Contacts, Explorer, Analytics, Attachments, Archive Browser, ATC |
| `Tab` / `Shift+Tab` | Next/previous screen | Cycles through all 16 screens; while a field, form, or dialog takes text, Tab moves within it |
| `Ctrl+P` | Command palette | Always available outside text-entry conflicts |
| `:` | Command palette | Suppressed during text input |
| `/` | Screen filter, else global search | Screens with their own filter or search bar open it; the others open Search with query focus |
| `.` | Contextual action menu | Uses focused row/entity actions |
| `Ctrl+N` | Open compose overlay | Global compose panel |
| `Ctrl+Y` | Toggle toast focus mode | Enter toast navigation/dismiss mode |
| `Ctrl+T` / `Shift+T` | Cycle theme | Shows toast confirmation with theme name |
| `Ctrl+E` | Export menu | Snapshot/export overlay |
| `m` | Toggle MCP/API base path | Restarts listener on `/mcp/` or `/api/` |
| `?` | Toggle help overlay | Includes screen and global keymaps |
| `q` | Quit | Immediate when not blocked by overlays |
| `Esc` | Dismiss overlay / close toast focus | Also used for quit-confirm flow |

### Screen-Specific

Each screen has its own keybindings shown in the bottom hint bar and
accessible via `?`. Common patterns:

- `j`/`k` or `Up`/`Down` — Navigate rows
- `Space`/`v`/`A`/`C` — Toggle/extend/select-all/clear multi-select (batch-capable screens)
- `Ctrl+S`/`Ctrl+L` — Save/load filter presets (Messages, Reservations, Timeline)
- `Enter` — Inspect/open selected item (screen-dependent deep links)
- `.` — Open contextual action menu on focused row

Action-menu writes run the same tools agents call, on the agent's behalf, and
toast what they did or why the tool refused. They never count as the agent's
own activity, so clearing a dead agent's lock does not make it look alive.
Reservations: Renew (+30 min) and Release act for the holder; Force-release
acts as `HumanOverseer`, keeps the tool's staleness check (an active holder is
refused), and tells the holder. Contacts: Approve, Deny and Block answer for
the recipient (Deny leaves the requester blocked). Messages: Acknowledge and
Mark read apply for every recipient.

### 3.1 Command Palette Usage

Use the palette (`Ctrl+P` or `:`) for fast, low-friction control:

1. Open palette and type fuzzy text (screen/tool/agent/project/thread/reservation).
2. Use arrow keys + `Enter` to execute actions.
3. Prefer palette when direct jump keys are ambiguous (especially screens 11-16).
4. Use palette for transport/layout/macro actions to keep workflows deterministic.

### 3.2 Toast Focus Mode

Enter toast focus mode with `Ctrl+Y` when multiple notifications are active.

| Key | Action |
|-----|--------|
| `j`/`Down` | Next toast |
| `k`/`Up` | Previous toast |
| `Enter` | Dismiss focused toast |
| `m` | Mute/unmute toasts (runtime) |
| `Esc` | Exit toast focus mode |

### 3.3 High-Signal Screen Keys

- Messages / Threads: `Ctrl+X` cuts the selected message and `Ctrl+V` pastes it into the selected thread (Esc cancels); `X` clears the search/filter. Messages: `g` toggles Local/Global inbox mode; `c` opens compose.
- Threads: `e/c` expands/collapses all message cards; `Left/Right` collapses/expands selected branch. `.` → Summarize lists the thread's bullet points and checkbox action items above the conversation (`summarize_thread`, no LLM).
- Agents: `.` opens profile, inbox, reservations, and compose for the selected agent.
- Timeline: `V` cycles Events/Commits/Combined/Log; lowercase `v` toggles visual selection mode.
- Search: `f` focuses facet rail; use `j/k` + `Enter` to cycle scope/sort/field facets. Scope Project narrows messages to the selected result's project and Product to every project in that project's product; the facet names the target.
- Contacts: `n` cycles Table/Graph/Matrix (sender × recipient heatmap of recent message flow); `g` toggles Mermaid panel.
- Reservations: `n` opens create-reservation form. "View reservations" on an agent narrows the table to that agent; `X` shows every agent again.
- ATC: `d` opens decision detail; `r` opens the retention report.

## 4. Screens Reference

| # | Screen       | Purpose                                           |
|---|--------------|---------------------------------------------------|
| 1 | Dashboard    | Event stream, anomaly rail, throughput and triage summary |
| 2 | Messages     | Inbox/outbox triage, presets, compose/reply, detail pane |
| 3 | Threads      | Thread correlation and conversation drill-down |
| 4 | Agents       | Agent roster, activity, unread state, deep links |
| 5 | Search       | Query/facets/results/preview explorer |
| 6 | Reservations | Active/released file reservations, create/release workflows |
| 7 | Tool Metrics | Per-tool latency/error/call-count observability |
| 8 | SystemHealth | Probes, disk/memory, and circuit-breaker state |
| 9 | Timeline     | Events/Commits/Combined/Log chronology + inspector |
| 10 | Projects    | Project inventory, stats, and routing helpers |
| 11 | Contacts    | Contact graph and policy management |
| 12 | Explorer    | Unified mailbox explorer with direction and ack filters |
| 13 | Analytics   | Anomaly feed with confidence and remediation links |
| 14 | Attachments | Attachment inventory, preview, and provenance |
| 15 | Archive Browser | Two-pane Git archive tree + file content preview |
| 16 | ATC | Snapshot-driven control surface, decision detail, and retention report |

### 4.1 Representative Operator Workflows

1. Incident triage from Dashboard:
   `1` → inspect anomaly rail and event log → `Enter` on high-signal event to deep-link Timeline → `9` verify sequence and timestamps.
2. Ack backlog chase:
   `2` Messages with filter/sort + presets → locate `ack_required` high/urgent traffic → pivot to `3` Threads for context → acknowledge via MCP/CLI.
3. Reservation contention diagnosis:
   `6` Reservations to identify conflicting globs/holders → `4` Agents for ownership/activity recency → `11` Contacts if policy/linking blocks direct coordination.
4. Tool latency regression check:
   `7` Tool Metrics to identify slow/failing tools → `8` SystemHealth to check DB/circuit pressure → `13` Analytics for anomaly context → capture diagnostics bundle.
5. Attachment and archive forensics:
   `14` Attachments to locate suspect payloads/messages → `15` Archive Browser for canonical file history → export evidence.

### 4.2 Cross-Project Inbox Usage (Messages)

1. Jump to Messages (`2`) and press `g` to toggle Local vs Global inbox mode.
2. In Global mode, triage by urgency/ack requirements first; then pivot to Threads (`3`) for context.
3. Save high-value filter setups with `Ctrl+S`; restore with `Ctrl+L`.
4. Use `p/P` query presets for rapid rotation between All/Urgent/Ack-focused views.

### 4.3 Advanced Search With Scope Filters

1. Open Search (`5`) and press `/` to focus the query bar.
2. Press `f` to focus the facet rail.
3. Use `j/k` to move between facets and `Enter` to cycle values.
4. Critical facets: Scope (Global/Project/Product), Sort Order (Newest/Oldest/Relevance), Field Scope (Subject/Body/Both), Importance/Ack.
5. Press `r` to reset all facets to defaults when search gets over-constrained.

### 4.4 Archive Browsing in TUI

1. Jump to Archive Browser (`%` / screen 15).
2. Navigate tree with `j/k`; use `Enter` to expand directories or preview files.
3. Use `Tab` to switch between tree and preview panes.
4. Use `Ctrl+D/U` for preview paging and `/` for filename filtering.
5. Use this view for canonical Git-backed evidence when diagnosing message/archive drift.

### 4.5 Human Overseer Message Composition

Use the web overseer form when humans need to redirect active agents quickly:

1. Open `/mail/{project}/overseer/compose`.
2. Select explicit recipients, enter the intervention reason, and write subject/body
   (optionally set `thread_id`).
3. For multiple recipients, confirm the final recipient list before sending.
4. Submit to send a high-importance message as `HumanOverseer`.
5. Agents receive it through normal inbox resources/tools and can reply in-thread.

The overseer route rejects broadcast-style sends and unknown recipients. The
response and structured audit event include the `HumanOverseer` marker, reason,
recipient list, thread id, and contact-policy-bypass flag.

### 4.6 Agent Network Graph Interpretation (Contacts)

1. Open Contacts (`!` / screen 11) and press `n` for Graph mode.
2. In Graph mode, inspect node centrality (high message volume) and dense edge clusters (coordination hotspots).
3. Press `g` to toggle Mermaid panel for textual graph export/inspection.
4. Use this before large multi-agent swarms to identify overloaded communication paths.

## 5. Transport Modes

The server exposes identical tools and resources under two base paths:

| Mode | Base path | Use case                        |
|------|-----------|----------------------------------|
| MCP  | `/mcp/`   | Standard MCP protocol (default)  |
| API  | `/api/`   | Alternative REST-style routing   |

**Switch at runtime:** Press `m` or use the command palette action
"Toggle MCP/API mode". The server restarts its HTTP listener with the
new base path. Active connections are dropped and reconnect
automatically.

**Switch at startup:** `am serve-http --path api` or `HTTP_PATH=/api/`.

## 6. Configuration Reference

All configuration is via environment variables. The `Config::from_env()`
function reads them at startup. A cached singleton (`global_config()`)
is used in hot paths.

### Core

| Variable                | Default          | Description                              |
|-------------------------|------------------|------------------------------------------|
| `APP_ENVIRONMENT`       | `development`    | `development` or `production`            |
| `WORKTREES_ENABLED`     | `false`          | Enable git worktree build slot support   |
| `PROJECT_IDENTITY_MODE` | `dir`            | `dir`, `git_remote`, `git_common_dir`, `git_toplevel` |

### Database

| Variable                       | Default               | Description                      |
|--------------------------------|-----------------------|----------------------------------|
| `DATABASE_URL`                 | `sqlite+aiosqlite:///./storage.sqlite3` | SQLite connection URL (relative to working directory) |
| `DATABASE_POOL_SIZE`           | auto (4-16 by cores)  | Connection pool size             |
| `DATABASE_MAX_OVERFLOW`        | auto (max 32 total; fsqlite writer bound) | Additional overflow connections   |
| `DATABASE_POOL_TIMEOUT`        | `10` (seconds)        | Pool acquisition timeout; values of 1000 or more are read as milliseconds |
| `AM_CACHE_PROFILE`             | `balanced`            | Cache budget preset: `conservative`, `balanced`, or `high-memory` |
| `DATABASE_CACHE_BUDGET_KB`     | profile-derived `524288` | Total SQLite page-cache budget across pooled connections, clamped to 16 MiB..4 GiB |
| `AM_READ_CACHE_ENTRIES_PER_CATEGORY` | profile-derived `16384` | Per-category read-cache entry cap, clamped to 1,024..1,048,576 |
| `INTEGRITY_CHECK_ON_STARTUP`   | `true`                | Run the boot-time `PRAGMA quick_check`; `false` skips only this probe, leaving the background guard enabled |
| `INTEGRITY_GUARD_ENABLED`      | `true`                | Enable periodic integrity checks, automatic backups and database maintenance; `false` stops that worker |
| `INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS` | `300`       | Background quick-check cadence and delay before the first cycle when startup checking is skipped (minimum 1 second) |
| `INTEGRITY_CHECK_INTERVAL_HOURS` | `1`                | Periodic full integrity-check cadence (`0` disables scheduled full checks, leaving quick checks enabled) |
| `DB_MAINTENANCE_ENABLED`       | `true`                | Enable checkpoint/ANALYZE/VACUUM/journal-size maintenance inside the guard; `false` leaves checks and backups enabled |

Skipping startup checking leaves the critical integrity verdict yellow until a
full background check succeeds. Health names `INTEGRITY_CHECK_ON_STARTUP=false`
and the first cycle's scheduled time, or reports that no running worker has
published a schedule. Failed checks remain red. Changes to these settings
require restarting the server; `INTEGRITY_GUARD_ENABLED=false` also disables
automatic backup refresh and K4 maintenance, even if maintenance is enabled.

### HTTP Server

| Variable                              | Default      | Description                    |
|---------------------------------------|--------------|--------------------------------|
| `HTTP_HOST`                           | `127.0.0.1`  | Bind address                   |
| `HTTP_PORT`                           | `8765`        | Bind port                      |
| `HTTP_PATH`                           | `/mcp/`       | Base path                      |
| `HTTP_BEARER_TOKEN`                   | (none)        | Bearer auth token              |
| `HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED`| `false`       | Skip auth for 127.0.0.1       |
| `HTTP_ALLOWED_HOSTS`                  | (none)        | Comma-separated extra `Host:` header values the listener accepts (additive to the bind host, its loopback variant, and `localhost`). Needed to reach `/mail` via a hostname or reverse proxy without an HTTP 421. Same as repeatable `serve-http --allowed-host`. |

### Storage

| Variable             | Default                  | Description                   |
|----------------------|--------------------------|-------------------------------|
| `STORAGE_ROOT`       | XDG-aware (see README)   | Archive root directory (see Canonical File Layout in README) |
| `GIT_AUTHOR_NAME`    | `mcp-agent-mail`         | Git commit author name        |
| `GIT_AUTHOR_EMAIL`   | `mail@agent.local`       | Git commit author email       |

### Monitoring

| Variable                        | Default | Description                        |
|---------------------------------|---------|------------------------------------|
| `DISK_SPACE_MONITOR_ENABLED`    | `true`  | Enable disk space monitoring       |
| `DISK_SPACE_WARNING_MB`         | `500`   | Warning threshold (MB)             |
| `DISK_SPACE_CRITICAL_MB`        | `100`   | Critical threshold (MB)            |
| `DISK_SPACE_FATAL_MB`           | `10`    | Fatal threshold (MB)               |
| `MEMORY_WARNING_MB`             | `2048`  | RSS warning threshold (MB)         |
| `MEMORY_CRITICAL_MB`            | `4096`  | RSS critical threshold (MB)        |
| `MEMORY_FATAL_MB`               | `8192`  | RSS fatal threshold (MB)           |
| `AM_HEALTH_SWEEP_ENABLED`       | `true`  | Enable periodic read-only git ref-integrity sweeps |
| `AM_HEALTH_SWEEP_INTERVAL_SEC`  | `900`   | Seconds between git ref-integrity sweep cycles |
| `AM_HEALTH_SWEEP_BATCH`         | `5`     | Registered projects checked per sweep cycle |

### Worker Thread Stacks

A stack overflow is **not recoverable** in Rust: the runtime prints
`fatal runtime error: stack overflow` and aborts the process. It cannot be
caught, and every other thread's in-flight work dies with it. Rust gives
spawned threads a 2 MiB stack by default while the main thread inherits the
process rlimit (usually 8 MiB), which is how GH#202 aborted the daemon — the
`am-archive-read` worker ran the archive reconstruction/salvage path on 2 MiB
at production scale.

Every worker thread this project spawns is therefore given an explicit 32 MiB
stack from a single shared policy, rather than sizing only the threads that
look deep. Thread stacks are reserved address space committed lazily per page,
so an untouched 32 MiB stack costs approximately zero resident memory; the
whole fleet of workers reserves well under a gigabyte of a 128 TiB address
space. Leaving these at their defaults is correct for essentially all
deployments.

| Variable                                     | Default | Description                          |
|----------------------------------------------|---------|--------------------------------------|
| `MCP_AGENT_MAIL_WORKER_STACK_MB`             | `32`    | Stack (MiB) for every spawned worker thread, clamped to 8..512. A value below the floor is clamped up rather than honored, so the GH#202 abort cannot be reintroduced by a stray small setting. |
| `MCP_AGENT_MAIL_READ_SNAPSHOT_STACK_MB`      | —       | Legacy alias for the above, honored so existing GH#202 workarounds keep working. Prefer the new name. |
| `MCP_AGENT_MAIL_READ_SNAPSHOT_EXACT_AUDIT_MS`| `1000`  | Interval between exact (content-hash) generation audits, capped at 30s |

`RUST_MIN_STACK` is also honored: the worker stack is the larger of the
configured value and `RUST_MIN_STACK`. `Builder::stack_size` normally overrides
`RUST_MIN_STACK` in std, so this is folded in deliberately — an operator who
already raised it as a GH#202 workaround keeps that headroom instead of being
silently lowered to the built-in default.

Note this bounds *deep* recursion, not *unbounded* recursion. A call chain that
recurses proportionally to mailbox or archive size would still exhaust any
fixed stack; that has to be fixed in the recursion itself.

### TUI

| Variable               | Default   | Description                          |
|------------------------|-----------|--------------------------------------|
| `TUI_ENABLED`          | `true`    | Enable interactive TUI               |
| `TUI_DOCK_POSITION`    | `right`   | Dock position (`top`, `bottom`, `left`, `right`) |
| `TUI_DOCK_RATIO_PERCENT` | `40`   | Dock size as % of terminal           |
| `TUI_DOCK_VISIBLE`     | `true`    | Show dock on startup                 |
| `TUI_HIGH_CONTRAST`    | `false`   | High-contrast accessibility mode     |
| `TUI_KEY_HINTS`        | `true`    | Show key hints in status bar         |
| `TUI_REDUCED_MOTION`   | `false`   | Accessibility reduced-motion mode    |
| `TUI_SCREEN_READER`    | `false`   | Screen-reader-friendly rendering hints |
| `TUI_KEYMAP_PROFILE`   | `default` | Keymap profile (`default`/`vim`/`emacs`/`minimal`/`custom`) |
| `TUI_ACTIVE_PRESET`    | `default` | Active keymap preset name            |
| `AM_TUI_THEME`         | `default` | Theme override (`default`, `solarized`, `dracula`, `nord`, `gruvbox`, `frankenstein`) |
| `AM_TUI_DEBUG`         | `false`   | Enable TUI debug behaviors           |
| `AM_TUI_EFFECTS`       | `true`    | Enable TUI visual effects            |
| `AM_TUI_AMBIENT`       | `subtle`  | Ambient rendering mode (`off`/`subtle`/`full`) |
| `AM_TUI_COACH_HINTS_ENABLED` | `true` | Enable contextual coach-hint toasts |
| `AM_TUI_TOAST_ENABLED` | `true`    | Enable toast notifications           |
| `AM_TUI_TOAST_SEVERITY` | `info`   | Toast severity floor (`info`/`warning`/`error`/`off`) |
| `AM_TUI_TOAST_POSITION` | `top-right` | Toast stack position              |
| `AM_TUI_TOAST_MAX_VISIBLE` | `3`   | Max visible toasts (1-10 clamp)     |
| `AM_TUI_TOAST_INFO_DISMISS_SECS` | `5` | Info toast timeout (seconds)   |
| `AM_TUI_TOAST_WARN_DISMISS_SECS` | `8` | Warning toast timeout (seconds) |
| `AM_TUI_TOAST_ERROR_DISMISS_SECS` | `15` | Error toast timeout (seconds) |
| `AM_TUI_THREAD_PAGE_SIZE` | `20`   | Threads screen conversation page size |
| `AM_TUI_THREAD_GUIDES` | `rounded` (theme default) | Thread tree guide style (`ascii`/`unicode`/`bold`/`double`/`rounded`) |

### Logging

| Variable                       | Default | Description                        |
|--------------------------------|---------|------------------------------------|
| `LOG_LEVEL`                    | `info`  | Minimum log level                  |
| `LOG_RICH_ENABLED`             | `false` | Colored structured output          |
| `LOG_TOOL_CALLS_ENABLED`       | `false` | Log every tool call                |
| `LOG_TOOL_CALLS_RESULT_MAX_CHARS` | `500` | Truncate tool results in logs     |
| `LOG_JSON_ENABLED`             | `false` | JSON-formatted logs                |

## 7. Troubleshooting

### Port already in use

**Symptom:** Startup probe fails with "Port 8765 is already in use"

**Fix:**
```bash
# Find the process using the port
ss -tlnp | grep 8765
# or
lsof -i :8765

# If it is already Agent Mail, reuse that server.
# Otherwise, start on a different port.
am serve-http --port 9000
```

### Database locked

**Symptom:** `database is locked` errors in logs or tool responses

**Causes:**
1. Another `mcp-agent-mail` process has the database open
2. Pool exhaustion under high load
3. Long-running transaction blocking WAL checkpointing

**Fix:**
```bash
# Check for other processes
pgrep -f mcp-agent-mail

# Increase pool size
DATABASE_POOL_SIZE=50 DATABASE_MAX_OVERFLOW=150 am serve-http

# Check for stuck WAL
sqlite3 "$DATABASE_URL" "PRAGMA wal_checkpoint(TRUNCATE);"
```

### Message archive reconciliation checkpoint unavailable (Windows and Unix)

`message_archive_checkpoint_unavailable` means the reconciler could not use or
publish its scheduling sidecar beside SQLite (`.am-message-reconcile-*.json`,
with a paired `.json.lock`). These scheduling hints do not replace mailbox
records or authorize repair. Successful messaging does not prove checkpoint
persistence, and this warning does not establish message loss.

Use the structured fields to locate the failure before changing storage:

| Field | Interpretation |
|-------|----------------|
| `phase=initialization` | Database/archive binding, path validation, or lock opening/acquisition failed. |
| `phase=restore` | Reading, decoding, validating, or merging saved scheduling hints failed. |
| `phase=publication` | Revalidating the live source or staging, syncing, or publishing updated hints failed. |
| `error_kind`, `raw_os_error` | Rust's classification and the original OS code, when present. |
| `reason` | For filesystem failures, the operation, affected path, and underlying error; component validation also names the exact `symlink_metadata` prefix. |

For Windows `Incorrect function. (os error 1)`, inspect that operation and prefix;
do not infer a directory-flush failure from the code alone. Checkpoint directory
sync runs only on Unix. Genuine lock contention defers the pass; it does not
grant another worker permission to publish. Do not remove an active lock or
disable link checks to silence a warning.

Reconciliation can continue in memory while persistence is unavailable. Failed
publication retains unsaved work for later passes; failure before replacement
leaves the prior checkpoint intact. After restart, valid durable hints are
replayed, or scanning starts without them. Every restored ID is checked against
the current source. Collect the complete event, version, platform, and affected
filesystem when reporting a repeated failure.

For **native Windows** qualification, run in PowerShell from the repository root
with the pinned Rust toolchain and permission to create test symlinks:

```powershell
$probe = Join-Path $env:TEMP ("am-checkpoint-" + [guid]::NewGuid())
python scripts/ci/checkpoint_path_probe.py --repo . --output $probe
cargo test --locked -p mcp-agent-mail-storage --no-default-features --features portable --lib path_prefix_tests:: -- --test-threads=1 --nocapture
cargo test --locked -p mcp-agent-mail-storage --no-default-features --features portable --lib recovery::message_reconcile::database::checkpoint::tests:: -- --test-threads=1 --nocapture
```

The probe diagnoses production path validation; Cargo tests cover checkpoint
lifecycle, restart, contention, and unsafe paths. Record results and OS: Linux,
cross-compiles, Wine, and unexecuted tests do not establish a native Windows pass.

### Authentication failures

**Symptom:** Tool calls return 401 Unauthorized

**Fix:**
1. Verify token is set: `echo $HTTP_BEARER_TOKEN`
2. Check env file: `cat ${XDG_CONFIG_HOME:-~/.config}/mcp-agent-mail/config.env` (or legacy `~/.mcp_agent_mail/.env`)
3. For local dev, use `--no-auth` or set `HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED=true`

### SQLite corruption

**Symptom:** `PRAGMA integrity_check` fails at startup

**Fix:**
```bash
# Run integrity check manually
sqlite3 /path/to/storage.sqlite3 "PRAGMA integrity_check;"

# If corrupt, rebuild from archive (the archive is the source of truth):
# 1. Back up the corrupt database
cp storage.sqlite3 storage.sqlite3.corrupt

# 2. Quarantine the broken file (non-destructive)
mv storage.sqlite3 "storage.sqlite3.corrupt.$(date +%Y%m%d_%H%M%S)"

# 3. Restart — the server will create a fresh database
am serve-http
```

See also: [RECOVERY_RUNBOOK.md](RECOVERY_RUNBOOK.md)

### No events appearing in Dashboard

**Symptom:** Dashboard shows no events or stale data

**Causes:**
1. Server not receiving requests (check port/path)
2. Poller not running (TUI disabled or crashed)
3. Event buffer overflow under extreme load

**Fix:**
1. Verify the server is reachable: `curl -s http://127.0.0.1:8765/mcp/`
2. Switch to System Health screen (`8`) to check connection probes
3. Press `r` to force refresh

### Transport mode switch fails

**Symptom:** Pressing `m` shows toast but server doesn't respond on new path

**Fix:**
1. Check logs for bind errors
2. The old port/path is released and the new one is bound. If the new path
   is invalid, the server falls back to the previous path.
3. Restart with the desired path: `am serve-http --path api`

### High memory usage

**Symptom:** RSS exceeds warning thresholds (visible in System Health screen)

**Fix:**
```bash
# Check current RSS
grep VmRSS /proc/$(pgrep -f mcp-agent-mail)/status

# Reduce pool sizes
DATABASE_POOL_SIZE=10 DATABASE_MAX_OVERFLOW=20 am serve-http

# Reduce event buffer capacity (in-memory event ring)
# Check memory pressure on System Health screen (8)
```

### Capacity governor warnings

**Symptom:** `am robot health` shows the `backpressure` probe as `yellow` or
`red`, with a detail like `decision=defer`, `decision=downgrade`, or
`decision=shed`.

**Model:** The governor combines DB pool pressure, WBQ depth, commit-coalescer
depth, queue wait p95, disk pressure, and RSS pressure. Missing or stale
disk/RSS samples are ignored so the system falls back to the older static
queue/pool behavior instead of pinning itself in a stale overload state.

**Policy:** Coordination-critical mutations such as `send_message`,
reservations, acknowledgements, contacts writes, and build-slot writes remain
accepted. Low-priority read paths such as search, summarization, `whois`,
`list_contacts`, and product-bus reads are the only shedable class.

**Fix:**
```bash
# Inspect the decision and raw signals.
AM_INTERFACE_MODE=cli am robot health --format json

# Confirm queue and storage pressure.
AM_INTERFACE_MODE=cli am robot metrics --format json

# Enforce shedding only after confirming callers can tolerate retries.
BACKPRESSURE_SHEDDING_ENABLED=true am serve-http
```

Leave `BACKPRESSURE_SHEDDING_ENABLED=false` for shadow mode. In shadow mode the
probe still reports the admission recommendation, but dispatch does not reject
shedable reads.

### Adaptive archive commit coalescing

**Symptom:** Archive commits lag during bursts, or Git churn is too high when
disk pressure is elevated.

**Model:** The commit coalescer now computes a recommended flush window from
per-repo depth, global pending commit requests, disk pressure, and the operator
latency budget. By default this is shadow-only: workers record the recommended
target window, the effective window, batching ratio, and max archive lag while
continuing to use the static `AM_ARCHIVE_BATCH_MS` cadence.

**Fix:**
```bash
# Inspect queue health and storage latency.
AM_INTERFACE_MODE=cli am robot metrics --format json

# Tune the latency budget while staying in shadow mode.
AM_COALESCER_TARGET_ARCHIVE_LAG_MS=1000 am serve-http

# Enable adaptive worker cadence after confirming operators tolerate the lag.
AM_COALESCER_ADAPTIVE_FLUSH_ENABLED=true \
  AM_COALESCER_TARGET_ARCHIVE_LAG_MS=1000 \
  am serve-http
```

The adaptive window is clamped to 5-5000 ms. `flush_sync`, graceful shutdown,
and explicit flushes still bypass the timed window and drain queued work before
returning or timing out.

### Git index.lock contention

**Symptom:** `index.lock` errors in logs during high-throughput commits

The commit coalescer retries with jittered exponential backoff (up to 7
attempts) and removes stale locks older than 60 seconds as a last resort.

**Fix:**
```bash
# Check for stale locks (adjust path to your STORAGE_ROOT)
find "${STORAGE_ROOT:-${XDG_DATA_HOME:-~/.local/share}/mcp-agent-mail/git_mailbox_repo}" -name "index.lock" -ls

# If the owning process is dead, quarantine the stale lock:
SROOT="${STORAGE_ROOT:-${XDG_DATA_HOME:-~/.local/share}/mcp-agent-mail/git_mailbox_repo}"
mv "$SROOT/projects/<slug>/.git/index.lock" \
   "$SROOT/projects/<slug>/.git/index.lock.stale"
```

### Disk space warnings

**Symptom:** Yellow/red disk indicators in System Health screen

**Fix:**
```bash
# Check disk usage (adjust path to your STORAGE_ROOT)
du -sh "${STORAGE_ROOT:-${XDG_DATA_HOME:-~/.local/share}/mcp-agent-mail/git_mailbox_repo}/"

# Inventory proof artifacts before cleanup
am doctor artifacts --json | jq '{totals, disk, largest_roots, warnings}'

# Archive reviewed artifacts manually; am doctor artifacts never deletes
tar -C <parent> -czf /tmp/<root>.tgz <root>
mkdir -p <storage-root>/doctor/archive-quarantine/manual
mv <reviewed-stale-root> <storage-root>/doctor/archive-quarantine/manual/

# Adjust thresholds
DISK_SPACE_WARNING_MB=200 DISK_SPACE_CRITICAL_MB=50 am serve-http
```

`am doctor artifacts` is the safe retention governor for proof artifacts:
it reports repo test/perf/e2e roots, CLI failure artifacts, refactor ledgers,
doctor reports, forensic bundles, quarantine roots, recovery backups, and
per-project attachment roots. The command is read-only. It includes retention
classes, byte/file totals, the largest exact roots, disk pressure state, and
manual remediation guidance. Cleanup remains an operator action: archive or
quarantine reviewed evidence only after preserving anything needed for a
postmortem, regression proof, release gate, or user-facing support thread.

### Deployment Validation (`verify-live`)

Use native verify-live for operator checks and release gates:

```bash
# Create bundle artifact (local pre-flight input)
am share export -o /tmp/agent-mail-bundle --no-zip

# Verify deployed host against the local bundle
am share deploy verify-live https://example.github.io/agent-mail \
  --bundle /tmp/agent-mail-bundle \
  --json > /tmp/verify-live.json

# Fast triage view
jq '{verdict, summary, remote_checks: [.stages.remote.checks[] | {id, severity, passed, message}]}' /tmp/verify-live.json
```

Cloudflare Pages deployment path (native artifacts + verification):

```bash
# Generate deployment tooling files, including Cloudflare workflow + wrangler template.
# They land at the root of the git repo that contains the bundle (else the
# nearest project-marker root, else the bundle's parent directory), so keep
# the bundle inside the site repository you deploy from.
am share deploy tooling ~/site-repo/agent-mail-bundle

# Expected Cloudflare artifacts (repo root, beside the bundle)
ls ~/site-repo/.github/workflows/deploy-cf-pages.yml
ls ~/site-repo/wrangler.toml.template

# Verify a Cloudflare Pages host against the same bundle
am share deploy verify-live https://<project>.pages.dev \
  --bundle /tmp/agent-mail-bundle \
  --json > /tmp/verify-live-cf.json
```

Interpretation:
- Exit `0`: pass, or warning-only in non-strict mode.
- Exit `1`: at least one error check failed, or warning-only with `--strict`.
- Stage-level details and per-check messages are in the JSON report.

Compatibility-only wrapper behavior:
- Generated `scripts/validate_deploy.sh <bundle_dir>` can check local bundle structure when `am` is unavailable.
- Supply a deployment URL only when `am` is on `PATH`. For CI and existing exported tooling, use `am share deploy verify-live` directly.

### Troubleshooting Suite Map (Use Before Escalation)

Search V3-specific steady-state procedures live in:
`docs/RUNBOOK-search-v3-migration.md#steady-state-operations-post-cutover`.

| Symptom / Concern | Run This Suite | Expected Artifact Root |
|-------------------|----------------|------------------------|
| MCP/API mode drift or deny behavior mismatch | `am e2e run --project . dual_mode` | `tests/artifacts/dual_mode/<timestamp>/` |
| TUI startup/bootstrap/token-redaction regressions | `am e2e run --project . tui_startup` | `tests/artifacts/tui_startup/<timestamp>/` |
| Search V3 relevance/latency/resilience drift | `am e2e run --project . search_v3_stdio search_v3_http search_v3_resilience search_v3_load_concurrency` | `tests/artifacts/search_v3_*/<timestamp>/` |
| Browser/WASM state-sync poll+ingress contract regressions | `am e2e run --project . tui_wasm` | `tests/artifacts/tui_wasm/<timestamp>/` |
| Accessibility keyboard/contrast/reduced-motion regressions | `am e2e run --project . tui_a11y` | `tests/artifacts/tui_a11y/<timestamp>/` |
| TUI resize/reflow/screen rendering regressions | `am e2e run --project . tui_compat_matrix` | `tests/artifacts/tui_compat_matrix/<timestamp>/` |
| Explorer/analytics/widgets interaction regressions | `am e2e run --project . tui_interactions` | `tests/artifacts/tui_interactions/<timestamp>/` |
| Web UI route/action parity issues | `am e2e run --project . mail_ui` | `tests/artifacts/mail_ui/<timestamp>/` |
| Artifact bundle schema/manifest failures | `am e2e run --project . artifacts_schema` | `tests/artifacts/artifacts_schema/<timestamp>/` |
| Static export routing/search/hash parity | `am e2e run --project . share` | `tests/artifacts/share/<timestamp>/` |
| Verify-live exit-code/severity/compatibility regressions | `am e2e run --project . share_verify_live` | `tests/artifacts/share_verify_live/<timestamp>/` |
| Search V3 stale/missing evidence detection | `scripts/search_v3_evidence_freshness_check.sh --strict --output tests/artifacts/search_v3_freshness/latest.json` | `tests/artifacts/search_v3_freshness/latest.json` |

For any failing suite, validate forensic bundle structure:

```bash
source scripts/e2e_lib.sh
e2e_validate_bundle_tree tests/artifacts
```

Compatibility fallback for native-regression emergencies:
`AM_E2E_FORCE_LEGACY=1 ./scripts/e2e_test.sh <suite>`

### Structured Diagnostics Pointers (Phase 5)

| Suite | Primary Diagnostics File |
|-------|---------------------------|
| `search_v3_stdio` | `tests/artifacts/search_v3_stdio/<timestamp>/search_v3/summaries/suite_summary.json` |
| `search_v3_http` | `tests/artifacts/search_v3_http/<timestamp>/search_v3/summaries/suite_summary.json` |
| `search_v3_resilience` | `tests/artifacts/search_v3_resilience/<timestamp>/search_v3/summaries/suite_summary.json` |
| `search_v3_load_concurrency` | `tests/artifacts/search_v3_load_concurrency/<timestamp>/search_v3/summaries/suite_summary.json` |
| `search_v3_freshness_check` | `tests/artifacts/search_v3_freshness/latest.json` |
| `tui_wasm` | `tests/artifacts/tui_wasm/<timestamp>/diagnostics/wasm_scenarios.jsonl` |
| `tui_interaction` | `tests/artifacts/tui_interaction/<timestamp>/diagnostics/pty_scenarios.jsonl` |
| `tui_interactions` | `tests/artifacts/tui_interactions/<timestamp>/diagnostics/pty_scenarios.jsonl` |
| `t16_perf_gate` | `tests/artifacts/t16_perf_gate/<timestamp>/diagnostics/perf_gate_scenarios.jsonl` |

## 8. Diagnostics Collection

When reporting issues, collect the following:

```bash
# 1. Server version and build info
cargo run -p mcp-agent-mail -- --version

# 2. Configuration dump (sanitized — no tokens)
env | grep -E '^(HTTP_|DATABASE_|STORAGE_|TUI_|LOG_|DISK_|MEMORY_)' | sed 's/TOKEN=.*/TOKEN=***/'

# 3. Database health
sqlite3 /path/to/storage.sqlite3 "PRAGMA integrity_check; PRAGMA journal_mode; PRAGMA wal_checkpoint;"

# 4. Process stats
ps aux | grep mcp-agent-mail
cat /proc/$(pgrep -f mcp-agent-mail)/status | grep -E 'VmRSS|VmSize|Threads'

# 5. Disk usage (adjust path to your STORAGE_ROOT)
SROOT="${STORAGE_ROOT:-${XDG_DATA_HOME:-~/.local/share}/mcp-agent-mail/git_mailbox_repo}"
du -sh "$SROOT/"
df -h "$SROOT/"

# 6. MCP resource snapshots (if server is running)
curl -s http://127.0.0.1:8765/mcp/ -H "Authorization: Bearer $HTTP_BEARER_TOKEN" \
  -d '{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"resource://tooling/diagnostics"}}'

# 7. Recent logs
# If LOG_JSON_ENABLED=true, logs are structured and can be filtered with jq
```

### One-Command CI Artifact Retrieval + Unpack (Failing Run)

From the repository root, this command downloads the latest failed CI run
artifacts, unpacks them, and validates all discovered `bundle.json` files:

```bash
RUN_ID="$(gh run list --workflow ci.yml --status failure --limit 1 --json databaseId -q '.[0].databaseId')" && \
OUT_DIR="/tmp/am-ci-artifacts-${RUN_ID}" && \
mkdir -p "${OUT_DIR}" && \
gh run download "${RUN_ID}" -D "${OUT_DIR}" && \
bash -lc 'source scripts/e2e_lib.sh; e2e_validate_bundle_tree "'"${OUT_DIR}"'"'
```

Manual equivalent (specific run ID):

```bash
RUN_ID=<run-id>
OUT_DIR="/tmp/am-ci-artifacts-${RUN_ID}"
gh run download "${RUN_ID}" -D "${OUT_DIR}"
source scripts/e2e_lib.sh
e2e_validate_bundle_tree "${OUT_DIR}"
```

### MCP Diagnostic Resources

These resources are available via MCP `resources/read`:

| URI                                 | Content                                    |
|-------------------------------------|--------------------------------------------|
| `resource://tooling/diagnostics`    | Full diagnostic report (health, metrics)   |
| `resource://tooling/metrics`        | Per-tool call counts and latencies         |
| `resource://tooling/locks`          | Active lock state and contention info      |
| `resource://tooling/directory`      | Available tools by cluster                 |
| `resource://projects`               | All registered projects                    |
| `resource://agents/{slug}`          | Agents for a project                       |
| `resource://file_reservations/{slug}` | Active file reservations                 |

## 9. Themes

Five built-in themes are available, cycled with `Shift+T`:

1. **Cyberpunk Aurora** — Neon accents on dark background
2. **Darcula** — IntelliJ-style dark theme
3. **Lumen Light** — Light theme for bright environments
4. **Nordic Frost** — Cool blue tones
5. **High Contrast** — Maximum readability (also via `TUI_HIGH_CONTRAST=true`)

Theme selection is not persisted across restarts. Set
`CONSOLE_THEME=<name>` for a default preference.

## 10. Launch Safety Checklist

Run this before declaring a rollout candidate:

1. Security/auth:
   confirm expected auth mode (`HTTP_BEARER_TOKEN` configured unless explicitly local-only), and verify unauthorized requests are denied when auth is on.
2. Accessibility:
   verify `TUI_HIGH_CONTRAST=true` readability and key workflows (`Dashboard`, `Messages`, `Reservations`, `SystemHealth`) with keyboard-only navigation.
3. Reliability:
   run critical suites from Section 7 and keep artifact bundles for review.
4. Parity:
   verify no regressions on active parity tracks (`mail_ui`, `dual_mode`, export/share suites).
5. Rollback readiness:
   confirm fallback launch command and prior known-good commit are recorded in incident notes before go/no-go.

## 11. Deterministic Showcase Demo

Use this when you need a reproducible handoff bundle that demonstrates startup,
search/explorer, analytics/widgets, security/redaction, macro workflows/playback,
and cross-terminal compatibility in one run.

### Run

```bash
# Native standard suite path:
am e2e run --project . tui_startup

# Showcase compatibility path (includes --showcase staging extras):
bash scripts/e2e_tui_startup.sh --showcase
```

Optional deterministic overrides:

```bash
AM_TUI_SHOWCASE_SEED=20260211 \
AM_TUI_SHOWCASE_TIMESTAMP=20260211_120000 \
bash scripts/e2e_tui_startup.sh --showcase
```

### Stage Contract (Reset/Setup/Teardown Included)

1. Reset/setup captures deterministic env and creates `tests/artifacts/tui_showcase/<timestamp>/showcase/`.
2. Suite stages run and validate expected artifacts:
   `tui_startup`, `search_cockpit`, `tui_interactions`, `security_privacy`,
   `macros`, `tui_compat_matrix`.
3. Macro playback forensics stage runs:
   `rch exec -- cargo test -p mcp-agent-mail-server operator_macro_record_save_load_replay_forensics -- --nocapture`.
4. Teardown writes handoff metadata without deleting artifacts.

### Handoff Artifacts

| Artifact | Path |
|----------|------|
| Showcase manifest | `tests/artifacts/tui_showcase/<timestamp>/showcase/manifest.json` |
| Stage index (suite + rc + log) | `tests/artifacts/tui_showcase/<timestamp>/showcase/index.tsv` |
| Deterministic replay command | `tests/artifacts/tui_showcase/<timestamp>/showcase/repro_command.txt` |
| Explorer/analytics/widgets trace | `tests/artifacts/tui_interactions/<timestamp>/trace/analytics_widgets_timeline.tsv` |
| Security/redaction evidence | `tests/artifacts/security_privacy/<timestamp>/case_06_hostile_md.txt`, `tests/artifacts/security_privacy/<timestamp>/case_09_secret_body.txt` |
| Cross-terminal profile matrix | `tests/artifacts/tui_compat_matrix/<timestamp>/profiles/tmux_screen_resize_matrix/layout_trace.tsv` |
| Macro playback forensic report | `tests/artifacts/tui/macro_replay/*_record_save_load_replay/report.json` |

### Demo Failure Recovery Appendix

| Failure | Recovery Command |
|---------|------------------|
| Missing `pyte` for PTY render emulation | `python3 -m pip install --user pyte` |
| Missing shell tools (`expect`, `tmux`, `script`) | Install required packages, then re-run showcase command. |
| A specific suite fails and you need focused rerun | `AM_TUI_SHOWCASE_SUITES=tui_interactions bash scripts/e2e_tui_startup.sh --showcase` |
| Macro playback forensic step fails | `rch exec -- cargo test -p mcp-agent-mail-server operator_macro_record_save_load_replay_forensics -- --nocapture` |
| `tui_wasm` records `RCH_REMOTE_DEP_MISMATCH` skips | `rch workers probe --all && rch status && rch queue` then rerun `am e2e run --project . tui_wasm` |
| Artifact path mismatch (wrong timestamp) | `ls -1 tests/artifacts/tui_showcase/ | tail -n 5` then open matching `showcase/index.tsv` |

## 12. Graceful Shutdown

Press `q` to initiate shutdown. The server:

1. Stops accepting new connections
2. Flushes the commit coalescer queue (waits up to 30 seconds)
3. Releases all file reservations held by this process
4. Closes the database pool
5. Exits

For immediate termination, send `SIGTERM` or `SIGINT` (Ctrl+C).

## 13. Health Levels

The System Health screen shows overall health as Green/Yellow/Red:

| Level  | Meaning                              | Action                       |
|--------|--------------------------------------|------------------------------|
| Green  | All systems operational              | None needed                  |
| Yellow | Warning thresholds exceeded          | Monitor closely              |
| Red    | Critical condition detected          | Investigate and remediate    |

At Red level, the server may shed non-essential tools to protect core
operations. Check the System Health screen for specifics.

## 14. Common Operations

### Restart without data loss
```bash
# The commit coalescer flushes on shutdown
# Just stop and start again
q  # or Ctrl+C
am serve-http
```

### Change database location
```bash
DATABASE_URL=sqlite:///path/to/new.sqlite3 am serve-http
```

The three-slash form names an absolute path (`sqlite:///var/lib/am/x.sqlite3` is `/var/lib/am/x.sqlite3`, the same as `sqlite:////var/lib/am/x.sqlite3`). A path relative to the working directory must be spelled that way: `sqlite:///./x.sqlite3` or `sqlite://x.sqlite3`. A missing relative target is never replaced by an absolute file that happens to share the suffix.

### Run in production mode
```bash
APP_ENVIRONMENT=production \
  LOG_LEVEL=warn \
  LOG_JSON_ENABLED=true \
  HTTP_HOST=0.0.0.0 \
  mcp-agent-mail serve --no-tui
```

### Enable rate limiting
```bash
HTTP_RATE_LIMIT_ENABLED=true \
  HTTP_RATE_LIMIT_PER_MINUTE=1000 \
  HTTP_RATE_LIMIT_TOOLS_PER_MINUTE=500 \
  am serve-http
```

### Enable periodic integrity checks
```bash
INTEGRITY_CHECK_ON_STARTUP=true \
  INTEGRITY_CHECK_INTERVAL_HOURS=12 \
  am serve-http
```

---

## Emergency: Roll Back Archive Batch-Write Optimization

Use this when the storage-native batch archive write path regresses edge cases in
production: missing canonical files, archive/DB parity drift after bursts,
unexpected commit-coalescer behavior, or durability concerns after crashes.

### Filesystem Guidance for Archive Perf and Durability

The archive batch path is portable across supported filesystems, but `fsync` cost
and durability semantics are not identical. Use the cross-filesystem probe
before concluding that a regression is universal:

```bash
scripts/bench_archive_fsync_matrix.sh --filesystem ext4-ordered
scripts/bench_archive_fsync_matrix.sh --filesystem btrfs
```

Use these rules when choosing or diagnosing a host filesystem:

- **Prefer ext4 (`data=ordered`) or xfs for lowest archive write latency.**
  These are the reference Linux targets for the `<250ms` batch-100 `p95`
  budget.
- **ext4 (`data=journal`) is supported when stronger journal guarantees matter
  more than latency.** Expect slower burst writes and compare against the
  journal-specific budget rather than the ordered-mode baseline.
- **btrfs is supported but slower.** CoW + metadata updates amplify the batch
  path, so the CI gate allows up to `<500ms` batch-100 `p95` on btrfs. If only
  btrfs regresses, check snapshot churn, compression settings, and other
  metadata-heavy workload interference before rolling back a global archive
  change.
- **APFS is supported with different semantics.** Treat the macOS probe as a
  barrier-style durability signal, not a byte-for-byte match for Linux
  `fdatasync` behavior. Use APFS results to catch macOS-specific regressions,
  not to rewrite Linux budgets.
- **tmpfs is a negative control only.** Use it to separate logic/allocator
  regressions from disk regressions. Never treat tmpfs success as durable
  storage evidence.

Known quirks:

- ext4/xfs typically fail only when the archive path truly regresses.
- btrfs is the most sensitive to metadata churn and background snapshotting.
- APFS can look healthy on latency while still having different flush/barrier
  semantics than Linux; keep manual macOS spot-checks in the release checklist.

If the cross-filesystem matrix shows a regression on only one filesystem, keep
the incident scoped to that filesystem row in `benches/BUDGETS.md` first. If
multiple filesystems fail, treat it as a real archive-path regression and use
the rollback procedure below.

### Current reality

- The archive perf fix shipped in commit `99bc2663` (`fix(archive): batch 100 p95=238ms under budget (br-8qdh0.4)`).
- There is **no** `ARCHIVE_WRITE_MODE=fast|legacy|auto` runtime switch in the
  current codebase.
- Rollback therefore means **reverting the archive perf change and redeploying**
  a build that restores the pre-fix per-message write path.

### Trigger signals

Treat any of these as rollback candidates:

- `am doctor check` reports archive/DB parity drift immediately after a burst write window.
- Operators observe messages acknowledged in the UI but missing from the Git archive.
- `tests/artifacts/perf/archive_batch_*` remain healthy, but real traffic shows
  corruption, crash-recovery drift, or commit-coalescer edge cases that benches
  did not model.
- A crash or forced restart during a burst leaves archive state inconsistent and
  `am doctor repair --dry-run` proposes unexpected message reconstruction.

### Immediate containment

1. Stop promoting new builds that include the archive perf fix.
2. Capture operator evidence before mutation:
```bash
git rev-parse HEAD
am doctor check
am doctor repair --dry-run
```
3. Preserve the active forensic inputs:
   - latest `tests/artifacts/perf/archive_batch_*` artifacts
   - any `am doctor` warning report paths
   - the project slug(s) showing parity drift

### Rollback procedure

1. Move to `main` and fast-forward to the deployed revision:
```bash
git checkout main
git pull --ff-only
```
2. Revert the archive perf change that introduced the batch path:
```bash
git revert --no-edit 99bc2663
```
3. Rebuild and redeploy the reverted revision.
   Use `rch` for the heavy compile path:
```bash
rch exec -- cargo check -p mcp-agent-mail --bench benchmarks
rch exec -- cargo test -p mcp-agent-mail-storage
```
4. Restart the service so writes return to the legacy per-message path:
```bash
q  # or Ctrl+C if running in the foreground
am serve-http
```

### Post-rollback verification

Run the operator checks in this order:

```bash
am doctor check
am doctor repair --dry-run
```

- If `am doctor repair --dry-run` reports only safe hygiene, apply it:
```bash
am doctor repair --yes
```
- If parity still favors the Git archive or SQLite trust is in doubt, escalate to
  archive-first rebuild instead of forcing more in-place writes:
```bash
am doctor reconstruct --dry-run
```

### Re-enable the stress guard before re-promotion

Before allowing a new archive perf candidate back into rollout, rerun the
storage stress and batch benchmark guardrails on the reverted-or-fixed branch:

```bash
rch exec -- cargo test -p mcp-agent-mail-storage --test it stress_pipeline:: -- --nocapture
MCP_AGENT_MAIL_ARCHIVE_PROFILE=1 \
  rch exec -- cargo bench -p mcp-agent-mail --bench benchmarks -- archive_write_batch
```

Expected result:

- storage stress passes without archive/DB divergence
- warm `batch-100` remains within the documented budget envelope in
  `benches/BUDGETS.md`
- no new `am doctor` parity or integrity warnings after restart

### Incident follow-up

After rollback:

1. File or update the incident bead with the trigger symptom, affected project
   slugs, and whether `repair` or `reconstruct` was required.
2. Record the exact reverted commit (`99bc2663`) and the rollback timestamp.
3. Attach the `archive_batch_*` perf artifacts and any `doctor` warning bundle
   paths so the next fix can distinguish a real correctness regression from a
   benchmark-only signal.

### Notes

- Keep follow-up documentation-only commits such as `5912d807`
  (`docs(perf): refresh archive baseline after under-budget fix`) unless you
  specifically need the release branch to present pre-fix benchmark narratives.
- Do not invent a runtime flag during an incident. If a future release adds an
  explicit archive write mode toggle, update this section to prefer the config
  flip over a git revert.

---

## Emergency: Disable ATC Learning

If ATC learning is causing production issues (latency spikes, DB errors, privacy concerns):

### Option A — ENV override (fastest, requires restart)

```bash
ATC_LEARNING_DISABLED=1 am serve-http
```

This overrides `AM_ATC_WRITE_MODE` regardless of its value. All `atc_note_*` calls
become immediate no-ops with zero compute.

### Option B — Kill-switch file (no restart, effective within one ATC tick)

```bash
# Activate — create sentinel file in the storage root
echo "latency spike incident 2026-04-18" > ~/.mcp_agent_mail_git_mailbox_repo/.atc_kill_switch

# Deactivate — remove the file to resume
rm ~/.mcp_agent_mail_git_mailbox_repo/.atc_kill_switch
```

The ATC operator loop checks for this file every tick (~5 seconds) and again before
each action. When present, `atc_write_mode()` returns `Off` regardless of
`AM_ATC_WRITE_MODE`, and actions already decided are stopped as
`suppressed:kill_switch_active` instead of sending mail or releasing reservations.
After the file is removed, a deadlock that ATC still knows about is reported in the
next rounds. ATC forgets a conflict after `AM_ATC_ADVISORY_COOLDOWN_SECS` or four
probe intervals, whichever is longer. It takes no note of conflicts while the file is
there, so a deadlock that arises then is reported only after its agents ask for the
paths again. A stopped reservation release is not repeated:
the reservation ends with its own TTL.

### Verify

```bash
am robot atc --summary-only --format toon | grep kill_switch
```

### Behavior while disabled

- All `atc_note_*` return immediately (no engine lock, no compute, no log)
- State transitions are logged at INFO level when the kill switch activates or deactivates
- When re-enabled, the system resumes insertion without backfilling missed events (gaps are expected and documented in the ledger)

### Related env vars

The complete `AM_ATC_*` surface is registered in `am flags` — run `am config atc`
(or `am flags list --subsystem atc`) for effective values and their sources, and
`am flags explain <VAR>` for accepted values. Defaults and meanings are tabulated
in the README ("Air Traffic Control (ATC) configuration").

| Variable | Values | Default | Purpose |
|---|---|---|---|
| `ATC_LEARNING_DISABLED` | `0`, `1` | `0` | Hard override: forces `AM_ATC_WRITE_MODE=off` and `AM_ATC_ENABLED=false` |
| `AM_ATC_ENABLED` | `true`, `false` | `true` | Master switch; `false` = passive liveness only (no probes/advisories/releases, DB `last_active_ts` heuristics) |
| `AM_ATC_EXECUTOR_MODE` | `shadow`, `dry_run`, `canary`, `live` | `shadow` | Whether decisions become mail / reservation releases |
| `AM_ATC_WRITE_MODE` | `off`, `shadow`, `live` | `off` | Controls the experience write pipeline |
| `AM_ATC_PROBE_INTERVAL_SECS` | integer ≥ 5 | `120` | Operator tick / probe cadence |
| `AM_ATC_ADVISORY_COOLDOWN_SECS` | integer ≥ 10 | `300` | Per-agent advisory cooldown |
| `AM_ATC_SUMMARY_INTERVAL_SECS` | integer ≥ 10 | `300` | Summary log cadence |
| `AM_ATC_SAFE_MODE_RECOVERY_COUNT` | integer ≥ 1 | `20` | Correct predictions to exit safe mode |
| `AM_ATC_EPROCESS_THRESHOLD` | float > 0 | `20` | Calibration alert threshold (enters safe mode) |
| `AM_ATC_CUSUM_THRESHOLD` | float > 0 | `5` | CUSUM change-point threshold |
| `AM_ATC_CUSUM_DELTA` | float > 0 | `0.1` | CUSUM minimum detectable shift |
| `AM_ATC_LEDGER_CAPACITY` | integer ≥ 10 | `1000` | Evidence ledger ring-buffer size |
| `AM_ATC_SUSPICION_K` | float > 0 | `3` | Rhythm-liveness suspicion factor |
| `AM_ATC_EXPERIENCE_MAX_ROWS` | integer (`0` = off) | `50000` | Ceiling on raw experience rows |
| `AM_ATC_RETENTION_SWEEP_INTERVAL_SECS` | integer (`0` = off) | `900` | Seconds between ATC age and row-ceiling sweeps. The append-time ceiling is independent. |
| `AM_ATC_POPULATION_RECENCY_SECS` | integer ≥ 0 | `604800` | Hydration recency window (7 days) |
| `AM_ATC_POPULATION_LIMIT` | `1..=65536` | `4096` | Max agents per population sync |
| `AM_ATC_POLICY_BUNDLE_PATH` | path | unset | Policy bundle JSON overriding the baseline |
| `AM_ATC_CANARY_REPORT_PATH` | path | unset | Exact canary report JSON for robot/TUI (no restart needed) |
| `AM_ATC_CANARY_REPORT_DIR` | path | unset | Directory of `latest_canary_report.json` (no restart needed) |

### ATC observability signals

When ATC learning is enabled, watch these signals together:

- Tracing events: `atc.insert_experience`, `atc.resolve_experience`, `atc.sweep.resolution_window`, `atc.decision`, `atc.shadow.would_insert`, `atc.safe_mode.enter`, `atc.safe_mode.exit`, `atc.kill_switch.change`
- Metrics: experience writes/resolutions, open-experience counts by stratum, resolution-sweep latency, safe-mode transitions, shadow events, derivation errors, kill-switch gauge
- TUI surface: the SystemHealth dashboard includes an `ATC Health` widget summarizing write volume, unresolved strata, sweep p95, kill-switch state, and safe-mode state

Use [`docs/ATC_ALERTS_EXAMPLE.yaml`](ATC_ALERTS_EXAMPLE.yaml) as the baseline alert contract for Prometheus-compatible rules. The file is intentionally small and focuses on operator actionability rather than exhaustive coverage.

### ATC retention

Run `am robot atc --project /absolute/project --format json` and inspect
`privacy.retention_debt` for the local ATC sidecar. The counts span the whole
sidecar. A null inventory means the data could not be read. A null `progress`
means no age sweep has committed yet. Neither indicates zero backlog.

- `stale_open_rows` counts unresolved work at least 7 days old.
  `open_past_terminalization` counts the subset at least 30 days old.
  A sweep expires up to 256 open or executed rows. Planned and dispatched
  rows stay visible because execution is unconfirmed.
- Each sweep examines up to 256 resolved, censored or expired rows in
  resolution order. After 30 days it removes feature detail and free-form
  evidence. The numeric message ID and feedback label still support late
  acknowledgements. `terminal_past_drop` counts rows at least 365 days past
  resolution. The age sweep removes them only after checking the stored rollup.
- `progress.last_success_ts_micros` is the last committed sweep time.
  `more` indicates another terminal batch is pending at the saved cutoff.
  `held_in_pass` counts rows the current or most recently completed pass
  could not summarize. A failed batch rolls back its changes and cursor.
  Check maintenance failures and subsequent sweep timestamps before assuming
  the backlog is clearing.

These are eligibility ages. Sweep cadence, holds and backlog affect actual
residence time. The independent emergency row ceiling can evict earlier.
This job does not prune the operator's evidence JSONL, individual cards or
Git history.

### ATC historical backfill policy

ATC learns only from events observed going forward — there is no backfill of prior messaging history from the Git archive. The archive contains Markdown artifacts and commit metadata, but these lack the feature-vector context (posterior distributions, calibration state, safe-mode flags, timing signals) that live-captured experiences carry, so any reconstructed rows would be systematically lower quality and could bias the learning pipeline. This is an intentional design decision (Option A from br-bn0vb.23). If a future release adds an optional `am atc ingest-archive` tool for exploratory backfill, ingested rows will be tagged `backfilled=true` so policies can down-weight or exclude them.
