# Runbook: Legacy Python -> Rust Import (`am legacy`, `am upgrade`)

Last updated: 2026-12-22

## Goal

Migrate an existing Python-era Agent Mail installation (SQLite DB + Git-backed storage root) to the Rust schema and tooling without mutating the source, with an auditable receipt.

## Command Surface

- `am legacy detect`
- `am legacy import`
- `am legacy status`
- `am upgrade`

## Safety Model

1. `am legacy import` resolves DB/storage paths using precedence rules.
2. It opens the source only through canonical SQLite read-only access.
3. It creates a new target DB with SQLite's online backup API, copies the source storage root, and migrates only those targets.
4. It verifies canonical readability of both source and target, then runs target `PRAGMA integrity_check` and core-table count checks.
5. It writes a JSON receipt under `<target_storage_root>/legacy_import_receipts/`.
6. It runs setup refresh (`am setup run --yes`) and records whether refresh succeeded.
7. It sets `DATABASE_URL` and `STORAGE_ROOT` in the user's `config.env` to the new mailbox, so that the next server opens it. A server never takes these two from a project's `.env`. If `config.env` already selects another mailbox that is in use, that one stays selected; the receipt then has `selected_for_server: false` and a warning with the two values to set.

Messages, recipients with their read and acknowledgement times, agents with their registration tokens, contacts, reservations and reply parents keep their IDs and values. Two things in the Python `projects` table have no counterpart here: `archived_at` (a project archived in Python is an ordinary one afterwards; the receipt names each) and `admin_token_hash`.

## Path Resolution Precedence

For DB and storage root independently:

1. Explicit CLI flags (`--db`, `--storage-root`)
2. Process environment (`DATABASE_URL`, `STORAGE_ROOT`)
3. Project `.env` under `--search-root`
4. User env file (`~/.mcp_agent_mail/.env`, then `~/mcp_agent_mail/.env`)
5. Legacy defaults

## Typical Workflows

### 1) Detect only

```bash
am legacy detect --search-root /abs/path/to/project
am legacy detect --search-root /abs/path/to/project --json
```

### 2) Dry-run import plan (no writes)

```bash
am legacy import --auto --search-root /abs/path/to/project --dry-run --yes
```

### 3) Copy-only import (default)

```bash
am legacy import --auto --search-root /abs/path/to/project --yes
```

### 4) Explicit source + target paths

```bash
am legacy import \
  --db /abs/path/to/storage.sqlite3 \
  --storage-root /abs/path/to/.mcp_agent_mail_git_mailbox_repo \
  --target-db /abs/path/to/storage.rust.sqlite3 \
  --target-storage-root /abs/path/to/.mcp_agent_mail_git_mailbox_repo-rust \
  --yes
```

### 5) One-command orchestrated upgrade

```bash
am upgrade --search-root /abs/path/to/project --yes
```

Behavior:

1. Detect legacy installation markers.
2. If found, run legacy import (auto path resolution).
3. If not found, run setup refresh only.

### 6) View import history

```bash
am legacy status --search-root /abs/path/to/project
am legacy status --search-root /abs/path/to/project --json
```

This reads the receipts of the copy beside the source, or those of the mailbox that `config.env` selects. For any other target, pass `--storage-root <target_storage_root>`.

## Rollback Procedure

The source database and storage root are never changed by import. To go back, stop the Rust server and start the Python server again in its own directory: its `.env` still names the source. Mail sent through the Rust server since the import is only in the target.

If target validation fails, keep the target paths for inspection and retry with new target paths after resolving the reported failure.

## Operational Checks After Successful Import

1. `am legacy status --json` shows the new receipt.
2. `integrity_check_ok` is `true` in receipt.
3. `setup_refresh_ok` is `true` (or warning documented if false).
4. `selected_for_server` is `true`. Restart a Rust server that was already running.
5. Core table counts are non-zero where expected for active installs.
6. Agent workflow sanity smoke test succeeds:

```bash
am mail status /abs/path/to/project
```

## Troubleshooting

### `no legacy installation detected`

Run with JSON output and inspect marker details:

```bash
am legacy detect --search-root /abs/path --json
```

Then retry with explicit DB/storage flags.

### `target storage root already exists and is not empty`

Use a fresh target path. Legacy import never overwrites or migrates the source in place.

### `integrity_check failed after migration`

Do not continue; inspect the target failure and confirm the source remains readable before retrying with fresh target paths.

### setup refresh warning

Import may still be successful. Retry setup explicitly:

```bash
am setup run --yes --project-dir /abs/path/to/project
```
