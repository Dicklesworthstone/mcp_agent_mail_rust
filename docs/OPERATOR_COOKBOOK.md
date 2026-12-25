# MCP Agent Mail Operator Cookbook

Canonical copy-paste recipes for common operator workflows. Use this when you
need a known-good command sequence quickly; use
[`docs/OPERATOR_RUNBOOK.md`](OPERATOR_RUNBOOK.md) for deeper operational
background and TUI-specific troubleshooting.

> Replace placeholders such as `/abs/path/project`, `BlueLake`, `THREAD_ID`,
> `MESSAGE_ID`, and `age1...` before running anything.
>
> Recipes marked "read-only" inspect state. Recipes marked "stateful" write
> config, register agents, reserve files, send mail, or export bundles.
>
> Use targeted messaging only. `am mail send` requires explicit `--to`
> recipients; broadcast messaging is intentionally unsupported.

### Check the connected build before registering

Treat credentials as private even when both executables say 0.3.41.
After MCP initialization, request `tools/list` and follow each `nextCursor`.
Inspect the entry for the exact operation you intend to call.

| Intended action | Check before sending any credentials or registering |
|---|---|
| Register or update an agent | Inspect `register_agent` → `inputSchema.properties` for `return_registration_token`. Only request suppression if advertised. |
| Allocate a new identity | Check `create_agent_identity` independently. It cannot update an existing agent. |
| Start a session or prepare a thread | Check `macro_start_session` or `macro_prepare_thread` directly. The omission marker lives under `agent`. |
| Rotate or revoke a token | Look up `rotate_agent_token` and `revoke_agent_token` separately. Both require the current credential. Use a private channel. |

Require a boolean option that accepts `false` for the exact operation.
When available, send `return_registration_token: false`. Before displaying
anything, verify that `registration_token_returned` is false and the result
contains no `registration_token`. Allowlist the fields you display. A successful
call can silently ignore an unknown option. If the option is absent, use a
trusted private response channel or decline the call. Disable raw RPC logging.
Check `am agents register --help`, `am agents create --help`,
`am macros start-session --help` and `am macros prepare-thread --help`
separately for `--show-token` before relying on private output defaults.

Probe `resource://agents/<project-slug>?unread=false&format=json` on a populated
roster. A server returning `unread_count` ignored the option. Check
`am inbox-events --help` for `--timeout-seconds` before using it and persist
`next_cursor` only after processing the page. The signed Linux x86-64 GNU
v0.3.41 release ignored `unread=false` and lacked the timeout flag.

Run these checks from the repository against a trusted pair on your PATH.
Each command creates isolated synthetic mailboxes and keeps its raw responses
private. The reports identify the executable by SHA-256. To test a particular
artifact, set `AM_EXPECT_BINARY_SHA256` to the verified digest of that
executable for its invocation. An unsupported operation fails the check.

```bash
python3 -B scripts/check_stdio_mailbox.py --identity "$(command -v mcp-agent-mail)"
python3 -B scripts/check_stdio_mailbox.py --identity "$(command -v mcp-agent-mail)" serve
python3 -B scripts/check_stdio_mailbox.py --identity "$(command -v am)" serve-stdio
```

### Verify notification privacy and background work

On Linux, run the following against the same trusted CLI build. Each run
uses private SQLite and Git stores. The HTTP run binds an authenticated
loopback listener and shuts it down through its own terminal.

```bash
AM_EXPECT_BINARY_SHA256="$am_sha256" python3 -B scripts/check_stdio_mailbox.py --signals "$(command -v am)" serve-stdio
AM_EXPECT_BINARY_SHA256="$am_sha256" python3 -B scripts/check_stdio_mailbox.py --signals "$(command -v am)" serve-http
```

The first five cases check default-off notifications, optional metadata,
debounce and a change of settings on restart. Only To and CC may appear
in public receipts and signal files. Previewing an inbox or reading a
limited page must leave its signal intact. A complete drain clears that
agent's signal without erasing earlier delivery receipts. The existing
`--full` transport checks also run the debounce and receipt privacy case.

The worker case enables the ACK scanner, metrics emitter and reservation
cleanup in private child processes. These workers default to off on both
transports. The probe checks thread counts, actual overdue grants,
conflicting leases, persisted send counts and restart behavior. For stdio,
the escalation case checks quota warnings and uses recorded ACK cutoffs
to verify two complete scans before release and another after recovery.
The HTTP console suppresses tracing, so that case checks persisted effects
only. The final case stages a synthetic pending ACK and omits lease files from a private
copy. It waits through the 30-second grant grace period for idle repair
with destructive retention disabled and ATC in shadow mode. Inspect each
JSON line's `status` and `reason`. Any failed case returns a nonzero exit.

### Preserve a recoverable mailbox

Use a consistent SQLite snapshot of the database resolved from `DATABASE_URL`
and keep the whole archive, including the shared `$STORAGE_ROOT/.git/`.
A project directory alone omits the history shared with other projects.
After pending writes have drained, record the Git commit and inspect its tree.

```bash
# Set STORAGE_ROOT to the archive you intend to inspect.
git -C "${STORAGE_ROOT:?set the archive path}" rev-parse --show-toplevel
git -C "$STORAGE_ROOT" rev-parse HEAD
git -C "$STORAGE_ROOT" ls-tree --name-only HEAD:projects
```

Check that the first result is the intended root. Compare the committed
message IDs against the snapshot. Git can lag successful deliveries, and the
database can live outside this directory. An exact retry against the original
database can reuse a retained idempotency receipt. An archive-only reconstruction
does not recover those receipts. Inspect deliveries and leases before resending.

## 1. Bootstrap a local checkout and inspect setup [read-only]

**Goal:** See what `am setup` would configure before writing any local config.

```bash
cd /abs/path/project
am setup run --dry-run --yes --project-dir "$PWD" --format toon
am setup status --format toon
am setup status --format json
```

**Expected output:** A dry-run summary showing which config files would be
written or skipped, followed by a status report for the detected shell/editor
integration. Status output includes `primary_drift_reason`, `risk`, current and
expected server entries, and a remediation command. Tokens are redacted.

**Troubleshooting:** If the detected host, port, or path are wrong for this
checkout, rerun with `--host`, `--port`, or `--path`. For bearer-header drift,
provide the expected token with `--token` or through `HTTP_BEARER_TOKEN` /
`config.env`. When the dry run looks correct, apply the exact same target with
an explicit fix command:

```bash
am setup run --dry-run --project-dir "$PWD" --format toon
am setup run --yes --project-dir "$PWD" --format toon
```

## 2. Start a local HTTP server on a custom port [stateful]

**Goal:** Bring up a local MCP HTTP server quickly for manual testing.

Terminal A:

```bash
am serve-http --host 127.0.0.1 --port 9000 --no-auth --no-tui
```

Terminal B:

```bash
curl http://127.0.0.1:9000/health
```

**Expected output:** Terminal A stays attached to the server process. Terminal B
returns a health payload or status response proving the server bound to the
requested port.

CLI mail, inbox, agent, contact and reservation commands discover a custom
port when the same mailbox has one exclusive daemon owner and its recorded
listener hint still matches the operating system's listener PID. This needs
the same temporary directory and readable process/listener information.
Dead or ambiguous listeners are not selected. Explicit `AGENT_MAIL_URL`,
`HTTP_HOST` or `HTTP_PORT` settings take precedence over discovery. If that
explicit endpoint fails, the ownership refusal names the verified listener
and an `AGENT_MAIL_URL` override you can use to reach it.

To select the endpoint explicitly across repositories, export
`AGENT_MAIL_URL=http://127.0.0.1:9000/mcp/` in your shell, or set `HTTP_PORT`
in the user configuration file (`$XDG_CONFIG_HOME/mcp-agent-mail/config.env`).
`am config set-port` updates the working-directory `.env`; it does not export
a variable into other shells. Process variables override user configuration,
which overrides the working-directory `.env`.

**Troubleshooting:** If the port is already in use, choose another `--port`
instead of killing the existing server. If you expect auth to be enabled, drop
`--no-auth` and make sure `HTTP_BEARER_TOKEN` resolves from your env file.

For a slow headless start (`--no-tui`), use `LOG_LEVEL=info` in the launching
environment. Look for `startup_phase_started` and `startup_phase_finished`.
The `phase` field identifies the database self-check, listener detection,
backup rotation, individual probes and archive preflight; `duration_us` records
elapsed work. On a large mailbox `database-self-check` takes longest: it checks
a private copy before anything opens the live database. A finish event means the call returned; use the probe report to
determine success. A start with no finish identifies an interrupted or still
running phase. Work deferred during listener handoff has no phase events.

With the TUI enabled, HTTP discovery can succeed while the database is still
starting. If the first `fetch_inbox` fails, inspect `error.data.error` in the
JSON-RPC response. A recoverable `RESOURCE_BUSY` with
`data.reason = "database_initializing"` means the request stopped before
opening the mailbox. Retry the read with a short backoff within the client's
deadline. Keep the last known inbox until a read succeeds. An empty inbox
and a failed read have different meanings.

If `/health` answers 503 with the reason `database_initialization_failed`, the
start was tried and refused, and waiting alone may not end it. `health_check`
names the cause as `mailbox_start`, and refused writes return the same text. Each
write tries the start again, so a cause that goes away needs no restart.

For `DATABASE_POOL_EXHAUSTED`, check `error_detail` before changing the pool
size. The phrase `connection setup started after` means a slot was available.
The first duration measures the wait before setup. Later durations cover
completed stages such as file initialization or the in-memory schema. If
setup consumed most of the deadline, inspect startup logs and run
`am doctor health` against the same mailbox.

If a live CLI operation holds a mailbox activity lock, server startup waits
for its release. The `startup_mailbox_activity_lock_waiting` log names the
startup phase, elapsed wait, and available owner details. A systemd
`Type=notify` service remains activating: periodic `STATUS` and timeout
extensions keep the wait alive without advertising readiness. Startup resumes
when the lock is available; `SIGINT` and `SIGTERM` still stop a standalone
server that is waiting. Inspect a prolonged wait with the read-only
`am doctor locks --json`; do not remove lock files. Invalid lock paths and
filesystem permission failures still fail startup. Skipping the integrity
probe does not bypass the runtime mailbox ownership locks.

For a slow boot-time integrity probe, `INTEGRITY_CHECK_ON_STARTUP=false` skips
only that startup probe. The background guard remains enabled and starts its
first cycle after `INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS` (default 300 seconds,
minimum 1). The integrity verdict stays yellow with the configured skip and
scheduled time until a full check passes; a failed check stays red. The full
check cadence remains `INTEGRITY_CHECK_INTERVAL_HOURS` (default 1; `0` disables
scheduled full checks).

