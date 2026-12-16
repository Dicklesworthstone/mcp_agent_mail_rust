# MCP Agent Mail (Rust) — Unified Product Vision

> Synthesized from 10 days of user direction (Feb 4-14, 2026).
> Later statements override earlier ones where they conflict.
> This document describes product goals. Current operating rules in
> [AGENTS.md](AGENTS.md) and accepted architecture decisions take precedence.
> See the [release checklist](docs/RELEASE_CHECKLIST.md) for qualification.

---

## The One-Sentence Vision

**Typing `am` in an interactive terminal opens the operations console and starts or attaches to the local MCP server. Setup discovers coding agents and configures their connections during installation or on explicit request.**

---

## Core Philosophy: "Total Auto / Just Works"

These principles are non-negotiable and override all other design considerations:

1. **Automatic discovery** — Discover supported clients, machine settings, and mailbox state wherever their authority is clear. Register individual agent identities through MCP or the CLI.
2. **Predictable startup** — Bare `am` keeps the existing client configuration and uses the configured endpoint. When stdout is non-interactive it reports robot status.
3. **Native operator interface** — The `am` binary owns setup, runtime, migration, and diagnostics commands. The distribution installers authenticate and install the released binary pair.
4. **Showcase Quality** — The TUI must match the frankentui demo showcase in every way: visual polish, rounded borders, focus-aware panels, gradient text, rich charts, mouse support, semantic color tokens. "Same level of quality and attention to detail."
5. **Zero Garbling** — ANSI escape codes must never appear as visible characters. Emoji widths must "just work" automatically without library users thinking about it.

---

## Interface Architecture

### What Happens When You Type `am`

Interactive `am` uses the loopback HTTP endpoint `127.0.0.1:8765` by default. An unrelated listener is a startup error. Use `am serve-http --no-tui` for an intentional headless launch and `am serve-stdio` for stdio transport. See the [operator cookbook](docs/OPERATOR_COOKBOOK.md).

If a healthy service already owns the endpoint, the default interactive prompt (`AM_ATTACH_MODE=ask`) offers read-only attachment on Enter. Use `AM_ATTACH_MODE=attach` to attach without a prompt. Takeover requires an explicit choice through the prompt, `am serve-http --takeover` or `AM_ATTACH_MODE=takeover`. It can stop the existing server.

### Two Audiences, One Binary

| Audience | Interface | Design Goal |
|----------|-----------|-------------|
| **Human operators** | Full-screen TUI | Showcase-demo-quality visual experience with real-time dashboards, search, mouse interaction |
| **Coding agents** | `am robot` CLI + MCP tools | Hyper-optimized, token-efficient JSON/TOON/Markdown output; the interface YOU would want if YOU were using it |

---

## TUI: Showcase-Quality Operations Console

The TUI must be visually indistinguishable in quality from the frankentui demo showcase. Every screen must use frankentui's rich widget library natively — no ANSI string building, no manual cell rendering, no Paragraph widgets where Table/Sparkline/MiniBar should be used.

### 16 Registered Screens and Their Intended Behavior