Keep `INTEGRITY_GUARD_ENABLED=true` to retain periodic checks and automatic
backups. Setting it to `false` disables the entire worker, including database
maintenance. To disable only checkpoint/ANALYZE/VACUUM/journal-size maintenance,
use `DB_MAINTENANCE_ENABLED=false`; checks and backups still run. These settings
take effect when the server starts. Existing service overrides remain an
operator decision; inspect them before changing a deployment.

### Inspect a managed service from scripts [read-only]

Use the native service manager for a status report that does not open the
mailbox database or acquire its ownership lock:

```bash
am service status
am service status --json
am service status --json | jq '{service, pid, host, port, port_reachable}'
```

The JSON command emits one object with `schema_version: 1`. `manager` is
`systemd` on Linux or `launchd` on macOS. `service` classifies the manager's
state as `running`, `stopped`, `starting`, `stopping`, `reloading`, `failed`,
`not_loaded`, `not_installed`, or `unknown`; `state` preserves the native state.
`installed` is a boolean when installation is established, otherwise `null`.
`manager_available` distinguishes a usable manager response from an unavailable
user bus, missing command, or failed query. Inspect `error` when state is unknown.
An unavailable manager is never reported as a stopped or absent service.

`pid` comes from the native service manager and is `null` when no positive PID
is known. `host` and `port` come from the generated service configuration;
both remain `null` when its binding cannot be read. `port_reachable` reports a
TCP connection probe, or `null` when the binding is unknown. A reachable port
does not prove that Agent Mail owns the listener or that the mailbox is healthy.
A stopped service can therefore have `port_reachable: true` if another process
owns the port.

A produced report exits successfully even when the service is stopped, missing,
or unknown, so automation should inspect the fields. For example, this requires
both a running supervisor state and a reachable configured port:

```bash
am service status --json | jq -e '.service == "running" and .port_reachable == true'
```

Unsupported platforms and failures to serialize the report remain command
errors. Without `--json`, the existing human-readable status output is retained.

### Verify a mailbox before upgrading [read-only]

Use the installed binary and the same `STORAGE_ROOT` and `DATABASE_URL` as
the service. Stop the service gracefully through its supervisor and prevent
automatic restarts while inspecting or copying the mailbox. Then run:

```bash
am doctor locks --json
am doctor drain --json
am doctor check --json
am doctor archive-verify --json
am doctor backups --json
```

Inspect `safe_to_mutate` in the drain report; its exit code alone does not
prove the owner has stopped. Resolve findings before upgrading. Preserve an
offline copy of the entire storage directory and, if the database lives
elsewhere, its complete database family, including WAL, SHM, engine sidecars,
and recovery artifacts. Keep the old binary and the diagnostic output. Copy
only while all mailbox writers remain stopped; copying the main SQLite file
alone can omit committed WAL data.

There is no required standalone forced-checkpoint command in this procedure.
Do not delete WAL, SHM, certificate, or namespace files to make an upgrade
start. `am doctor check` is verification, not a promise to checkpoint or
migrate. Start the new binary with the same configuration, then repeat the
checks and review startup logs. Preserve the offline copy until verification
passes. A support bundle can retain sanitized diagnostic evidence:

```bash
am doctor support-bundle --output-dir /abs/path/upgrade-evidence --json
```

For GH#357, startup may reconcile archive-ahead state before normal pool
migrations. Bounded replay now prepares its required additive message columns
transactionally through canonical SQLite before querying them; the ordinary
migration runner subsequently records the migrations and performs dependent
work. When columns are added, canonical record materialization preserves
legacy row values before runtime reads resume. Replay rechecks missing IDs in
its write transaction and leaves already present messages untouched. If
post-apply inventories still disagree, the reconcile fails without
reconstructing; a primary that passed its health check keeps serving, with the
drift left pending for the periodic retry. The startup warning says to run
`am doctor health`, then `am doctor reconstruct --yes` to retry under
supervision.
A replay/schema error rolls back and stops reconciliation without
reconstructing a healthy primary. Existing corruption recovery still has its
separate health checks and recovery admission controls.

Archive-ahead means inventory drift, not confirmed corruption. A successful
reconciliation message does not establish damage. The reported 984-versus-982
upgrade discrepancy has not been reproduced here; stale WAL certification is
an unverified hypothesis. Keep the complete pre-upgrade database family and
logs if inventories disagree. Do not infer missing committed rows from an
`immutable=1` read of a main file when a populated WAL exists: that mode ignores
the WAL.

## 3. Register a named operator agent [stateful]

**Goal:** Create or refresh an explicit agent identity for a project.

Before running the example, [check the installed CLI](#check-the-connected-build-before-registering).
If you cannot confirm that it suppresses tokens, run only in a trusted private
terminal with logging disabled or stop. Re-registration can rotate a credential.

```bash
PROJECT=/abs/path/project
AGENT=BlueLake

am agents register \
  --project "$PROJECT" \
  --program codex-cli \
  --model gpt-5 \
  --name "$AGENT" \
  --task "Operator sweep" \
  --format toon

am agents show --project "$PROJECT" "$AGENT" --format toon
```

**Expected output:** The register call returns the agent profile that was
created or refreshed. The follow-up show command prints the current stored
metadata for that exact agent name.

**Troubleshooting:** If the name is rejected, pick a valid adjective+noun name
or omit `--name` and let the CLI generate one. If the project key is wrong, the
agent will be registered in the wrong archive namespace.

### Change an existing identity's reaper exemption

Preview the metadata change before applying it:

```bash
PROJECT=/abs/path/project
AGENT=BlueLake

am agents set-reaper-exempt \
  --project "$PROJECT" --agent "$AGENT" --exempt false --dry-run --json
```

The preview reports `before.reaper_exempt`, `after.reaper_exempt`, and
`would_change`; `changed` and `archive_written` remain false. It reads an existing
mailbox and does not register a project or identity. Missing or ambiguous
project/agent names are refused.

For the stateful operation, gracefully stop the mailbox owner through its usual
supervisor, then inspect `am doctor locks --json` and `am doctor drain --json`.
Confirm `safe_to_mutate` before applying:

```bash
am agents set-reaper-exempt \
  --project "$PROJECT" --agent "$AGENT" --exempt false --json
```

The command holds the existing mailbox ownership locks through the database and
archive updates, and refuses an unsupported live-owner write. It changes only
the exemption flag and its archived profile field. Registration credentials,
agent ID, program/model/task, pane binding, retirement/deregistration state, and
last-active time are preserved. Credentials are never included in the receipt.
Use `--exempt true` to explicitly protect an identity from the inactivity reaper;
existing exemptions remain sticky until explicitly changed.

A repeated request reports `changed: false`. It still checks the archive, so the
same command can repair a missing or stale profile after an earlier partial
failure. A missing profile is recreated from non-secret identity metadata;
malformed, mismatched, or symlinked profiles are refused. If the database flag
committed but archive publication failed, the command exits with an error
containing `db_committed=true`; resolve the reported archive problem and retry
the same command. Restart the mailbox service after the maintenance window.

The reaper itself rechecks eligibility in its write transaction. An identity
that becomes active or exempt after a sweep selects it is preserved, and the
sweep reports it in `skipped_changed_count` rather than `reaped_count`.

### Merge two keys of one repository with `am projects adopt`

`am projects adopt SOURCE TARGET` prints a plan and changes nothing. With
`--apply` it re-keys the source project's agents, messages and file
reservations to the target, moves its product links, moves the source's archive
files into the target's archive, and records the source slug in the target's
`aliases.json`. It refuses when an agent name exists in both projects. Applying
needs exclusive local mailbox ownership, like the reaper-exemption change
above.

Both keys must resolve to the same Git common directory: two worktrees of one
repository, or two directories inside one checkout. The plan's last line says
which case applies:

- `- Plan status: executable; rerun with --apply to perform it` (exit 0)
- `- Plan status: refused; nothing was changed` (exit 1, with or without
  `--apply`)

There is no supported re-key for a project key that is not inside a Git
repository, such as a plain coordination directory. Keep using the existing
key. If a new key is needed, register agents under it; the old project's
messages stay readable under the old key.

## 4. Triage urgent inbox items and ack backlog [read-only]

**Goal:** See what needs attention first for one operator.

```bash
PROJECT=/abs/path/project
AGENT=BlueLake

am robot status --project "$PROJECT" --agent "$AGENT" --format toon
am robot inbox --project "$PROJECT" --agent "$AGENT" --urgent --format toon
am robot inbox --project "$PROJECT" --agent "$AGENT" --ack-overdue --format toon
am list-acks --project "$PROJECT" --agent "$AGENT" --limit 20
```

**Expected output:** A compact status summary, then the urgent inbox, then a
focused list of ack-overdue items. `am list-acks` then shows both `pending` and
`acked` acknowledgement-required messages across direct deliveries and the
project's shared mailbox, newest first. Reading a message leaves it pending
until that agent acknowledges it. The limit applies to acknowledgement-required
messages; ordinary mail cannot displace them. (`--format md` is only accepted by
`am robot thread` and `am robot message`.)

**Troubleshooting:** If the inbox comes back empty unexpectedly, confirm the
agent name spelling with `am agents list --project "$PROJECT"`. If the mailbox
is busy, wait for the current long-running operation to finish and retry.

## 5. Inspect a bead thread and a specific message [read-only]

**Goal:** Jump from a bead ID to the matching thread and then to one message.

```bash
PROJECT=/abs/path/project
AGENT=BlueLake
THREAD_ID=br-o217s.12
MESSAGE_ID=14

am robot search "$THREAD_ID" --project "$PROJECT" --agent "$AGENT" --format toon
am robot thread "$THREAD_ID" --project "$PROJECT" --agent "$AGENT" --format md
am robot message "$MESSAGE_ID" --project "$PROJECT" --agent "$AGENT" --format md
```

**Expected output:** Search results that confirm the thread exists, a rendered
thread transcript, and then a deep view of the selected message.

**Troubleshooting:** If `MESSAGE_ID` is wrong, rerun the thread view first and
pick a valid message ID from the recent messages. If the bead has no thread yet,
search by subject text instead of the bead ID.

### Search messages and continue a result page

Portable release binaries default to `lexical`, which searches the local Tantivy
index. Use `AM_SEARCH_ENGINE` to select the server default and
`AM_SEARCH_ENGINE_FOR_SEARCH_MESSAGES` to override the MCP message-search tool.
The old `legacy` and `fts5` settings select lexical search. Semantic retrieval
requires a build with `hybrid` and `AM_SEARCH_SEMANTIC_ENABLED=true`. With the
switch off, `semantic`, `hybrid`, and `auto` use lexical search. In a portable
build with the switch on, `hybrid` and `auto` have only lexical candidates, and
an eligible `semantic` request returns `DATABASE_ERROR` with the detail
`semantic search unavailable: build without hybrid feature`.

Set `project_key` on `search_messages`. Lexical text supports quoted phrases
such as `"build plan"`, prefixes such as `migrat*`, and Boolean operators such
as `deployment AND NOT checklist`. Use explicit parameters for `sender`,
`thread_id`, comma-separated `importance`, inclusive dates, and
`recipient_kind` (`to`, `cc`, or `bcc`). The `bcc` filter never exposes BCC
identities. Invalid filters such as an unrecognized importance return an
`INVALID_ARGUMENT` tool error.

The default relevance order uses the selected backend. `ranking="recency"`,
filter-only search, and filters the index cannot enforce before truncation
use the deterministic SQL planner. A literally blank MCP query returns an
empty result. Searchable relevance queries surface index errors instead of
silently retrying on SQLite FTS5. Use `explain=true` and read `explain.method`,
`normalized_query`, and `facets_applied` to see the executed route and filters.
The `used_like_fallback` flag describes the SQL planner; the explicit shadow
route reports `shadow_v3` with that flag false even though it scans with `LIKE`.

MCP `limit` defaults to 20 and caps at 1,000. Without a cursor, `offset` plus
the effective limit may total at most 5,000. Pass the returned `next_cursor`
to continue, keeping the project, query, ranking, filters, and read route fixed.
A cursor overrides `offset`. Keep paging when an empty recipient-kind page
carries a cursor and partial-page diagnostics. `am robot search` marks the live
route with `served_by: "server"`. If it switches to a private snapshot, start
from page one. The corpus can change between reads on either route.

Pass the entire cursor back unchanged. Current builds check the saved position,
mailbox, project, query, filters, ranking and read route. Product searches also
check which projects are linked. If a project joins between pages, one of its
messages could sort before the saved position. Restart without `cursor` to
include those results. You can change the page size.

MCP reports `INVALID_ARGUMENT` with `data.field` set to `cursor` for malformed
or mismatched cursors. For `am robot search`, omit `--cursor` to restart.
After an upgrade, discard old cursors. If the running server lacks scoped
pagination, robot search starts on a private snapshot and refuses to resume
an old live cursor.

In v0.3.41, robot search rejects malformed cursors before opening a mailbox.
MCP can treat malformed cursors as absent and can accept a cursor from a
different project while only returning rows from the requested project. Start
again from page one if you lose the original query or cursor. The deprecated
`AM_SEARCH_ENGINE=shadow` route uses up to five distinct positive keywords and
rejects more than five distinct exclusions. Its keyword continuation can skip
matches in v0.3.41 (`br-kp1in.107`), and robot search refuses live shadow hits
without relevance scores. Use the lexical route for routine pagination.

See the [Search V3 quality gates](SPEC-search-v3-quality-gates.md) for separate
relevance and performance acceptance criteria.

## 6. Review one agent's last 24 hours [read-only]

**Goal:** Pull a compact recent activity review without guessing timestamp
syntax.

```bash
PROJECT=/abs/path/project
AGENT=BlueLake
SINCE="$(python3 - <<'PY'
from datetime import datetime, timedelta, timezone
print((datetime.now(timezone.utc) - timedelta(hours=24)).isoformat(timespec='seconds').replace('+00:00', 'Z'))
PY
)"

am robot timeline --project "$PROJECT" --source "$AGENT" --since "$SINCE" --format toon
am robot analytics --project "$PROJECT" --agent "$AGENT" --format toon
```

**Expected output:** A timeline covering the last 24 hours and an analytics
summary highlighting anomalies or remediation hints, if any.

**Troubleshooting:** `--since` expects an ISO-8601 timestamp, not shorthand such
as `24h`. If the timeline is too noisy, add `--kind` or `--source` filters.

## 7. See what work is ready before assigning agents [read-only]

**Goal:** Check the bead queue without leaving the CLI.

```bash
cd /abs/path/project
am beads status --format toon
am beads ready --limit 10 --format toon
am beads show br-o217s.12 --format toon
```

**Expected output:** A project status summary, then the current ready queue, and
then a detailed view of one candidate bead.

**Troubleshooting:** If the bead is not ready, inspect its blockers in the show
output before assigning it. For graph-level prioritization, use `bv
--robot-triage` instead of the interactive `bv` TUI.

## 8. Check reservation contention before editing [read-only]

**Goal:** See who already holds the files you want to touch.

```bash
PROJECT=/abs/path/project

am robot reservations --project "$PROJECT" --all --conflicts --format toon
am file_reservations conflicts "$PROJECT" README.md AGENTS.md
am file_reservations active "$PROJECT" --limit 20
```

**Expected output:** A robot-formatted conflict summary, a direct conflict check
for the named paths, and a broader list of active reservations in the project.

**Troubleshooting:** If you see a conflict, wait for the TTL to expire or
coordinate in-thread with the holder before editing. Do not work around the
reservation by touching the file anyway.

### Read reservations through an already running server

A healthy server can keep serving its admitted database connections while a
new CLI read-only connection is refused with `database is busy (recovery in
progress)` (GH#368). Select the existing server's authoritative MCP resource
with `--server`; this read mode never opens, migrates, repairs, or reconstructs
the local mailbox and does not require restarting the owner.

```bash
PROJECT=/abs/path/project
export AGENT_MAIL_URL=http://127.0.0.1:8765/mcp/
# Supply the existing server credential through AGENT_MAIL_TOKEN or
# HTTP_BEARER_TOKEN when authentication is enabled; do not disable server auth.

am reservations --project "$PROJECT" --all --json --server
am file_reservations active "$PROJECT" --server
am robot navigate "resource://file_reservations?project=$PROJECT&active_only=true" \
  --project "$PROJECT" --json --server
```

`--server` is also supported by `am robot reservations` and by
`am file_reservations list`, `soon`, and `conflicts`. JSON fields, table columns,
agent filtering, expiry warnings, conflict detection, and navigation ordering
remain the same. Reservation attestation identifies `source: "mcp_server"`;
the database/archive comparison fields are null because no local database was
read.

Without `--server`, `am reservations`, `am robot reservations` and
`am file_reservations list`, `active`, `soon` and `conflicts` first try a
loopback server whose reported database and storage root match the CLI's own
configuration. The probe has a 2 s timeout. If such a server answers, the read
goes through it and its authentication, protocol and identity failures are
errors. If no server answers, or the server is older and does not report its
mailbox, or it serves a different mailbox, the command reads the local files
directly. With `WORKTREES_ENABLED` and a Git `PROJECT_IDENTITY_MODE`, an
absolute project path always uses the direct read. `am robot navigate` reads
directly unless `--server` is given. Use `--server` when automation must never
fall back to the local files.

The endpoint follows the existing client configuration (`AGENT_MAIL_URL`, or
the configured `HTTP_HOST`, `HTTP_PORT`, and `HTTP_PATH` with existing local
owner discovery). `AGENT_MAIL_TOKEN` takes precedence over the existing
configured/service bearer token. Select the intended endpoint explicitly when
more than one mailbox is available. The CLI verifies the stored project ID,
slug, human key, creation timestamp, and agent roster before and after reading;
an absolute project path must match the stored path, including canonical path
aliases. Navigation rejects a URI project that disagrees with `--project` or
`AGENT_MAIL_PROJECT`. It does not infer a different project from a colliding
slug or create a missing project. An explicit `--agent` must be present in the
verified roster. Complete snapshots include retired reservation holders; on
older servers, explicit agent selection uses the available-agent directory.

For project-wide automation, use `am reservations --all --json --server`:
`--all` includes every agent's active reservations, not released history.
`am file_reservations active` remains a text view with a default display limit
of 50 rows.

Authentication failure, an unavailable server, changed/mismatched identity,
redirects, malformed responses, and incomplete lists exit nonzero without
printing a reservation result or falling back to local/archive data. Automation
must check the exit status before using stdout or deciding that no leases exist.

**Server protocol and completeness:** A snapshot-capable server returns the
project, holder identities, and complete reservation set from one database
read scope. The client validates the snapshot's version, completeness marker,
row count, project and holder IDs, timestamps, and requested active/history
scope. A snapshot is bounded to 10,000 reservations and holder identities and
4 MiB of JSON; exceeding a bound is an error, never a truncated success.

In both complete and paged snapshots, `agents` contains only the distinct
holders of the returned reservation set. Active-only reads exclude identities
whose holds are all expired or released, and both modes exclude identities with
no returned reservation. Retired agents that still hold a returned reservation
remain included. These identity and byte limits therefore apply to reservation
holders, independently of the total project roster size (GH#423). An empty
reservation set has an empty `agents` list; use the project or agent directory
to discover registered identities without holds.

**Large reservation sets (GH#377, GH#423):** The CLI handles that specific
capacity refusal by requesting a materialized paged snapshot from the same
authenticated endpoint, preserving the requested active-only or historical
scope. This covers both `am file_reservations list <project> --active-only`
and `--all`, as well as other complete reservation reads. It also applies when
the matching local daemon is selected automatically. The running server must
contain the paged-snapshot implementation; upgrade and restart older servers.
The CLI never substitutes an unverified local database after a server refusal.

The server captures the entire requested set in one database read scope and
releases that connection before serving cached pages. Concurrent inserts,
deletes, releases, and renewals cannot move page boundaries or change an
already-captured row. The result is complete **as of that capture**, not as of
the last HTTP request. A fresh read sees later changes. Project recreation,
mailbox engine replacement, or changed project/agent authority still causes
the read to fail closed.

The larger snapshot is bounded to 100,000 reservations and holder identities,
64 MiB of serialized pages (including repeated identity metadata), and at most
250 reservations / 4 MiB per response. Pages may be short because of bytes;
only `next_offset: null` signals the terminal page. One row or the required
identity metadata that cannot fit a page is rejected explicitly. The server
keeps at most four snapshots and 128 MiB of serialized cache data, counting
in-progress captures against capacity. Tokens expire after 300 seconds without
refresh and are lost on server restart. Capacity, expiry, authentication, or
validation errors discard accumulated rows; retry the command from the start.
The CLI also bounds the read to 1,024 page requests and a 300-second deadline.

For a raw MCP client, start with
`resource://file_reservations/<slug>?snapshot_pages=true&active_only=false&format=json`.
Use `active_only=true` for current holds, keeping that value unchanged on every
continuation and release request.
Validate `schema_version: 1` and `consistency: "materialized_snapshot"`, then
continue with the same URI plus `snapshot_token=<returned-token>` and
`offset=<next_offset>`. The token, captured timestamp, project, complete holder
set, requested active/history scope, and total count remain identical across every page.
Check contiguous offsets, exact counts, and ascending `(created_ts, id)` order;
do not publish a complete result until the terminal page accounts for the
entire `total_count`. Each continuation passes normal server authentication.
Neither `limit` nor `snapshot` is accepted alongside `snapshot_pages=true`.

Pages advertising `supports_release: true` support explicit cache cleanup.
After consuming or abandoning a snapshot, use the same URI with
`snapshot_token=<returned-token>&snapshot_release=true`, omitting `offset`.
The authenticated response identifies the token and reports `released: true`
when it frees the entry, or `released: false` when the token is already gone.
Repeating release is safe; a known token with the wrong project or mailbox
scope is rejected without removing it. Normal page reads remain repeatable
until release or expiry. The CLI automatically attempts this cleanup with a
two-second request timeout, without replacing a successful result or the
original read error if cleanup fails. This allows repeated large reservation reads
to reuse the cache immediately. Process termination, lost authorization, and
older paged servers without the capability still rely on the 300-second expiry.

An already-running v0.3.39 server supports only ordinary resource pages and
ignores the newer `snapshot` parameter. A newer client recognizes only a
successful, well-formed array response as that older protocol. It discards
this initial response, which may contain only the default 20 rows, then reads
the same resource from the same authenticated endpoint with explicit
`limit=250&offset=0`. Only a short page (at most 249 matching reservations) is
accepted as complete. A full 250-row page is refused even when a smaller CLI
display or navigation limit was requested. The project and available-agent
roster are still verified before and after the read. This path needs a client
containing the server-read implementation, but no server restart or mailbox
change. The released v0.3.39 CLI itself does not have `--server`.

An authentication/transport error, unrelated RPC error, invalid envelope, or
malformed snapshot object never causes protocol negotiation. Only a recognized
snapshot-capacity refusal enables the new history path. The client does not
combine independent OFFSET pages, change endpoints, or read local storage
after a refusal. Numeric JSON-RPC codes and bounded, sanitized server reasons
remain visible; unrelated rejections no longer suggest checking authentication.
Keep automation blocked if it cannot establish a complete result. Active-only
safety reads retain the original single-snapshot limits; larger sets on an
older server still require an upgraded server or an independently successful
direct read for a complete safety decision.

Navigation sorts the verified complete result into its existing newest-first
order before applying `limit`/`offset`. These reads observe reservation state;
they do not prevent later lease changes or make subsequent cleanup atomic.

## 9. Release a crashed agent's reservations [stateful]

**Goal:** Clean up stale reservations after confirming an agent is no longer
active.

```bash
PROJECT=/abs/path/project
AGENT=BlueLake

am agents show --project "$PROJECT" "$AGENT" --format toon
am file_reservations active "$PROJECT"
am file_reservations release "$PROJECT" "$AGENT"
```

**Expected output:** The agent profile confirms who owns the reservations, the
active list shows what is currently leased, and the release command drops that
agent's active reservations.

**Troubleshooting:** Make sure the agent is actually idle before releasing its
leases. If you only want a subset, use `am file_reservations release "$PROJECT"
"$AGENT" --paths <path>`.

## 10. Send a targeted urgent message that requires acknowledgement [stateful]

**Goal:** Notify one agent about a blocking condition without spamming everyone
else.

```bash
PROJECT=/abs/path/project
FROM=BrownDove
TO=BlueLake
THREAD_ID=br-o217s.12

am mail send \
  --project "$PROJECT" \
  --from "$FROM" \
  --to "$TO" \
  --subject "[${THREAD_ID}] Action required" \
  --body "Please stop new edits and reply in-thread." \
  --thread-id "$THREAD_ID" \
  --topic "release.blocker" \
  --importance urgent \
  --ack-required \
  --format toon
```

**Expected output:** A delivery summary showing the message was queued for the
explicit recipient and attached to the requested thread.

`--topic` is optional. Use it when several threads belong to one stable work
stream: topics are case-insensitive, 1-64 safe ASCII characters, and replies
inherit the original topic. Use `--thread-id` for conversation identity and
`--topic` for cross-thread grouping; they are deliberately separate fields.

**Sender token (proving identity):** `am mail send` accepts a per-agent
`sender_token`. If `--from` was registered with `am agents register` or
`am macros start-session`, the token is persisted locally and reused
automatically — no extra flags needed. To supply it explicitly without echoing
the raw secret into shell history, prefer one of:

```bash
# From a file (contents trimmed):
am mail send ... --sender-token-file ~/.config/mcp-agent-mail/sender.token

# From the environment (not visible in `ps`/history):
AGENT_MAIL_SENDER_TOKEN="$(cat ~/.config/mcp-agent-mail/sender.token)" \
  am mail send ...
```

Resolution precedence: `--sender-token` (discouraged — visible in the process
list) > `--sender-token-file` > `AGENT_MAIL_SENDER_TOKEN` > persisted identity.

**Troubleshooting:** If the recipient is unknown, confirm the exact agent name
with `am agents list --project "$PROJECT"`. Do not look for a broadcast flag;
targeted delivery is the only supported path.

## 11. Export a mailbox bundle for a collaborator [stateful]

**Goal:** Produce a share bundle, preview it first, then export an encrypted
archive.

```bash
PROJECT=/abs/path/project
OUT=~/mailbox-share
AGE_RECIPIENT=age1example...

am share export --output "$OUT" --project "$PROJECT" --dry-run
am share export --output "$OUT" --project "$PROJECT" --zip --age-recipient "$AGE_RECIPIENT"
am share verify "$OUT"
```

**Expected output:** The dry run summarizes what would be exported. The real
export writes the bundle directory to `OUT` and the encrypted archive beside it
(`$OUT.zip.age`; `$OUT.zip` without `--age-recipient`). `am share verify` checks
a bundle directory, not an archive: to check what you will ship, run
`am share decrypt "$OUT.zip.age"` (it writes `$OUT.zip`), unzip that, and verify
the unpacked directory. It hashes every file the export wrote against the
manifest (`Files valid`), so with a signature the whole bundle is covered; the
hosting config the deploy wizard rewrites per provider (`_headers`,
`_redirects`, `.nojekyll`) is left out, and a file added to the directory later
is not flagged. Pass `--public-key` with the publisher's key: without it, a
signature only shows that the bundle matches the key it carries.

**What a reader can see:** `--scrub-preset` decides, and the default is
`standard`.

| | `standard` | `strict` | `archive` |
|---|---|---|---|
| Subject, thread ID, topic, agent names, programs and task descriptions | Yes | Yes | Yes |
| Message bodies and attachments | Yes | No | Yes |
| To and Cc recipients | Yes | No | Yes |
| Bcc recipients | No | No | Yes |
| Read and acknowledgement times, reservations, contact links | No | No | Yes |
| Project paths and recognized credentials in text | Redacted | Redacted | Yes |

Credentials are found by pattern, and the contents of an attached file are not
scanned, so review a `standard` export before you publish it. A project's slug is
usually its path with hyphens (`home-alice-clients-acme`), so `standard` and
`strict` publish only the last directory of it (`acme`). A second project with
the same last directory becomes `acme-2`. `am share update` keeps these names,
but a bundle made by v0.3.41 or earlier gets the short ones at its next update,
and links into its pages by project name change.
`archive` is for your own backups.

`am share static-export --output DIR --project "$PROJECT"` writes plain web
pages for a static host instead of a bundle. It takes the same `--scrub-preset`
with the same default, and unlike `am share export` it can run while the server
is up. Its Attachments page names each attached file but does not include it.

**Troubleshooting:** If you need a different scrub profile or chunking behavior,
add the relevant `am share export` flags explicitly. Use a real Age recipient
before dropping `--dry-run`.

## 12. Dry-run a legacy Python import or upgrade [stateful]

**Goal:** Inspect legacy state before performing any migration.

```bash
am legacy detect
am legacy status --format toon
am legacy import --auto --search-root "$HOME" --dry-run --format toon
am upgrade --search-root "$HOME" --dry-run --format toon
```

**Expected output:** Detection/status output describing legacy installations,
followed by dry-run plans for import and upgrade actions.

**Troubleshooting:** Narrow `--search-root` if the scan is too broad or too
slow. Keep the first pass as a dry run so you can review the detected paths
before changing anything.

## 13. Run doctor checks and inspect backups [read-only]

**Goal:** Collect health diagnostics before attempting manual repairs.

```bash
PROJECT=/abs/path/project

am doctor check "$PROJECT" --format toon
am doctor backups --format toon

# Reliability diagnostics (all read-only; run before any mutating repair):
am doctor health                      # one-line multi-verdict health rollup; exit 1 on findings
am doctor locks --json                # owner intelligence: who holds the mailbox (live/wedged/stale)
am doctor drain                       # is it safe_to_mutate right now? (no live owner)
am doctor mcp-selftest --format json  # live MCP round-trip self-test
am doctor reclaim --dry-run           # preview consolidation of stale recovery artifacts
am doctor support-bundle --json       # sanitized incident bundle for maintainer triage (no raw DB/bodies)
```

**Expected output:** `doctor check` reports archive or database problems, and
`doctor backups` lists any available backup snapshots or recovery artifacts.
With `--json`, `--format json`, or `--format toon`, `doctor check` exits 0 when
it produces the report, including reports with `healthy: false`. Scripts must
inspect the top-level `healthy` field. Table output exits 1 when `healthy` is
false; use `am doctor health` for a simple exit-status health gate. An installer
smoke test that checks only the structured command's exit 0 proves report
execution; mailbox health requires reading the result or running the health gate.
`doctor locks` / `doctor drain` tell you whether a live `am` still owns the
mailbox — `repair` and `reconstruct` refuse while a live owner is present, so
drain it via your supervisor first (never kill `am` directly).
`doctor health` prints `warn: reservation parity: reconciling N ...` and exits
0 when the only reservation drift is releases the server's background
reconciler is visibly republishing (one repaired within the last 10 minutes).
If that reconciler is not running or has stopped making progress, health exits
1 and names the `am doctor fix --only ... --yes` command that repairs the drift.

When `am doctor reclaim --yes --json` reports individual move failures, it
emits the report and exits 1. `moved` counts confirmed moves, and `moved_to`
is the requested quarantine path on an incomplete run. Each
`unconfirmed_moves` entry gives the source and requested destination of a
completed rename whose durability or directory identity could not be
confirmed. Keep the staged evidence and review `failures` before retrying.

**Troubleshooting:** If the mailbox lock is busy, wait for the current archive
operation to finish and retry. Run repair commands only after reading the doctor
output; diagnosis should come before mutation.

### Recover from an archive with incomplete mailbox state [stateful]

An archive can contain every message and still be an incomplete recovery
source (GH#404). Reconstruction checks the completed candidate before
promotion. Automatic startup/runtime recovery, `doctor repair`, and ordinary
`am doctor reconstruct --yes` require complete readable salvage or a validated
recovery-state checkpoint with evidence that delivery cursors can be reset
safely. `--yes` confirms the operation; it does not authorize state loss.
Creating a private archive-derived snapshot for inspection does not authorize
replacing the live database.

Current builds checkpoint project/agent identities, direct and shared-mailbox
read/ack receipts, and contact decisions in `STORAGE_ROOT/recovery-state/`.
Subsequent receipt and contact changes publish per-key records. Keep that
directory and the delivery-cursor evidence with the message archive. A
validated checkpoint can restore receipt/contact state without a readable
database. Archive recovery still cannot reproduce the original delivery
ledger: it advances beyond the recorded cursor ceiling and explicitly expires
old cursors so consumers can resynchronize. See the
[recovery runbook](RECOVERY_RUNBOOK.md#archive-only-coordination-recovery-gh404).

Legacy archives without a completed checkpoint cannot recover read/ack
receipts or contact decisions that were never saved. Matching message counts
do not prove those survived. Missing identity evidence can also renumber
project/agent IDs or leave unknown sender placeholders; conflicting or
ambiguous identity evidence cannot safely be guessed. These losses can replay
unread history, require new contact handshakes, and invalidate consumers'
saved delivery cursors. A validated checkpoint that establishes complete
product state can restore product identities and project associations. If the
reconstruction report says it cannot establish those associations, use
readable salvage or a suitable database backup to recover them.

During degraded reads, `fetch_inbox` rejects `unread_only=true` or
`ack_overdue_only=true` with `RECOVERY_STATE_UNAVAILABLE` when its archive
snapshot cannot establish receipt continuity. The same safeguard applies to
CLI `check-inbox`, pending-ack commands, and filtered `robot inbox` views
(including its default unread view). An archive-only candidate with a validated
checkpoint permits those reads even when it still lacks other evidence
required for live promotion. Incomplete salvage remains refused. Unfiltered
history remains available, including `robot inbox --all`;
without validated receipt evidence, receipt-derived counts, priorities, and
missing read/ack timestamps in historical or diagnostic views are unknown
state, not proof that a message is unread or unacknowledged.

On refusal, retain the original database family and any preserved reconstruction
candidate or quarantine artifacts. Inspect the diagnostic and available
backups before choosing recovery. A valid database backup can contain state
the message archive lacks. Use the service's exact `DATABASE_URL` and
`STORAGE_ROOT`, stop it gracefully through its supervisor, prevent automatic
restarts, and confirm `safe_to_mutate` in the drain report:

```bash
am doctor locks --json
am doctor drain --json
am doctor backups --json
am doctor reconstruct --dry-run --json
```

The dry run builds and checks a private candidate without promoting it.
Inspect `salvage_outcome`, `candidate_validation.would_refuse`,
`requires_lossy_recovery`, and `state_loss_risks`. The existing `salvage` field
describes the source and does not prove that a merge completed. If a suitable
backup cannot restore the mailbox and you explicitly accept the reported
state loss, run:

```bash
am doctor reconstruct --allow-state-loss --yes
```

This override applies only to that manual reconstruction. Ownership, integrity,
and recovery-promotion checks still apply. Preserve the recovery evidence,
review the resulting warnings, and reconcile consumer read/ack tracking and
delivery cursors before resuming polling or notifications. The override does
not recover missing state or establish ambiguous cross-project identities.

### Interpreting descriptor growth

The daemon's MCP `health_check` includes a `descriptors` health contributor
with its current open-file count and soft limit. A rising descriptor floor
also raises a warning before the limit is close: the minimum count must rise
in six consecutive completed 30-minute windows, by at least 64 descriptors
overall. Releasing descriptors clears that growth warning immediately when
the sampler observes the recovery. A sampler restart or an unobserved window
starts a new history instead of treating missing samples as evidence of growth.

When both a rising floor and a finite limit are available, the contributor
estimates the seconds to exhaust the remaining headroom at the observed rate.
For example, 1,900 open descriptors, a limit of 2,048, and growth of 200 per hour
produce an estimate of 2,664 seconds. The resource-monitor warning logs also
include `observed_span_us` and `projected_exhaustion_seconds`. The rate uses the
actual times at which the window minima were observed. This is a linear
projection, not proof of a leak or a guaranteed deadline; a workload change
can change it. Unknown or unlimited headroom produces no estimate. The
existing pressure thresholds remain yellow at 70% and red at 90% utilization.

### Inspect parked archive commits

When `health_check` reports a nonzero `queues.commit_coalescer.retired_requests_total`,
that many requests exhausted their retry budget and reached the repair journal
during this server process. The counter restarts at zero with the daemon.

Check `queues.commit_coalescer.repair_inventory` for evidence from earlier
runs. `record_files` counts regular files with completed record names, including
any written by this process. Never add it to the retirement counter. The scan
examines up to 64 entries without reading their contents. If `complete` is false,
the count is a lower bound, even when it is zero. Older servers may omit the
inventory entirely.

`am robot health --json` can report a degraded `commit_repair` probe even
with the daemon stopped. Both retained files and an incomplete scan trigger
the warning. A repaired archive can still have these records, so a healthy
`am doctor check` and a repair warning can coexist.

Run these read-only commands from the affected archive, including a linked worktree.

```bash
repair_dir=$(git rev-parse --git-path agent-mail-commit-repair) &&
  find "$repair_dir" -maxdepth 1 -type f -name '*.json' -print
```

Each JSON record identifies the enqueue time, requested paths, and failure counts.
A private staging file ending in `.pending` marks an interrupted handoff. The worker
can resume writing it while the request remains active. Only a completed record
allows the worker to remove the request from its pending count. The queue can
therefore reach zero with publications still requiring repair.

Use the listed paths as diagnostic input. Validate them against the archive root
before opening any artifact. Compare the authoritative database and working-tree
state with the current Git tree, correct the cause, and reconcile the affected
artifacts. A record preserves the references needed for repair. Reconstructing
the exact historical commit or message requires other evidence.

### Controlling background archive repair

The daemon has three independent repair lanes for file-backed mailboxes. Each
defaults to enabled and accepts a process environment override:

| Environment variable | Repair lane |
|----------------------|-------------|
| `AM_MESSAGE_ARCHIVE_RECONCILE_ENABLED` | Missing message archive artifacts |
| `AM_AGENT_ARCHIVE_RECONCILE_ENABLED` | Agent profiles, including retirement and deregistration state |
| `AM_RESERVATION_ARCHIVE_RECONCILE_ENABLED` | Terminal reservation release artifacts |

Set the agent flag to `false` in the service environment to pause agent-profile
repair while keeping message durability repair and reservation convergence on.
Disabling the message flag does not disable the agent lane. Apply environment
changes through the service's normal restart procedure. Explicit `true`, `1`,
`yes`, and `on` values enable a lane (case-insensitive, surrounding whitespace
ignored); other explicit values disable it. In-memory mailboxes never run these
repair lanes.

The startup log reports `message_archive_reconcile_enabled`,
`agent_archive_reconcile_enabled`, and `reservation_release_reconcile_enabled`
separately. Each enabled lane retains its own scan deadline and bounded backlog
retries. Enabling any one lane starts the maintenance worker even when retention
and quota reporting are off. Disabling all three removes repair work; the worker
still runs if `RETENTION_REPORT_ENABLED`, `QUOTA_ENABLED`, or a positive
`MESSAGES_RETENTION_DAYS` requests it. Otherwise it is not started. Repair flags
do not enable destructive message retention or accelerate the reporting and
pruning schedule.

### Automatic backup retention and actual disk reclamation

Successful automatic publication runs retention immediately, including during
long-running server operation. On supported Unix systems the default policy
physically removes superseded periodic backup generations when verification
and filesystem checks establish that doing so preserves recovery. Rotation of
incident evidence into `doctor/reclaimable/` remains a move: those bytes still
occupy the filesystem.

`AM_BACKUP_KEEP_COUNT` requests the newest three generations per backup kind by
default, with a minimum of one. For periodic backups, this is one window across
images beside the database and eligible images in native
`doctor/reclaimable/rotation-*/` directories. Dated periodic generations are
ordered by their filename timestamps and collision suffixes, independently of
directory names or copy-preserved modification times. The current `.bak`
publication slot retains its modification-time ordering and counts toward that
window; it and the exact verified recovery generation remain protected even
when they fall outside it. Automatic deletion accepts only strict
timestamped periodic names, requires a fully verified newer restore point and
a valid standalone candidate, and proves common mailbox scope through a
matching nonempty database lineage or an exact byte-for-byte match to the
verified restore point. These checks apply to resident and historical files.
Companion recovery state, changed files, unsafe paths, or observed active
readers cause refusal. On Linux this includes memory mappings whose file
descriptors have already closed. A bad backup cannot become disposable merely
because its filename looks old.

On Linux, retention retries a denied descriptor, mapping or surviving-worker
inventory once after 5 ms, within the same bounded scan. Retained process and
task directory descriptors prevent PID reuse from redirecting that inspection.
A persistent same-user denial is recorded as **unobservable readers**, not proof
that the process is unrelated to the backup. Scanning continues: any observable reader
still refuses deletion, as do malformed or unreadable process identity, scan
exhaustion, and other IO errors. The cleaner's current descriptor table is
strictly inspected first, before verification opens a candidate, preserving
same-process SQLite locks. Every worker's descriptor table is inspected because
a worker can unshare its table while its leader remains alive. Shared memory
mappings are reused only after a successful nonempty inventory. A matching
exclusive kernel flock identifies the cleaner's own retained descriptor across
its threads; another reader reusing that descriptor number is still protected.

Retention also performs the no-open current-thread check before selecting its
verified restore point. That read-only selection checks actual POSIX lock
records on every matching descriptor in the current descriptor table. It
permits unlocked identity handles retained by the backup producer, while
protecting POSIX locks on both the eventual pin and earlier candidates that
verification would reject. Opening and closing such a candidate just to reject
it could otherwise release a same-process POSIX lock. Descriptor-specific
flock and OFD locks are not released by that independent open/close operation.
Unavailable descriptor inventory, incomplete records or unrecognized lock
data cause refusal. The full reader and mapping checks before deleting a
candidate remain unchanged.
If no verified fallback can be selected after a reader refusal, admission
fails; the blocked pin does not count as missing verification or authorize a
repair export.
The existing shared-authority protocol for cooperating restore readers is
unchanged.

Automatic-export cleanup carries the retained parent-directory admission
through preparation, publication and failure handling. Snapshot authority
compares its captured directory handle with that retained parent before
selecting a pin, and keeps the binding for later checks. A replaced parent
pathname refuses cleanup of both backup files and empty rotation directories;
it cannot lend the displaced directory's lease to a replacement mailbox.
Standalone rotation acquires and binds its own parent admission.

For a fully verified, superseded periodic snapshot only, this uncertainty need
not block retention. Under exclusive snapshot and recovery authority, an owned,
single-link file in an owned directory without group/world write access may be
**unlinked**, with every verification and namespace check above still required.
An external process's existing descriptor, `O_PATH` handle or memory mapping
keeps the original inode and its bytes alive; the original pathname disappears,
and reopening that pathname is not guaranteed. Cooperating Agent Mail restore
readers remain excluded by snapshot authority. Retention never truncates or
overwrites an unseen reader's bytes. Incident evidence, generic file cleanup,
and empty-directory cleanup retain the strict same-owner visibility policy.

The report distinguishes these successful unlinks with
`unlinks_with_unobserved_readers` and `bytes_unlinked_with_unobserved_readers`.
Their allocation is unknown and is not added to `bytes_reclaimed`: a hidden
reader may retain blocks until its last descriptor or mapping closes. Namespace
removal and directory-sync uncertainty are accounted separately. No reader scan,
including a complete one, makes `bytes_reclaimed` a measured free-space delta.
Session-daemon names, different groups, and capability changes do not prove
that inherited descriptors or mappings have closed. A terminated thread-group
leader is skipped only when kernel evidence proves its own descriptor table
and address space are gone; surviving workers are still inspected. Cleanup
uses the mounted `/proc/self` PID when excluding its own retained descriptor,
so an ancestor procfs mount does not make it count itself as another reader.
This inspection is bounded and best-effort for noncooperating external opens;
snapshot authority supplies the separate exclusion for cooperating publishers
and restore readers. Permission uncertainty grants no deletion authority by
itself and never makes a generic reclaim operation safe.

Retention inventories both resident backups and material already accumulated
under `doctor/reclaimable/`. Native historical rotation files are eligible only
inside generated `rotation-YYYYMMDDTHHMMSSZ[-N]` directories, with the same
verification and scope proof as resident candidates. A recreated mailbox's
older lineage remains protected unless it is an exact duplicate. Recorded recovery
runs, including the offline script's `rotated-backups-*` and
`proactive-staging-*` directories, retain their complete manifest, action logs,
and payloads for inspection, resume, or restore. Successful move receipts do
not authorize deletion. Unrecognized material and failed or interrupted backup
stages remain recovery evidence.

Empty native rotation directories are also removed, including directories
emptied by the current reclamation pass. This releases directory inodes as well
as backup-file storage. Cleanup inspects only immediate, strictly named native
rotation directories and uses an empty-directory removal through retained
directory handles. Unknown directories, nested trees, manifests, and active
directory readers or staging operations remain protected. A bounded empty-only
sweep runs before the full backup inventory, so an old installation with more
than 16,384 empty rotation directories can drain over successive passes instead
of remaining permanently blocked by the inventory limit. Each rotation removes
at most 128 empty directories across its pre-inventory and post-reclamation
sweeps. Explicit `AM_BACKUP_ROTATION_DELETE=false` also disables this cleanup.

Automatic exporters also have admission limits so refused reclamation cannot
silently produce unlimited new copies. The periodic count limit is
`keep_count + 3`, including retained historical periodic files. The projected
logical byte limit is the larger of 512 MiB and
`(keep_count + 3) × (current database bytes + WAL bytes)`. Existing periodic
images and the full observed `doctor/reclaimable/` footprint count toward that
byte limit; a proposed publication also reserves one current database-plus-WAL
estimate. Separate staging admission and disk-headroom checks still apply.
Metadata inspection now uses the same bounded staging namespace as backup
exports. Legacy `.snapshot-inspect-*.sqlite3` files left beside the database
by older interrupted inspections also spend the parent-wide staging count
and byte budget. They remain uncertain recovery evidence; automatic retention
does not delete them. A failed inspection preserves its new staging directory
and reports that path, while successful metadata publication removes it.
The periodic retention window can shorten to restore count or byte capacity,
while preserving the publication slot and verified recovery generation. It
uses the same generation ordering as keep-window selection: the oldest
eligible image goes first, including numeric collision suffixes across resident
and parked locations. Directory spelling and copied mtimes cannot promote a
newer dated collision ahead of an older one for deletion. Only
confirmed removals reduce that calculation; an ordinary candidate-local refusal
before mutation cannot prevent cleanup from considering another safely
superseded generation in the window. Loss of the shared snapshot or namespace
authority still stops the pass.
These are bounds on cooperating automatic producers, not a filesystem quota
on operator exports or other programs.

An old oversized backlog with missing or stale verification metadata may need
a fresh verified publication before any safe deletion can proceed. The
per-mailbox automatic-backup journal durably reserves **one** such repair export
after live verification and exclusive snapshot admission, immediately before
the first backup mutation. An ordinary export also passes its disk-headroom
check first; preserving stale companion recovery files can spend the allowance
before that later check. A reader or a failed live check can therefore defer
without spending the allowance. Once export begins, a crash, failed backup
validation, or failed metadata publication does not replenish that allowance.
Further over-budget exports remain refused
until the next attempt's ordinary admission check observes sufficient retained
count and byte capacity after cleanup. Completion and post-attempt cleanup never
replenish the durable repair allowance: an unlink with unconfirmed durability
can make a pathname inventory look smaller without confirming reusable capacity.
Existing failed-stage admission is checked first. A
refused export still permits independently admitted, bounded reclamation of
superseded backups, including when interrupted staging or an unavailable
journal prevents publication, or when the producer refuses disk headroom or
fails verification before publishing. This leaves the preserved operation evidence
and export retry state intact. Do not remove the journal or authority lock to
bypass a refusal: inspect the preserved evidence and resolve the underlying
retention, permission, or verification finding.

Setting `AM_BACKUP_ROTATION_DELETE=false` explicitly preserves move-only
retention and disables the extra repair export; automatic publication stops at
the same admission limits when staging cannot release space. Leaving the
variable unset enables the verified periodic reclamation policy. Setting it
to `true` also allows incident-backup reclamation. On Unix, this requires an
older, standalone SQLite image with a fully verified successor, matching
mailbox lineage or exact duplicate bytes, and the same pin, hardlink, and
namespace checks used for periodic generations, plus the strict same-owner
reader-visibility policy. Corrupt or insufficiently
verified incident evidence stays available even with explicit deletion enabled.
Platforms without the verified descriptor-bound deletion boundary preserve
incident evidence. Explicit opt-in never falls back to unchecked pathname deletion.

Retention also holds the existing database recovery election from selection
through reclamation. A live recovery, an occupied legacy `.recovery.lock`, or
an unresolved recovery receipt ending in `.pending` prevents cleanup. The
verified survivor's inode, links, timestamps, and companion state are checked
again before each destructive operation. Explicit CLI restore holds the same
election before copying its backup, so retention cannot remove its source
during staging. Resolve pending recovery operations through recovery tooling;
removing their markers does not establish that their evidence is disposable.

Startup and publication logs report `bytes_staged`, `bytes_deleted`,
`bytes_reclaimed`, and `bytes_retained`; scheduled retention also reports
`empty_directories_deleted` separately from backup payload counts and bytes.
Staged and retained values are logical file lengths still occupying storage.
Deleted bytes are the logical lengths of confirmed removals; reclaimed bytes
count the allocated blocks associated with verified backup unlinks without
recorded reader uncertainty. The latter
is not a measurement of the
filesystem's free-space delta: filesystem snapshots and shared storage can
retain blocks independently. Refused operations retain their byte accounting.
An incomplete backup namespace inventory refuses backup-file mutations and
marks totals as lower bounds; the separately admitted empty-directory sweep
can still make progress.
Uncertain moves or unlinks have separate counters rather than being reported
as successful reclamation. If a rename or unlink completed but its durability
or namespace validation failed, the current pass stops further mutations and
refuses backup publication. The apparent absence of a pathname cannot override
that unconfirmed result. Each cleanup pass attempts at most 128 periodic
candidates, with a candidate-byte budget of the larger of 512 MiB and the
current database's size. One oversized candidate can still be attempted so a
large mailbox can make progress. Verifying the pinned restore point adds I/O
beyond that candidate budget. A shared progress cursor keeps refused older
files from repeatedly preventing examination of the remaining backlog.
Explicit incident reclamation has a separate 128-candidate allowance and the
same candidate-byte limit, so incident verification cannot spend the periodic
queue's entire cleanup allowance.
Bounded cleanup passes can leave more work for a later attempt; the publication
limit remains in force while that work is pending.

Startup cleanup also has a wall-clock budget. Its early empty-directory sweep
checks the deadline before acquiring authority. After inventory finishes for
retained counts and bytes, a further deadline check precedes admission of new
backup-file reclamation and survivor verification work. If the budget has
expired, it preserves the remaining files for a later pass and reports
`deadline_reached`; deferral alone does not report an admission refusal or create
snapshot/recovery control files.
This is a cooperative budget: it does not interrupt an operation already
underway or impose a hard limit on inventory, a syscall, or a SQLite check.

`am doctor health` prints a `backup_retention:` line for this state. It reads
`storage.sqlite3.bak.meta.json` the way a verified backup would and computes
the producer's count and byte footprint with the same rule as admission. An
unversioned sidecar written by v0.3.13 through v0.3.30 is a warning: the next
verified backup keeps it as a `.legacy-<sha256>.json` sibling and replaces it.
Health fails (exit 1) when verified backups cannot replace the sidecar
(malformed, foreign, from a newer format, or not a regular file), because
verified backups then keep failing and rotation keeps every backup generation.
It also fails when the footprint is at the publication limit, because
automatic backups are then paused. For an unrecognized sidecar, move it aside
and keep it as evidence; the next verified backup records fresh metadata.
While automatic backups are paused, retention can delete superseded
generations only after a verified backup has recorded current metadata, and
the server makes at most one verified repair backup while over the limit. If
health still does not show `snapshot_metadata=current` after the next backup
attempt, stop the server and remove old `storage.sqlite3.bak.<timestamp>`
files by hand, keeping `storage.sqlite3.bak` and the newest few. Generations
that retention cannot tie to this mailbox also stay where they are; if
`backup_images` stops falling, remove them the same way.

### Check recovery against known history in a disposable mailbox

Use this check to qualify a Linux CLI build. It creates two synthetic
projects under a fresh private directory, starts its own stdio servers and
accepts no existing mailbox path. From the repository root, put the trusted
directory containing `am` first on PATH and supply the executable's SHA-256
from the build receipt. Use Python 3.11 or newer and Git.

```bash
python3 -B -m unittest scripts.tests.test_check_recovery_history
python3 -B -m scripts.check_recovery_history \
    --am "$(command -v am)" --sha256 "$am_sha256"
```

The first six messages include a shared delivery, two replies and an
acknowledgment. A seventh arrives after the first verified backup while
publication to Git is pending. The check restarts from that captured
state and waits up to 75 seconds for the exact canonical, inbox and outbox
objects to appear in a commit. An empty queue, a new commit ID or a
successful health probe alone cannot establish that the message survived.

Inspect `report.json` under the printed evidence path. A backup may match
its earlier cutoff and still be behind the latest delivery. The stale
backup case advances the inspector clock by two days. The retention check
uses six real backup files and the actual `am doctor health` exit code.
Missing generation evidence makes a comparison indeterminate and fails the
run. Retry keys are checked in SQLite and its backup only. Keep the private
fixture directories local. They contain synthetic message bodies and
identity state. This experiment makes no diagnosis of a live mailbox.

### Join client and reader evidence from a private E2E run

Use this offline check for a synthetic run with a backup taken before the
first consuming read. Keep the entire E2E directory private. Only the
checker's JSON output is intended for sharing.

```bash
python3 -B -m scripts.check_recovery_history --join "$private_bundle" \
    --sha256 "$bundle_sha256" --intent-sha256 "$client_pin"
```

Before dispatch, call `write_intent` in `scripts/check_recovery_history.py`
with the run's `RunReport.evidence`, suite, timestamp, incident fixture
fingerprint, candidate hash, ordered cases, reader plan and backup prefix
length. Keep the returned SHA-256 outside the bundle. Register the fixture
fingerprint with `add_fixture_id` or `E2E_FIXTURE_IDS`. Keep case labels on
the client and resolve parents through the actual delivery responses.

Write the independent captures to `history-observations.json` before the
E2E writer finalizes `bundle.json`. The version 1 example in
`scripts/tests/test_check_recovery_history.py` uses four deliveries, a
three-message SQLite backup, a Git commit and four ordered reader visits.
Every visit records its identity, time interval and whether it consumes
state. Include explicit negative results for hidden cases. A missing case
cannot prove invisibility. Git has no retry-key evidence.

The command takes the final manifest digest from the producer receipt.
Exit 0 means the joined fields match, 1 identifies a mismatch by layer,
field and ordinal, and 2 means the evidence is insufficient. The synthetic
fixture tests the join. A production claim also requires independent
evidence for each real interface and the executed candidate.

## 14. Plan archive pack maintenance [read-only]

**Goal:** Measure mailbox archive bloat without changing the Git archive.

```bash
am doctor pack-archive --plan
am doctor pack-archive --plan --json
git -C "$STORAGE_ROOT" count-objects -vH
```

**Expected output:** The planner reports global archive size, per-project
archive sizes, loose-object and packfile counts, pack ages, top artifact
categories, threshold verdicts, and exact safe follow-up commands.

**Safety:** The planner is read-only. It never runs `git maintenance`, never
prunes objects, and never deletes user data. If the verdict recommends action,
preserve the JSON output as evidence before running the stateful command:

```bash
am doctor pack-archive --json
```

`pack-archive` uses Git's loose-object and incremental-repack maintenance. That
can rewrite packfiles and temporarily increase disk usage while Git builds new
packs, but it does not prune live archive data. Do not run lower-level cleanup
commands unless a human has separately approved the exact command and risk.

## 15. Capture a quick benchmark baseline [read-only]

**Goal:** Get a fast performance snapshot before or after a change.

```bash
cd /abs/path/project
am bench --list
am bench --quick
am bench --quick --save-baseline /tmp/am-bench-baseline.json
```

**Expected output:** The available benchmark set, a quick benchmark run, and a
saved baseline file you can compare later.

**Troubleshooting:** If you only care about a subset, rerun with `--filter`.
For release-signoff performance work, capture the baseline on a machine that is
not already saturated by other agent builds.

## 16. Save and diagnose a private mailbox archive [read-only preview; stateful save]

**Goal:** Complete a restorable backup within an existing maintenance window,
and identify the expensive phase when it does not finish. These observations
address the visibility gap in
[GH#365](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/365);
they do not establish the cause of the reporter's earlier slow saves.

**Build requirement:** Check the actual binary's command help. The installed
v0.3.39 from that report does not expose these progress and diagnostic options,
and a newer source build may still report package version `0.3.39`:

```bash
# From a checkout containing these changes, with the default target directory:
cargo build --locked --release -p mcp-agent-mail-cli --features portable --bin am
./target/release/am archive save --help
```

If `CARGO_TARGET_DIR` is customized, use the binary from that directory.
Confirm that help lists `--progress`, `--diagnostics`, `--compression-level`,
`--exclude-recovery`, and `--dry-run`. Help does not create an archive. Use that exact
binary for the examples below, keeping the existing command's project
selectors, working directory, mailbox configuration, and timeout.

Use the same `DATABASE_URL` and `STORAGE_ROOT` as the service. Archives are saved
under `archived_mailbox_states/` in the detected project root. Keep output and
captured logs outside `STORAGE_ROOT` when possible. If the output directory is
inside storage, save excludes that exact subtree to avoid including previous
backups or its own temporary ZIP. The output directory cannot be the storage
root itself. Relative paths and directory aliases are resolved for this check.
Stop writers gracefully through the existing supervisor and confirm ownership
with `am doctor locks --json` and `am doctor drain --json`; inspect
`safe_to_mutate`, not just the exit status.
Keep the supervisor's recovery/startup tail and the existing outage deadline.
Run these commands only against an isolated replica or in the already scheduled
backup window; diagnosing a previous timeout does not require another daytime
archive attempt.

```bash
am archive save --label nightly --scrub-preset archive --progress text

# For a scheduled job, retain structured phase records alongside its log:
am archive save --label nightly --progress json \
  2>/abs/path/backup-evidence/archive-save.stderr.log

# Independent coarse-phase heartbeats, without the cooperative progress stream:
am archive save --label nightly --progress off --diagnostics \
  2>/abs/path/backup-evidence/archive-save.stderr.log
```

Text progress is enabled by default and goes to stderr, including when the
command runs without a terminal. `--progress json` emits structured progress
records; other error or warning diagnostics may also appear on stderr.
`--progress off` suppresses progress. The final archive path and success
summary remain on stdout. `--diagnostics` is a separate, optional stream that
is off by default. It can be combined with any progress mode.

### Preview the selected storage [read-only]

Use the same mailbox configuration and working directory as the scheduled job:

```bash
am archive save --dry-run
am archive save --dry-run --exclude-recovery
```

The preview reads filesystem metadata without opening SQLite, acquiring
mailbox activity locks, creating a snapshot, compressing files, or writing an
archive. It reports regular-file counts and bytes, selected recovery-copy totals,
selected and excluded bytes, and the selected compression level. A running
service can change the files during the scan. These totals are not a
compressed-size forecast, an integrity check, or a measurement of snapshot CPU
time. A large omitted-byte total does not establish which phase caused an
earlier timeout.

The preview does not validate attachment references against a database
snapshot; an actual save performs that check before applying the optional
recovery-copy exclusion. Run the preview before the maintenance window while
retaining the supervised stop/save/restart procedure and bounded timeout for
the real backup.

### Interpreting the phases

| Progress phase | Diagnostic phase | Work being measured |
|----------------|------------------|---------------------|
| `prepare`, `mailbox_lock` | `prepare` | Validate arguments and paths, then acquire mailbox activity locks before reading the source |
| `source_reconciliation` | `snapshot_source` | Compare the live database with the canonical archive and, if needed, reconstruct a private source; this may traverse archives and execute SQL before the main snapshot copy |
| `snapshot_prepare` | `snapshot` | Validate paths and prepare private staging for an unscoped lossless image |
| `snapshot_source_open` | `snapshot` | Open the resolved source through its guarded read-only engine |
| `snapshot_full_copy` | `snapshot` | Copy the full primary database, including committed WAL state, into a fresh private SQLite image |
| `snapshot_neutralize` | `snapshot` | Settle only the private image and retire its engine handoff sidecars |
| `snapshot_validate` | `snapshot` | Check the private image and gather mailbox counts |
| `snapshot_publish` | `snapshot` | Publish the completed private SQLite image to the save's staging location |
| `snapshot_copy` | `snapshot` | Read one consistent engine-owned transaction into a selected projection for a scoped or scrubbed export |
| `snapshot_scope` | `filter` | Apply project selection to a projected snapshot when requested |
| `snapshot_scrub` | `scrub` | Apply the selected scrub policy; the default `archive` preset preserves private recovery state |
| `snapshot_compact` | `finalize` | Produce the standalone projected snapshot; private backups build no additional viewer FTS indexes or materialized tables |
| `recovery_exclusion_check` | `archive_metadata` | Check the optional recovery-copy policy against the primary database path and both attachment path fields |
| `metadata` | `archive_metadata` | Read snapshot metadata and prepare archive metadata |
| `storage_inventory` | `storage_enumeration` | Enumerate selected regular storage files and their sizes, including recovery history |
| `compress_snapshot`, `compress_storage`, `finalize_zip` | `zip_writing` | Write metadata, snapshot, and storage payloads, then finish the ZIP central directory |
| `verify_zip` | `archive_verification` | Read back the completed ZIP and verify its members before publication |
| `publish` | `publication` | Sync the completed, verified ZIP, publish without replacing an existing destination, and sync parent directories on Unix |

Storage inventory precedes ZIP writing. The diagnostic `zip_writing` phase is
one continuous occurrence across the three finer compression/finalization
phases, followed by `archive_verification` and then `publication`.
The unscoped lossless image uses `snapshot_prepare` through
`snapshot_publish`, all under the coarse `snapshot` diagnostic. Project filters
or other scrub presets use the projected copy/scope/scrub/compact path.

Elapsed phase time measures this invocation. It is not an estimate of the
remaining maintenance window. A single SQL operation can take time between
progress callbacks; the last phase identifies where to investigate, while
process CPU and I/O samples help determine whether work is continuing.
Progress records carry `schema_version: 1`, the phase, a state such as
`started`, `progress`, `completed`, `cancelled`, or `failed`, and elapsed times.
File/byte counters reset for each phase; projected snapshot `rows_copied` counts
rows in the named table. A native full copy can spend time inside one database
statement without per-table row counts. `recovery_files` and `recovery_bytes`
count selected regular files beneath only `doctor/forensics/` and
`doctor/reclaimable/`; they do not classify the whole `doctor/` tree. Omitted
files contribute to `excluded_files` and `excluded_bytes` in metadata and the
dry-run report. Retain completed records to compare totals across phases.
Verification reads payloads again;
its phase-local byte count is verification work, not additional archive input.
The `snapshot_bytes` and `archive_bytes` fields are size gauges retained across
phase changes.

Cooperative progress is rate-limited to a two-second interval between
checkpoints, with immediate boundary records. It is not an independent timer
that proves a blocked operation is responsive. Cancellation is checked between
SQL pages and filesystem copy chunks; an individual database statement or
blocking filesystem call may still delay shutdown, so keep the supervisor's
hard limit. On Unix, the first SIGINT/SIGTERM requests cleanup at a checkpoint;
a second termination signal uses its default termination behavior and may leave
unpublished temporary files.

### Optional independent diagnostics and privacy

`--diagnostics` writes records prefixed `archive_save_diagnostic` to stderr.
Coarse phase start, completion, and failure records are immediate. While a
phase runs, an independent reporter emits at most one periodic `running`
record per five seconds on its cadence; a periodic record may be close to a
phase boundary. `heartbeat=1` means that worker started. `heartbeat=0` means
it could not start and only boundary records are available. Elapsed times use
a monotonic clock, and numeric values saturate instead of wrapping.

Diagnostic work counters accumulate across the whole invocation:

| Counter | Meaning |
|---------|---------|
| `storage_files` | Selected regular storage files discovered by inventory |
| `storage_bytes` | Sum of their observed sizes |
| `storage_size_unknown` | Unknown selected-file sizes; the current inventory requires metadata and fails rather than silently selecting an unknown size |
| `zip_files` | Entries whose input payload was fully accepted, including metadata and snapshot entries |
| `zip_bytes` | Uncompressed payload bytes accepted at progress checkpoints, including a partial current entry; verification reads do not increase this counter |
| `snapshot_bytes` | Most recently observed snapshot size, a gauge rather than a running sum |
| `archive_bytes` | Observed compressed size of the completed ZIP, also a gauge |

A zero size gauge may mean it has not yet been measured, and a snapshot can
shrink during finalization. Even after an entry's input is fully accepted,
compression or central-directory output may remain until ZIP writing completes.
These are observations rather than a completion percentage or an ETA.

SQLite work can continue while file and byte counters stay unchanged. A
heartbeat proves that the diagnostic reporter is running, not that the current
operation is advancing. Forced termination cannot reliably emit a failure
record. Phase timing alone does not prove a deadlock, establish a reconciliation
backlog, or attribute cost to recovery-directory size.

The progress records and prefixed diagnostic records contain fixed
phase/status/schema names and numeric times or counters. They do not include
paths, project selectors, labels, message bodies, credentials, SQL, or raw
errors. Normal command output and existing warnings/errors may still contain
operator details. To retain only the coarse diagnostics for review:

```bash
rg '^archive_save_diagnostic ' /abs/path/backup-evidence/archive-save.stderr.log \
  > /abs/path/backup-evidence/archive-save.diagnostics.log
```

Enabling diagnostics does not change payload selection, scrub policy,
compression, locking, or the maintenance deadline.

The snapshot source decision may reconstruct a private database if the live
index is missing or behind authoritative archive state. That is separate from
the daemon's periodic message, identity, and reservation reconcilers. Historical
`deferred reconcile` warnings count retries, often of the same entity; their
line count is not the number of outstanding repairs.

### Safe diagnostics for an existing run [read-only]

On Linux, sample the actual archive-save PID from the supervisor during its
already scheduled invocation. Do not launch another save just to collect these
observations:

```bash
SAVE_PID=12345  # replace with the verified archive-save process ID
date --iso-8601=seconds
cat "/proc/$SAVE_PID/io"
cat "/proc/$SAVE_PID/stat"
find "/proc/$SAVE_PID/fd" -mindepth 1 -maxdepth 1 -type l -printf '.' | wc -c
```

Record samples at a modest interval, such as the existing 60-second sampling
plan, together with phase output and the supervisor's CPU/wall-time summary.
Retain the PID's start time from `/proc/PID/stat` so PID reuse is not mistaken
for continuation of the same run. Permission errors or process exit mean the
sample is unavailable, not zero activity.

`rchar`/`wchar` report read/write activity including cached I/O;
`read_bytes`/`write_bytes` describe storage I/O and can remain flat when data is
cached. Growing CPU time with little storage I/O can be SQL computation or
compression. A fixed temporary database size or unchanged mtime does not prove
a deadlock or identify the active SQL statement. Descriptor counts show resource
growth but do not measure completion. Treat these as supporting observations;
the named phase and its counters provide the attribution. Keep file-descriptor
targets and mailbox paths private if collecting additional local detail.

Existing native diagnostics answer narrower questions:

| Command | What it can establish | What it does not establish |
|---------|-----------------------|----------------------------|
| `am doctor locks --json` / `am doctor drain --json` | Current ownership and whether the mailbox is drained | Which archive-save phase is consuming CPU |
| `am doctor check --json` | Database/namespace health and archive inventory findings | That an archive save will finish within its deadline |
| `am doctor archive-scan --json` | Archive hygiene findings | A current, deduplicated reconciler backlog or ZIP integrity |
| `am doctor archive-verify --json` | Read-only comparison of archive artifacts with SQLite | Verification of a saved mailbox ZIP; commit provenance is not checked by this pass |
| `am doctor artifacts --json` / `am doctor backups --json` | Recovery and backup inventory | Permission to discard an old-looking artifact |
| `am doctor reclaim --dry-run --json` | A preview of recovery-debris consolidation | A reduction in archived bytes: move-only consolidation still leaves those bytes under `doctor/reclaimable/` |

Run diagnostics at an appropriate existing inspection point; full archive
comparison itself traverses and reads data. The v0.3.39 binary in the report
has no archive-save phase-progress flag, and these health commands cannot
retroactively identify the expensive phase of an earlier invocation. A healthy
result is evidence against the specific failures checked, not a reason to run
an unrequested repair or reconstruct operation.

### Recovery history, compression, and verification

Compression settings range from `0` through `9`; the default is `6`.
`--compression-level 1` trades a larger ZIP for less compression work, level `0`
uses uncompressed ZIP storage, and levels `1` through `9` use deflate with
increasing compression effort. Compare
phase times and output sizes on isolated copies of the same fixture before
changing a production maintenance budget. A smaller archive is not necessarily
faster to produce, and host CPU contention affects wall time independently of
archive contents. For such a comparison, preserve the full recovery history:

```bash
am archive save --label compression-comparison --scrub-preset archive \
  --compression-level 1 --progress json
```

By default, all regular files under top-level `doctor/`, including forensic
bundles and `doctor/reclaimable/`, remain included. They may contain unique
recovery evidence or the bytes needed by a later undo. Their size alone does
not prove they caused a timeout, and age or a filename containing `reclaimable`
is not sufficient proof that they can be omitted. ZIP64 supports large
individual recovery files as well as archives with many members.

`--exclude-recovery` is an explicit opt-in policy; its visible alias is
`--exclude-recovery-artifacts`. Both omit only the exact
`STORAGE_ROOT/doctor/forensics/` and `STORAGE_ROOT/doctor/reclaimable/` trees
from the new ZIP. They do not prune, move, or delete source evidence or alter
existing backups. Retain the original generations or make a separate evidence
backup when they are still needed for investigation or rollback. Do not select
this policy when the backup must preserve complete recovery history.

The rest of `doctor/` remains included. In particular,
`doctor/backlog_dead_letter.jsonl` can contain serialized writes that have not
been applied to the archive, and `doctor/reservation-reconcile.json` records
reconciliation progress. `doctor/archive-quarantine/`, `doctor/quarantine/`,
recovery receipts, unknown files, `.archive_backlog/`, regular message and
attachment files, and Git history remain covered by the normal storage
traversal. A project's nested `doctor/` directory and similarly named paths
such as `doctor/forensics-extra/` are also retained. Do not replace the narrow
policy with a blanket `doctor/` exclusion.

Save refuses exclusion if the configured primary database or either attachment
path (`path` or `original_path`) in the selected snapshot points into an
omitted tree. The check handles normalized paths and filesystem aliases.
Unreadable attachment metadata also prevents exclusion because safety cannot
be established. Rerun without the flag to retain those files. These checks do
not establish that historical evidence is no longer needed for a separate
investigation or rollback.

Recovery bytes already stored in Git objects may still be included; exclusion
is not an erasure or redaction policy. Metadata records the compression level,
recovery-history policy, omitted storage paths, and selected/excluded byte
counts. These settings do not change the scrub preset or restore command.

The automatically excluded output subtree prevents recursive backup growth.
The dedicated SQLite snapshot remains included, while the embedded live
database and its sidecars are excluded from the storage payload. Storage
symlinks are not dereferenced. Snapshot staging lives beneath the excluded
output directory, and any private source staging within storage is explicitly
omitted. If no regular storage files are selected, an explicit `storage_repo/`
directory entry preserves the restore format and is checked by ZIP verification.

For a complete private mailbox backup, use the default `archive` scrub preset
without `--project`. This path preserves the resolved primary database's full
schema and data, including additional application tables, columns, indexes,
triggers, and identity state outside the share viewer's schema. Project filters
and other scrub presets intentionally produce selected or sanitized database
projections. Archive metadata records `database.source_kind`: if it is
`ArchiveSnapshot`, source resolution first reconstructed the mailbox from
storage, so the existing reconstruction limits still apply to that resolved
source. The full-image guarantee concerns the primary database; separate
runtime telemetry such as an external `atc.sqlite3` is not added automatically.

The current FrankenSQLite implementation materializes the database row image
in memory during `VACUUM INTO`; this is not a constant-memory snapshot algorithm.
Measure memory as well as elapsed time for a representative replica. ZIP
compression streams the separate storage files through bounded buffers. Source
authority changes during the native copy can still cause a safe refusal, so
the existing mailbox quiescence procedure remains necessary.

The `archive` preset is intended for a private backup and preserves sensitive
mailbox state. `--project` scopes the SQLite snapshot, while the selected storage
tree is included for restoration. A mailbox archive is therefore not a
sanitized share bundle; use the share/export workflow in section 11 for
publication. Published share bundles still build their viewer artifacts.

Before publication, save compares every ZIP member's name and uncompressed
size with the expected inventory, then reads each entry through EOF to check
its CRC, including the required snapshot and metadata members. This deliberate
verification pass consumes additional I/O and decompression work; its time is
reported separately. A failed or cancelled save does not replace an existing
good archive.

New ZIPs use owner-only permissions on Unix because private backups contain
registration credentials and mail. Publication uses the existing atomic
no-replace move: a competing backup, directory, or dangling symlink at the
chosen destination cannot be overwritten. The completed file is flushed before
the move, and parent directory updates are synced on Unix. Windows retains the
file flush and atomic no-replace move.

Before verification succeeds, a handled failure or cooperative cancellation
cleans up partial temporary ZIP output. Forced termination can still leave
unpublished temporary files. Source recovery evidence and existing good
archives are not removed by this cleanup.

If publication or its durability check fails, save reports failure and retains
the verified ZIP's staging directory for inspection. An already-published
destination is preserved. The error identifies both locations; inspect them
before retrying instead of assuming that no archive was created.

ZIP verification establishes container integrity. It does not prove that the
runtime database engine can restore and use the snapshot. Meaningful recovery
tests must also restore into an isolated mailbox and inspect database rows,
message/attachment files, and recovery evidence. `am archive restore --dry-run`
only prints the proposed destination and preservation operations. It does not
decompress every entry, verify the SQLite snapshot, or prove that restoration
will succeed. Preserve existing good archives until the new archive has passed
the required restore checks.

The completed component checks, paired compression measurements, and remaining
native test gates for issue #365 are recorded in
[Archive issue #365: validation record](ARCHIVE_365_VALIDATION.md).