| # | Screen | What It Shows | Key Widgets |
|---|--------|---------------|-------------|
| 1 | **Dashboard** | Real-time event stream, throughput sparklines, Braille heatmap, DB stats as MiniBar gauges | Sparkline, MiniBar, LogViewer, Panel (ROUNDED) |
| 2 | **Messages** | Message browser with **search-as-you-type** across all mail content, inline body preview snippets | Table (sortable/filterable), TextInput, Panel |
| 3 | **Threads** | Thread view with message correlation, participant list, timeline | Tree, Table, Timeline |
| 4 | **Agents** | Registered agents with activity sparklines, capability badges, last-seen indicators | Table (sortable), Sparkline per row, StatusDot |
| 5 | **Search** | **Global search-as-you-type** with facets (project, agent, date range) + live result preview. Modeled on frankentui Shakespeare/SQLite search examples | TextInput, List, Panel (split preview), Facet chips |
| 6 | **Reservations** | File reservations with TTL countdown progress bars, path grouping, conflict highlighting | Table, ProgressBar per row, Tree (path hierarchy) |
| 7 | **Tool Metrics** | Per-tool latency sparklines, call/error counts, MiniBar error rate gauges | Table, Sparkline, MiniBar |
| 8 | **System Health** | Connection probes, disk/memory usage, circuit breaker states, pool utilization | MiniBar gauges, StatusDot, Panel grid |
| 9 | **Timeline** | Chronological event stream with inspector panel, zoom, correlation lines | LogViewer, Panel (split detail) |
| 10 | **Projects** | Project list, routing, sibling relationships | Table, Tree |
| 11 | **Contacts** | Contact graph, policy surface, approval queue | Table, StatusDot, Panel |
| 12 | **Explorer** | Unified inbox/outbox explorer with direction and acknowledgement filters | Table, Panel, Filter chips |
| 13 | **Analytics** | Anomaly insight feed with confidence scoring and deep links | Table, Sparkline, Panel |
| 14 | **Attachments** | Attachment inventory with preview and provenance metadata | Table, Preview panel, StatusDot |
| 15 | **Archive Browser** | Two-pane Git archive browser with tree navigation and file preview | Tree, Panel, Preview pane |
| 16 | **ATC** | Snapshot-driven Air Traffic Controller surface with decision drill-in and retention visibility | Table, Panel, Status cards |

### Visual Requirements (Match Showcase Demo)

- **Borders**: ROUNDED by default (`╭╮╰╯`), HEAVY for emphasis, DOUBLE for critical alerts
- **Focus states**: Active panel has bright colored border + title highlight; inactive panels have dim borders
- **Color system**: All colors via semantic `TuiThemePalette` tokens — zero hardcoded `Color::Rgb(...)` anywhere
- **Theme cycling**: `Shift+T` rotates through Dark/Light/Solarized/Nord (minimum 4 themes)
- **Mouse support**: Click to focus panels, click table rows to select, scroll wheel in all scrollable areas
- **Keyboard**: `?` help overlay, `Ctrl+P` command palette (25+ actions), `Tab`/`Shift+Tab` panel focus cycling, number keys for screen switching
- **Shortcuts bar**: Always visible at bottom showing available shortcuts for current screen
- **Toasts**: Real-time event notifications via `NotificationQueue` overlay (auto-dismiss, severity-colored)
- **Responsive**: Panels reflow on terminal resize. No garbled layouts at any reasonable terminal size.

### Search-as-You-Type (Critical Feature)

This was requested multiple times and must be implemented exactly like the frankentui showcase search examples:

1. **Keystroke-driven**: Every character typed immediately filters/searches results. No "press Enter to search."
2. **Global scope**: Searches across message subjects, bodies, agent names, thread IDs — everything.
3. **Live preview**: Selected result shows full message body in adjacent preview panel.
4. **Faceted filtering**: Filter by project, agent, date range, importance level.
5. **Progressive search** — The goal is a fast potion-128M pass followed by smooth refinement with MiniLM-L6. Portable releases use lexical Search V3. Model-based retrieval requires a build with `hybrid`, `AM_SEARCH_SEMANTIC_ENABLED=true` and an available model. A hash fallback does not demonstrate model inference.
6. **Debounce**: Short debounce (50-100ms) to avoid hammering SQLite on every keystroke.

---

## Agent "Robot Mode" CLI

Use `am robot` for non-interactive inspection. Most commands default to TOON on a terminal and JSON when piped. Only `thread` and `message` accept Markdown (`md`), their default even when piped. Choose `--format json` explicitly for machine-readable output.

```bash
am robot status --project /backend --agent BlueLake --format json
am robot inbox --project /backend --agent BlueLake --limit 10 --format toon
am robot search "deployment failed" --project /backend --format json
am robot thread br-123 --project /backend --agent BlueLake --format md
am robot reservations --project /backend --agent BlueLake --conflicts
```

The reservations view is read-only. To change a lease, use `am file_reservations reserve`, `renew` or `release`, or the corresponding MCP tools. See the [command reference](README.md#robot-mode-am-robot).

---

## Agent Discovery and MCP Configuration

`am setup status` shows discovered clients and their configuration. Use `am setup run --dry-run` to preview the writes, `am setup run` to apply them, or `am serve-http --setup` to apply them for the requested server endpoint. Native setup uses `franken-agent-detection` and the configured home directories. Environment overrides and client-specific locations are covered in the [operator cookbook](docs/OPERATOR_COOKBOOK.md).

Setup merges Agent Mail entries with existing client configuration. It keeps the bearer token in the private canonical config, normally `${XDG_CONFIG_HOME:-$HOME/.config}/mcp-agent-mail/config.env`. Agent registration and transport policy remain explicit. Any move toward automatic client rewrites at bare startup would require deciding when those writes have operator authorization.

---

## Performance Architecture

### SQLite Hardening (Implemented)
- WAL mode, PRAGMA tuning, connection pooling
- Write-behind cache with dual indexing and deferred touch batching (30s flush)
- Async git commit coalescer (batches writes to avoid commit storms)

### frankensqlite Integration (Implemented, Hardening Ongoing)

The primary mailbox pool uses `DbConn` through `sqlmodel-frankensqlite`. The binaries also bundle C SQLite through `sqlmodel-sqlite` (`CanonicalDbConn`) for doctor, reconstruction and legacy import. ATC also uses `CanonicalDbConn` at runtime. For a file-backed mailbox, the experience ledger and rollups live in `atc.sqlite3` beside the primary database. See `open_canonical_atc_conn` in `crates/mcp-agent-mail-db/src/queries.rs` and `open_atc_sidecar_conn` in `pool.rs`.

The runtime pool pins autocommit writes to concurrent MVCC. The `health_check` field `sqlite_autocommit_write_mode` reports the observed mode. Explicit transactions default to `BEGIN IMMEDIATE`. Eligible paths can opt into `BEGIN CONCURRENT` with `FSQLITE_CONCURRENT_MODE=true`.

The long-term goal is full FrankenSQLite ownership of runtime data with independent recovery checks. Qualify page-level concurrency, conflict handling, WAL durability and crash recovery before changing defaults. The target of 128 concurrent writers still needs workload evidence.

### ATC decisions and learning

The default executor mode is `shadow` and experience writes default to `off`. An active estimator alone grants no authority to send mail or release reservations.

The [method ledger](crates/mcp-agent-mail-core/src/atc_transparency.rs) marks six families active. They update Bayesian beliefs, minimize expected loss, apply conformal risk checks, monitor calibration with an e-process, detect changes with CUSUM and adapt the work budget.

Four families are marked inactive. Empirical Bayes shrinkage, regret-bounded policy adaptation and value-of-information optimization are Phase 3 proposals. Kaplan–Meier survival analysis collects observations, but its estimates do not drive liveness decisions. The [engine](crates/mcp-agent-mail-server/src/atc_engine.rs) already tracks regret and ranks probes using entropy and recency. The [assumptions registry](crates/mcp-agent-mail-core/src/atc_assumptions.rs) identifies the sequential probability ratio test (SPRT) as a placeholder. The engine resets `sprt_log_lr` and makes no decision from it.

### asupersync Everywhere

The workspace uses Asupersync for async work and HTTP. Its structured-concurrency context flows from callers. The [workspace rules](AGENTS.md) describe the dependency boundary and production feature checks.

---

## Tool Documentation Preservation

> "The documentation for each MCP tool, the way that incorrect tool calls are handled, etc. from the original Python project are MASTERPIECES OF ENGINEERING AND THE RESULT OF MONTHS OF WORK AND RESEARCH. EVERY SINGLE ELEMENT OF THEM — LITERALLY TO THE LAST PUNCTUATION MARKS — MUST BE PRESERVED EXACTLY IN THIS RUST VERSION."

The original goal was exact preservation of Python documentation and error handling. The current compatibility contract allows Rust-specific wording while preserving the supported calls and useful guidance.

The unfiltered server exposes 47 MCP tools and 25 logical resources. The inventory includes 38 compatibility tools plus 9 Rust-native tools. The [conformance suite](crates/mcp-agent-mail-conformance/README.md) checks names, input schemas, error envelopes and resource coverage. It rejects empty descriptions while allowing revised prose. Required arguments may be relaxed but cannot become stricter.

---

## Console Output Quality

### Startup Banner
Rich ASCII art "MCP MAIL" logo in bright cyan, server config table (ROUNDED borders, bright blue), DB stats table, success message. Full parity with Python's `rich_logger.py:display_startup_banner()`.

### Tool Call Logging
Structured panels for each tool invocation showing: tool name, parameters (with sensitive values masked as `●●●●●●●●`), duration, result summary. Not raw JSON dumps.

### ANSI Garbling Fix (Critical)
The staircase garbling bug was caused by pushing ANSI-escaped strings into `LogPane` via `Text::raw()`, which treated escape codes as visible characters. The fix is an `ansi_to_text()` converter that properly parses ANSI SGR sequences into styled `ftui::text::Text` objects. This must be bulletproof — zero garbling under any circumstances.

### Emoji Width Handling
VS16 (U+FE0F) variation selectors must be stripped before width calculation in `grapheme_width()`. Text-default emoji with VS16 render as 1 cell in most terminals but `unicode-display-width` reports 2. The fix is framework-level in `ftui-core` so all users benefit automatically.

---

## Testing Philosophy

- **Real dependencies** — Exercise actual databases, Git repositories, transports and file I/O on decisive paths. Document substitutes and compensating tests in the [verification coverage ledger](docs/VERIFICATION_COVERAGE_LEDGER.md).
- **Conformance testing** — Captured behavior fixtures cover 37 compatibility tools. The remaining tool, `fetch_topic`, has shared schema and description coverage plus topic-bearing router tests. Rust-native tools have separate checks.
- **E2E test scripts** with detailed logging across all transports (stdio, HTTP, CLI)
- **Stress tests** — Concurrent operations, pool exhaustion recovery, cache coherency under load
- **Property tests** — Fuzzing for edge cases in parsing, validation, serialization
- **Every required test must pass** — Resolve failures and flakes. Run long stress campaigns and external-fixture cases marked `#[ignore]` explicitly when qualifying those paths. Report skipped and unexecuted tests separately.

---

## What's NOT Part of This Vision

- Live browser mirroring of the terminal console remains [deferred](docs/SPEC-browser-parity-contract-deferred.md). The original prototype is parked in `experimental/mcp-agent-mail-wasm`. The separate `crates/mcp-agent-mail-dashboard-wasm` supports browser replay. Both are excluded from the main Cargo workspace. The server provides the `/mail` HTML inspection and overseer UI.
- Multi-machine federation (single-machine, multi-agent coordination only)
- Backwards compatibility shims (no users yet, do it right with zero tech debt)

---

## Priority Stack (What to Fix/Build First)

1. **Reliable `am` startup** — Keep interactive launch, live attach, explicit setup, and headless operation reliable across supported platforms.
2. **Fix ANSI garbling** — Zero garbled output anywhere in the TUI. Ever.
3. **Search-as-you-type** — Keep filtering and previews responsive while mail arrives.
4. **Visual polish to showcase quality** — Theme system, semantic colors, focus states, rounded borders, mouse support.
5. **All 16 screens fully implemented** — No placeholder stubs. Every screen uses real widgets with real data.
6. **Robot mode CLI** — Agent-optimized `am robot` subcommands with JSON/TOON/Markdown output.
7. **FrankenSQLite hardening** — Keep the live path on FrankenSQLite and qualify opt-in concurrent writes under realistic workloads.

---

*This document represents the canonical, synthesized product vision. When in doubt about what to build or how, refer here. Later user statements always override earlier ones.*
