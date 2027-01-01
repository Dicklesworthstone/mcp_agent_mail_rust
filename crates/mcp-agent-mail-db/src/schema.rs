//! Database schema creation and migrations
//!
//! Creates all tables, indexes, and FTS5 virtual tables.

use crate::DbConn;
use asupersync::{Cx, Outcome};
use sqlmodel_core::{Connection, Error as SqlError, Value};
use sqlmodel_schema::{Migration, MigrationRunner, MigrationStatus};
use std::collections::HashSet;
use std::time::Duration;

// Schema creation SQL - no runtime dependencies needed

/// SQL statements for creating the database schema
pub const CREATE_TABLES_SQL: &str = r"
-- Projects table
CREATE TABLE IF NOT EXISTS projects (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slug TEXT NOT NULL UNIQUE,
    human_key TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_slug ON projects(slug);
CREATE INDEX IF NOT EXISTS idx_projects_human_key ON projects(human_key);
CREATE INDEX IF NOT EXISTS idx_projects_created_id_desc ON projects(created_at DESC, id DESC);

-- Products table
CREATE TABLE IF NOT EXISTS products (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    product_uid TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_products_uid ON products(product_uid);
CREATE INDEX IF NOT EXISTS idx_products_name ON products(name);

-- Product-Project links (many-to-many)
CREATE TABLE IF NOT EXISTS product_project_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    product_id INTEGER NOT NULL REFERENCES products(id),
    project_id INTEGER NOT NULL REFERENCES projects(id),
    created_at INTEGER NOT NULL,
    UNIQUE(product_id, project_id)
);

-- Agents table
CREATE TABLE IF NOT EXISTS agents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    name TEXT NOT NULL,
    program TEXT NOT NULL,
    model TEXT NOT NULL,
    task_description TEXT NOT NULL DEFAULT '',
    inception_ts INTEGER NOT NULL,
    last_active_ts INTEGER NOT NULL,
    attachments_policy TEXT NOT NULL DEFAULT 'auto',
    contact_policy TEXT NOT NULL DEFAULT 'auto',
    reaper_exempt INTEGER NOT NULL DEFAULT 0,
    registration_token TEXT,
    retired_at INTEGER,
    UNIQUE(project_id, name)
);
CREATE INDEX IF NOT EXISTS idx_agents_project_name ON agents(project_id, name);
CREATE INDEX IF NOT EXISTS idx_agents_last_active_id_desc ON agents(last_active_ts DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_agents_project_active ON agents(project_id, retired_at, last_active_ts DESC);

-- Explicit deregistration ledger. Agent rows and all message history remain intact.
CREATE TABLE IF NOT EXISTS agent_deregistrations (
    agent_id INTEGER PRIMARY KEY REFERENCES agents(id),
    deregistered_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_deregistrations_ts ON agent_deregistrations(deregistered_at);

-- Messages table
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    sender_id INTEGER NOT NULL REFERENCES agents(id),
    thread_id TEXT,
    topic TEXT COLLATE NOCASE,
    subject TEXT NOT NULL,
    body_md TEXT NOT NULL,
    importance TEXT NOT NULL DEFAULT 'normal',
    ack_required INTEGER NOT NULL DEFAULT 0,
    created_ts INTEGER NOT NULL,
    recipients_json TEXT NOT NULL DEFAULT '{}',
    attachments TEXT NOT NULL DEFAULT '[]',
    archive_metadata_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_messages_project_created ON messages(project_id, created_ts);
CREATE INDEX IF NOT EXISTS idx_messages_project_thread_activity ON messages(project_id, thread_id, created_ts, id);
CREATE INDEX IF NOT EXISTS idx_messages_project_sender_created ON messages(project_id, sender_id, created_ts);
CREATE INDEX IF NOT EXISTS idx_messages_thread_id ON messages(thread_id);
CREATE INDEX IF NOT EXISTS idx_messages_project_topic ON messages(project_id, topic);
CREATE INDEX IF NOT EXISTS idx_messages_importance ON messages(importance);
CREATE INDEX IF NOT EXISTS idx_messages_created_ts ON messages(created_ts);
CREATE INDEX IF NOT EXISTS idx_msg_thread_created ON messages(thread_id, created_ts);
CREATE INDEX IF NOT EXISTS idx_msg_project_importance_created ON messages(project_id, importance, created_ts);
CREATE INDEX IF NOT EXISTS idx_messages_ack_required_id ON messages(ack_required, id);

-- Explicit logical thread changes do not rewrite immutable message artifacts.
-- No live-row foreign key: retention must preserve assignments for archived mail.
CREATE TABLE IF NOT EXISTS message_thread_assignments (
    message_id INTEGER PRIMARY KEY,
    assignment_json TEXT NOT NULL
);

-- Message recipients (many-to-many)
CREATE TABLE IF NOT EXISTS message_recipients (
    message_id INTEGER NOT NULL REFERENCES messages(id),
    agent_id INTEGER NOT NULL REFERENCES agents(id),
    kind TEXT NOT NULL DEFAULT 'to',
    read_ts INTEGER,
    ack_ts INTEGER,
    PRIMARY KEY(message_id, agent_id)
);
CREATE INDEX IF NOT EXISTS idx_message_recipients_agent ON message_recipients(agent_id);
CREATE INDEX IF NOT EXISTS idx_message_recipients_agent_message ON message_recipients(agent_id, message_id);
CREATE INDEX IF NOT EXISTS idx_mr_agent_ack ON message_recipients(agent_id, ack_ts);
CREATE INDEX IF NOT EXISTS idx_mr_ack_message ON message_recipients(ack_ts, message_id);

-- Project-addressed shared mailbox deliveries (GH#282). A message sent to the
-- `project:<slug>` recipient is stored ONCE, with exactly one delivery row
-- here, instead of a message_recipients row per agent. Every active agent of
-- the project other than the sender reads it from its inbox. `kind` is the
-- address slot the sender used (to or cc). This is not broadcast: nothing is
-- fanned out per agent at send time or at registration time.
CREATE TABLE IF NOT EXISTS project_mailbox_deliveries (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id),
    project_id INTEGER NOT NULL REFERENCES projects(id),
    kind TEXT NOT NULL DEFAULT 'to',
    delivered_ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_project_mailbox_deliveries_project_ts ON project_mailbox_deliveries(project_id, delivered_ts);

-- Per-agent read and acknowledgement state for project mailbox deliveries
-- (GH#282). Rows are created lazily, only when an agent marks a project
-- message read or acknowledges it, so reading the shared mailbox never
-- materializes per-agent delivery rows and never touches another agent.
CREATE TABLE IF NOT EXISTS project_mailbox_receipts (
    message_id INTEGER NOT NULL REFERENCES messages(id),
    agent_id INTEGER NOT NULL REFERENCES agents(id),
    read_ts INTEGER,
    ack_ts INTEGER,
    PRIMARY KEY(message_id, agent_id)
);
CREATE INDEX IF NOT EXISTS idx_project_mailbox_receipts_agent ON project_mailbox_receipts(agent_id, message_id);

-- File reservations table
CREATE TABLE IF NOT EXISTS file_reservations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    agent_id INTEGER NOT NULL REFERENCES agents(id),
    path_pattern TEXT NOT NULL,
    exclusive INTEGER NOT NULL DEFAULT 1,
    reason TEXT NOT NULL DEFAULT '',
    created_ts INTEGER NOT NULL,
    expires_ts INTEGER NOT NULL,
    released_ts INTEGER,
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0)
);
CREATE INDEX IF NOT EXISTS idx_file_reservations_project_released_expires ON file_reservations(project_id, released_ts, expires_ts);
CREATE INDEX IF NOT EXISTS idx_file_reservations_project_agent_released ON file_reservations(project_id, agent_id, released_ts);
CREATE INDEX IF NOT EXISTS idx_file_reservations_expires_ts ON file_reservations(expires_ts);
CREATE INDEX IF NOT EXISTS idx_file_reservations_released_expires_id ON file_reservations(released_ts, expires_ts, id, project_id);

-- File reservation release ledger (avoids mutating hot reservation rows in-place)
CREATE TABLE IF NOT EXISTS file_reservation_releases (
    reservation_id INTEGER PRIMARY KEY REFERENCES file_reservations(id),
    released_ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_file_reservation_releases_ts ON file_reservation_releases(released_ts);

-- Agent links (contact relationships)
CREATE TABLE IF NOT EXISTS agent_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    a_project_id INTEGER NOT NULL REFERENCES projects(id),
    a_agent_id INTEGER NOT NULL REFERENCES agents(id),
    b_project_id INTEGER NOT NULL REFERENCES projects(id),
    b_agent_id INTEGER NOT NULL REFERENCES agents(id),
    status TEXT NOT NULL DEFAULT 'pending',
    reason TEXT NOT NULL DEFAULT '',
    created_ts INTEGER NOT NULL,
    updated_ts INTEGER NOT NULL,
    expires_ts INTEGER,
    UNIQUE(a_project_id, a_agent_id, b_project_id, b_agent_id)
);
CREATE INDEX IF NOT EXISTS idx_agent_links_a_project ON agent_links(a_project_id);
CREATE INDEX IF NOT EXISTS idx_agent_links_b_project ON agent_links(b_project_id);
CREATE INDEX IF NOT EXISTS idx_agent_links_status ON agent_links(status);
CREATE INDEX IF NOT EXISTS idx_al_a_agent_status ON agent_links(a_project_id, a_agent_id, status);
CREATE INDEX IF NOT EXISTS idx_al_b_agent_status ON agent_links(b_project_id, b_agent_id, status);
CREATE INDEX IF NOT EXISTS idx_agent_links_updated_id_desc ON agent_links(updated_ts DESC, id DESC);

-- Transaction-coupled recovery snapshots. No live-row foreign keys: retention
-- and metadata repair must not erase a committed receipt or contact decision.
CREATE TABLE IF NOT EXISTS recovery_receipt_outbox (
    version INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id INTEGER NOT NULL,
    agent_id INTEGER NOT NULL,
    shared INTEGER NOT NULL CHECK (shared IN (0, 1)),
    read_ts INTEGER,
    ack_ts INTEGER,
    message_created_ts INTEGER NOT NULL,
    message_subject TEXT NOT NULL,
    message_project_id INTEGER NOT NULL,
    message_project_slug TEXT NOT NULL,
    message_project_human_key TEXT NOT NULL,
    agent_name TEXT NOT NULL,
    project_id INTEGER NOT NULL,
    project_slug TEXT NOT NULL,
    project_human_key TEXT NOT NULL,
    UNIQUE(message_id, agent_id, shared),
    CHECK (read_ts IS NOT NULL OR ack_ts IS NOT NULL),
    CHECK (shared = 0 OR project_id = message_project_id)
);

CREATE TABLE IF NOT EXISTS recovery_contact_outbox (
    version INTEGER PRIMARY KEY AUTOINCREMENT,
    contact_id INTEGER NOT NULL,
    status TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_ts INTEGER NOT NULL,
    updated_ts INTEGER NOT NULL,
    expires_ts INTEGER,
    from_agent_id INTEGER NOT NULL,
    from_agent_name TEXT NOT NULL,
    from_project_id INTEGER NOT NULL,
    from_project_slug TEXT NOT NULL,
    from_project_human_key TEXT NOT NULL,
    to_agent_id INTEGER NOT NULL,
    to_agent_name TEXT NOT NULL,
    to_project_id INTEGER NOT NULL,
    to_project_slug TEXT NOT NULL,
    to_project_human_key TEXT NOT NULL,
    UNIQUE(from_agent_id, to_agent_id)
);

-- A zero project_id snapshots a product, positive IDs snapshot complete links.
-- These records have no live-row foreign keys so committed recovery debt
-- survives removed source metadata until the archive acknowledges its version.
CREATE TABLE IF NOT EXISTS recovery_product_outbox (
    version INTEGER PRIMARY KEY AUTOINCREMENT,
    product_id INTEGER NOT NULL,
    product_uid TEXT NOT NULL,
    product_name TEXT NOT NULL,
    product_created_at INTEGER NOT NULL,
    project_id INTEGER NOT NULL DEFAULT 0,
    project_slug TEXT NOT NULL DEFAULT '',
    project_human_key TEXT NOT NULL DEFAULT '',
    link_created_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE(product_id, project_id)
);

-- Project sibling suggestions
CREATE TABLE IF NOT EXISTS project_sibling_suggestions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_a_id INTEGER NOT NULL REFERENCES projects(id),
    project_b_id INTEGER NOT NULL REFERENCES projects(id),
    score REAL NOT NULL,
    status TEXT NOT NULL DEFAULT 'suggested',
    rationale TEXT NOT NULL DEFAULT '',
    created_ts INTEGER NOT NULL,
    evaluated_ts INTEGER NOT NULL,
    confirmed_ts INTEGER,
    dismissed_ts INTEGER,
    UNIQUE(project_a_id, project_b_id)
);

-- Consumed registration-proof nonces (durable replay prevention for the
-- optional proof gate). A proof's (issuer_key, nonce) pair may be accepted at
-- most once. The composite PRIMARY KEY makes the consume atomic: an INSERT that
-- hits the constraint is a replay. `retain_until` is the proof's skewed expiry;
-- rows are pruned after that, so the table stays bounded. Durable + shared DB =
-- replay prevention that survives process restarts and spans processes, unlike
-- the previous in-memory store.
CREATE TABLE IF NOT EXISTS proof_gate_consumed_nonces (
    issuer_key TEXT NOT NULL,
    nonce TEXT NOT NULL,
    retain_until INTEGER NOT NULL,
    consumed_at INTEGER NOT NULL,
    PRIMARY KEY (issuer_key, nonce)
);
CREATE INDEX IF NOT EXISTS idx_proof_nonces_retain_until ON proof_gate_consumed_nonces(retain_until);

-- Client-supplied idempotency keys for mutating tool calls
-- (br-idempotency-keys-mutating-tools-h0x9k). A send_message / reply_message /
-- acknowledge_message / file_reservation_paths call carrying an `idempotency_key`
-- records the key here INSIDE the mutation's own transaction, so a client that
-- retries after its 30 s deadline (while the write already committed, per
-- br-hpv61) cannot double-apply it. Scoped per (project_id, tool). The composite
-- PRIMARY KEY makes the INSERT the atomic replay check. `payload_fingerprint`
-- detects same-key different-payload conflicts, `result_json` is the replayed
-- original result, and `expires_ts` bounds the retention window (default 24 h,
-- pruned on access). See crate::idempotency for the full contract.
-- NOTE: this comment must not contain a semicolon character -- CREATE_TABLES_SQL
-- is split on the statement separator to derive migrations, so one here would
-- corrupt the migration.
CREATE TABLE IF NOT EXISTS idempotency_keys (
    project_id INTEGER NOT NULL,
    tool TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    payload_fingerprint TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_ts INTEGER NOT NULL,
    expires_ts INTEGER NOT NULL,
    PRIMARY KEY (project_id, tool, idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expires ON idempotency_keys(expires_ts);

-- Per-physical-DB generation identity (br-n8qh6). A single row holds a random
-- hex token minted once, when this database file is first created. It survives
-- restarts (the row persists) but is re-minted whenever the DB is wiped and
-- re-created — i.e. exactly at a database *generation* boundary. File
-- reservation archive artifacts embed this token in their filename
-- (`id-<id>-g<generation>.json`) so a new generation's rowid-1 artifact can
-- never overwrite or collide with a prior generation's, and parity/reconstruct
-- can attribute each archive artifact to the generation that wrote it. The
-- CHECK pins the table to a single logical row.
CREATE TABLE IF NOT EXISTS db_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 0),
    generation_id TEXT NOT NULL
);

-- FTS5 virtual table for message search
-- Porter stemmer: run/running/runs → run. Unicode61: Unicode-aware tokenization.
-- remove_diacritics 2: normalize accented characters. prefix='2 3': fast prefix queries.
CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(
    message_id UNINDEXED,
    subject,
    body,
    tokenize='porter unicode61 remove_diacritics 2',
    prefix='2 3'
);
";

/// SQL for FTS triggers
pub const CREATE_FTS_TRIGGERS_SQL: &str = r"
-- Insert trigger for FTS
CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO fts_messages(message_id, subject, body)
    VALUES (NEW.id, NEW.subject, NEW.body_md);
END;

-- Delete trigger for FTS
CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
    DELETE FROM fts_messages WHERE message_id = OLD.id;
END;

-- Update trigger for FTS
CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
    DELETE FROM fts_messages WHERE message_id = OLD.id;
    INSERT INTO fts_messages(message_id, subject, body)
    VALUES (NEW.id, NEW.subject, NEW.body_md);
END;
";

/// SQL for WAL mode and performance settings.
///
/// Legacy-style PRAGMAs matching the Python `db.py` on-connect behavior.
///
/// Note: some PRAGMAs are database-wide (notably `journal_mode`). In the Rust
/// server we apply `journal_mode=WAL` once per sqlite file during pool warmup
/// (see `mcp-agent-mail-db/src/pool.rs`) to avoid high-concurrency races where
/// multiple connections simultaneously attempt WAL/migrations; per-connection
/// settings intentionally do not repeat that journal-mode transition.
///
/// - `journal_mode=WAL`: readers never block writers; writers never block readers
/// - `synchronous=NORMAL`: fsync on commit (not per-statement); safe with WAL
/// - `busy_timeout=15s`: bounded wait for locks; must stay below the 30s
///   ecosystem client deadline so a lock-contended query gives up before its
///   dispatch thread is abandoned (br-ovy6e). Keep the literal equal to
///   `mcp_agent_mail_core::config::DB_RUNTIME_BUSY_TIMEOUT_MS` (asserted by
///   `runtime_pragma_bundles_use_runtime_busy_timeout` in `pool.rs`); the
///   legacy Python 60s value outlived the 30s dispatch deadline and produced
///   zombie dispatch threads
/// - `wal_autocheckpoint=1000`: balanced checkpoint frequency for concurrent workloads
/// - `cache_size`: budget-aware, scales inversely with pool size (see [`build_conn_pragmas`])
/// - `mmap_size=256MB`: memory-mapped I/O for sequential scan acceleration
/// - `temp_store=MEMORY`: temp tables and indices stay in RAM (never hit disk)
/// - `threads=4`: allow `SQLite` to parallelize sorting and other internal work
/// - `journal_size_limit=256MB`: cap WAL file size; generous to avoid truncation races with readers
/// - `foreign_keys=OFF`: the statically linked `SQLite` is compiled with
///   `SQLITE_DEFAULT_FOREIGN_KEYS` which enables FK enforcement by default.
///   We must explicitly disable it because: (a) our schema uses `REFERENCES`
///   for documentation only, not for runtime enforcement; (b) FK checks on
///   every INSERT/UPDATE cause cascading failures when orphan data exists
///   (e.g. agents referencing deleted projects); (c) FK enforcement must be
///   the FIRST pragma since it is per-connection and must be set before any
///   DML.
pub const PRAGMA_SETTINGS_SQL: &str = r"
PRAGMA foreign_keys = OFF;
PRAGMA busy_timeout = 15000;
PRAGMA autocommit_retain = OFF;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA cache_size = -8192;
PRAGMA mmap_size = 268435456;
PRAGMA temp_store = MEMORY;
PRAGMA threads = 4;
PRAGMA journal_size_limit = 268435456;
";

/// Runtime startup PRAGMAs for file-backed mailboxes.
///
/// These are issued by the single startup init path before pooled connections
/// are exposed. The same bundle may run on migration, canonical follow-up, and
/// runtime init connections so every phase agrees on lock and journal mode.
pub const PRAGMA_DB_INIT_SQL: &str = r"
PRAGMA foreign_keys = OFF;
PRAGMA busy_timeout = 15000;
PRAGMA autocommit_retain = OFF;
PRAGMA journal_mode = WAL;
";

/// Base-only DB init PRAGMAs for isolated recovery/export paths.
///
/// Runtime startup must use [`PRAGMA_DB_INIT_SQL`] so Agent Mail always opens
/// file-backed mailboxes in WAL mode. This rollback-journal variant is reserved
/// for one-shot paths that intentionally avoid the normal pooled runtime.
///
/// `busy_timeout` deliberately stays at the generous 60s here: these one-shot
/// recovery/export paths run outside any dispatch deadline, so waiting out a
/// long lock is preferable to failing a recovery (br-ovy6e keeps only the
/// runtime bundles below that deadline).
pub const PRAGMA_DB_INIT_BASE_SQL: &str = r"
PRAGMA foreign_keys = OFF;
PRAGMA busy_timeout = 60000;
PRAGMA autocommit_retain = OFF;
PRAGMA journal_mode = 'DELETE';
";

/// Per-connection PRAGMAs (safe to run on every new connection).
///
/// IMPORTANT: `foreign_keys = OFF` must come first to override the
/// `SQLITE_DEFAULT_FOREIGN_KEYS` compile-time default before any DML.
/// `busy_timeout` comes next so lock waits apply to subsequent PRAGMAs.
/// `journal_mode` is intentionally omitted because it is database-wide and is
/// applied once during sqlite-file initialization; reissuing it per connection
/// turns ordinary pool acquires and durability probes into avoidable lock
/// contention.
pub const PRAGMA_CONN_SETTINGS_SQL: &str = r"
PRAGMA foreign_keys = OFF;
PRAGMA busy_timeout = 15000;
PRAGMA autocommit_retain = OFF;
PRAGMA synchronous = NORMAL;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA cache_size = -8192;
PRAGMA mmap_size = 268435456;
PRAGMA temp_store = MEMORY;
PRAGMA threads = 4;
PRAGMA journal_size_limit = 268435456;
";

/// Default total memory budget (in KB) for page caches across all pooled
/// connections.  Override at runtime via `Config::database_cache_budget_kb`
/// / the `DATABASE_CACHE_BUDGET_KB` environment variable.
pub const DEFAULT_CACHE_BUDGET_KB: usize = 512 * 1024;

/// Build per-connection PRAGMAs with a `cache_size` that respects the total
/// memory budget.
///
/// `max_connections` is the pool's maximum size.  `cache_budget_kb` is the
/// total page-cache budget across all connections (KiB); pass
/// `Config::database_cache_budget_kb` or [`DEFAULT_CACHE_BUDGET_KB`].
/// The per-connection cache is `cache_budget_kb / max_connections`, clamped
/// to \[2 MB, 64 MB\].
///
/// `journal_mode` is intentionally excluded here because the init gate applies
/// WAL once per database file; repeating that database-wide state change on
/// every connection creation amplifies lock contention.
///
/// Returns a SQL string suitable for `execute_raw()`.
#[must_use]
pub fn build_conn_pragmas(max_connections: usize, cache_budget_kb: usize) -> String {
    let per_conn_kb =
        (cache_budget_kb.checked_div(max_connections).unwrap_or(8192)).clamp(2048, 65536);

    format!(
        "\
PRAGMA foreign_keys = OFF;
PRAGMA busy_timeout = 15000;
PRAGMA autocommit_retain = OFF;
PRAGMA synchronous = NORMAL;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA cache_size = -{per_conn_kb};
PRAGMA mmap_size = 268435456;
PRAGMA temp_store = MEMORY;
PRAGMA threads = 4;
PRAGMA journal_size_limit = 268435456;
"
    )
}

/// Initialize the full database schema (tables, FTS5 virtual tables, triggers).
///
/// Prefer [`init_schema_sql_base`] for runtime DBs. The full schema keeps
/// legacy FTS objects for explicit export/compatibility paths only.
#[must_use]
pub fn init_schema_sql() -> String {
    format!("{PRAGMA_SETTINGS_SQL}\n{CREATE_TABLES_SQL}\n{CREATE_FTS_TRIGGERS_SQL}")
}

/// Initialize the base database schema without FTS5 virtual tables, triggers, or PRAGMAs.
///
/// Safe for databases that will be opened by `FrankenConnection` (pure-Rust `SQLite`).
/// PRAGMAs are intentionally excluded because:
/// - The pool applies per-connection PRAGMAs separately via [`build_conn_pragmas`]
/// - The pool's init gate applies runtime DB init pragmas via
///   [`PRAGMA_DB_INIT_SQL`] before pooled connections open
///
/// Search queries automatically fall back to LIKE-based search when FTS5 tables are absent.
#[must_use]
pub fn init_schema_sql_base() -> String {
    // Strip the trailing FTS5 virtual table definition from CREATE_TABLES_SQL.
    // Everything before the "-- FTS5 virtual table" comment is base DDL.
    let base = CREATE_TABLES_SQL
        .find("-- FTS5 virtual table")
        .map_or(CREATE_TABLES_SQL, |idx| &CREATE_TABLES_SQL[..idx]);
    base.to_string()
}

/// Base-DDL index statements that depend on a column a later migration adds.
///
/// `messages.topic` arrives with v27 and `agents.retired_at` with v28.
/// [`schema_migrations`] defers these ids behind their column migrations; an
/// init path that executes the base DDL as one blob before migrations must
/// skip them the same way, or a pre-v27/v28 database fails with
/// "no such column".
pub const COLUMN_DEPENDENT_INDEX_MIGRATION_IDS: &[&str] = &[
    "v1_create_index_idx_agents_project_active",
    "v1_create_index_idx_messages_project_topic",
];

/// [`init_schema_sql_base`] without the column-dependent index statements.
///
/// For init paths that run the base DDL directly and then apply
/// [`schema_migrations`]: the deferred index migrations recreate those
/// indexes once their columns exist, so nothing is lost on a fresh database
/// and a legacy database no longer fails base init.
#[must_use]
pub fn init_schema_sql_base_deferring_column_dependent_indexes() -> String {
    let base = init_schema_sql_base();
    let mut kept = Vec::new();
    for chunk in base.split(';') {
        let stmt = chunk.trim();
        if stmt.is_empty() {
            continue;
        }
        let deferred = derive_migration_id_and_description(stmt)
            .is_some_and(|(id, _)| COLUMN_DEPENDENT_INDEX_MIGRATION_IDS.contains(&id.as_str()));
        if !deferred {
            kept.push(chunk.trim_end());
        }
    }
    let mut sql = kept.join(";");
    sql.push_str(";\n");
    sql
}

/// Schema version for migrations
pub const SCHEMA_VERSION: i32 = 1;

/// SQL for synchronizing SQLite `user_version` with the current schema version.
#[must_use]
pub fn schema_user_version_sql() -> String {
    format!("PRAGMA user_version = {SCHEMA_VERSION};")
}

/// Name of the schema migration tracking table.
///
/// Stored in the same `SQLite` database as the rest of Agent Mail data.
pub const MIGRATIONS_TABLE_NAME: &str = "mcp_agent_mail_migrations";

fn extract_ident_after_keyword(stmt: &str, keyword_lc: &str) -> Option<String> {
    let lower = stmt.to_ascii_lowercase();
    let idx = lower.find(keyword_lc)?;
    let after = stmt[idx + keyword_lc.len()..].trim_start();
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    let ident = after[..end].trim();
    if ident.is_empty() {
        None
    } else {
        Some(ident.to_string())
    }
}

fn derive_migration_id_and_description(stmt: &str) -> Option<(String, String)> {
    const CREATE_TABLE: &str = "create table if not exists ";
    const CREATE_INDEX: &str = "create index if not exists ";
    const CREATE_VIRTUAL_TABLE: &str = "create virtual table if not exists ";
    const CREATE_TRIGGER: &str = "create trigger if not exists ";

    if let Some(name) = extract_ident_after_keyword(stmt, CREATE_TABLE) {
        return Some((
            format!("v1_create_table_{name}"),
            format!("create table {name}"),
        ));
    }
    if let Some(name) = extract_ident_after_keyword(stmt, CREATE_INDEX) {
        return Some((
            format!("v1_create_index_{name}"),
            format!("create index {name}"),
        ));
    }
    if let Some(name) = extract_ident_after_keyword(stmt, CREATE_VIRTUAL_TABLE) {
        return Some((
            format!("v1_create_virtual_table_{name}"),
            format!("create virtual table {name}"),
        ));
    }
    if let Some(name) = extract_ident_after_keyword(stmt, CREATE_TRIGGER) {
        return Some((
            format!("v1_create_trigger_{name}"),
            format!("create trigger {name}"),
        ));
    }

    None
}

fn extract_trigger_statements(sql: &str) -> Vec<&str> {
    let lower = sql.to_ascii_lowercase();
    let mut starts: Vec<usize> = Vec::new();
    let mut pos: usize = 0;
    while let Some(rel) = lower[pos..].find("create trigger if not exists") {
        let start = pos + rel;
        starts.push(start);
        pos = start + 1;
    }

    let mut out: Vec<&str> = Vec::new();
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(sql.len());
        let stmt = sql[start..end].trim();
        if !stmt.is_empty() {
            out.push(stmt);
        }
    }
    out
}

const TRG_INBOX_STATS_INSERT_COMPAT_SQL: &str = "CREATE TRIGGER IF NOT EXISTS trg_inbox_stats_insert \
         AFTER INSERT ON message_recipients \
         BEGIN \
             INSERT OR IGNORE INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
             VALUES ( \
                 NEW.agent_id, \
                 0, \
                 0, \
                 0, \
                 (SELECT m.created_ts FROM messages m WHERE m.id = NEW.message_id) \
             ); \
             UPDATE inbox_stats SET \
                 total_count = total_count + 1, \
                 unread_count = unread_count + 1, \
                 ack_pending_count = ack_pending_count + \
                     COALESCE((SELECT m.ack_required FROM messages m WHERE m.id = NEW.message_id), 0), \
                 last_message_ts = MAX(COALESCE(last_message_ts, 0), \
                     COALESCE((SELECT m.created_ts FROM messages m WHERE m.id = NEW.message_id), 0)) \
             WHERE agent_id = NEW.agent_id; \
         END";

/// Every recipient insertion receives a durable, recipient-local delivery
/// sequence in the same transaction as the message. It is deliberately
/// independent from `messages.id`: archive recovery and historical imports may
/// preserve message ids without preserving a monitor's delivery position.
const TRG_INBOX_DELIVERY_EVENTS_RECIPIENT_INSERT_SQL: &str = "CREATE TRIGGER IF NOT EXISTS trg_inbox_delivery_events_recipient_insert \
         AFTER INSERT ON message_recipients \
         BEGIN \
             INSERT OR IGNORE INTO inbox_delivery_events \
                 (project_id, agent_id, message_id, kind, delivered_ts) \
             SELECT m.project_id, NEW.agent_id, NEW.message_id, NEW.kind, m.created_ts \
             FROM messages AS m WHERE m.id = NEW.message_id; \
         END";

const PROJECT_EVENT_SCOPE_MIGRATION: &str = "v33_project_scoped_inbox_delivery_events";

// Both predicates below are migration history, not the evolving read policy.
// In particular, changing visible_to_viewer_sql! must never change an applied
// v34 checksum. A policy change needs its own checked trigger replacement.
macro_rules! cursor_delete_trigger_sql {
    ($visibility:expr) => {
        concat!(
            "CREATE TRIGGER IF NOT EXISTS trg_inbox_delivery_cursor_delete ",
            "AFTER DELETE ON inbox_delivery_events BEGIN ",
                "INSERT INTO inbox_delivery_cursor_state ",
                    "(project_id, scope, scope_id, tail_seq, pruned_through_seq) ",
                "VALUES (OLD.project_id, CASE WHEN OLD.agent_id IS NULL THEN 'project' ELSE 'agent' END, ",
                        "COALESCE(OLD.agent_id, OLD.project_id), OLD.seq, ",
                        "CASE WHEN OLD.agent_id IS NULL THEN 0 ELSE OLD.seq END) ",
                "ON CONFLICT (project_id, scope, scope_id) DO UPDATE SET ",
                    "tail_seq = MAX(inbox_delivery_cursor_state.tail_seq, excluded.tail_seq), ",
                    "pruned_through_seq = MAX(inbox_delivery_cursor_state.pruned_through_seq, excluded.pruned_through_seq); ",
                "INSERT INTO inbox_delivery_cursor_state ",
                    "(project_id, scope, scope_id, tail_seq, pruned_through_seq) ",
                "SELECT OLD.project_id, 'agent', viewer.id, OLD.seq, OLD.seq ",
                "FROM agents AS viewer ",
                "JOIN messages AS m ON m.id = OLD.message_id ",
                "JOIN project_mailbox_deliveries AS d ON d.message_id = m.id ",
                "WHERE OLD.agent_id IS NULL AND OLD.kind = 'project' AND ",
                $visibility,
                " ON CONFLICT (project_id, scope, scope_id) DO UPDATE SET ",
                    "tail_seq = MAX(inbox_delivery_cursor_state.tail_seq, excluded.tail_seq), ",
                    "pruned_through_seq = MAX(inbox_delivery_cursor_state.pruned_through_seq, excluded.pruned_through_seq); ",
            "END"
        )
    };
}

const V34_CURSOR_DELETE_TRIGGER_SQL: &str = cursor_delete_trigger_sql!(
    "d.project_id = viewer.project_id \
     AND m.project_id = d.project_id \
     AND m.sender_id <> viewer.id \
     AND viewer.retired_at IS NULL \
     AND viewer.inception_ts <= m.created_ts \
     AND LOWER(COALESCE(viewer.contact_policy, 'auto')) <> 'block_all' \
     AND NOT EXISTS (SELECT 1 FROM message_recipients direct \
                     WHERE direct.message_id = d.message_id AND direct.agent_id = viewer.id)"
);

const SHARED_CURSOR_LIFECYCLE_MIGRATION: &str = "v35_replace_shared_cursor_delete_lifecycle";
const V35_CURSOR_DELETE_TRIGGER_SQL: &str = cursor_delete_trigger_sql!(
    "d.project_id = viewer.project_id \
     AND m.project_id = d.project_id \
     AND m.sender_id <> viewer.id \
     AND viewer.retired_at IS NULL \
     AND NOT EXISTS (SELECT 1 FROM agent_deregistrations lifecycle WHERE lifecycle.agent_id = viewer.id) \
     AND viewer.inception_ts <= m.created_ts \
     AND LOWER(COALESCE(viewer.contact_policy, 'auto')) <> 'block_all' \
     AND NOT EXISTS (SELECT 1 FROM message_recipients direct \
                     WHERE direct.message_id = d.message_id AND direct.agent_id = viewer.id)"
);
const SHARED_CURSOR_LIFECYCLE_STATEMENTS: &[&str] = &[
    "DROP TRIGGER trg_inbox_delivery_cursor_delete",
    V35_CURSOR_DELETE_TRIGGER_SQL,
];

// Keep v29 SQL/checksums frozen. Only identity changes that can affect an
// existing message invalidate lexical documents. Inserting a previously
// missing referenced identity remains observable, including orphan imports.
const RELEVANT_LEXICAL_IDENTITY_MIGRATION: &str = "v36_relevant_lexical_identity_changes";
const V36_SENDER_INDEX_SQL: &str =
    "CREATE INDEX IF NOT EXISTS idx_messages_sender_id ON messages(sender_id)";

macro_rules! relevant_lexical_identity_trigger_sql {
    ($table:literal, $event:literal, $suffix:literal, $predicate:literal) => {
        concat!(
            "CREATE TRIGGER IF NOT EXISTS trg_lexical_clock_",
            $table,
            "_",
            $suffix,
            " AFTER ",
            $event,
            " ON ",
            $table,
            " WHEN ",
            $predicate,
            " BEGIN ",
            "UPDATE lexical_change_clock SET revision = revision + 1, ",
            "rewrite_revision = rewrite_revision + 1 WHERE id = 1; END"
        )
    };
}

const V36_AGENT_INSERT_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "agents",
    "INSERT",
    "insert",
    "EXISTS (SELECT 1 FROM messages WHERE sender_id = NEW.id)"
);
const V36_AGENT_UPDATE_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "agents",
    "UPDATE OF id, name",
    "update",
    "(NEW.id IS NOT OLD.id OR NEW.name IS NOT OLD.name) \
     AND (EXISTS (SELECT 1 FROM messages WHERE sender_id = OLD.id) \
          OR EXISTS (SELECT 1 FROM messages WHERE sender_id = NEW.id))"
);
const V36_AGENT_DELETE_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "agents",
    "DELETE",
    "delete",
    "EXISTS (SELECT 1 FROM messages WHERE sender_id = OLD.id)"
);
const V36_PROJECT_INSERT_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "projects",
    "INSERT",
    "insert",
    "EXISTS (SELECT 1 FROM messages WHERE project_id = NEW.id)"
);
const V36_PROJECT_UPDATE_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "projects",
    "UPDATE OF id, slug",
    "update",
    "(NEW.id IS NOT OLD.id OR NEW.slug IS NOT OLD.slug) \
     AND (EXISTS (SELECT 1 FROM messages WHERE project_id = OLD.id) \
          OR EXISTS (SELECT 1 FROM messages WHERE project_id = NEW.id))"
);
const V36_PROJECT_DELETE_SQL: &str = relevant_lexical_identity_trigger_sql!(
    "projects",
    "DELETE",
    "delete",
    "EXISTS (SELECT 1 FROM messages WHERE project_id = OLD.id)"
);

const RELEVANT_LEXICAL_IDENTITY_TRIGGERS: &[(&str, &str, &str, &str)] = &[
    (
        "agents",
        "insert",
        "trg_lexical_clock_agents_insert",
        V36_AGENT_INSERT_SQL,
    ),
    (
        "agents",
        "update",
        "trg_lexical_clock_agents_update",
        V36_AGENT_UPDATE_SQL,
    ),
    (
        "agents",
        "delete",
        "trg_lexical_clock_agents_delete",
        V36_AGENT_DELETE_SQL,
    ),
    (
        "projects",
        "insert",
        "trg_lexical_clock_projects_insert",
        V36_PROJECT_INSERT_SQL,
    ),
    (
        "projects",
        "update",
        "trg_lexical_clock_projects_update",
        V36_PROJECT_UPDATE_SQL,
    ),
    (
        "projects",
        "delete",
        "trg_lexical_clock_projects_delete",
        V36_PROJECT_DELETE_SQL,
    ),
];
const RELEVANT_LEXICAL_IDENTITY_STATEMENTS: &[&str] = &[
    V36_SENDER_INDEX_SQL,
    "DROP TRIGGER trg_lexical_clock_agents_insert",
    V36_AGENT_INSERT_SQL,
    "DROP TRIGGER trg_lexical_clock_agents_update",
    V36_AGENT_UPDATE_SQL,
    "DROP TRIGGER trg_lexical_clock_agents_delete",
    V36_AGENT_DELETE_SQL,
    "DROP TRIGGER trg_lexical_clock_projects_insert",
    V36_PROJECT_INSERT_SQL,
    "DROP TRIGGER trg_lexical_clock_projects_update",
    V36_PROJECT_UPDATE_SQL,
    "DROP TRIGGER trg_lexical_clock_projects_delete",
    V36_PROJECT_DELETE_SQL,
];

// One atomic migration, including its ledger entry. Keep the historical v25
// and v32 SQL/checksums intact. Project events have no recipient agent; NULL
// expresses that without inventing an agent or weakening direct-event FKs.
// Copy seq verbatim and retain sqlite_sequence even when retention removed
// the newest (or every) event, so an issued cursor can never be reused.
pub(crate) const PROJECT_EVENT_SCOPE_STATEMENTS: &[&str] = &[
    "CREATE TABLE inbox_delivery_events_v33 (\
        seq INTEGER PRIMARY KEY AUTOINCREMENT,\
        project_id INTEGER NOT NULL REFERENCES projects(id),\
        agent_id INTEGER REFERENCES agents(id),\
        message_id INTEGER NOT NULL REFERENCES messages(id),\
        kind TEXT NOT NULL,\
        delivered_ts INTEGER NOT NULL,\
        UNIQUE(agent_id, message_id),\
        CHECK ((kind = 'project' AND agent_id IS NULL) OR \
               (kind <> 'project' AND agent_id IS NOT NULL))\
    )",
    "INSERT INTO inbox_delivery_events_v33 \
        (seq, project_id, agent_id, message_id, kind, delivered_ts) \
     SELECT seq, project_id, \
            CASE WHEN kind = 'project' AND agent_id = 0 THEN NULL ELSE agent_id END, \
            message_id, kind, delivered_ts FROM inbox_delivery_events ORDER BY seq",
    "INSERT INTO sqlite_sequence (name, seq) \
     SELECT 'inbox_delivery_events_v33', seq FROM sqlite_sequence \
     WHERE name = 'inbox_delivery_events' \
       AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'inbox_delivery_events_v33')",
    "UPDATE sqlite_sequence SET seq = MAX(seq, COALESCE(\
        (SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'inbox_delivery_events'), 0)) \
     WHERE name = 'inbox_delivery_events_v33'",
    "DROP TRIGGER IF EXISTS trg_inbox_delivery_events_recipient_insert",
    "DROP TRIGGER IF EXISTS trg_messages_cascade_project_mailbox",
    "DROP TABLE inbox_delivery_events",
    "ALTER TABLE inbox_delivery_events_v33 RENAME TO inbox_delivery_events",
    "CREATE INDEX idx_inbox_delivery_events_agent_seq ON inbox_delivery_events(agent_id, seq)",
    "CREATE UNIQUE INDEX idx_inbox_delivery_events_project_message \
     ON inbox_delivery_events(project_id, message_id) WHERE agent_id IS NULL",
    TRG_INBOX_DELIVERY_EVENTS_RECIPIENT_INSERT_SQL,
    "CREATE TRIGGER trg_messages_cascade_project_mailbox \
     AFTER DELETE ON messages BEGIN \
         DELETE FROM project_mailbox_receipts WHERE message_id = OLD.id; \
         DELETE FROM project_mailbox_deliveries WHERE message_id = OLD.id; \
         DELETE FROM inbox_delivery_events WHERE message_id = OLD.id AND agent_id IS NULL; \
     END",
];

const INBOX_DELIVERY_CURSOR_SEEK_MIGRATION: &str = "v40_inbox_delivery_cursor_seek";
const INBOX_DELIVERY_CURSOR_SEEK_STATEMENTS: [&str; 3] = [
    "ALTER TABLE inbox_delivery_events \
     ADD COLUMN cursor_seq INTEGER GENERATED ALWAYS AS (seq) VIRTUAL",
    "CREATE INDEX IF NOT EXISTS idx_inbox_delivery_events_agent_cursor_seq \
     ON inbox_delivery_events(agent_id, cursor_seq)",
    "CREATE INDEX IF NOT EXISTS idx_inbox_delivery_events_project_kind_cursor_seq \
     ON inbox_delivery_events(project_id, kind, cursor_seq)",
];

const V28_AGENT_DEREGISTRATION_BACKFILL: &str = "v28_backfill_agent_deregistrations";

// This definition has already been recorded in migration ledgers. Keep its
// exact bytes so existing mailboxes still pass checksum validation. The
// compatibility execution below fixes LIKE's case folding for pending upgrades
// without rewriting any already-applied ledger or deregistration evidence.
const V28_AGENT_DEREGISTRATION_BACKFILL_SQL: &str = "INSERT OR IGNORE INTO agent_deregistrations (agent_id, deregistered_at) \
     SELECT id, last_active_ts FROM agents \
     WHERE task_description LIKE '[DEREGISTERED %'";

const V28_AGENT_DEREGISTRATION_BACKFILL_EXACT_SQL: &str = "INSERT OR IGNORE INTO agent_deregistrations (agent_id, deregistered_at) \
     SELECT id, last_active_ts FROM agents \
     WHERE substr(task_description, 1, 14) = '[DEREGISTERED ' COLLATE BINARY";

fn migration_execution_sql(migration: &Migration) -> &str {
    // Restrict compatibility execution to the exact historical definition;
    // an unrelated or edited migration must retain ordinary drift detection.
    if migration.id == V28_AGENT_DEREGISTRATION_BACKFILL
        && migration.up == V28_AGENT_DEREGISTRATION_BACKFILL_SQL
    {
        V28_AGENT_DEREGISTRATION_BACKFILL_EXACT_SQL
    } else {
        &migration.up
    }
}

/// Physical statements of an authored migration. Table rebuilds and owned
/// trigger replacements run as a unit; their complete SQL remains covered by
/// the migration checksum. The frozen v28 backfill uses the same exact-prefix
/// compatibility execution for runtime upgrades and canonical reconstruction.
/// Callers own the surrounding migration transaction.
pub(crate) fn migration_sql_statements(migration: &Migration) -> Vec<&str> {
    if migration.id == PROJECT_EVENT_SCOPE_MIGRATION {
        PROJECT_EVENT_SCOPE_STATEMENTS.to_vec()
    } else if migration.id == SHARED_CURSOR_LIFECYCLE_MIGRATION {
        SHARED_CURSOR_LIFECYCLE_STATEMENTS.to_vec()
    } else if migration.id == RELEVANT_LEXICAL_IDENTITY_MIGRATION {
        RELEVANT_LEXICAL_IDENTITY_STATEMENTS.to_vec()
    } else if migration.id == INBOX_DELIVERY_CURSOR_SEEK_MIGRATION {
        INBOX_DELIVERY_CURSOR_SEEK_STATEMENTS.to_vec()
    } else if let Some(statements) = recovery_trigger_replacement(&migration.id)
        && migration.up == statements.join(";\n")
    {
        statements.iter().map(String::as_str).collect()
    } else {
        vec![migration_execution_sql(migration)]
    }
}

fn is_owned_cursor_delete_trigger_sql(sql: &str) -> bool {
    [V34_CURSOR_DELETE_TRIGGER_SQL, V35_CURSOR_DELETE_TRIGGER_SQL]
        .into_iter()
        .any(|authored| {
            sql == authored
                || sql.strip_prefix("CREATE TRIGGER ")
                    == authored.strip_prefix("CREATE TRIGGER IF NOT EXISTS ")
        })
}

/// Recognize only the exact owned versions. SQLite may remove IF NOT EXISTS
/// from its stored creation prefix; whitespace and literal changes elsewhere
/// can alter visibility and must not be accepted as equivalent.
fn owned_cursor_delete_trigger(rows: &[sqlmodel_core::Row]) -> Result<Option<String>, SqlError> {
    let mut found = None;
    for row in rows {
        let name = row.get_named::<String>("name")?;
        if !name.eq_ignore_ascii_case("trg_inbox_delivery_cursor_delete") {
            continue;
        }
        let sql = row.get_named::<String>("sql")?;
        if found.is_some()
            || name != "trg_inbox_delivery_cursor_delete"
            || row.get_named::<String>("type")? != "trigger"
            || row.get_named::<String>("tbl_name")? != "inbox_delivery_events"
            || !is_owned_cursor_delete_trigger_sql(&sql)
        {
            return Err(SqlError::Custom(
                "refuses unsupported definition of trg_inbox_delivery_cursor_delete; preserve or migrate this schema before retrying"
                    .to_string(),
            ));
        }
        found = Some(sql);
    }
    Ok(found)
}

fn same_owned_creation_sql(actual: &str, authored: &str, kind: &str) -> bool {
    if actual == authored {
        return true;
    }
    let stored_prefix = format!("CREATE {kind} ");
    let authored_prefix = format!("CREATE {kind} IF NOT EXISTS ");
    let Some(authored_body) = authored.strip_prefix(authored_prefix.as_str()) else {
        return false;
    };
    actual.strip_prefix(stored_prefix.as_str()) == Some(authored_body)
}

/// Capture only exact owned versions. This also protects the temporary
/// removal/restoration of external references during a legacy v15 rebuild.
fn owned_lexical_identity_triggers(
    rows: &[sqlmodel_core::Row],
) -> Result<Vec<(String, String)>, SqlError> {
    let historical = schema_migrations();
    let mut owned = Vec::new();
    for &(table, suffix, name, replacement) in RELEVANT_LEXICAL_IDENTITY_TRIGGERS {
        let old_id = format!("v29_lexical_clock_{table}_{suffix}");
        let original = historical
            .iter()
            .find(|entry| entry.id == old_id)
            .expect("historical lexical trigger migration exists");
        let mut found = false;
        for row in rows {
            let actual_name = row.get_named::<String>("name")?;
            if !actual_name.eq_ignore_ascii_case(name) {
                continue;
            }
            let sql = row.get_named::<String>("sql")?;
            if found
                || actual_name != name
                || row.get_named::<String>("type")? != "trigger"
                || row.get_named::<String>("tbl_name")? != table
                || !(same_owned_creation_sql(&sql, &original.up, "TRIGGER")
                    || same_owned_creation_sql(&sql, replacement, "TRIGGER"))
            {
                return Err(SqlError::Custom(format!(
                    "refuses unsupported definition of {name}; preserve or migrate this schema before retrying"
                )));
            }
            found = true;
            owned.push((actual_name, sql));
        }
    }
    Ok(owned)
}

/// The v38, v43 and v45 receipt-recovery triggers live on `message_recipients` and
/// `project_mailbox_receipts` but read `messages`. On a legacy mailbox the
/// base pass installs them before the deferred canonical v15 rebuild, and
/// SQLite revalidates them during that rebuild's DROP/RENAME gap. Capture only
/// the exact authored versions so the rebuild can remove and restore them;
/// refuse any other definition under those names before any DDL.
fn owned_recovery_receipt_triggers(
    rows: &[sqlmodel_core::Row],
) -> Result<Vec<(String, String)>, SqlError> {
    let mut owned = Vec::new();
    for update in [false, true] {
        let suffix = if update { "update" } else { "insert" };
        for shared in [false, true] {
            let (lane, table) = if shared {
                ("shared", "project_mailbox_receipts")
            } else {
                ("direct", "message_recipients")
            };
            let name = format!("trg_recovery_{lane}_receipt_{suffix}");
            let authored = [
                recovery_receipt_outbox_trigger(shared, update),
                recovery_receipt_lookup_trigger(shared, update, false),
                recovery_receipt_lookup_trigger(shared, update, true),
            ];
            let mut found = false;
            for row in rows {
                let actual_name = row.get_named::<String>("name")?;
                if !actual_name.eq_ignore_ascii_case(&name) {
                    continue;
                }
                let sql = row.get_named::<String>("sql")?;
                if found
                    || actual_name != name
                    || row.get_named::<String>("type")? != "trigger"
                    || row.get_named::<String>("tbl_name")? != table
                    || !authored
                        .iter()
                        .any(|text| same_owned_creation_sql(&sql, text, "TRIGGER"))
                {
                    return Err(SqlError::Custom(format!(
                        "refuses unsupported definition of {name}; preserve or migrate this schema before retrying"
                    )));
                }
                found = true;
                owned.push((actual_name, sql));
            }
        }
    }
    Ok(owned)
}

/// Trigger replacement is allowed only for exact versions owned by Agent
/// Mail. Preserve customized schemas by rejecting them before any DDL. A
/// restored schema may already contain v36 without its ledger entry.
fn validate_relevant_lexical_identity_schema(
    migration: &Migration,
    rows: &[sqlmodel_core::Row],
) -> Result<(), SqlError> {
    if migration.up != RELEVANT_LEXICAL_IDENTITY_STATEMENTS.join(";\n") {
        return Err(SqlError::Custom(
            "lexical identity migration differs from its checked statements".to_string(),
        ));
    }
    let owned = owned_lexical_identity_triggers(rows)?;
    for &(_, _, name, _) in RELEVANT_LEXICAL_IDENTITY_TRIGGERS {
        if !owned.iter().any(|(actual, _)| actual == name) {
            return Err(SqlError::Custom(format!(
                "lexical identity migration requires existing owned trigger {name}"
            )));
        }
    }
    for row in rows {
        let name = row.get_named::<String>("name")?;
        if name.eq_ignore_ascii_case("idx_messages_sender_id")
            && (name != "idx_messages_sender_id"
                || row.get_named::<String>("type")? != "index"
                || row.get_named::<String>("tbl_name")? != "messages"
                || !same_owned_creation_sql(
                    &row.get_named::<String>("sql")?,
                    V36_SENDER_INDEX_SQL,
                    "INDEX",
                ))
        {
            return Err(SqlError::Custom(
                "refuses unsupported definition of idx_messages_sender_id".to_string(),
            ));
        }
    }
    Ok(())
}

/// Shared preflight for runtime upgrades and canonical reconstruction. All
/// destructive statements remain inside the caller's migration transaction.
pub(crate) fn validate_multi_statement_migration_schema(
    migration: &Migration,
    rows: &[sqlmodel_core::Row],
) -> Result<(), SqlError> {
    if migration.id == SHARED_CURSOR_LIFECYCLE_MIGRATION {
        if migration.up != SHARED_CURSOR_LIFECYCLE_STATEMENTS.join(";\n") {
            return Err(SqlError::Custom(
                "shared cursor lifecycle migration definition differs from its checked statements"
                    .to_string(),
            ));
        }
        if owned_cursor_delete_trigger(rows)?.is_none() {
            return Err(SqlError::Custom(
                "shared cursor lifecycle migration requires the existing owned cursor-delete trigger"
                    .to_string(),
            ));
        }
        Ok(())
    } else if migration.id == RELEVANT_LEXICAL_IDENTITY_MIGRATION {
        validate_relevant_lexical_identity_schema(migration, rows)
    } else if let Some(statements) = recovery_trigger_replacement(&migration.id) {
        if migration.up != statements.join(";\n") {
            return Err(SqlError::Custom(format!(
                "migration {} differs from its checked statements",
                migration.id
            )));
        }
        Ok(())
    } else if migration.id == INBOX_DELIVERY_CURSOR_SEEK_MIGRATION {
        if migration.up != INBOX_DELIVERY_CURSOR_SEEK_STATEMENTS.join(";\n") {
            return Err(SqlError::Custom(
                "inbox cursor seek migration definition differs from its checked statements"
                    .to_string(),
            ));
        }
        Ok(())
    } else {
        validate_project_event_rebuild_schema(migration, rows)
    }
}

/// Inspect the complete persistent schema, including references from views,
/// triggers on other tables, and child foreign keys, before the v33 rebuild.
pub(crate) const PROJECT_EVENT_SCHEMA_SQL: &str =
    "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE sql IS NOT NULL";

/// A rebuild must not silently discard custom columns, indexes or triggers,
/// or temporarily invalidate an unrecognized view/foreign-key dependency.
/// Refuse those schemas before any DDL; the surrounding migration transaction
/// keeps the old ledger usable and leaves its migration record pending.
pub(crate) fn validate_project_event_rebuild_schema(
    migration: &Migration,
    rows: &[sqlmodel_core::Row],
) -> Result<(), SqlError> {
    fn normalized(sql: &str) -> String {
        sql.split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
            .replace(" if not exists ", " ")
            .trim_end_matches(';')
            .to_string()
    }
    if migration.id != PROJECT_EVENT_SCOPE_MIGRATION {
        return Ok(());
    }
    let authored = schema_migrations();
    let mut found_table = false;
    for row in rows {
        let kind = row.get_named::<String>("type")?;
        let name = row.get_named::<String>("name")?;
        let table = row.get_named::<String>("tbl_name")?;
        let sql = row.get_named::<String>("sql")?;
        if !sql.to_ascii_lowercase().contains("inbox_delivery_events")
            && !table.eq_ignore_ascii_case("inbox_delivery_events")
            && !matches!(
                name.to_ascii_lowercase().as_str(),
                "inbox_delivery_events"
                    | "idx_inbox_delivery_events_agent_seq"
                    | "trg_inbox_delivery_events_recipient_insert"
                    | "trg_messages_cascade_project_mailbox"
            )
        {
            continue;
        }
        let expected_id = match (kind.as_str(), name.as_str()) {
            ("table", "inbox_delivery_events") => {
                found_table = true;
                "v25_create_inbox_delivery_events"
            }
            ("index", "idx_inbox_delivery_events_agent_seq") => {
                "v25_idx_inbox_delivery_events_agent_seq"
            }
            ("trigger", "trg_inbox_delivery_events_recipient_insert") => {
                "v25_trg_inbox_delivery_events_recipient_insert"
            }
            ("trigger", "trg_messages_cascade_project_mailbox") => {
                "v32_trg_messages_cascade_project_mailbox"
            }
            _ => "",
        };
        if !authored.iter().any(|expected| {
            expected.id == expected_id && normalized(&expected.up) == normalized(&sql)
        }) {
            return Err(SqlError::Custom(format!(
                "project event migration refuses unsupported {kind} {name}; \
                 preserve or migrate this custom schema before retrying"
            )));
        }
    }
    if !found_table {
        return Err(SqlError::Custom(
            "project event migration requires the existing inbox_delivery_events table".to_string(),
        ));
    }
    Ok(())
}

// This exact statement (including its comment and whitespace) was already
// recorded with a checksum before v30. The latest bootstrap DDL may evolve;
// an applied migration may not. Fresh and existing ledgers both add the new
// column through v30 without weakening drift detection or rewriting history.
const V1_CREATE_MESSAGES_MIGRATION_SQL: &str = r"-- Messages table
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    sender_id INTEGER NOT NULL REFERENCES agents(id),
    thread_id TEXT,
    topic TEXT COLLATE NOCASE,
    subject TEXT NOT NULL,
    body_md TEXT NOT NULL,
    importance TEXT NOT NULL DEFAULT 'normal',
    ack_required INTEGER NOT NULL DEFAULT 0,
    created_ts INTEGER NOT NULL,
    recipients_json TEXT NOT NULL DEFAULT '{}',
    attachments TEXT NOT NULL DEFAULT '[]'
)";

// Preserve the already-applied v1 checksum as the bootstrap schema gains
// revision ordering. Existing ledgers add the column through v37 instead.
const V1_CREATE_FILE_RESERVATIONS_MIGRATION_SQL: &str = r"-- File reservations table
CREATE TABLE IF NOT EXISTS file_reservations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES projects(id),
    agent_id INTEGER NOT NULL REFERENCES agents(id),
    path_pattern TEXT NOT NULL,
    exclusive INTEGER NOT NULL DEFAULT 1,
    reason TEXT NOT NULL DEFAULT '',
    created_ts INTEGER NOT NULL,
    expires_ts INTEGER NOT NULL,
    released_ts INTEGER
)";

// Keep the exact text of the v38 migrations for installed ledgers.
fn recovery_receipt_outbox_trigger(shared: bool, update: bool) -> String {
    let shared_delivery = if shared {
        " AND a.project_id = m.project_id AND EXISTS (\
         SELECT 1 FROM project_mailbox_deliveries d \
         WHERE d.message_id = m.id AND d.project_id = m.project_id)"
    } else {
        ""
    };
    let source = format!(
        "FROM messages m JOIN projects p ON p.id = m.project_id \
         JOIN agents a ON a.id = NEW.agent_id \
         JOIN projects ap ON ap.id = a.project_id \
         WHERE m.id = NEW.message_id{shared_delivery}"
    );
    receipt_snapshot_trigger(
        shared,
        update,
        "",
        &format!("NOT EXISTS (SELECT 1 {source})"),
        &format!(
            "m.created_ts, m.subject, p.id, p.slug, p.human_key, \
             a.name, ap.id, ap.slug, ap.human_key {source}"
        ),
    )
}

// br-kp1in.13: the native engine scans the agents, projects and deliveries for
// v38's joins, so recording one receipt took 17 ms among 3,100 agents and 44 ms
// for a project delivery. Reach every source row by its primary key instead. As
// in v42, the projection has no FROM clause and always emits exactly one row.
//
// That still takes 6 ms, so a batch records its receipts beforehand
// (`recovery_state::record_reads_ahead`), and v45 (`skip_recorded`) skips what
// is already there. Keep the exact text of both for installed ledgers: a
// mailbox does not open if a migration it has applied reads differently.
fn recovery_receipt_lookup_trigger(shared: bool, update: bool, skip_recorded: bool) -> String {
    const MESSAGE_PROJECT: &str = "(SELECT project_id FROM messages WHERE id = NEW.message_id)";
    const AGENT_PROJECT: &str = "(SELECT project_id FROM agents WHERE id = NEW.agent_id)";
    let no_shared_delivery = if shared {
        format!(
            " OR {AGENT_PROJECT} IS NOT {MESSAGE_PROJECT} \
             OR NOT EXISTS (SELECT 1 FROM project_mailbox_deliveries \
             WHERE message_id = NEW.message_id AND project_id = {MESSAGE_PROJECT})"
        )
    } else {
        String::new()
    };
    let not_recorded = if skip_recorded {
        format!(
            " AND NOT EXISTS (SELECT 1 FROM recovery_receipt_outbox \
             WHERE message_id = NEW.message_id AND agent_id = NEW.agent_id AND shared = {} \
             AND read_ts IS NEW.read_ts AND ack_ts IS NEW.ack_ts)",
            i32::from(shared)
        )
    } else {
        String::new()
    };
    // A missing message or agent has no project either.
    receipt_snapshot_trigger(
        shared,
        update,
        &not_recorded,
        &format!(
            "NOT EXISTS (SELECT 1 FROM projects WHERE id = {MESSAGE_PROJECT}) \
             OR NOT EXISTS (SELECT 1 FROM projects WHERE id = {AGENT_PROJECT}){no_shared_delivery}"
        ),
        &format!(
            "(SELECT created_ts FROM messages WHERE id = NEW.message_id), \
             (SELECT subject FROM messages WHERE id = NEW.message_id), \
             {MESSAGE_PROJECT}, (SELECT slug FROM projects WHERE id = {MESSAGE_PROJECT}), \
             (SELECT human_key FROM projects WHERE id = {MESSAGE_PROJECT}), \
             (SELECT name FROM agents WHERE id = NEW.agent_id), \
             {AGENT_PROJECT}, (SELECT slug FROM projects WHERE id = {AGENT_PROJECT}), \
             (SELECT human_key FROM projects WHERE id = {AGENT_PROJECT})"
        ),
    )
}

fn receipt_snapshot_trigger(
    shared: bool,
    update: bool,
    not_recorded: &str,
    missing_source: &str,
    identities: &str,
) -> String {
    let (table, lane, shared_value) = if shared {
        ("project_mailbox_receipts", "shared", 1)
    } else {
        ("message_recipients", "direct", 0)
    };
    let (event, suffix, changed) = if update {
        (
            "UPDATE OF read_ts, ack_ts, message_id, agent_id",
            "update",
            " AND (OLD.read_ts IS NOT NEW.read_ts OR OLD.ack_ts IS NOT NEW.ack_ts \
             OR OLD.message_id IS NOT NEW.message_id OR OLD.agent_id IS NOT NEW.agent_id)",
        )
    } else {
        ("INSERT", "insert", "")
    };
    // Delete then insert also works when the outer statement uses OR IGNORE:
    // its conflict policy must not turn an inner replacement into stale debt.
    // RAISE is explicit so a missing identity cannot silently capture zero rows.
    format!(
        "CREATE TRIGGER IF NOT EXISTS trg_recovery_{lane}_receipt_{suffix} \
         AFTER {event} ON {table} \
         WHEN (NEW.read_ts IS NOT NULL OR NEW.ack_ts IS NOT NULL){changed}{not_recorded} BEGIN \
             SELECT RAISE(ABORT, 'recovery receipt source identity is missing') \
             WHERE {missing_source}; \
             DELETE FROM recovery_receipt_outbox \
             WHERE message_id = NEW.message_id AND agent_id = NEW.agent_id AND shared = {shared_value}; \
             INSERT INTO recovery_receipt_outbox \
                 (message_id, agent_id, shared, read_ts, ack_ts, message_created_ts, message_subject, \
                  message_project_id, message_project_slug, message_project_human_key, \
                  agent_name, project_id, project_slug, project_human_key) \
             SELECT NEW.message_id, NEW.agent_id, {shared_value}, NEW.read_ts, NEW.ack_ts, \
                    {identities}; \
         END"
    )
}

const RECOVERY_CONTACT_SOURCE_V38_SQL: &str = "FROM agents a JOIN projects ap ON ap.id = a.project_id \
     JOIN agents b ON b.id = NEW.b_agent_id AND b.project_id = NEW.b_project_id \
     JOIN projects bp ON bp.id = b.project_id \
     WHERE a.id = NEW.a_agent_id AND a.project_id = NEW.a_project_id";

const RECOVERY_CONTACT_SOURCE_V39_SQL: &str = "FROM agents a JOIN projects ap ON ap.id = a.project_id \
     CROSS JOIN agents b JOIN projects bp ON bp.id = b.project_id \
     WHERE a.id = NEW.a_agent_id AND a.project_id = NEW.a_project_id \
     AND b.id = NEW.b_agent_id AND b.project_id = NEW.b_project_id";

pub(crate) const RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION: &str = "v39_recovery_contact_source_join";
pub(crate) const RECOVERY_CONTACT_LOOKUP_MIGRATION: &str = "v42_recovery_contact_endpoint_lookups";
pub(crate) const RECOVERY_RECEIPT_LOOKUP_MIGRATION: &str = "v43_recovery_receipt_source_lookups";
pub(crate) const RECOVERY_RECEIPT_SKIP_MIGRATION: &str = "v45_recovery_receipt_skip_recorded";

static RECOVERY_CONTACT_SOURCE_JOIN_STATEMENTS: std::sync::LazyLock<[String; 4]> =
    std::sync::LazyLock::new(|| {
        [
            "DROP TRIGGER IF EXISTS trg_recovery_contact_insert".to_string(),
            recovery_contact_outbox_trigger(false, RECOVERY_CONTACT_SOURCE_V39_SQL),
            "DROP TRIGGER IF EXISTS trg_recovery_contact_update".to_string(),
            recovery_contact_outbox_trigger(true, RECOVERY_CONTACT_SOURCE_V39_SQL),
        ]
    });

static RECOVERY_CONTACT_LOOKUP_STATEMENTS: std::sync::LazyLock<[String; 4]> =
    std::sync::LazyLock::new(|| {
        [
            "DROP TRIGGER IF EXISTS trg_recovery_contact_insert".to_string(),
            recovery_contact_lookup_trigger(false),
            "DROP TRIGGER IF EXISTS trg_recovery_contact_update".to_string(),
            recovery_contact_lookup_trigger(true),
        ]
    });

static RECOVERY_RECEIPT_LOOKUP_STATEMENTS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| recovery_receipt_lookup_statements(false));

static RECOVERY_RECEIPT_SKIP_STATEMENTS: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| recovery_receipt_lookup_statements(true));

fn recovery_receipt_lookup_statements(skip_recorded: bool) -> Vec<String> {
    let mut statements = Vec::new();
    for (update, suffix) in [(false, "insert"), (true, "update")] {
        for (shared, lane) in [(false, "direct"), (true, "shared")] {
            statements.push(format!(
                "DROP TRIGGER IF EXISTS trg_recovery_{lane}_receipt_{suffix}"
            ));
            statements.push(recovery_receipt_lookup_trigger(
                shared,
                update,
                skip_recorded,
            ));
        }
    }
    statements
}

/// The statements of a migration that replaces recovery triggers as a unit.
fn recovery_trigger_replacement(id: &str) -> Option<&'static [String]> {
    match id {
        RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION => {
            Some(RECOVERY_CONTACT_SOURCE_JOIN_STATEMENTS.as_slice())
        }
        RECOVERY_CONTACT_LOOKUP_MIGRATION => Some(RECOVERY_CONTACT_LOOKUP_STATEMENTS.as_slice()),
        RECOVERY_RECEIPT_LOOKUP_MIGRATION => Some(RECOVERY_RECEIPT_LOOKUP_STATEMENTS.as_slice()),
        RECOVERY_RECEIPT_SKIP_MIGRATION => Some(RECOVERY_RECEIPT_SKIP_STATEMENTS.as_slice()),
        _ => None,
    }
}

// Keep the exact text of the v38/v39 migrations for installed ledgers.
fn recovery_contact_outbox_trigger(update: bool, source: &str) -> String {
    contact_snapshot_trigger(
        update,
        &format!("NOT EXISTS (SELECT 1 {source})"),
        &format!(
            "a.id, a.name, ap.id, ap.slug, ap.human_key, \
             b.id, b.name, bp.id, bp.slug, bp.human_key {source}"
        ),
    )
}

// GH#427: the native engine can materialize the entire agent cross product
// before applying v39's WHERE clause. Validate each endpoint by primary key
// before replacing any pending snapshot, even with foreign keys disabled.
// The projection has no FROM clause and always emits exactly one row.
fn recovery_contact_lookup_trigger(update: bool) -> String {
    contact_snapshot_trigger(
        update,
        "NOT EXISTS (SELECT 1 FROM agents WHERE id = NEW.a_agent_id AND project_id = NEW.a_project_id) \
         OR NOT EXISTS (SELECT 1 FROM projects WHERE id = NEW.a_project_id) \
         OR NOT EXISTS (SELECT 1 FROM agents WHERE id = NEW.b_agent_id AND project_id = NEW.b_project_id) \
         OR NOT EXISTS (SELECT 1 FROM projects WHERE id = NEW.b_project_id)",
        "NEW.a_agent_id, (SELECT name FROM agents WHERE id = NEW.a_agent_id), \
         NEW.a_project_id, (SELECT slug FROM projects WHERE id = NEW.a_project_id), \
         (SELECT human_key FROM projects WHERE id = NEW.a_project_id), \
         NEW.b_agent_id, (SELECT name FROM agents WHERE id = NEW.b_agent_id), \
         NEW.b_project_id, (SELECT slug FROM projects WHERE id = NEW.b_project_id), \
         (SELECT human_key FROM projects WHERE id = NEW.b_project_id)",
    )
}

fn contact_snapshot_trigger(update: bool, missing_endpoint: &str, endpoints: &str) -> String {
    let (event, suffix, changed) = if update {
        (
            "UPDATE",
            "update",
            " WHEN OLD.id IS NOT NEW.id OR OLD.a_project_id IS NOT NEW.a_project_id \
             OR OLD.a_agent_id IS NOT NEW.a_agent_id OR OLD.b_project_id IS NOT NEW.b_project_id \
             OR OLD.b_agent_id IS NOT NEW.b_agent_id OR OLD.status IS NOT NEW.status \
             OR OLD.reason IS NOT NEW.reason OR OLD.created_ts IS NOT NEW.created_ts \
             OR OLD.updated_ts IS NOT NEW.updated_ts OR OLD.expires_ts IS NOT NEW.expires_ts",
        )
    } else {
        ("INSERT", "insert", "")
    };
    format!(
        "CREATE TRIGGER IF NOT EXISTS trg_recovery_contact_{suffix} \
         AFTER {event} ON agent_links{changed} BEGIN \
             SELECT RAISE(ABORT, 'recovery contact source identity is missing') \
             WHERE {missing_endpoint}; \
             DELETE FROM recovery_contact_outbox \
             WHERE from_agent_id = NEW.a_agent_id AND to_agent_id = NEW.b_agent_id; \
             INSERT INTO recovery_contact_outbox \
                 (contact_id, status, reason, created_ts, updated_ts, expires_ts, \
                  from_agent_id, from_agent_name, from_project_id, from_project_slug, from_project_human_key, \
                  to_agent_id, to_agent_name, to_project_id, to_project_slug, to_project_human_key) \
             SELECT NEW.id, NEW.status, NEW.reason, NEW.created_ts, NEW.updated_ts, NEW.expires_ts, \
                    {endpoints}; \
         END"
    )
}

fn recovery_product_outbox_trigger(update: bool) -> String {
    let (event, suffix, changed) = if update {
        (
            "UPDATE",
            "update",
            " WHEN OLD.id IS NOT NEW.id OR OLD.product_uid IS NOT NEW.product_uid \
             OR OLD.name IS NOT NEW.name OR OLD.created_at IS NOT NEW.created_at",
        )
    } else {
        ("INSERT", "insert", "")
    };
    let links = "FROM product_project_links l JOIN projects p ON p.id = l.project_id \
                 WHERE l.product_id = NEW.id";
    // Refresh embedded product identities in every current link snapshot too.
    // Delete only those live keys: unrelated retained snapshots remain debt.
    format!(
        "CREATE TRIGGER IF NOT EXISTS trg_recovery_product_{suffix} \
         AFTER {event} ON products{changed} BEGIN \
             SELECT RAISE(ABORT, 'recovery product link source identity is missing') \
             WHERE (SELECT COUNT(*) FROM product_project_links WHERE product_id = NEW.id) \
                != (SELECT COUNT(*) {links}); \
             DELETE FROM recovery_product_outbox WHERE product_id = NEW.id AND project_id = 0; \
             INSERT INTO recovery_product_outbox \
                 (product_id, product_uid, product_name, product_created_at) \
             VALUES (NEW.id, NEW.product_uid, NEW.name, NEW.created_at); \
             DELETE FROM recovery_product_outbox WHERE product_id = NEW.id AND project_id IN \
                 (SELECT project_id FROM product_project_links WHERE product_id = NEW.id); \
             INSERT INTO recovery_product_outbox \
                 (product_id, product_uid, product_name, product_created_at, \
                  project_id, project_slug, project_human_key, link_created_at) \
             SELECT NEW.id, NEW.product_uid, NEW.name, NEW.created_at, \
                    p.id, p.slug, p.human_key, l.created_at {links}; \
         END"
    )
}

fn recovery_product_link_outbox_trigger(update: bool) -> String {
    let (event, suffix, changed) = if update {
        (
            "UPDATE",
            "update",
            " WHEN OLD.product_id IS NOT NEW.product_id OR OLD.project_id IS NOT NEW.project_id \
             OR OLD.created_at IS NOT NEW.created_at",
        )
    } else {
        ("INSERT", "insert", "")
    };
    let source = "FROM products pr CROSS JOIN projects p \
                  WHERE pr.id = NEW.product_id AND p.id = NEW.project_id";
    format!(
        "CREATE TRIGGER IF NOT EXISTS trg_recovery_product_link_{suffix} \
         AFTER {event} ON product_project_links{changed} BEGIN \
             SELECT RAISE(ABORT, 'recovery product link source identity is missing') \
             WHERE NOT EXISTS (SELECT 1 {source}); \
             DELETE FROM recovery_product_outbox \
             WHERE product_id = NEW.product_id AND project_id = NEW.project_id; \
             INSERT INTO recovery_product_outbox \
                 (product_id, product_uid, product_name, product_created_at, \
                  project_id, project_slug, project_human_key, link_created_at) \
             SELECT pr.id, pr.product_uid, pr.name, pr.created_at, \
                    p.id, p.slug, p.human_key, NEW.created_at {source}; \
         END"
    )
}

/// Return the complete list of schema migrations.
///
/// Migrations are designed so each `up` is a single `SQLite` statement (compatible with
/// `DbConn::execute_sync`, which only executes the first
/// prepared statement). Triggers are included as single `CREATE TRIGGER ... END;` statements.
/// Multi-statement rebuilds and replacements execute through
/// [`migration_sql_statements`] in the same transaction as their ledger entry.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn schema_migrations() -> Vec<Migration> {
    let mut migrations: Vec<Migration> = Vec::new();
    let mut deferred_column_dependent_indexes: Vec<Migration> = Vec::new();

    for chunk in CREATE_TABLES_SQL.split(';') {
        let stmt = chunk.trim();
        if stmt.is_empty() {
            continue;
        }

        let Some((id, desc)) = derive_migration_id_and_description(stmt) else {
            continue;
        };

        let up = if id == "v1_create_table_messages" {
            V1_CREATE_MESSAGES_MIGRATION_SQL
        } else if id == "v1_create_table_file_reservations" {
            V1_CREATE_FILE_RESERVATIONS_MIGRATION_SQL
        } else {
            stmt
        };
        let migration = Migration::new(id, desc, up.to_string(), String::new());
        if COLUMN_DEPENDENT_INDEX_MIGRATION_IDS.contains(&migration.id.as_str()) {
            deferred_column_dependent_indexes.push(migration);
        } else {
            migrations.push(migration);
        }
    }

    // Drop legacy Python FTS triggers that conflict with the Rust triggers below.
    // The Python schema created triggers named `fts_messages_ai/ad/au` while the Rust
    // schema uses `messages_ai/ad/au`. When both exist, every message INSERT fires two
    // FTS insert triggers, causing constraint failures on the FTS5 rowid.
    for (suffix, desc) in [
        ("ai", "drop legacy fts insert trigger"),
        ("ad", "drop legacy fts delete trigger"),
        ("au", "drop legacy fts update trigger"),
    ] {
        migrations.push(Migration::new(
            format!("v2_drop_legacy_fts_trigger_{suffix}"),
            desc.to_string(),
            format!("DROP TRIGGER IF EXISTS fts_messages_{suffix}"),
            String::new(),
        ));
    }

    for stmt in extract_trigger_statements(CREATE_FTS_TRIGGERS_SQL) {
        let Some((id, desc)) = derive_migration_id_and_description(stmt) else {
            continue;
        };
        migrations.push(Migration::new(id, desc, stmt.to_string(), String::new()));
    }

    // v3: Convert legacy Python TEXT timestamps to INTEGER (i64 microseconds).
    // The Python schema used SQLAlchemy DATETIME columns that store ISO-8601 strings
    // like "2026-02-04 22:13:11.079199", but the Rust port expects i64 microseconds.
    // The conversion: strftime('%s', text) * 1000000 + fractional_micros
    let ts_conversion = legacy_text_timestamp_to_micros_sql;

    // projects.created_at
    migrations.push(Migration::new(
        "v3_fix_projects_text_timestamps".to_string(),
        "convert legacy TEXT created_at to INTEGER microseconds in projects".to_string(),
        format!(
            "UPDATE projects SET created_at = ({}) WHERE typeof(created_at) = 'text'",
            ts_conversion("created_at")
        ),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v3b_rebuild_projects_created_at_integer_affinity".to_string(),
        "rebuild legacy projects table when created_at has TEXT affinity".to_string(),
        "-- handled by the migration runner".to_string(),
        String::new(),
    ));

    // agents.inception_ts + last_active_ts
    migrations.push(Migration::new(
        "v3_fix_agents_text_timestamps".to_string(),
        "convert legacy TEXT timestamps to INTEGER microseconds in agents".to_string(),
        format!(
            "UPDATE agents SET \
             inception_ts = CASE WHEN typeof(inception_ts) = 'text' THEN ({}) ELSE inception_ts END, \
             last_active_ts = CASE WHEN typeof(last_active_ts) = 'text' THEN ({}) ELSE last_active_ts END \
             WHERE typeof(inception_ts) = 'text' OR typeof(last_active_ts) = 'text'",
            ts_conversion("inception_ts"),
            ts_conversion("last_active_ts")
        ),
        String::new(),
    ));

    // messages.created_ts
    migrations.push(Migration::new(
        "v3_fix_messages_text_timestamps".to_string(),
        "convert legacy TEXT created_ts to INTEGER microseconds in messages".to_string(),
        format!(
            "UPDATE messages SET created_ts = ({}) WHERE typeof(created_ts) = 'text'",
            ts_conversion("created_ts")
        ),
        String::new(),
    ));

    // file_reservations.created_ts + expires_ts + released_ts
    migrations.push(Migration::new(
        "v3_fix_file_reservations_text_timestamps".to_string(),
        "convert legacy TEXT timestamps to INTEGER microseconds in file_reservations".to_string(),
        format!(
            "UPDATE file_reservations SET \
             created_ts = CASE WHEN typeof(created_ts) = 'text' THEN ({}) ELSE created_ts END, \
             expires_ts = CASE WHEN typeof(expires_ts) = 'text' THEN ({}) ELSE expires_ts END, \
             released_ts = CASE WHEN typeof(released_ts) = 'text' THEN ({}) ELSE released_ts END \
             WHERE typeof(created_ts) = 'text' OR typeof(expires_ts) = 'text' OR typeof(released_ts) = 'text'",
            ts_conversion("created_ts"),
            ts_conversion("expires_ts"),
            ts_conversion("released_ts")
        ),
        String::new(),
    ));

    // products.created_at
    migrations.push(Migration::new(
        "v3_fix_products_text_timestamps".to_string(),
        "convert legacy TEXT created_at to INTEGER microseconds in products".to_string(),
        format!(
            "UPDATE products SET created_at = ({}) WHERE typeof(created_at) = 'text'",
            ts_conversion("created_at")
        ),
        String::new(),
    ));

    // product_project_links.created_at
    migrations.push(Migration::new(
        "v3_fix_product_project_links_text_timestamps".to_string(),
        "convert legacy TEXT created_at to INTEGER microseconds in product_project_links"
            .to_string(),
        format!(
            "UPDATE product_project_links SET created_at = ({}) WHERE typeof(created_at) = 'text'",
            ts_conversion("created_at")
        ),
        String::new(),
    ));

    // message_recipients.read_ts + ack_ts (both nullable)
    // Uses a composite WHERE so a single UPDATE handles both nullable columns.
    migrations.push(Migration::new(
        "v3_fix_message_recipients_text_timestamps".to_string(),
        "convert legacy TEXT timestamps to INTEGER microseconds in message_recipients".to_string(),
        format!(
            "UPDATE message_recipients SET \
             read_ts = CASE WHEN typeof(read_ts) = 'text' THEN ({}) ELSE read_ts END, \
             ack_ts  = CASE WHEN typeof(ack_ts)  = 'text' THEN ({}) ELSE ack_ts  END \
             WHERE typeof(read_ts) = 'text' OR typeof(ack_ts) = 'text'",
            ts_conversion("read_ts"),
            ts_conversion("ack_ts")
        ),
        String::new(),
    ));

    // agent_links.created_ts + updated_ts + expires_ts
    migrations.push(Migration::new(
        "v3_fix_agent_links_text_timestamps".to_string(),
        "convert legacy TEXT timestamps to INTEGER microseconds in agent_links".to_string(),
        format!(
            "UPDATE agent_links SET \
             created_ts = CASE WHEN typeof(created_ts) = 'text' THEN ({}) ELSE created_ts END, \
             updated_ts = CASE WHEN typeof(updated_ts) = 'text' THEN ({}) ELSE updated_ts END, \
             expires_ts = CASE WHEN typeof(expires_ts) = 'text' THEN ({}) ELSE expires_ts END \
             WHERE typeof(created_ts) = 'text' OR typeof(updated_ts) = 'text' OR typeof(expires_ts) = 'text'",
            ts_conversion("created_ts"),
            ts_conversion("updated_ts"),
            ts_conversion("expires_ts")
        ),
        String::new(),
    ));

    // project_sibling_suggestions: created_ts + evaluated_ts (required) +
    // confirmed_ts + dismissed_ts (nullable)
    migrations.push(Migration::new(
        "v3_fix_project_sibling_suggestions_text_timestamps".to_string(),
        "convert legacy TEXT timestamps to INTEGER microseconds in project_sibling_suggestions"
            .to_string(),
        format!(
            "UPDATE project_sibling_suggestions SET \
             created_ts   = CASE WHEN typeof(created_ts)   = 'text' THEN ({}) ELSE created_ts   END, \
             evaluated_ts = CASE WHEN typeof(evaluated_ts) = 'text' THEN ({}) ELSE evaluated_ts END, \
             confirmed_ts = CASE WHEN typeof(confirmed_ts) = 'text' THEN ({}) ELSE confirmed_ts END, \
             dismissed_ts = CASE WHEN typeof(dismissed_ts) = 'text' THEN ({}) ELSE dismissed_ts END \
             WHERE typeof(created_ts) = 'text' OR typeof(evaluated_ts) = 'text' \
               OR typeof(confirmed_ts) = 'text' OR typeof(dismissed_ts) = 'text'",
            ts_conversion("created_ts"),
            ts_conversion("evaluated_ts"),
            ts_conversion("confirmed_ts"),
            ts_conversion("dismissed_ts")
        ),
        String::new(),
    ));

    // ── v4: composite indexes for hot-path queries ──────────────────────
    // These cover the most frequent query patterns that previously required
    // full table scans or suboptimal single-column index usage.
    //
    // 1. message_recipients(agent_id, ack_ts) — ack-required / ack-overdue views
    //    Queries: list_unacknowledged_messages, fetch_unacked_for_agent
    migrations.push(Migration::new(
        "v4_idx_mr_agent_ack".to_string(),
        "composite index on message_recipients(agent_id, ack_ts) for ack views".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_mr_agent_ack ON message_recipients(agent_id, ack_ts)"
            .to_string(),
        String::new(),
    ));

    // 2. messages(thread_id, created_ts) — thread retrieval with ordering
    //    Queries: list_thread_messages, summarize_thread
    migrations.push(Migration::new(
        "v4_idx_msg_thread_created".to_string(),
        "composite index on messages(thread_id, created_ts) for thread queries".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_msg_thread_created ON messages(thread_id, created_ts)"
            .to_string(),
        String::new(),
    ));

    // 3. messages(project_id, importance, created_ts) — urgent-unread views
    //    Queries: fetch_inbox (urgent_only=true), views/urgent-unread resource
    migrations.push(Migration::new(
        "v4_idx_msg_project_importance_created".to_string(),
        "composite index on messages(project_id, importance, created_ts) for urgent views"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS idx_msg_project_importance_created ON messages(project_id, importance, created_ts)"
            .to_string(),
        String::new(),
    ));

    // 4. agent_links(a_project_id, a_agent_id, status) — outgoing contact queries
    //    Queries: list_contacts (outgoing), list_approved_contact_ids, is_contact_allowed
    migrations.push(Migration::new(
        "v4_idx_al_a_agent_status".to_string(),
        "composite index on agent_links(a_project_id, a_agent_id, status) for contact queries"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS idx_al_a_agent_status ON agent_links(a_project_id, a_agent_id, status)"
            .to_string(),
        String::new(),
    ));

    // 5. agent_links(b_project_id, b_agent_id, status) — incoming contact queries
    //    Queries: list_contacts (incoming), reverse contact lookups
    migrations.push(Migration::new(
        "v4_idx_al_b_agent_status".to_string(),
        "composite index on agent_links(b_project_id, b_agent_id, status) for reverse contact queries"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS idx_al_b_agent_status ON agent_links(b_project_id, b_agent_id, status)"
            .to_string(),
        String::new(),
    ));

    // 6. ANALYZE to update query planner statistics after new indexes
    migrations.push(Migration::new(
        "v4_analyze_after_indexes".to_string(),
        "run ANALYZE to update query planner statistics for new indexes".to_string(),
        "ANALYZE".to_string(),
        String::new(),
    ));

    // ── v5: FTS5 tokenizer upgrade ──────────────────────────────────────
    // Rebuild FTS table with porter stemmer, unicode61, and prefix indexes.
    // This enables stemming (run/running → run), accent-insensitive search,
    // and fast prefix queries (migrat* → migration, migratable, ...).
    //
    // Step 1: Drop the old FTS table (triggers on `messages` are unaffected;
    // they will resume working once the new table is created in step 2).
    migrations.push(Migration::new(
        "v5_drop_fts_for_tokenizer_rebuild".to_string(),
        "drop old FTS5 table for tokenizer rebuild".to_string(),
        "DROP TABLE IF EXISTS fts_messages".to_string(),
        String::new(),
    ));

    // Step 2: Recreate with porter stemmer + unicode61 + prefix indexes.
    migrations.push(Migration::new(
        "v5_create_fts_with_porter".to_string(),
        "create FTS5 table with porter stemmer, unicode61, and prefix indexes".to_string(),
        "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(\
             message_id UNINDEXED, \
             subject, \
             body, \
             tokenize='porter unicode61 remove_diacritics 2', \
             prefix='2 3'\
         )"
        .to_string(),
        String::new(),
    ));

    // Step 3: Rebuild FTS content from existing messages.
    migrations.push(Migration::new(
        "v5_rebuild_fts_content".to_string(),
        "rebuild FTS5 content from messages table after tokenizer upgrade".to_string(),
        "INSERT INTO fts_messages(message_id, subject, body) \
         SELECT id, subject, body_md FROM messages"
            .to_string(),
        String::new(),
    ));

    // ── v6: Materialized inbox aggregate counters ───────────────────────
    // Maintain per-agent counters (total, unread, ack_pending) via SQLite
    // triggers so that inbox stats are always O(1) instead of scanning
    // message_recipients. Triggers fire within the same transaction as the
    // write, so counters are always consistent.

    // Step 1: Create the inbox_stats table.
    migrations.push(Migration::new(
        "v6_create_inbox_stats".to_string(),
        "create inbox_stats table for materialized aggregate counters".to_string(),
        "CREATE TABLE IF NOT EXISTS inbox_stats (\
             agent_id INTEGER PRIMARY KEY REFERENCES agents(id), \
             total_count INTEGER NOT NULL DEFAULT 0, \
             unread_count INTEGER NOT NULL DEFAULT 0, \
             ack_pending_count INTEGER NOT NULL DEFAULT 0, \
             last_message_ts INTEGER\
         )"
        .to_string(),
        String::new(),
    ));

    // Step 2: Trigger — after INSERT into message_recipients, increment counters.
    migrations.push(Migration::new(
        "v6_trg_inbox_stats_insert".to_string(),
        "trigger to increment inbox_stats on new message recipient".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_inbox_stats_insert \
         AFTER INSERT ON message_recipients \
         BEGIN \
             INSERT INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
             VALUES ( \
                 NEW.agent_id, \
                 1, \
                 1, \
                 (SELECT CASE WHEN m.ack_required = 1 THEN 1 ELSE 0 END FROM messages m WHERE m.id = NEW.message_id), \
                 (SELECT m.created_ts FROM messages m WHERE m.id = NEW.message_id) \
             ) \
             ON CONFLICT(agent_id) DO UPDATE SET \
                 total_count = total_count + 1, \
                 unread_count = unread_count + 1, \
                 ack_pending_count = ack_pending_count + \
                     (SELECT CASE WHEN m.ack_required = 1 THEN 1 ELSE 0 END FROM messages m WHERE m.id = NEW.message_id), \
                 last_message_ts = MAX(COALESCE(last_message_ts, 0), \
                     (SELECT m.created_ts FROM messages m WHERE m.id = NEW.message_id)); \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 3: Trigger — after UPDATE of read_ts (mark read), decrement unread.
    migrations.push(Migration::new(
        "v6_trg_inbox_stats_mark_read".to_string(),
        "trigger to decrement unread_count when message marked read".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_inbox_stats_mark_read \
         AFTER UPDATE OF read_ts ON message_recipients \
         WHEN OLD.read_ts IS NULL AND NEW.read_ts IS NOT NULL \
         BEGIN \
             UPDATE inbox_stats SET \
                 unread_count = MAX(0, unread_count - 1) \
             WHERE agent_id = NEW.agent_id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 4: Trigger — after UPDATE of ack_ts (acknowledge), decrement ack_pending.
    migrations.push(Migration::new(
        "v6_trg_inbox_stats_ack".to_string(),
        "trigger to decrement ack_pending_count when message acknowledged".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_inbox_stats_ack \
         AFTER UPDATE OF ack_ts ON message_recipients \
         WHEN OLD.ack_ts IS NULL AND NEW.ack_ts IS NOT NULL \
         BEGIN \
             UPDATE inbox_stats SET \
                 ack_pending_count = MAX(0, ack_pending_count - 1) \
             WHERE agent_id = NEW.agent_id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 5: Backfill inbox_stats from existing data.
    migrations.push(Migration::new(
        "v6_backfill_inbox_stats".to_string(),
        "backfill inbox_stats from existing message_recipients data".to_string(),
        "INSERT OR REPLACE INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
         SELECT \
             r.agent_id, \
             COUNT(*) AS total_count, \
             SUM(CASE WHEN r.read_ts IS NULL THEN 1 ELSE 0 END) AS unread_count, \
             SUM(CASE WHEN m.ack_required = 1 AND r.ack_ts IS NULL THEN 1 ELSE 0 END) AS ack_pending_count, \
             MAX(m.created_ts) AS last_message_ts \
         FROM message_recipients r \
         JOIN messages m ON m.id = r.message_id \
         GROUP BY r.agent_id"
            .to_string(),
        String::new(),
    ));

    // ── v7: Search corpus FTS for agents + projects ──────────────────────
    // Add lightweight identity indexes without paying write amplification costs
    // on high-churn columns (e.g. `agents.last_active_ts`).

    migrations.push(Migration::new(
        "v7_create_fts_agents".to_string(),
        "create fts_agents for agent identity search".to_string(),
        "CREATE VIRTUAL TABLE IF NOT EXISTS fts_agents USING fts5(\
             agent_id UNINDEXED, \
             project_id UNINDEXED, \
             name, \
             task_description, \
             program UNINDEXED, \
             model UNINDEXED, \
             tokenize='porter unicode61 remove_diacritics 2', \
             prefix='2 3'\
         )"
        .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v7_create_fts_projects".to_string(),
        "create fts_projects for project identity search".to_string(),
        "CREATE VIRTUAL TABLE IF NOT EXISTS fts_projects USING fts5(\
             project_id UNINDEXED, \
             slug, \
             human_key, \
             tokenize='porter unicode61 remove_diacritics 2', \
             prefix='2 3'\
         )"
        .to_string(),
        String::new(),
    ));

    // Agents -> fts_agents triggers
    migrations.push(Migration::new(
        "v7_trg_fts_agents_insert".to_string(),
        "trigger to insert fts_agents on new agents".to_string(),
        "CREATE TRIGGER IF NOT EXISTS agents_ai \
         AFTER INSERT ON agents \
	         BEGIN \
	             INSERT INTO fts_agents(rowid, agent_id, project_id, name, task_description, program, model) \
	             VALUES (NEW.id, NEW.id, NEW.project_id, NEW.name, NEW.task_description, NEW.program, NEW.model); \
	         END"
	        .to_string(),
	        String::new(),
	    ));
    migrations.push(Migration::new(
        "v7_trg_fts_agents_delete".to_string(),
        "trigger to delete fts_agents on agent delete".to_string(),
        "CREATE TRIGGER IF NOT EXISTS agents_ad \
	         AFTER DELETE ON agents \
	         BEGIN \
	             DELETE FROM fts_agents WHERE rowid = OLD.id; \
	         END"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v7_trg_fts_agents_update".to_string(),
        "trigger to update fts_agents when indexed agent fields change".to_string(),
        "CREATE TRIGGER IF NOT EXISTS agents_au \
         AFTER UPDATE OF name, task_description, program, model ON agents \
	         BEGIN \
	             DELETE FROM fts_agents WHERE rowid = OLD.id; \
	             INSERT INTO fts_agents(rowid, agent_id, project_id, name, task_description, program, model) \
	             VALUES (NEW.id, NEW.id, NEW.project_id, NEW.name, NEW.task_description, NEW.program, NEW.model); \
	         END"
	        .to_string(),
	        String::new(),
	    ));

    // Projects -> fts_projects triggers
    migrations.push(Migration::new(
        "v7_trg_fts_projects_insert".to_string(),
        "trigger to insert fts_projects on new projects".to_string(),
        "CREATE TRIGGER IF NOT EXISTS projects_ai \
         AFTER INSERT ON projects \
	         BEGIN \
	             INSERT INTO fts_projects(rowid, project_id, slug, human_key) \
	             VALUES (NEW.id, NEW.id, NEW.slug, NEW.human_key); \
	         END"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v7_trg_fts_projects_delete".to_string(),
        "trigger to delete fts_projects on project delete".to_string(),
        "CREATE TRIGGER IF NOT EXISTS projects_ad \
	         AFTER DELETE ON projects \
	         BEGIN \
	             DELETE FROM fts_projects WHERE rowid = OLD.id; \
	         END"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v7_trg_fts_projects_update".to_string(),
        "trigger to update fts_projects when indexed project fields change".to_string(),
        "CREATE TRIGGER IF NOT EXISTS projects_au \
         AFTER UPDATE OF slug, human_key ON projects \
	         BEGIN \
	             DELETE FROM fts_projects WHERE rowid = OLD.id; \
	             INSERT INTO fts_projects(rowid, project_id, slug, human_key) \
	             VALUES (NEW.id, NEW.id, NEW.slug, NEW.human_key); \
	         END"
        .to_string(),
        String::new(),
    ));

    // Backfill agent/project identity indexes from existing rows.
    migrations.push(Migration::new(
        "v7_backfill_fts_agents".to_string(),
        "backfill fts_agents from agents".to_string(),
        "INSERT INTO fts_agents(rowid, agent_id, project_id, name, task_description, program, model) \
         SELECT id, id, project_id, name, task_description, program, model FROM agents"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v7_backfill_fts_projects".to_string(),
        "backfill fts_projects from projects".to_string(),
        "INSERT INTO fts_projects(rowid, project_id, slug, human_key) \
         SELECT id, id, slug, human_key FROM projects"
            .to_string(),
        String::new(),
    ));
    // ── v8: Search recipes and query history ──────────────────────
    migrations.extend(crate::search_recipes::recipe_migrations());

    // ── v9: Persisted tool metrics snapshots ───────────────────────
    //
    // Stores periodic per-tool metric snapshots emitted by the server worker.
    // This enables TUI hydration after restart (tool metrics + analytics).
    migrations.push(Migration::new(
        "v9_create_tool_metrics_snapshots".to_string(),
        "create persisted per-tool metrics snapshot table".to_string(),
        "CREATE TABLE IF NOT EXISTS tool_metrics_snapshots (\
             id INTEGER PRIMARY KEY AUTOINCREMENT, \
             collected_ts INTEGER NOT NULL, \
             tool_name TEXT NOT NULL, \
             calls INTEGER NOT NULL DEFAULT 0, \
             errors INTEGER NOT NULL DEFAULT 0, \
             cluster TEXT NOT NULL DEFAULT '', \
             capabilities_json TEXT NOT NULL DEFAULT '[]', \
             complexity TEXT NOT NULL DEFAULT 'unknown', \
             latency_avg_ms REAL, \
             latency_min_ms REAL, \
             latency_max_ms REAL, \
             latency_p50_ms REAL, \
             latency_p95_ms REAL, \
             latency_p99_ms REAL, \
             latency_is_slow INTEGER NOT NULL DEFAULT 0\
         )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v9_idx_tool_metrics_snapshots_tool_ts".to_string(),
        "index tool_metrics_snapshots by tool_name + collected_ts desc".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_tool_metrics_snapshots_tool_ts \
         ON tool_metrics_snapshots(tool_name, collected_ts DESC)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v9_idx_tool_metrics_snapshots_collected_ts".to_string(),
        "index tool_metrics_snapshots by collected_ts for retention pruning".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_tool_metrics_snapshots_collected_ts \
         ON tool_metrics_snapshots(collected_ts)"
            .to_string(),
        String::new(),
    ));

    // ── v10: Case-insensitive unique index on agents ────────────────
    //
    // Enforce case-insensitive uniqueness for agent names per project.
    // This prevents "BlueLake" and "bluelake" from coexisting.
    //
    // Legacy Rust builds created a global partial/expression index
    // `uq_agents_name_ci` on `lower(name) WHERE is_active = 1`. Canonical
    // SQLite can open that schema, but the runtime FrankenConnection parser
    // cannot reconstruct it, which breaks fresh startup on existing
    // `storage.sqlite3` files. Drop it before runtime open.
    migrations.push(Migration::new(
        "v10_drop_legacy_agents_lower_name_index".to_string(),
        "drop legacy agents lower(name) partial index incompatible with runtime sqlite".to_string(),
        "DROP INDEX IF EXISTS uq_agents_name_ci".to_string(),
        String::new(),
    ));

    // v10a: Deduplicate any pre-existing case-duplicate agents before
    // creating the UNIQUE index. For each (project_id, LOWER(name)) group
    // with >1 row, keep the one with the lowest id (oldest) and DELETE the rest.
    migrations.push(Migration::new(
        "v10a_dedup_agents_case_insensitive".to_string(),
        "deduplicate case-duplicate agents before creating unique index".to_string(),
        "DELETE FROM agents WHERE id NOT IN (\
             SELECT MIN(id) FROM agents GROUP BY project_id, name COLLATE NOCASE\
         )"
        .to_string(),
        String::new(),
    ));

    // v10b: Now safe to create the UNIQUE index (no case-duplicates remain).
    migrations.push(Migration::new(
        "v10b_idx_agents_project_name_nocase".to_string(),
        "create unique index on agents(project_id, name COLLATE NOCASE)".to_string(),
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_agents_project_name_nocase \
         ON agents(project_id, name COLLATE NOCASE)"
            .to_string(),
        String::new(),
    ));

    // ── v11: Decommission FTS5 message search (Search V3: br-2tnl.8.4) ──
    //
    // ── v11: FTS5 decommission (br-2tnl.8.4) ────────────────────────
    //
    // Tantivy now handles all text search. Drop every FTS5 virtual table
    // and synchronization trigger. Each statement is its own migration
    // because the migration runner executes one statement per migration.
    //
    // Message FTS (created v1, rebuilt v5 with porter stemmer):
    migrations.push(Migration::new(
        "v11_drop_trigger_messages_ai".to_string(),
        "drop FTS5 messages insert trigger".to_string(),
        "DROP TRIGGER IF EXISTS messages_ai".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_messages_ad".to_string(),
        "drop FTS5 messages delete trigger".to_string(),
        "DROP TRIGGER IF EXISTS messages_ad".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_messages_au".to_string(),
        "drop FTS5 messages update trigger".to_string(),
        "DROP TRIGGER IF EXISTS messages_au".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_fts_messages_table".to_string(),
        "drop FTS5 messages virtual table".to_string(),
        "DROP TABLE IF EXISTS fts_messages".to_string(),
        String::new(),
    ));
    // Identity FTS (created v7):
    migrations.push(Migration::new(
        "v11_drop_trigger_agents_ai".to_string(),
        "drop FTS5 agents insert trigger".to_string(),
        "DROP TRIGGER IF EXISTS agents_ai".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_agents_ad".to_string(),
        "drop FTS5 agents delete trigger".to_string(),
        "DROP TRIGGER IF EXISTS agents_ad".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_agents_au".to_string(),
        "drop FTS5 agents update trigger".to_string(),
        "DROP TRIGGER IF EXISTS agents_au".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_fts_agents_table".to_string(),
        "drop FTS5 agents virtual table".to_string(),
        "DROP TABLE IF EXISTS fts_agents".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_projects_ai".to_string(),
        "drop FTS5 projects insert trigger".to_string(),
        "DROP TRIGGER IF EXISTS projects_ai".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_projects_ad".to_string(),
        "drop FTS5 projects delete trigger".to_string(),
        "DROP TRIGGER IF EXISTS projects_ad".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_trigger_projects_au".to_string(),
        "drop FTS5 projects update trigger".to_string(),
        "DROP TRIGGER IF EXISTS projects_au".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v11_drop_fts_projects_table".to_string(),
        "drop FTS5 projects virtual table".to_string(),
        "DROP TABLE IF EXISTS fts_projects".to_string(),
        String::new(),
    ));

    // ── v12: Drop legacy inbox_stats INSERT trigger shape ───────────────
    //
    // Some engines can surface PRIMARY KEY violations when running the prior
    // UPSERT form inside a trigger. We record only the DROP migration here,
    // then recreate a compatibility trigger idempotently after migrations run.
    migrations.push(Migration::new(
        "v12_drop_trg_inbox_stats_insert".to_string(),
        "drop inbox_stats insert trigger before compatibility recreation".to_string(),
        "DROP TRIGGER IF EXISTS trg_inbox_stats_insert".to_string(),
        String::new(),
    ));

    // ── v13: Poller and startup read-path index accelerators ────────────
    //
    // These indexes target frequent startup/TUI read patterns with large
    // mailboxes, reducing sort and scan work without changing semantics.
    migrations.push(Migration::new(
        "v13_idx_projects_created_id_desc".to_string(),
        "index projects by created_at desc + id desc for recent project snapshots".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_projects_created_id_desc \
         ON projects(created_at DESC, id DESC)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_idx_agents_last_active_id_desc".to_string(),
        "index agents by last_active_ts desc + id desc for activity leaderboard".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_agents_last_active_id_desc \
         ON agents(last_active_ts DESC, id DESC)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_idx_agent_links_updated_id_desc".to_string(),
        "index agent links by updated_ts desc + id desc for contacts view".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_agent_links_updated_id_desc \
         ON agent_links(updated_ts DESC, id DESC)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_idx_messages_ack_required_id".to_string(),
        "index messages by ack_required + id for ack pending joins".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_messages_ack_required_id \
         ON messages(ack_required, id)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_idx_mr_ack_message".to_string(),
        "index message_recipients by ack_ts + message_id for ack pending joins".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_mr_ack_message \
         ON message_recipients(ack_ts, message_id)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_idx_file_reservations_released_expires_id".to_string(),
        "index file_reservations by released/expires/id/project for active reservation scans"
            .to_string(),
        "CREATE INDEX IF NOT EXISTS idx_file_reservations_released_expires_id \
         ON file_reservations(released_ts, expires_ts, id, project_id)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v13_analyze_after_poller_indexes".to_string(),
        "run ANALYZE after poller/startup index additions".to_string(),
        "ANALYZE".to_string(),
        String::new(),
    ));

    // Split into two migrations so each contains a single statement,
    // per the contract documented at line 438-440.
    migrations.push(Migration::new(
        "v14_create_file_reservation_releases".to_string(),
        "create sidecar release ledger for file_reservations".to_string(),
        "CREATE TABLE IF NOT EXISTS file_reservation_releases (\
            reservation_id INTEGER PRIMARY KEY REFERENCES file_reservations(id),\
            released_ts INTEGER NOT NULL\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v14b_idx_file_reservation_releases_ts".to_string(),
        "index on file_reservation_releases.released_ts".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_file_reservation_releases_ts \
            ON file_reservation_releases(released_ts)"
            .to_string(),
        String::new(),
    ));

    // Split into three migrations so each contains a single statement.
    migrations.push(Migration::new(
        "v15_add_recipients_json_to_messages".to_string(),
        "add recipients_json column to messages table".to_string(),
        "ALTER TABLE messages ADD COLUMN recipients_json TEXT".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v15b_backfill_recipients_json".to_string(),
        "backfill recipients_json with empty object for existing rows".to_string(),
        "UPDATE messages SET recipients_json = '{}' WHERE recipients_json IS NULL OR recipients_json = ''"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v15c_trg_messages_default_recipients_json".to_string(),
        "trigger to default recipients_json on insert".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_messages_default_recipients_json \
         AFTER INSERT ON messages \
         WHEN NEW.recipients_json IS NULL OR NEW.recipients_json = '' \
         BEGIN \
             UPDATE messages SET recipients_json = '{}' WHERE id = NEW.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // ── v16: ATC experience store (br-0qt6e.1.3) ──────────────────────
    //
    // Raw experience table for ATC learning. Append-friendly, narrow
    // rows, optimized for point lookup, open-resolution, and stratum
    // queries. Rollups are maintained incrementally; raw history stays
    // in SQLite (not Git). Git receives only selected audit artifacts.
    //
    // Migration strategy for existing installations: the table is new,
    // no backfill needed. Pre-learning installations have no experience
    // data. Post-learning installations start accumulating rows from the
    // first ATC tick that emits experiences.
    //
    // Recovery note: interrupted bootstrap can leave behind partial ATC
    // tables. `CREATE TABLE IF NOT EXISTS` does not repair those, so we add
    // explicit `ALTER TABLE ... ADD COLUMN` repair steps before any dependent
    // index migrations run.

    migrations.push(Migration::new(
        "v16_create_atc_experiences".to_string(),
        "ATC experience store for learning: raw experience rows".to_string(),
        "CREATE TABLE IF NOT EXISTS atc_experiences (\
            experience_id INTEGER PRIMARY KEY,\
            decision_id INTEGER NOT NULL,\
            effect_id INTEGER NOT NULL,\
            trace_id TEXT NOT NULL,\
            claim_id TEXT NOT NULL,\
            evidence_id TEXT NOT NULL,\
            state TEXT NOT NULL DEFAULT 'planned',\
            subsystem TEXT NOT NULL,\
            decision_class TEXT NOT NULL DEFAULT '',\
            subject TEXT NOT NULL DEFAULT '',\
            project_key TEXT,\
            policy_id TEXT,\
            effect_kind TEXT NOT NULL,\
            action TEXT NOT NULL DEFAULT '',\
            posterior_json TEXT NOT NULL DEFAULT '[]',\
            expected_loss REAL NOT NULL DEFAULT 0.0,\
            runner_up_action TEXT,\
            runner_up_loss REAL,\
            evidence_summary TEXT NOT NULL DEFAULT '',\
            calibration_healthy INTEGER NOT NULL DEFAULT 1,\
            safe_mode_active INTEGER NOT NULL DEFAULT 0,\
            non_execution_json TEXT,\
            outcome_json TEXT,\
            features_json TEXT,\
            feature_ext_json TEXT,\
            feature_schema_version INTEGER NOT NULL DEFAULT 1,\
            created_ts INTEGER NOT NULL,\
            dispatched_ts INTEGER,\
            executed_ts INTEGER,\
            resolved_ts INTEGER,\
            context_json TEXT\
         )"
        .to_string(),
        String::new(),
    ));

    for (id, description, column_def) in [
        (
            "v16a_atc_experiences_add_effect_id",
            "repair partial atc_experiences schema by adding effect_id",
            "effect_id INTEGER NOT NULL DEFAULT -1",
        ),
        (
            "v16a_atc_experiences_add_trace_id",
            "repair partial atc_experiences schema by adding trace_id",
            "trace_id TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_claim_id",
            "repair partial atc_experiences schema by adding claim_id",
            "claim_id TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_evidence_id",
            "repair partial atc_experiences schema by adding evidence_id",
            "evidence_id TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_state",
            "repair partial atc_experiences schema by adding state",
            "state TEXT NOT NULL DEFAULT 'planned'",
        ),
        (
            "v16a_atc_experiences_add_subsystem",
            "repair partial atc_experiences schema by adding subsystem",
            "subsystem TEXT NOT NULL DEFAULT 'liveness'",
        ),
        (
            "v16a_atc_experiences_add_decision_class",
            "repair partial atc_experiences schema by adding decision_class",
            "decision_class TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_subject",
            "repair partial atc_experiences schema by adding subject",
            "subject TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_project_key",
            "repair partial atc_experiences schema by adding project_key",
            "project_key TEXT",
        ),
        (
            "v16a_atc_experiences_add_policy_id",
            "repair partial atc_experiences schema by adding policy_id",
            "policy_id TEXT",
        ),
        (
            "v16a_atc_experiences_add_effect_kind",
            "repair partial atc_experiences schema by adding effect_kind",
            "effect_kind TEXT NOT NULL DEFAULT 'probe'",
        ),
        (
            "v16a_atc_experiences_add_action",
            "repair partial atc_experiences schema by adding action",
            "action TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_posterior_json",
            "repair partial atc_experiences schema by adding posterior_json",
            "posterior_json TEXT NOT NULL DEFAULT '[]'",
        ),
        (
            "v16a_atc_experiences_add_expected_loss",
            "repair partial atc_experiences schema by adding expected_loss",
            "expected_loss REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v16a_atc_experiences_add_runner_up_action",
            "repair partial atc_experiences schema by adding runner_up_action",
            "runner_up_action TEXT",
        ),
        (
            "v16a_atc_experiences_add_runner_up_loss",
            "repair partial atc_experiences schema by adding runner_up_loss",
            "runner_up_loss REAL",
        ),
        (
            "v16a_atc_experiences_add_evidence_summary",
            "repair partial atc_experiences schema by adding evidence_summary",
            "evidence_summary TEXT NOT NULL DEFAULT ''",
        ),
        (
            "v16a_atc_experiences_add_calibration_healthy",
            "repair partial atc_experiences schema by adding calibration_healthy",
            "calibration_healthy INTEGER NOT NULL DEFAULT 1",
        ),
        (
            "v16a_atc_experiences_add_safe_mode_active",
            "repair partial atc_experiences schema by adding safe_mode_active",
            "safe_mode_active INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16a_atc_experiences_add_non_execution_json",
            "repair partial atc_experiences schema by adding non_execution_json",
            "non_execution_json TEXT",
        ),
        (
            "v16a_atc_experiences_add_outcome_json",
            "repair partial atc_experiences schema by adding outcome_json",
            "outcome_json TEXT",
        ),
        (
            "v16a_atc_experiences_add_features_json",
            "repair partial atc_experiences schema by adding features_json",
            "features_json TEXT",
        ),
        (
            "v16a_atc_experiences_add_feature_ext_json",
            "repair partial atc_experiences schema by adding feature_ext_json",
            "feature_ext_json TEXT",
        ),
        (
            "v16a_atc_experiences_add_created_ts",
            "repair partial atc_experiences schema by adding created_ts",
            "created_ts INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16a_atc_experiences_add_dispatched_ts",
            "repair partial atc_experiences schema by adding dispatched_ts",
            "dispatched_ts INTEGER",
        ),
        (
            "v16a_atc_experiences_add_executed_ts",
            "repair partial atc_experiences schema by adding executed_ts",
            "executed_ts INTEGER",
        ),
        (
            "v16a_atc_experiences_add_resolved_ts",
            "repair partial atc_experiences schema by adding resolved_ts",
            "resolved_ts INTEGER",
        ),
        (
            "v16a_atc_experiences_add_context_json",
            "repair partial atc_experiences schema by adding context_json",
            "context_json TEXT",
        ),
    ] {
        migrations.push(Migration::new(
            id.to_string(),
            description.to_string(),
            format!("ALTER TABLE atc_experiences ADD COLUMN {column_def}"),
            String::new(),
        ));
    }
    migrations.push(Migration::new(
        "v16a_atc_experiences_backfill_effect_id_from_pk".to_string(),
        "backfill synthetic effect_id values for partial atc_experiences rows".to_string(),
        "UPDATE atc_experiences SET effect_id = -experience_id WHERE effect_id = -1".to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v16_idx_atc_experiences_open".to_string(),
        "index for open experience lookup (resolution candidates)".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_exp_open \
         ON atc_experiences(state)"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v16_idx_atc_experiences_decision".to_string(),
        "index for decision correlation (one-to-many lookup)".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_exp_decision \
         ON atc_experiences(decision_id)"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v17_idx_atc_experiences_decision_effect_unique".to_string(),
        "unique index for idempotent ATC experience append".to_string(),
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_atc_exp_decision_effect \
         ON atc_experiences(decision_id, effect_id)"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v16_idx_atc_experiences_stratum".to_string(),
        "index for stratum queries (conformal risk control)".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_exp_stratum \
         ON atc_experiences(subsystem, effect_kind, state)"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v16_idx_atc_experiences_created".to_string(),
        "index for time-range scans and retention".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_exp_created \
         ON atc_experiences(created_ts DESC)"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v16_idx_atc_experiences_subject".to_string(),
        "index for per-agent experience lookup".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_exp_subject \
         ON atc_experiences(subject, created_ts DESC)"
            .to_string(),
        String::new(),
    ));

    // Rollup table: per-stratum materialized sufficient statistics plus
    // durable compacted-history baselines for post-compaction refreshes.
    migrations.push(Migration::new(
        "v16_create_atc_experience_rollups".to_string(),
        "ATC experience rollups: per-stratum materialized statistics".to_string(),
        "CREATE TABLE IF NOT EXISTS atc_experience_rollups (\
            stratum_key TEXT PRIMARY KEY,\
            subsystem TEXT NOT NULL,\
            effect_kind TEXT NOT NULL,\
            risk_tier INTEGER NOT NULL DEFAULT 0,\
            total_count INTEGER NOT NULL DEFAULT 0,\
            resolved_count INTEGER NOT NULL DEFAULT 0,\
            censored_count INTEGER NOT NULL DEFAULT 0,\
            expired_count INTEGER NOT NULL DEFAULT 0,\
            correct_count INTEGER NOT NULL DEFAULT 0,\
            incorrect_count INTEGER NOT NULL DEFAULT 0,\
            total_regret REAL NOT NULL DEFAULT 0.0,\
            total_loss REAL NOT NULL DEFAULT 0.0,\
            last_updated_ts INTEGER NOT NULL DEFAULT 0\
         )"
        .to_string(),
        String::new(),
    ));

    for (id, description, column_def) in [
        (
            "v16b_atc_rollups_add_subsystem",
            "repair partial atc_experience_rollups schema by adding subsystem",
            "subsystem TEXT NOT NULL DEFAULT 'liveness'",
        ),
        (
            "v16b_atc_rollups_add_effect_kind",
            "repair partial atc_experience_rollups schema by adding effect_kind",
            "effect_kind TEXT NOT NULL DEFAULT 'probe'",
        ),
        (
            "v16b_atc_rollups_add_risk_tier",
            "repair partial atc_experience_rollups schema by adding risk_tier",
            "risk_tier INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_total_count",
            "repair partial atc_experience_rollups schema by adding total_count",
            "total_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_resolved_count",
            "repair partial atc_experience_rollups schema by adding resolved_count",
            "resolved_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_censored_count",
            "repair partial atc_experience_rollups schema by adding censored_count",
            "censored_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_expired_count",
            "repair partial atc_experience_rollups schema by adding expired_count",
            "expired_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_correct_count",
            "repair partial atc_experience_rollups schema by adding correct_count",
            "correct_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_incorrect_count",
            "repair partial atc_experience_rollups schema by adding incorrect_count",
            "incorrect_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v16b_atc_rollups_add_total_regret",
            "repair partial atc_experience_rollups schema by adding total_regret",
            "total_regret REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v16b_atc_rollups_add_total_loss",
            "repair partial atc_experience_rollups schema by adding total_loss",
            "total_loss REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v16b_atc_rollups_add_last_updated_ts",
            "repair partial atc_experience_rollups schema by adding last_updated_ts",
            "last_updated_ts INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        migrations.push(Migration::new(
            id.to_string(),
            description.to_string(),
            format!("ALTER TABLE atc_experience_rollups ADD COLUMN {column_def}"),
            String::new(),
        ));
    }

    migrations.push(Migration::new(
        "v16_analyze_atc_experiences".to_string(),
        "update query planner stats after experience indexes".to_string(),
        "ANALYZE atc_experiences".to_string(),
        String::new(),
    ));

    // ── v17: ATC coordination, privacy classification, and snapshots ──
    //
    // Reserve schema surface for the next ATC seams before those runtime
    // features land: leader election across multiple processes, privacy
    // disclosure / secret-detection flags on experience rows, and rollup
    // snapshot metadata for doctor/archive durability workflows.
    migrations.push(Migration::new(
        "v17_create_atc_leader_lease".to_string(),
        "create singleton ATC leader lease table for multi-instance coordination".to_string(),
        "CREATE TABLE IF NOT EXISTS atc_leader_lease (\
            lease_slot INTEGER PRIMARY KEY NOT NULL DEFAULT 1 CHECK (lease_slot = 1),\
            instance_id TEXT NOT NULL,\
            acquired_at INTEGER NOT NULL,\
            renewed_at INTEGER NOT NULL,\
            ttl_micros INTEGER NOT NULL CHECK (ttl_micros > 0)\
         )"
        .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v17_atc_experiences_add_contained_suspected_secret".to_string(),
        "flag ATC experience rows whose upstream content was classified as secret-bearing"
            .to_string(),
        "ALTER TABLE atc_experiences ADD COLUMN contained_suspected_secret \
         INTEGER NOT NULL DEFAULT 0 CHECK (contained_suspected_secret IN (0, 1))"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v17_atc_experiences_add_privacy_classification".to_string(),
        "classify ATC experience rows by privacy handling policy".to_string(),
        "ALTER TABLE atc_experiences ADD COLUMN privacy_classification TEXT NOT NULL DEFAULT 'legacy_unclassified' \
         CHECK (privacy_classification IN ('legacy_unclassified', 'metadata_only', 'derived_pseudonymous', 'redacted_due_to_secret'))"
            .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v17_create_atc_rollup_snapshots".to_string(),
        "create ATC rollup snapshot metadata table for durability and restore flows".to_string(),
        "CREATE TABLE IF NOT EXISTS atc_rollup_snapshots (\
            snapshot_id INTEGER PRIMARY KEY AUTOINCREMENT,\
            captured_ts INTEGER NOT NULL,\
            archive_relpath TEXT NOT NULL DEFAULT '',\
            rollup_rows INTEGER NOT NULL DEFAULT 0,\
            payload_sha256 TEXT NOT NULL DEFAULT '',\
            restored_ts INTEGER\
         )"
        .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v17_idx_atc_rollup_snapshots_captured".to_string(),
        "index ATC rollup snapshots by capture time".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_atc_rollup_snapshots_captured \
         ON atc_rollup_snapshots(captured_ts DESC, snapshot_id DESC)"
            .to_string(),
        String::new(),
    ));

    // ── v18: EWMA and delay columns for rollups (br-0qt6e.3.2) ────────
    //
    // Adds EWMA-smoothed loss, EWMA count weight, and delay histogram
    // bins to the rollup table. These are computed incrementally on
    // resolution and never require raw-history rescans.
    //
    // Each ALTER TABLE must be its own migration — SQLite does not
    // support multiple ALTER TABLE statements in a single execution.
    migrations.push(Migration::new(
        "v18_rollup_ewma_loss".to_string(),
        "add EWMA loss column to experience rollups".to_string(),
        "ALTER TABLE atc_experience_rollups ADD COLUMN ewma_loss REAL NOT NULL DEFAULT 0.0"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v18_rollup_ewma_weight".to_string(),
        "add EWMA weight column to experience rollups".to_string(),
        "ALTER TABLE atc_experience_rollups ADD COLUMN ewma_weight REAL NOT NULL DEFAULT 0.0"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v18_rollup_delay_sum".to_string(),
        "add delay sum column to experience rollups".to_string(),
        "ALTER TABLE atc_experience_rollups ADD COLUMN delay_sum_micros INTEGER NOT NULL DEFAULT 0"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v18_rollup_delay_count".to_string(),
        "add delay count column to experience rollups".to_string(),
        "ALTER TABLE atc_experience_rollups ADD COLUMN delay_count INTEGER NOT NULL DEFAULT 0"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v18_rollup_delay_max".to_string(),
        "add delay max column to experience rollups".to_string(),
        "ALTER TABLE atc_experience_rollups ADD COLUMN delay_max_micros INTEGER NOT NULL DEFAULT 0"
            .to_string(),
        String::new(),
    ));

    // ── v19: Reaper-exempt agents (issue #64) ────────────────────────
    //
    // Allow agents to be marked as exempt from the inactivity reaper
    // while still being routable. Exempt agents keep their file
    // reservations even when idle beyond the normal timeout.
    migrations.push(Migration::new(
        "v19_agents_reaper_exempt".to_string(),
        "add reaper_exempt column to agents for inactivity reaper exemption".to_string(),
        "ALTER TABLE agents ADD COLUMN reaper_exempt INTEGER NOT NULL DEFAULT 0".to_string(),
        String::new(),
    ));

    // ── v20: Sender identity verification (issue #42) ─────────────────
    //
    // Add a registration_token column to agents. Each agent receives a
    // cryptographically random token at registration time. Callers present
    // it as `sender_token` when sending messages to prove ownership of the
    // agent identity. Without this, any agent can impersonate any other.
    migrations.push(Migration::new(
        "v20_agents_registration_token".to_string(),
        "add registration_token column to agents for sender identity verification".to_string(),
        "ALTER TABLE agents ADD COLUMN registration_token TEXT DEFAULT NULL".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v20_idx_agents_registration_token".to_string(),
        "index on agents.registration_token for token lookup".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_agents_registration_token \
         ON agents(registration_token)"
            .to_string(),
        String::new(),
    ));

    // ── v21: Explicit ATC feature-schema versioning ───────────────────
    //
    // Persist the feature schema version separately from the JSON payload so
    // future reprocessing passes can target legacy rows explicitly when the
    // feature contract evolves.
    migrations.push(Migration::new(
        "v21_atc_experiences_add_feature_schema_version".to_string(),
        "add feature_schema_version column to ATC experiences for payload reprocessing".to_string(),
        "ALTER TABLE atc_experiences ADD COLUMN feature_schema_version INTEGER NOT NULL DEFAULT 1"
            .to_string(),
        String::new(),
    ));

    for (id, description, column_def) in [
        (
            "v22_rollup_compacted_total_count",
            "add compacted total counter to ATC rollups",
            "compacted_total_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_resolved_count",
            "add compacted resolved counter to ATC rollups",
            "compacted_resolved_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_censored_count",
            "add compacted censored counter to ATC rollups",
            "compacted_censored_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_expired_count",
            "add compacted expired counter to ATC rollups",
            "compacted_expired_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_correct_count",
            "add compacted correct counter to ATC rollups",
            "compacted_correct_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_incorrect_count",
            "add compacted incorrect counter to ATC rollups",
            "compacted_incorrect_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_total_regret",
            "add compacted regret accumulator to ATC rollups",
            "compacted_total_regret REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v22_rollup_compacted_total_loss",
            "add compacted loss accumulator to ATC rollups",
            "compacted_total_loss REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v22_rollup_compacted_ewma_loss",
            "add compacted EWMA loss accumulator to ATC rollups",
            "compacted_ewma_loss REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v22_rollup_compacted_ewma_weight",
            "add compacted EWMA weight accumulator to ATC rollups",
            "compacted_ewma_weight REAL NOT NULL DEFAULT 0.0",
        ),
        (
            "v22_rollup_compacted_delay_sum",
            "add compacted delay sum accumulator to ATC rollups",
            "compacted_delay_sum_micros INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_delay_count",
            "add compacted delay count accumulator to ATC rollups",
            "compacted_delay_count INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_delay_max",
            "add compacted delay max accumulator to ATC rollups",
            "compacted_delay_max_micros INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "v22_rollup_compacted_last_updated_ts",
            "add compacted last-updated watermark to ATC rollups",
            "compacted_last_updated_ts INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        migrations.push(Migration::new(
            id.to_string(),
            description.to_string(),
            format!("ALTER TABLE atc_experience_rollups ADD COLUMN {column_def}"),
            String::new(),
        ));
    }

    // ── v23: FK-cascade-via-trigger + orphan scrub (#119/#120/#113) ──────
    //
    // Background.  The schema declares `REFERENCES agents(id)` on multiple
    // tables (`message_recipients`, `file_reservations`, `agent_links`,
    // `inbox_stats`, `messages.sender_id`) but the static-linked SQLite is
    // configured with `foreign_keys = OFF` because:
    //   - Tables have no `ON DELETE CASCADE` clause; flipping `foreign_keys`
    //     to ON would make every `DELETE FROM agents` fail when dependents
    //     exist (e.g. registered agents always have inbox_stats rows).
    //   - Recreating tables to add CASCADE clauses requires the SQLite "12-
    //     step" rebuild dance, which interacts badly with FrankenConnection's
    //     pool warmup, the v10a case-insensitive dedup migration, and the
    //     ATC follow-up canonical-only path.
    //
    // The pragmatic fix is to provide CASCADE semantics via `AFTER DELETE`
    // triggers.  Triggers are supported by FrankenConnection, fire inside the
    // same transaction as the parent DELETE, and do not require flipping the
    // database-wide `foreign_keys` PRAGMA.  This closes the orphan-creation
    // path documented in #120 (`message_recipients` accumulating after every
    // multi-agent test run) and the migration-time orphan-creation path in
    // #113 (v10a dedup deleting agent IDs that legacy Python rows still
    // reference) — going forward.
    //
    // For databases already in the bad state, this migration also runs a
    // one-shot orphan scrub.  We delete dangling `message_recipients` rows
    // whose parent message is gone (the doctor's existing missing-message
    // cleanup path) — the missing-agent rows are preserved by default for
    // mailbox readability and only removed under `am doctor repair
    // --prune-orphan-recipients` (see #113).  Stale `file_reservations`
    // rows whose holder agent is gone are likewise scrubbed: a reservation
    // with no holder is by definition unenforceable and the JSON archive
    // remains the audit trail.

    // Step 1: reconciliation pass — backfill `file_reservations.released_ts`
    // from the sidecar release ledger so existing #112 Bug B drift heals at
    // upgrade time.  The active-reservation predicate already consults the
    // sidecar, but stuck-NULL released_ts values still confuse external
    // tooling that reads `file_reservations` directly (and the doctor's
    // forensic exports).  Idempotent: rows whose `released_ts` is already
    // set are untouched.
    migrations.push(Migration::new(
        "v23_backfill_file_reservation_released_ts_from_sidecar".to_string(),
        "issue #112: backfill stuck-NULL file_reservations.released_ts from the sidecar release ledger".to_string(),
        "UPDATE file_reservations \
            SET released_ts = (\
                SELECT released_ts FROM file_reservation_releases \
                WHERE reservation_id = file_reservations.id\
            ) \
            WHERE released_ts IS NULL \
              AND EXISTS (\
                SELECT 1 FROM file_reservation_releases \
                WHERE reservation_id = file_reservations.id\
              )"
            .to_string(),
        String::new(),
    ));

    // Step 2: scrub `message_recipients` rows whose parent message is gone.
    // (#119/#120) These are the "dangling pointer" rows the startup
    // self-heal previously raced against and the doctor previously cleaned
    // up after open.  Doing the scrub at migration time means a fresh boot
    // with an existing dirty DB can apply the new triggers cleanly.
    //
    // Missing-agent rows are intentionally NOT deleted here: they preserve
    // mailbox readability ("to: \[unknown-agent-N\]").  Operators who want
    // to drop them must opt in via `am doctor repair --prune-orphan-recipients`
    // (#113).
    migrations.push(Migration::new(
        "v23_scrub_orphan_message_recipients_missing_message".to_string(),
        "issue #119/#120: delete message_recipients rows whose parent message is gone".to_string(),
        "DELETE FROM message_recipients \
         WHERE message_id NOT IN (SELECT id FROM messages)"
            .to_string(),
        String::new(),
    ));

    // Step 3: scrub `file_reservations` rows whose holder agent is gone.
    // Without a holder there is nothing to enforce — the JSON archive at
    // <storage_root>/projects/<slug>/file_reservations/id-N.json remains the
    // audit trail.  This closes the steady accumulation path documented in
    // #120's "file_reservations|3|agents|0" foreign_key_check output.
    migrations.push(Migration::new(
        "v23_scrub_orphan_file_reservations_missing_agent".to_string(),
        "issue #120: delete file_reservations rows whose holder agent is gone".to_string(),
        "DELETE FROM file_reservations \
         WHERE agent_id NOT IN (SELECT id FROM agents)"
            .to_string(),
        String::new(),
    ));

    // Step 4: also scrub the sidecar release ledger entries pointing at
    // file_reservations rows that we just deleted (or that were already
    // gone).  Keeps the sidecar consistent with the base table after step 3.
    migrations.push(Migration::new(
        "v23_scrub_orphan_file_reservation_releases".to_string(),
        "issue #120: delete file_reservation_releases entries whose reservation row is gone"
            .to_string(),
        "DELETE FROM file_reservation_releases \
         WHERE reservation_id NOT IN (SELECT id FROM file_reservations)"
            .to_string(),
        String::new(),
    ));

    // Step 5: scrub `agent_links` rows whose endpoints reference a missing
    // agent (either side).  Contact graphs from a deleted agent have no
    // valid edges by definition.
    migrations.push(Migration::new(
        "v23_scrub_orphan_agent_links_missing_a_agent".to_string(),
        "issue #120: delete agent_links rows whose `a` endpoint agent is gone".to_string(),
        "DELETE FROM agent_links \
         WHERE a_agent_id NOT IN (SELECT id FROM agents)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v23_scrub_orphan_agent_links_missing_b_agent".to_string(),
        "issue #120: delete agent_links rows whose `b` endpoint agent is gone".to_string(),
        "DELETE FROM agent_links \
         WHERE b_agent_id NOT IN (SELECT id FROM agents)"
            .to_string(),
        String::new(),
    ));

    // Step 6: scrub `inbox_stats` rows whose owner agent is gone.  Inbox
    // counters for a deleted agent are meaningless; the v6 backfill
    // recomputes counts from `message_recipients` so this row will be
    // recreated correctly when the agent is re-registered.
    migrations.push(Migration::new(
        "v23_scrub_orphan_inbox_stats_missing_agent".to_string(),
        "issue #120: delete inbox_stats rows whose owner agent is gone".to_string(),
        "DELETE FROM inbox_stats \
         WHERE agent_id NOT IN (SELECT id FROM agents)"
            .to_string(),
        String::new(),
    ));

    // Step 7 originally cascaded message recipient rows when an agent was
    // deleted. v24 below deliberately drops that trigger again: recipient rows
    // are message history, and preserving them lets reconstruction render
    // unknown-agent recipients instead of silently erasing who a message was
    // addressed to.
    migrations.push(Migration::new(
        "v23_trg_agents_cascade_message_recipients".to_string(),
        "issue #120: cascade-delete message_recipients when an agent is removed".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_agents_cascade_message_recipients \
         AFTER DELETE ON agents \
         BEGIN \
             DELETE FROM message_recipients WHERE agent_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 8: cascade-trigger — when an agent is deleted, drop their
    // `file_reservations` rows.  A reservation with no holder cannot be
    // enforced and the JSON archive retains the audit trail.
    migrations.push(Migration::new(
        "v23_trg_agents_cascade_file_reservations".to_string(),
        "issue #120: cascade-delete file_reservations when an agent is removed".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_agents_cascade_file_reservations \
         AFTER DELETE ON agents \
         BEGIN \
             DELETE FROM file_reservations WHERE agent_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 9: cascade-trigger — when a `file_reservations` row is deleted
    // (either directly or via Step 8), the matching sidecar release ledger
    // entry must go too.  Keeps the audit invariant from Step 4 stable
    // post-migration.
    migrations.push(Migration::new(
        "v23_trg_file_reservations_cascade_releases".to_string(),
        "issue #120: cascade-delete file_reservation_releases when a reservation row is removed"
            .to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_file_reservations_cascade_releases \
         AFTER DELETE ON file_reservations \
         BEGIN \
             DELETE FROM file_reservation_releases WHERE reservation_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 10: cascade-trigger — drop `agent_links` rows for either endpoint
    // when an agent is deleted.  The `OR` covers both sides in a single
    // trigger body so we do not need two separate triggers.
    migrations.push(Migration::new(
        "v23_trg_agents_cascade_agent_links".to_string(),
        "issue #120: cascade-delete agent_links when either endpoint agent is removed".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_agents_cascade_agent_links \
         AFTER DELETE ON agents \
         BEGIN \
             DELETE FROM agent_links \
             WHERE a_agent_id = OLD.id OR b_agent_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 11: cascade-trigger — drop `inbox_stats` row when its owning
    // agent is deleted.  Inbox counters lose meaning without the agent.
    migrations.push(Migration::new(
        "v23_trg_agents_cascade_inbox_stats".to_string(),
        "issue #120: cascade-delete inbox_stats when an agent is removed".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_agents_cascade_inbox_stats \
         AFTER DELETE ON agents \
         BEGIN \
             DELETE FROM inbox_stats WHERE agent_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // Step 12: cascade-trigger — when a `messages` row is deleted, drop its
    // recipient rows.  This complements Step 7 (recipients are deleted on
    // either parent agent or parent message removal) and matches what the
    // existing `messages_ad` FTS trigger already does for FTS state.
    migrations.push(Migration::new(
        "v23_trg_messages_cascade_recipients".to_string(),
        "issue #120: cascade-delete message_recipients when a parent message is removed"
            .to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_messages_cascade_recipients \
         AFTER DELETE ON messages \
         BEGIN \
             DELETE FROM message_recipients WHERE message_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v24_drop_agents_cascade_message_recipients".to_string(),
        "preserve message recipient history when agent metadata is removed".to_string(),
        "DROP TRIGGER IF EXISTS trg_agents_cascade_message_recipients".to_string(),
        String::new(),
    ));

    // ── v25: durable recipient delivery cursors (GH#238) ───────────────
    //
    // `fetch_inbox` is intentionally a bounded, mutable snapshot. Monitors
    // need an append-only cursor that survives process restarts and unread
    // state changes, so every recipient insertion receives its own sequence
    // row in the same transaction. The sequence is not a message id: it is
    // scoped to the recipient and never depends on message-id allocation.
    migrations.push(Migration::new(
        "v25_create_inbox_delivery_events".to_string(),
        "GH#238: create durable per-recipient inbox delivery event ledger".to_string(),
        "CREATE TABLE IF NOT EXISTS inbox_delivery_events (\
            seq INTEGER PRIMARY KEY AUTOINCREMENT,\
            project_id INTEGER NOT NULL REFERENCES projects(id),\
            agent_id INTEGER NOT NULL REFERENCES agents(id),\
            message_id INTEGER NOT NULL REFERENCES messages(id),\
            kind TEXT NOT NULL,\
            delivered_ts INTEGER NOT NULL,\
            UNIQUE(agent_id, message_id)\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v25_idx_inbox_delivery_events_agent_seq".to_string(),
        "GH#238: paginate recipient inbox delivery events by durable sequence".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_inbox_delivery_events_agent_seq \
         ON inbox_delivery_events(agent_id, seq)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v25_backfill_inbox_delivery_events".to_string(),
        "GH#238: backfill durable inbox delivery events from existing recipients".to_string(),
        "INSERT OR IGNORE INTO inbox_delivery_events \
            (project_id, agent_id, message_id, kind, delivered_ts) \
         SELECT m.project_id, r.agent_id, r.message_id, r.kind, m.created_ts \
         FROM message_recipients AS r \
         JOIN messages AS m ON m.id = r.message_id \
         ORDER BY m.created_ts ASC, m.id ASC, r.agent_id ASC"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v25_trg_inbox_delivery_events_recipient_insert".to_string(),
        "GH#238: append recipient delivery event in the message transaction".to_string(),
        TRG_INBOX_DELIVERY_EVENTS_RECIPIENT_INSERT_SQL.to_string(),
        String::new(),
    ));

    // ── v26: message-bound signal delivery receipts (GH#218) ────────────
    //
    // A recipient's `.signal` file is a debounced latest-state indicator and
    // cannot prove which of several concurrent messages it represents. Keep
    // the durable, append-only observation separate from that mutable file so
    // callers can distinguish a persisted message from one whose signal write
    // actually completed for this exact recipient and route.
    migrations.push(Migration::new(
        "v26_create_message_delivery_signal_receipts".to_string(),
        "GH#218: create message-bound signal delivery receipt ledger".to_string(),
        "CREATE TABLE IF NOT EXISTS message_delivery_signal_receipts (\
            message_id INTEGER NOT NULL REFERENCES messages(id),\
            agent_id INTEGER NOT NULL REFERENCES agents(id),\
            delivery_route TEXT NOT NULL,\
            signal_path_digest TEXT NOT NULL,\
            observed_ts INTEGER NOT NULL,\
            PRIMARY KEY(message_id, agent_id, delivery_route)\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v26_idx_message_delivery_signal_receipts_message".to_string(),
        "GH#218: index signal delivery receipts by message and recipient".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_message_delivery_signal_receipts_message \
         ON message_delivery_signal_receipts(message_id, agent_id)"
            .to_string(),
        String::new(),
    ));

    // ── v27: durable message topics (GH#259) ──────────────────────────
    //
    // Topics are optional, case-insensitive tags. They are stored directly on
    // the canonical message row so inbox filtering, replies, archive rebuilds,
    // and cross-process readers all observe the same value.
    migrations.push(Migration::new(
        "v27_add_topic_to_messages".to_string(),
        "GH#259: add optional case-insensitive topic tag to messages".to_string(),
        "ALTER TABLE messages ADD COLUMN topic TEXT COLLATE NOCASE".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v27_idx_messages_project_topic".to_string(),
        "GH#259: index case-insensitive message topic lookups by project".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_messages_project_topic \
         ON messages(project_id, topic)"
            .to_string(),
        String::new(),
    ));

    // ── v28: durable agent lifecycle state (GH#255) ───────────────
    migrations.push(Migration::new(
        "v28_add_retired_at_to_agents".to_string(),
        "GH#255: add reversible agent retirement timestamp".to_string(),
        "ALTER TABLE agents ADD COLUMN retired_at INTEGER".to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v28_create_agent_deregistrations".to_string(),
        "GH#255: create explicit history-preserving deregistration ledger".to_string(),
        "CREATE TABLE IF NOT EXISTS agent_deregistrations (\
            agent_id INTEGER PRIMARY KEY REFERENCES agents(id),\
            deregistered_at INTEGER NOT NULL\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v28_idx_agents_project_active".to_string(),
        "GH#255: index active roster filtering".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_agents_project_active \
         ON agents(project_id, retired_at, last_active_ts DESC)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v28_idx_agent_deregistrations_ts".to_string(),
        "GH#255: index deregistration audit chronology".to_string(),
        "CREATE INDEX IF NOT EXISTS idx_agent_deregistrations_ts \
         ON agent_deregistrations(deregistered_at)"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        V28_AGENT_DEREGISTRATION_BACKFILL.to_string(),
        "GH#255: recognize Python deregistration tombstones during upgrade".to_string(),
        V28_AGENT_DEREGISTRATION_BACKFILL_SQL.to_string(),
        String::new(),
    ));

    // A row count and the highest message ID cannot detect edits to an older
    // message. These counters move in the source transaction, including writes
    // made outside the Agent Mail query helpers. Rollback restores the counters
    // along with the rows. The separate rewrite counter preserves incremental
    // indexing for an append-only tail.
    migrations.push(Migration::new(
        "v29_create_lexical_change_clock".to_string(),
        "track committed changes to lexical source documents".to_string(),
        "CREATE TABLE IF NOT EXISTS lexical_change_clock (\
            id INTEGER PRIMARY KEY CHECK (id = 1),\
            revision INTEGER NOT NULL,\
            rewrite_revision INTEGER NOT NULL\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v29_seed_lexical_change_clock".to_string(),
        "initialize lexical source counters without resetting existing state".to_string(),
        "INSERT OR IGNORE INTO lexical_change_clock (id, revision, rewrite_revision) \
         VALUES (1, 0, 0)"
            .to_string(),
        String::new(),
    ));
    for (table, event, suffix, rewrite) in [
        ("messages", "INSERT", "insert", false),
        ("messages", "UPDATE", "update", true),
        ("messages", "DELETE", "delete", true),
        ("agents", "INSERT", "insert", true),
        ("agents", "UPDATE OF id, name", "update", true),
        ("agents", "DELETE", "delete", true),
        ("projects", "INSERT", "insert", true),
        ("projects", "UPDATE OF id, slug", "update", true),
        ("projects", "DELETE", "delete", true),
    ] {
        let rewrite_increment = i32::from(rewrite);
        migrations.push(Migration::new(
            format!("v29_lexical_clock_{table}_{suffix}"),
            format!("invalidate lexical documents after {table} {suffix}"),
            format!(
                "CREATE TRIGGER IF NOT EXISTS trg_lexical_clock_{table}_{suffix} \
                 AFTER {event} ON {table} BEGIN \
                 UPDATE lexical_change_clock SET revision = revision + 1, \
                 rewrite_revision = rewrite_revision + {rewrite_increment} WHERE id = 1; END"
            ),
            String::new(),
        ));
    }

    // NULL retains the uncertainty of legacy rows. A fresh send explicitly
    // stores {}, while a reply stores its exact immediate parent. Never
    // backfill from thread_id: it identifies a conversation, not a parent.
    migrations.push(Migration::new(
        "v30_add_archive_metadata_json_to_messages".to_string(),
        "retain exact reply metadata in the accepted message transaction".to_string(),
        "ALTER TABLE messages ADD COLUMN archive_metadata_json TEXT".to_string(),
        String::new(),
    ));
    // br-2hpuk: rows stored before v30 keep their 12-field records after the
    // ADD COLUMN. On a live mailbox FrankenSQLite decoded such short records
    // shifted by one column (project_id read the rowid, subject read topic,
    // ...), while C SQLite read them correctly. Rewriting every legacy row through C
    // SQLite stores full 13-field records with unchanged values. This runs
    // only in the canonical pass (see is_runtime_canonical_followup_migration):
    // a FrankenSQLite UPDATE would decode the short record first and persist
    // the shifted values.
    migrations.push(Migration::new(
        "v31_materialize_archive_metadata_json_on_messages".to_string(),
        "rewrite pre-v30 messages rows as full records".to_string(),
        "UPDATE messages SET archive_metadata_json = NULL WHERE archive_metadata_json IS NULL"
            .to_string(),
        String::new(),
    ));

    // ── v32: project-addressed shared mailboxes (GH#282) ──────────────
    //
    // The delivery and receipt tables themselves come from the static DDL
    // above (generated v1 IDs). Removing a message must not leave a delivery
    // that resurrects an empty row in every agent's inbox, a receipt that
    // would claim a later message reusing the id was already read, or the
    // delivery's cursor event (historically agent_id 0; v33 repairs that
    // representation without changing this already-recorded migration).
    migrations.push(Migration::new(
        "v32_trg_messages_cascade_project_mailbox".to_string(),
        "GH#282: cascade-delete project mailbox delivery and receipts with their message"
            .to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_messages_cascade_project_mailbox \
         AFTER DELETE ON messages \
         BEGIN \
             DELETE FROM project_mailbox_receipts WHERE message_id = OLD.id; \
             DELETE FROM project_mailbox_deliveries WHERE message_id = OLD.id; \
             DELETE FROM inbox_delivery_events WHERE message_id = OLD.id AND agent_id = 0; \
         END"
        .to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        PROJECT_EVENT_SCOPE_MIGRATION.to_string(),
        "br-kp1in.39: represent project cursor events without an agent foreign-key violation"
            .to_string(),
        PROJECT_EVENT_SCOPE_STATEMENTS.join(";\n"),
        String::new(),
    ));

    // Event sequences are global, while retained history is recipient-scoped.
    // Keep issued tails and observed losses independently of retained events.
    // These durable observations deliberately have no live-row foreign keys:
    // removing identity metadata must not erase a monitor's cursor history.
    migrations.push(Migration::new(
        "v34_create_inbox_delivery_cursor_state".to_string(),
        "retain recipient delivery tails and loss watermarks across retention".to_string(),
        "CREATE TABLE IF NOT EXISTS inbox_delivery_cursor_state (\
            project_id INTEGER NOT NULL,\
            scope TEXT NOT NULL CHECK (scope IN ('agent', 'project')),\
            scope_id INTEGER NOT NULL,\
            tail_seq INTEGER NOT NULL CHECK (tail_seq >= 0),\
            pruned_through_seq INTEGER NOT NULL CHECK (pruned_through_seq >= 0 AND pruned_through_seq <= tail_seq),\
            PRIMARY KEY (project_id, scope, scope_id),\
            CHECK (scope = 'agent' OR (scope = 'project' AND scope_id = project_id))\
        )"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v34_backfill_inbox_delivery_cursor_state".to_string(),
        "preserve issued pre-upgrade cursors without inventing recipient history loss".to_string(),
        // Before v34, retention did not record who lost an event. The global
        // AUTOINCREMENT ceiling still bounds every issued cursor, even after
        // complete pruning. Seed existing scopes at that known ceiling, with
        // no invented loss. Fresh scopes continue tracking their exact tails.
        "INSERT OR IGNORE INTO inbox_delivery_cursor_state \
            (project_id, scope, scope_id, tail_seq, pruned_through_seq) \
         SELECT a.project_id, 'agent', a.id, \
                COALESCE((SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'inbox_delivery_events'), 0), 0 \
         FROM agents a \
         UNION ALL \
         SELECT p.id, 'project', p.id, \
                COALESCE((SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'inbox_delivery_events'), 0), 0 \
         FROM projects p"
            .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v34_trg_inbox_delivery_cursor_insert".to_string(),
        "advance the durable delivery tail in the event insertion transaction".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_inbox_delivery_cursor_insert \
         AFTER INSERT ON inbox_delivery_events BEGIN \
             INSERT INTO inbox_delivery_cursor_state \
                 (project_id, scope, scope_id, tail_seq, pruned_through_seq) \
             VALUES (NEW.project_id, CASE WHEN NEW.agent_id IS NULL THEN 'project' ELSE 'agent' END, \
                     COALESCE(NEW.agent_id, NEW.project_id), NEW.seq, 0) \
             ON CONFLICT (project_id, scope, scope_id) DO UPDATE SET \
                 tail_seq = MAX(inbox_delivery_cursor_state.tail_seq, excluded.tail_seq); \
         END"
        .to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v34_trg_inbox_delivery_cursor_delete".to_string(),
        "record lost deliveries only for their direct or visible shared recipients".to_string(),
        V34_CURSOR_DELETE_TRIGGER_SQL.to_string(),
        String::new(),
    ));
    migrations.push(Migration::new(
        "v34_trg_messages_cascade_inbox_delivery_events".to_string(),
        "record cursor loss before deleting message visibility authority".to_string(),
        "CREATE TRIGGER IF NOT EXISTS trg_messages_cascade_inbox_delivery_events \
         BEFORE DELETE ON messages BEGIN \
             DELETE FROM inbox_delivery_events WHERE message_id = OLD.id; \
         END"
        .to_string(),
        String::new(),
    ));

    // The v34 trigger embedded the then-current visibility predicate. Keep
    // that ledger definition immutable and replace only a recognized owned
    // trigger in one transaction with this new checksum. Direct loss remains
    // historical; shared loss excludes authoritative deregistrations.
    migrations.push(Migration::new(
        SHARED_CURSOR_LIFECYCLE_MIGRATION.to_string(),
        "exclude deregistered viewers from shared cursor loss accounting".to_string(),
        SHARED_CURSOR_LIFECYCLE_STATEMENTS.join(";\n"),
        String::new(),
    ));
    migrations.push(Migration::new(
        RELEVANT_LEXICAL_IDENTITY_MIGRATION.to_string(),
        "invalidate lexical documents only for referenced identity changes".to_string(),
        RELEVANT_LEXICAL_IDENTITY_STATEMENTS.join(";\n"),
        String::new(),
    ));

    migrations.push(Migration::new(
        "v37_file_reservations_revision".to_string(),
        "order reservation intent and expiry snapshots independently of TTL".to_string(),
        "ALTER TABLE file_reservations ADD COLUMN revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0)"
            .to_string(),
        String::new(),
    ));

    // Record publication debt in the same transaction as its source mutation.
    // Snapshots survive retention and deleted identity metadata, while a fresh
    // AUTOINCREMENT version protects concurrent updates from delayed clearing.
    for update in [false, true] {
        let suffix = if update { "update" } else { "insert" };
        for shared in [false, true] {
            let lane = if shared { "shared" } else { "direct" };
            migrations.push(Migration::new(
                format!("v38_trg_recovery_{lane}_receipt_{suffix}"),
                format!("retain committed {lane} receipt snapshots until archive publication"),
                recovery_receipt_outbox_trigger(shared, update),
                String::new(),
            ));
        }
        migrations.push(Migration::new(
            format!("v38_trg_recovery_contact_{suffix}"),
            "retain committed contact snapshots until archive publication".to_string(),
            recovery_contact_outbox_trigger(update, RECOVERY_CONTACT_SOURCE_V38_SQL),
            String::new(),
        ));
    }

    // Keep v38 bytes immutable for installed ledgers. Replace both triggers
    // atomically; the independently rooted endpoint predicates belong in the
    // shared WHERE clause for native and canonical execution alike.
    migrations.push(Migration::new(
        RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION.to_string(),
        "preserve valid contact snapshots across both endpoint joins".to_string(),
        RECOVERY_CONTACT_SOURCE_JOIN_STATEMENTS.join(";\n"),
        String::new(),
    ));

    // The runtime engine excludes INTEGER PRIMARY KEY aliases from composite
    // index ranges. A generated alias keeps seq as the only event authority
    // while allowing recipient/project equality plus a cursor seek. Use kind
    // for shared equality because IS NULL is a residual planner predicate.
    migrations.push(Migration::new(
        INBOX_DELIVERY_CURSOR_SEEK_MIGRATION.to_string(),
        "seek inbox event cursors within recipient and project indexes".to_string(),
        INBOX_DELIVERY_CURSOR_SEEK_STATEMENTS.join(";\n"),
        String::new(),
    ));

    for update in [false, true] {
        let suffix = if update { "update" } else { "insert" };
        migrations.push(Migration::new(
            format!("v41_trg_recovery_product_{suffix}"),
            "retain committed product snapshots until archive publication".to_string(),
            recovery_product_outbox_trigger(update),
            String::new(),
        ));
        migrations.push(Migration::new(
            format!("v41_trg_recovery_product_link_{suffix}"),
            "retain committed product-project links until archive publication".to_string(),
            recovery_product_link_outbox_trigger(update),
            String::new(),
        ));
    }

    migrations.push(Migration::new(
        RECOVERY_CONTACT_LOOKUP_MIGRATION.to_string(),
        "capture contact recovery snapshots with independent endpoint lookups".to_string(),
        RECOVERY_CONTACT_LOOKUP_STATEMENTS.join(";\n"),
        String::new(),
    ));

    migrations.push(Migration::new(
        RECOVERY_RECEIPT_LOOKUP_MIGRATION.to_string(),
        "capture receipt recovery snapshots with primary-key lookups".to_string(),
        RECOVERY_RECEIPT_LOOKUP_STATEMENTS.join(";\n"),
        String::new(),
    ));

    // Three other indexes on this table start with agent_id. The runtime
    // engine preferred this one for `agent_id = ? AND message_id = ?`, so
    // recording one receipt read every message the agent had (br-kp1in.13).
    migrations.push(Migration::new(
        "v44_drop_idx_message_recipients_agent".to_string(),
        "let receipt updates seek one recipient row".to_string(),
        "DROP INDEX IF EXISTS idx_message_recipients_agent".to_string(),
        String::new(),
    ));

    migrations.push(Migration::new(
        RECOVERY_RECEIPT_SKIP_MIGRATION.to_string(),
        "skip receipt recovery snapshots that a batch has already recorded".to_string(),
        RECOVERY_RECEIPT_SKIP_STATEMENTS.join(";\n"),
        String::new(),
    ));

    // These indexes are also present in the latest static DDL, which gives
    // them generated v1 migration IDs. On an existing pre-v27/v28 database,
    // however, their columns do not exist until the explicit evolution
    // migrations above run. Keep the generated IDs, but record them only after
    // the column migrations and their canonical indexes are satisfied.
    migrations.extend(deferred_column_dependent_indexes);

    migrations
}

/// Returns `true` if a migration creates, backfills, or drops FTS5 objects.
fn is_fts_migration(id: &str) -> bool {
    let id_lower = id.to_ascii_lowercase();
    id_lower.contains("fts")
}

fn is_analyze_migration(id: &str) -> bool {
    matches!(
        id,
        "v4_analyze_after_indexes"
            | "v13_analyze_after_poller_indexes"
            | "v16_analyze_atc_experiences"
    )
}

fn is_obsolete_message_fts_trigger_migration(id: &str) -> bool {
    matches!(
        id,
        "v1_create_trigger_messages_ai"
            | "v1_create_trigger_messages_ad"
            | "v1_create_trigger_messages_au"
    )
}

fn is_fts_decommission_trigger_migration(id: &str) -> bool {
    matches!(
        id,
        "v11_drop_trigger_messages_ai"
            | "v11_drop_trigger_messages_ad"
            | "v11_drop_trigger_messages_au"
            | "v11_drop_trigger_agents_ai"
            | "v11_drop_trigger_agents_ad"
            | "v11_drop_trigger_agents_au"
            | "v11_drop_trigger_projects_ai"
            | "v11_drop_trigger_projects_ad"
            | "v11_drop_trigger_projects_au"
    )
}

/// Migrations that use SQL features unsupported by `FrankenConnection`.
///
/// Includes FTS5 object DDL/backfills, official v11 FTS trigger-drop ledger IDs,
/// queries with aggregate functions over JOINs, CREATE INDEX with expressions
/// (COLLATE NOCASE), and message triggers that depend on `fts_messages`.
/// Search V3 decommissions FTS, and base mode uses separate cleanup migration
/// IDs for FTS trigger/table cleanup. That lets the later canonical full-ledger
/// pass replay historical v7 FTS creation followed by the official v11 drops in
/// authored order instead of seeing the v11 trigger-drop IDs already recorded.
/// ANALYZE migrations are also excluded because their `sqlite_stat1` table can
/// make FrankenSQLite reenter schema refresh while query planning.
///
/// `v15_add_recipients_json_to_messages` is also excluded from base mode.
/// The base-mode startup path and compatibility probes do not require the
/// column, and legacy Python-shaped `messages` tables can fail canonical
/// `ALTER TABLE ... ADD COLUMN` reparsing under the base engine even though the
/// rest of the schema is readable and migratable.
fn is_unsupported_by_franken(id: &str) -> bool {
    is_fts_migration(id)
        || is_obsolete_message_fts_trigger_migration(id)
        || is_fts_decommission_trigger_migration(id)
        || is_analyze_migration(id)
        || is_runtime_canonical_followup_migration(id)
}

#[must_use]
pub(crate) fn is_atc_runtime_canonical_migration(id: &str) -> bool {
    matches!(
        id,
        "v16_create_atc_experiences"
            | "v16a_atc_experiences_backfill_effect_id_from_pk"
            | "v16_create_atc_experience_rollups"
            | "v17_idx_atc_experiences_decision_effect_unique"
            | "v17_create_atc_leader_lease"
            | "v17_create_atc_rollup_snapshots"
            | "v17_idx_atc_rollup_snapshots_captured"
            | "v21_atc_experiences_add_feature_schema_version"
    ) || id.starts_with("v16a_atc_experiences_add_")
        || id.starts_with("v16_idx_atc_experiences_")
        || id.starts_with("v16b_atc_rollups_add_")
        || id.starts_with("v17_atc_experiences_add_")
        || id.starts_with("v18_rollup_")
        || id.starts_with("v22_rollup_compacted_")
}

#[must_use]
fn is_runtime_canonical_followup_migration(id: &str) -> bool {
    is_atc_runtime_canonical_migration(id)
        || matches!(
            id,
            "v6_backfill_inbox_stats"
                | "v6_trg_inbox_stats_insert"
                | "v6_trg_inbox_stats_mark_read"
                | "v6_trg_inbox_stats_ack"
                | "v10a_dedup_agents_case_insensitive"
                | "v10b_idx_agents_project_name_nocase"
                | "v15_add_recipients_json_to_messages"
                | "v15b_backfill_recipients_json"
                | "v15c_trg_messages_default_recipients_json"
                | "v31_materialize_archive_metadata_json_on_messages"
        )
}

#[must_use]
fn create_table_statement_for(table: &str) -> Option<&'static str> {
    let expected_id = format!("v1_create_table_{table}");
    CREATE_TABLES_SQL.split(';').find_map(|chunk| {
        let stmt = chunk.trim();
        let (id, _desc) = derive_migration_id_and_description(stmt)?;
        (id == expected_id).then_some(stmt)
    })
}

#[must_use]
fn base_schema_contains_column(table: &str, column: &str) -> bool {
    let Some(stmt) = create_table_statement_for(table) else {
        return false;
    };
    let expected_prefix = format!("{} ", column.to_ascii_lowercase());
    stmt.lines().any(|line| {
        let normalized = line.trim().trim_end_matches(',').to_ascii_lowercase();
        normalized == column.to_ascii_lowercase() || normalized.starts_with(&expected_prefix)
    })
}

/// Previously used to filter ADD COLUMN migrations from base mode when the
/// column already existed in the static base schema definition.  Removed from
/// `schema_migrations_base()` because it incorrectly skipped columns on
/// Python-imported databases, but retained for potential future use.
#[allow(dead_code)]
#[must_use]
fn add_column_migration_is_redundant_for_base_schema(migration: &Migration) -> bool {
    let Some((table, column)) = parse_alter_table_add_column(&migration.up) else {
        return false;
    };
    base_schema_contains_column(&table, &column)
}

/// Base-only trigger cleanup migrations.
///
/// Base mode runs during startup to make DB files safe for later runtime access.
/// Any pre-existing message->FTS triggers can break message inserts in that mode,
/// so base startup drops both legacy
/// Python trigger names and current Rust trigger names.
fn base_trigger_cleanup_migrations() -> Vec<Migration> {
    let cleanup_steps = vec![
        (
            "base_v1_drop_legacy_fts_messages_ai",
            "drop legacy python fts insert trigger for base mode",
            "DROP TRIGGER IF EXISTS fts_messages_ai",
        ),
        (
            "base_v1_drop_legacy_fts_messages_ad",
            "drop legacy python fts delete trigger for base mode",
            "DROP TRIGGER IF EXISTS fts_messages_ad",
        ),
        (
            "base_v1_drop_legacy_fts_messages_au",
            "drop legacy python fts update trigger for base mode",
            "DROP TRIGGER IF EXISTS fts_messages_au",
        ),
        (
            "base_v1_drop_rust_messages_ai",
            "drop rust fts insert trigger for base mode",
            "DROP TRIGGER IF EXISTS messages_ai",
        ),
        (
            "base_v1_drop_rust_messages_ad",
            "drop rust fts delete trigger for base mode",
            "DROP TRIGGER IF EXISTS messages_ad",
        ),
        (
            "base_v1_drop_rust_messages_au",
            "drop rust fts update trigger for base mode",
            "DROP TRIGGER IF EXISTS messages_au",
        ),
        (
            "base_v2_drop_fts_agents_insert_trigger",
            "drop identity fts agent insert trigger for base mode",
            "DROP TRIGGER IF EXISTS agents_ai",
        ),
        (
            "base_v2_drop_fts_agents_delete_trigger",
            "drop identity fts agent delete trigger for base mode",
            "DROP TRIGGER IF EXISTS agents_ad",
        ),
        (
            "base_v2_drop_fts_agents_update_trigger",
            "drop identity fts agent update trigger for base mode",
            "DROP TRIGGER IF EXISTS agents_au",
        ),
        (
            "base_v2_drop_fts_projects_insert_trigger",
            "drop identity fts project insert trigger for base mode",
            "DROP TRIGGER IF EXISTS projects_ai",
        ),
        (
            "base_v2_drop_fts_projects_delete_trigger",
            "drop identity fts project delete trigger for base mode",
            "DROP TRIGGER IF EXISTS projects_ad",
        ),
        (
            "base_v2_drop_fts_projects_update_trigger",
            "drop identity fts project update trigger for base mode",
            "DROP TRIGGER IF EXISTS projects_au",
        ),
        (
            "base_v2_drop_fts_agents_table",
            "drop identity fts agent table for base mode",
            "DROP TABLE IF EXISTS fts_agents",
        ),
        (
            "base_v2_drop_fts_projects_table",
            "drop identity fts project table for base mode",
            "DROP TABLE IF EXISTS fts_projects",
        ),
    ];

    cleanup_steps
        .into_iter()
        .map(|(id, desc, up)| {
            Migration::new(
                id.to_string(),
                desc.to_string(),
                up.to_string(),
                String::new(),
            )
        })
        .collect()
}

/// Re-apply base-mode cleanup statements at startup.
///
/// This is intentionally separate from migration history so servers can recover
/// from DB files that were later touched by full/CLI migrations and reintroduced
/// incompatible FTS identity objects.
#[allow(clippy::result_large_err)]
pub fn enforce_base_mode_cleanup(conn: &DbConn) -> std::result::Result<(), SqlError> {
    for migration in base_trigger_cleanup_migrations() {
        conn.execute_raw(&migration.up)?;
    }
    Ok(())
}

/// Re-apply runtime cleanup for ALL FTS artifacts (messages + identity).
///
/// Since Search V3 decommission (br-2tnl.8.4), Tantivy handles all text search.
/// This drops `fts_messages`, `fts_agents`, `fts_projects` and all their triggers.
#[allow(clippy::result_large_err)]
pub fn enforce_runtime_fts_cleanup(conn: &DbConn) -> std::result::Result<(), SqlError> {
    // Drop all FTS artifacts — same as base mode cleanup
    for migration in base_trigger_cleanup_migrations() {
        conn.execute_raw(&migration.up)?;
    }
    // Also drop fts_messages table itself
    conn.execute_raw("DROP TABLE IF EXISTS fts_messages")?;
    Ok(())
}

/// Canonical-SQLite variant of [`enforce_runtime_fts_cleanup`].
///
/// Recovery staging paths must never be opened through FrankenSQLite because
/// its persistent namespace records make a subsequently renamed candidate
/// ambiguous. Archive restore uses this variant while converting a private
/// staged legacy database to the runtime's FTS-free schema.
#[allow(clippy::result_large_err)]
pub fn enforce_runtime_fts_cleanup_canonical(
    conn: &crate::CanonicalDbConn,
) -> std::result::Result<(), SqlError> {
    for migration in base_trigger_cleanup_migrations() {
        conn.execute_raw(&migration.up)?;
    }
    conn.execute_raw("DROP TABLE IF EXISTS fts_messages")?;
    Ok(())
}

/// Migrations excluding FTS5 object migrations, canonical-only cleanup ledger
/// IDs, and runtime-canonical follow-ups.
///
/// Safe for databases that will be opened by `FrankenConnection`. The migration
/// runner records core schema migrations plus base-specific cleanup drops in the
/// migrations table; it intentionally leaves the official canonical cleanup IDs
/// for the later full-ledger pass.
#[must_use]
pub fn schema_migrations_base() -> Vec<Migration> {
    // NOTE: We intentionally do NOT filter out ADD COLUMN migrations here.
    // The migration runner preflights `ALTER TABLE ... ADD COLUMN` migrations
    // against the current schema and records them without execution when the
    // target column already exists. This keeps latest-schema bootstrap paths
    // safe while still allowing legacy Python-imported databases (which lack
    // those columns) to receive the missing ADD COLUMN before dependent index
    // migrations run.
    let mut migrations: Vec<Migration> = schema_migrations()
        .into_iter()
        .filter(|m| !is_unsupported_by_franken(&m.id))
        .collect();
    migrations.extend(base_trigger_cleanup_migrations());
    migrations
}

#[must_use]
pub fn migration_runner() -> MigrationRunner {
    MigrationRunner::new(schema_migrations()).table_name(MIGRATIONS_TABLE_NAME)
}

/// Migration runner that skips FTS5 migrations (safe for `FrankenConnection` DBs).
#[must_use]
pub fn migration_runner_base() -> MigrationRunner {
    MigrationRunner::new(schema_migrations_base()).table_name(MIGRATIONS_TABLE_NAME)
}

#[must_use]
pub fn schema_migrations_runtime_canonical_followup() -> Vec<Migration> {
    let mut migrations: Vec<_> = schema_migrations()
        .into_iter()
        .filter(|migration| is_runtime_canonical_followup_migration(migration.id.as_str()))
        .collect();
    migrations.sort_by_key(|migration| runtime_canonical_followup_order(migration.id.as_str()));
    migrations
}

#[must_use]
pub fn schema_migrations_atc_runtime_canonical_followup() -> Vec<Migration> {
    schema_migrations_runtime_canonical_followup()
        .into_iter()
        .filter(|migration| is_atc_runtime_canonical_migration(migration.id.as_str()))
        .collect()
}

#[must_use]
fn runtime_canonical_followup_order(id: &str) -> u8 {
    if matches!(
        id,
        "v15_add_recipients_json_to_messages"
            | "v15b_backfill_recipients_json"
            | "v15c_trg_messages_default_recipients_json"
    ) {
        return 0;
    }
    1
}

#[must_use]
pub fn migration_runner_runtime_canonical_followup() -> MigrationRunner {
    MigrationRunner::new(schema_migrations_runtime_canonical_followup())
        .table_name(MIGRATIONS_TABLE_NAME)
}

async fn ensure_inbox_stats_insert_trigger_compat<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    match conn
        .execute(cx, TRG_INBOX_STATS_INSERT_COMPAT_SQL, &[])
        .await
    {
        Outcome::Ok(_) => Outcome::Ok(()),
        Outcome::Err(e) => {
            if is_known_trigger_engine_instability_message(&e.to_string()) {
                tracing::warn!(
                    error = %e,
                    "backend failed to create inbox_stats compatibility trigger; continuing without trigger"
                );
                Outcome::Ok(())
            } else {
                Outcome::Err(e)
            }
        }
        Outcome::Cancelled(r) => Outcome::Cancelled(r),
        Outcome::Panicked(p) => {
            if is_known_trigger_engine_instability_message(p.message()) {
                tracing::warn!(
                    panic = %p.message(),
                    "backend panicked while creating inbox_stats compatibility trigger; continuing without trigger"
                );
                Outcome::Ok(())
            } else {
                Outcome::Panicked(p)
            }
        }
    }
}

fn is_known_trigger_engine_instability_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("out of memory")
        || lower.contains("cursor stack is empty")
        || lower.contains("called `option::unwrap()` on a `none` value")
        || lower.contains("internal error")
}

async fn enforce_base_mode_cleanup_async<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    for migration in base_trigger_cleanup_migrations() {
        match conn.execute(cx, &migration.up, &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(e) => return Outcome::Err(e),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }
    Outcome::Ok(())
}

const MIGRATION_DDL_LOCK_RETRIES: usize = 8;
const MIGRATION_RUN_LOCK_RETRIES: usize = 8;

#[must_use]
fn is_retryable_migration_lock_error(error: &SqlError) -> bool {
    let lower = error.to_string().to_ascii_lowercase();
    lower.contains("database is busy")
        || lower.contains("database is locked")
        || lower.contains("busy")
        || lower.contains("locked")
        || lower.contains("page_lock_busy")
        || lower.contains("write conflict")
        || lower.contains("mvcc")
}

#[must_use]
fn migration_retry_delay(retry_index: usize) -> Duration {
    let exponent = u32::try_from(retry_index.min(4)).unwrap_or(4);
    Duration::from_millis(8_u64.saturating_mul(1_u64 << exponent))
}

async fn execute_migration_ddl_with_lock_retry<C: Connection>(
    cx: &Cx,
    conn: &C,
    sql: &str,
    operation: &str,
) -> Outcome<(), SqlError> {
    let mut retries = 0usize;
    loop {
        match conn.execute(cx, sql, &[]).await {
            Outcome::Ok(_) => return Outcome::Ok(()),
            Outcome::Err(err) => {
                if retries >= MIGRATION_DDL_LOCK_RETRIES || !is_retryable_migration_lock_error(&err)
                {
                    return Outcome::Err(err);
                }
                let delay = migration_retry_delay(retries);
                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                tracing::warn!(
                    operation,
                    error = %err,
                    retry = retries + 1,
                    max_retries = MIGRATION_DDL_LOCK_RETRIES,
                    delay_ms,
                    "base migration step hit lock/busy error; retrying"
                );
                std::thread::sleep(delay);
                retries += 1;
            }
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }
}

async fn has_applied_migration_id<C: Connection>(
    cx: &Cx,
    conn: &C,
    id: &str,
) -> Outcome<bool, SqlError> {
    let sql = format!("SELECT 1 AS present FROM {MIGRATIONS_TABLE_NAME} WHERE id = $1 LIMIT 1");
    let params = [Value::Text(id.to_string())];
    match conn.query(cx, &sql, &params).await {
        Outcome::Ok(rows) => Outcome::Ok(!rows.is_empty()),
        Outcome::Err(err) => Outcome::Err(err),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

async fn migration_set_is_complete<C: Connection>(
    cx: &Cx,
    conn: &C,
    expected: &[Migration],
) -> Outcome<bool, SqlError> {
    let Some(_latest_id) = expected.last().map(|m| m.id.clone()) else {
        return Outcome::Ok(true);
    };
    let sql = format!("SELECT id, checksum FROM {MIGRATIONS_TABLE_NAME}");
    let applied = match conn.query(cx, &sql, &[]).await {
        Outcome::Ok(rows) => rows
            .into_iter()
            .filter_map(|row| {
                Some((
                    row.get_named::<String>("id").ok()?,
                    row.get_named::<String>("checksum").ok()?,
                ))
            })
            .collect::<std::collections::HashMap<_, _>>(),
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let mut complete = true;
    for migration in expected {
        let Some(recorded) = applied.get(&migration.id) else {
            complete = false;
            continue;
        };
        let current = migration.checksum();
        if !recorded.is_empty() && *recorded != current {
            return Outcome::Err(SqlError::Custom(format!(
                "migration {} changed after application: recorded checksum {recorded}, current {current}",
                migration.id
            )));
        }
    }
    Outcome::Ok(complete)
}

async fn read_user_version<C: Connection>(cx: &Cx, conn: &C) -> Outcome<i64, SqlError> {
    let rows = match conn.query(cx, "PRAGMA user_version", &[]).await {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let Some(row) = rows.first() else {
        return Outcome::Err(SqlError::Custom(
            "schema gate failed: PRAGMA user_version returned no rows".to_string(),
        ));
    };
    match row
        .get_named::<i64>("user_version")
        .or_else(|_| row.get_as(0))
    {
        Ok(version) => Outcome::Ok(version),
        Err(err) => Outcome::Err(SqlError::Custom(format!(
            "schema gate failed: PRAGMA user_version did not return an integer: {err}"
        ))),
    }
}

/// Refuse databases written by a newer binary before startup migrations mutate them.
pub async fn refuse_newer_schema_version<C: Connection>(
    cx: &Cx,
    conn: &C,
    db_label: &str,
) -> Outcome<(), SqlError> {
    let on_disk = match read_user_version(cx, conn).await {
        Outcome::Ok(version) => version,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let compiled = i64::from(SCHEMA_VERSION);
    if on_disk > compiled {
        return Outcome::Err(SqlError::Custom(format!(
            "schema gate refused {db_label}: database user_version={on_disk} was written by a newer Agent Mail schema than this binary supports ({compiled}); upgrade binary before opening this mailbox"
        )));
    }
    Outcome::Ok(())
}

async fn sqlite_master_names<C: Connection>(
    cx: &Cx,
    conn: &C,
    object_type: &str,
) -> Outcome<std::collections::BTreeSet<String>, SqlError> {
    let params = [Value::Text(object_type.to_string())];
    let rows = match conn
        .query(
            cx,
            "SELECT name FROM sqlite_master WHERE type = $1 ORDER BY name",
            &params,
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    Outcome::Ok(
        rows.into_iter()
            .filter_map(|row| row.get_named::<String>("name").ok())
            .collect(),
    )
}

async fn table_column_names<C: Connection>(
    cx: &Cx,
    conn: &C,
    table: &str,
) -> Outcome<std::collections::BTreeSet<String>, SqlError> {
    let rows = match conn
        .query(cx, &format!("PRAGMA table_info({table})"), &[])
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    Outcome::Ok(
        rows.into_iter()
            .filter_map(|row| row.get_named::<String>("name").ok())
            .collect(),
    )
}

async fn applied_migration_ids<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<std::collections::BTreeSet<String>, SqlError> {
    let sql = format!("SELECT id FROM {MIGRATIONS_TABLE_NAME}");
    let rows = match conn.query(cx, &sql, &[]).await {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    Outcome::Ok(
        rows.into_iter()
            .filter_map(|row| row.get_named::<String>("id").ok())
            .collect(),
    )
}

fn missing_required(
    required: &[&str],
    present: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    required
        .iter()
        .filter(|name| !present.contains(**name))
        .map(|name| (*name).to_string())
        .collect()
}

fn format_schema_gate_failure(problems: &[String]) -> SqlError {
    SqlError::Custom(format!(
        "schema gate failed: {}; run `am migrate` or restart `am serve` so the single startup migration path can repair the mailbox before retrying",
        problems.join("; ")
    ))
}

/// Validate the post-migration schema surface before normal runtime traffic starts.
///
/// This is intentionally a compact gate over critical tables, columns, indexes,
/// triggers, legacy FTS residue, and the migration ledger. It turns schema drift
/// into an explicit startup action instead of letting later queries fail with
/// ambiguous `no such column` or corruption-like messages.
pub async fn validate_startup_schema_gate<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    const REQUIRED_TABLES: &[&str] = &[
        MIGRATIONS_TABLE_NAME,
        "projects",
        "products",
        "product_project_links",
        "agents",
        "messages",
        "message_recipients",
        "inbox_delivery_events",
        "inbox_delivery_cursor_state",
        "message_delivery_signal_receipts",
        "file_reservations",
        "file_reservation_releases",
        "agent_links",
        "inbox_stats",
    ];
    const REQUIRED_INDEXES: &[&str] = &[
        "idx_projects_slug",
        "idx_agents_project_name_nocase",
        "idx_messages_ack_required_id",
        "idx_mr_ack_message",
        "idx_inbox_delivery_events_agent_seq",
        "idx_inbox_delivery_events_project_message",
        "idx_inbox_delivery_events_agent_cursor_seq",
        "idx_inbox_delivery_events_project_kind_cursor_seq",
        "idx_message_delivery_signal_receipts_message",
        "idx_file_reservations_released_expires_id",
        "idx_file_reservation_releases_ts",
    ];
    const REQUIRED_TRIGGERS: &[&str] = &[
        "trg_messages_default_recipients_json",
        "trg_inbox_delivery_events_recipient_insert",
        "trg_inbox_delivery_cursor_insert",
        "trg_inbox_delivery_cursor_delete",
        "trg_messages_cascade_inbox_delivery_events",
    ];
    const FORBIDDEN_FTS_TABLES: &[&str] = &["fts_messages", "fts_agents", "fts_projects"];
    const FORBIDDEN_FTS_TRIGGERS: &[&str] = &[
        "messages_ai",
        "messages_ad",
        "messages_au",
        "agents_ai",
        "agents_ad",
        "agents_au",
        "projects_ai",
        "projects_ad",
        "projects_au",
        "fts_messages_ai",
        "fts_messages_ad",
        "fts_messages_au",
    ];
    const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
        ("projects", &["id", "slug", "human_key", "created_at"]),
        (
            "agents",
            &[
                "id",
                "project_id",
                "name",
                "program",
                "model",
                "inception_ts",
                "last_active_ts",
                "contact_policy",
                "reaper_exempt",
                "registration_token",
            ],
        ),
        (
            "messages",
            &[
                "id",
                "project_id",
                "sender_id",
                "thread_id",
                "subject",
                "body_md",
                "ack_required",
                "created_ts",
                "recipients_json",
                "attachments",
                "archive_metadata_json",
            ],
        ),
        (
            "message_recipients",
            &["message_id", "agent_id", "kind", "read_ts", "ack_ts"],
        ),
        (
            "inbox_delivery_events",
            &[
                "seq",
                "project_id",
                "agent_id",
                "message_id",
                "kind",
                "delivered_ts",
            ],
        ),
        (
            "inbox_delivery_cursor_state",
            &[
                "project_id",
                "scope",
                "scope_id",
                "tail_seq",
                "pruned_through_seq",
            ],
        ),
        (
            "message_delivery_signal_receipts",
            &[
                "message_id",
                "agent_id",
                "delivery_route",
                "signal_path_digest",
                "observed_ts",
            ],
        ),
        (
            "file_reservations",
            &[
                "id",
                "project_id",
                "agent_id",
                "path_pattern",
                "expires_ts",
                "released_ts",
                "revision",
            ],
        ),
        (
            "file_reservation_releases",
            &["reservation_id", "released_ts"],
        ),
        (
            "agent_links",
            &[
                "id",
                "a_project_id",
                "a_agent_id",
                "b_project_id",
                "b_agent_id",
                "status",
                "created_ts",
                "updated_ts",
                "expires_ts",
            ],
        ),
        (
            "inbox_stats",
            &[
                "agent_id",
                "total_count",
                "unread_count",
                "ack_pending_count",
                "last_message_ts",
            ],
        ),
        ("products", &["id", "product_uid", "name", "created_at"]),
        (
            "product_project_links",
            &["id", "product_id", "project_id", "created_at"],
        ),
    ];

    let tables = match sqlite_master_names(cx, conn, "table").await {
        Outcome::Ok(tables) => tables,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let indexes = match sqlite_master_names(cx, conn, "index").await {
        Outcome::Ok(indexes) => indexes,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let triggers = match sqlite_master_names(cx, conn, "trigger").await {
        Outcome::Ok(triggers) => triggers,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };

    let mut problems = Vec::new();
    let missing_tables = missing_required(REQUIRED_TABLES, &tables);
    if !missing_tables.is_empty() {
        problems.push(format!(
            "missing required table(s): {}",
            missing_tables.join(", ")
        ));
    }

    for (table, columns) in REQUIRED_COLUMNS {
        if missing_tables.iter().any(|missing| missing == table) {
            continue;
        }
        let present_columns = match table_column_names(cx, conn, table).await {
            Outcome::Ok(columns) => columns,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let missing_columns = missing_required(columns, &present_columns)
            .into_iter()
            .map(|column| format!("{table}.{column}"))
            .collect::<Vec<_>>();
        if !missing_columns.is_empty() {
            problems.push(format!(
                "missing required column(s): {}",
                missing_columns.join(", ")
            ));
        }
    }

    let missing_indexes = missing_required(REQUIRED_INDEXES, &indexes);
    if !missing_indexes.is_empty() {
        problems.push(format!(
            "missing critical index(es): {}",
            missing_indexes.join(", ")
        ));
    }

    let missing_triggers = missing_required(REQUIRED_TRIGGERS, &triggers);
    if !missing_triggers.is_empty() {
        problems.push(format!(
            "missing critical trigger(s): {}",
            missing_triggers.join(", ")
        ));
    }

    let present_fts_tables = FORBIDDEN_FTS_TABLES
        .iter()
        .filter(|name| tables.contains(**name))
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    if !present_fts_tables.is_empty() {
        problems.push(format!(
            "unexpected legacy FTS table(s): {}",
            present_fts_tables.join(", ")
        ));
    }

    let present_fts_triggers = FORBIDDEN_FTS_TRIGGERS
        .iter()
        .filter(|name| triggers.contains(**name))
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    if !present_fts_triggers.is_empty() {
        problems.push(format!(
            "unexpected legacy FTS trigger(s): {}",
            present_fts_triggers.join(", ")
        ));
    }

    if !missing_tables
        .iter()
        .any(|table| table == MIGRATIONS_TABLE_NAME)
    {
        let applied_ids = match applied_migration_ids(cx, conn).await {
            Outcome::Ok(ids) => ids,
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        let missing_migration_ids = schema_migrations()
            .into_iter()
            .filter_map(|migration| (!applied_ids.contains(&migration.id)).then_some(migration.id))
            .take(12)
            .collect::<Vec<_>>();
        if !missing_migration_ids.is_empty() {
            problems.push(format!(
                "migration ledger incomplete, missing id(s): {}",
                missing_migration_ids.join(", ")
            ));
        }
    }

    if problems.is_empty() {
        Outcome::Ok(())
    } else {
        mcp_agent_mail_core::global_metrics()
            .corruption
            .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::SchemaSmoke);
        Outcome::Err(format_schema_gate_failure(&problems))
    }
}

#[derive(Clone, Copy)]
enum MigrationAccess {
    Shared,
    PrivateMemory,
}

async fn run_specific_migrations<C: Connection>(
    cx: &Cx,
    conn: &C,
    migrations: Vec<Migration>,
) -> Outcome<Vec<String>, SqlError> {
    apply_pending_migrations(cx, conn, migrations, MigrationAccess::Shared).await
}

async fn apply_pending_migrations<C: Connection>(
    cx: &Cx,
    conn: &C,
    migrations: Vec<Migration>,
    access: MigrationAccess,
) -> Outcome<Vec<String>, SqlError> {
    let runner = MigrationRunner::new(migrations.clone()).table_name(MIGRATIONS_TABLE_NAME);
    let status = match runner.status(cx, conn).await {
        Outcome::Ok(status) => status,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let mut applied = Vec::new();
    for (id, migration_status) in &status {
        if let MigrationStatus::Drifted {
            recorded, current, ..
        } = migration_status
        {
            return Outcome::Err(SqlError::Custom(format!(
                "migration {id} changed after application: recorded checksum {recorded}, current {current}"
            )));
        }
    }
    for (id, migration_status) in status {
        if migration_status != MigrationStatus::Pending {
            continue;
        }
        // status() just read and checked the ledger. Another initializer can
        // change it on disk between steps. A fresh, unpublished :memory:
        // connection has only our own successful commits to account for.
        let already_applied = match access {
            MigrationAccess::PrivateMemory => applied.contains(&id),
            MigrationAccess::Shared => match has_applied_migration_id(cx, conn, &id).await {
                Outcome::Ok(value) => value,
                Outcome::Err(err) => return Outcome::Err(err),
                Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                Outcome::Panicked(payload) => return Outcome::Panicked(payload),
            },
        };
        if already_applied {
            continue;
        }
        let Some(migration) = migrations.iter().find(|candidate| candidate.id == id) else {
            continue;
        };
        match run_single_migration_with_lock_retry(cx, conn, migration).await {
            Outcome::Ok(()) => applied.push(id),
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }
    Outcome::Ok(applied)
}

async fn rollback_migration_txn_quietly<C: Connection>(cx: &Cx, conn: &C) {
    let _ = conn.execute(cx, "ROLLBACK", &[]).await;
}

fn migration_step_error(migration: &Migration, phase: &str, err: &SqlError) -> SqlError {
    SqlError::Custom(format!(
        "migration {} ({}) failed during {}: {}",
        migration.id, migration.description, phase, err
    ))
}

#[must_use]
fn is_missing_fts_messages_error(err: &SqlError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("no such table: main.fts_messages")
        || lower.contains("no such table: fts_messages")
}

#[must_use]
fn is_duplicate_column_error(err: &SqlError) -> bool {
    err.to_string()
        .to_ascii_lowercase()
        .contains("duplicate column name")
}

#[must_use]
fn trim_sql_identifier(token: &str) -> &str {
    token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '[' | ']' | ';'))
}

#[must_use]
fn parse_alter_table_add_column(sql: &str) -> Option<(String, String)> {
    let tokens: Vec<&str> = sql.split_whitespace().collect();
    if tokens.len() < 5
        || !tokens[0].eq_ignore_ascii_case("alter")
        || !tokens[1].eq_ignore_ascii_case("table")
        || !tokens[3].eq_ignore_ascii_case("add")
    {
        return None;
    }

    let table = trim_sql_identifier(tokens[2]);
    if table.is_empty() {
        return None;
    }

    let column_idx = if tokens
        .get(4)
        .is_some_and(|token| token.eq_ignore_ascii_case("column"))
    {
        5
    } else {
        4
    };
    let column = trim_sql_identifier(tokens.get(column_idx)?);
    if column.is_empty() {
        return None;
    }

    Some((table.to_string(), column.to_string()))
}

async fn migration_statement_already_satisfied<C: Connection>(
    cx: &Cx,
    conn: &C,
    migration: &Migration,
    err: &SqlError,
) -> Outcome<bool, SqlError> {
    // ANALYZE migrations are query-planner statistics refreshes: they change
    // no schema and no data. When the target table is absent (e.g. the legacy
    // atc_* tables now live in the ATC sidecar, or an older reconstruct
    // rebuilt the primary without them), a bare `ANALYZE <table>` hard-fails
    // with "no such table" — and one failing statistics migration must not
    // abort `migrate_to_latest` and wedge the whole server into DB-degraded
    // mode where every MCP op returns a generic database error (GH#185).
    // Skipping is safe: there is nothing to analyze, so the migration is
    // vacuously satisfied. Record it and move on.
    if is_analyze_migration(&migration.id) && is_missing_table_error(err) {
        tracing::warn!(
            migration_id = %migration.id,
            error = %err,
            "ANALYZE migration target table is absent; recording the migration \
             as applied without executing (statistics-only, safe to skip)"
        );
        return Outcome::Ok(true);
    }
    if !is_duplicate_column_error(err) {
        return Outcome::Ok(false);
    }
    migration_preflight_already_satisfied(cx, conn, migration).await
}

/// True when `err` is SQLite's "no such table: …" complaint (any table).
#[must_use]
fn is_missing_table_error(err: &SqlError) -> bool {
    err.to_string()
        .to_ascii_lowercase()
        .contains("no such table")
}

/// Parse `CREATE [UNIQUE] INDEX [IF NOT EXISTS] <name> ON <table> (...)`,
/// returning `(table, index_name)`.
#[must_use]
fn parse_create_index(sql: &str) -> Option<(String, String)> {
    // Split '(' off tokens so "agents(registration_token)" yields "agents".
    let normalized = sql.replace('(', " (");
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if !tokens.first()?.eq_ignore_ascii_case("create") {
        return None;
    }
    let mut idx = 1;
    if tokens
        .get(idx)
        .is_some_and(|token| token.eq_ignore_ascii_case("unique"))
    {
        idx += 1;
    }
    if !tokens.get(idx)?.eq_ignore_ascii_case("index") {
        return None;
    }
    idx += 1;
    if tokens
        .get(idx)
        .is_some_and(|token| token.eq_ignore_ascii_case("if"))
        && tokens
            .get(idx + 1)
            .is_some_and(|token| token.eq_ignore_ascii_case("not"))
        && tokens
            .get(idx + 2)
            .is_some_and(|token| token.eq_ignore_ascii_case("exists"))
    {
        idx += 3;
    }
    let index_name = trim_sql_identifier(tokens.get(idx)?);
    if index_name.is_empty() {
        return None;
    }
    idx += 1;
    if !tokens.get(idx)?.eq_ignore_ascii_case("on") {
        return None;
    }
    idx += 1;
    let table = trim_sql_identifier(tokens.get(idx)?);
    if table.is_empty() {
        return None;
    }
    Some((table.to_string(), index_name.to_string()))
}

/// Cheap structural pre-probe: decide whether a migration's DDL is already
/// satisfied by the live schema WITHOUT executing the DDL statement.
///
/// This matters beyond plain idempotency. Even a no-op `ALTER TABLE ... ADD
/// COLUMN` (failing with "duplicate column") or `CREATE INDEX IF NOT EXISTS`
/// (succeeding as a no-op) still routes through the engine's schema-change
/// path and can trigger a full schema reload — which the bespoke engine has
/// historically mishandled on legacy-shaped stores (e.g. the v20 pair on
/// Python-imported databases with implicit UNIQUE autoindexes, GH#236). The
/// probes below use PRAGMA table_info / PRAGMA index_list, which read schema
/// metadata without any schema mutation or reload.
///
/// Migrations whose shape is not recognized fall back to `false`, i.e. the
/// generic execute-then-inspect-error path in the caller.
async fn migration_preflight_already_satisfied<C: Connection>(
    cx: &Cx,
    conn: &C,
    migration: &Migration,
) -> Outcome<bool, SqlError> {
    // The first statement cannot establish that an entire checked batch was
    // applied. Only its transactional migration ledger proves completion.
    // In particular, a generated cursor column alone cannot prove both indexes.
    if migration_sql_statements(migration).len() > 1 {
        return Outcome::Ok(false);
    }
    if let Some((table, column)) = parse_alter_table_add_column(&migration.up) {
        let sql = format!("PRAGMA table_info({table})");
        return match conn.query(cx, &sql, &[]).await {
            Outcome::Ok(rows) => Outcome::Ok(
                rows.into_iter()
                    .filter_map(|row| row.get_named::<String>("name").ok())
                    .any(|name| name == column),
            ),
            Outcome::Err(query_err) => Outcome::Err(query_err),
            Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => Outcome::Panicked(payload),
        };
    }

    if let Some((table, index_name)) = parse_create_index(&migration.up) {
        // PRAGMA index_list on a missing table yields no rows (or an error on
        // stricter engines); either way the migration is not "already
        // satisfied" and the generic path runs.
        let sql = format!("PRAGMA index_list({table})");
        return match conn.query(cx, &sql, &[]).await {
            Outcome::Ok(rows) => Outcome::Ok(
                rows.into_iter()
                    .filter_map(|row| row.get_named::<String>("name").ok())
                    .any(|name| name == index_name),
            ),
            Outcome::Err(_) => Outcome::Ok(false),
            Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => Outcome::Panicked(payload),
        };
    }

    Outcome::Ok(false)
}

/// Columns of the v15 `messages` shape that its rebuild writes explicitly.
const V15_MESSAGES_COLUMNS: [&str; 11] = [
    "id",
    "project_id",
    "sender_id",
    "thread_id",
    "subject",
    "body_md",
    "importance",
    "ack_required",
    "created_ts",
    "recipients_json",
    "attachments",
];

/// Where the Python server (0.3.5 and later) stores a reply's parent, and the
/// index it puts on that column.
const PYTHON_REPLY_COLUMN: &str = "reply_to";
const PYTHON_REPLY_INDEX: &str = "ix_messages_reply_to";
/// Where this schema stores it.
const ARCHIVE_METADATA_COLUMN: &str = "archive_metadata_json";
/// A Python row's reply parent in the form a reply sent by this server has.
/// NULL, "not known", for a row that names none: older Python versions did not
/// record it. The conditions are those the readers of this column require.
const PYTHON_REPLY_METADATA_SQL: &str = "CASE WHEN typeof(reply_to) = 'integer' \
     AND reply_to > 0 AND reply_to <> id AND COALESCE(thread_id, '') <> '' \
     THEN '{\"reply_to\":' || CAST(reply_to AS TEXT) || '}' END";

/// Definition (`name TYPE ...`) of a `messages` column that an authored
/// `ALTER TABLE messages ADD COLUMN` migration introduces.
fn authored_messages_column_definition(column: &str) -> Option<String> {
    schema_migrations().into_iter().find_map(|migration| {
        let (table, added) = parse_alter_table_add_column(&migration.up)?;
        if !table.eq_ignore_ascii_case("messages") || !added.eq_ignore_ascii_case(column) {
            return None;
        }
        let tokens: Vec<&str> = migration.up.split_whitespace().collect();
        let start = if tokens[4].eq_ignore_ascii_case("column") {
            5
        } else {
            4
        };
        Some(tokens[start..].join(" ").trim_end_matches(';').to_string())
    })
}

async fn query_text_pairs<C: Connection>(
    cx: &Cx,
    conn: &C,
    sql: &str,
    first: &str,
    second: &str,
) -> Outcome<Vec<(String, String)>, SqlError> {
    match conn.query(cx, sql, &[]).await {
        Outcome::Ok(rows) => {
            let pairs = rows
                .iter()
                .map(|row| {
                    Ok((
                        row.get_named::<String>(first)?,
                        row.get_named::<String>(second)?,
                    ))
                })
                .collect::<Result<Vec<_>, SqlError>>();
            match pairs {
                Ok(pairs) => Outcome::Ok(pairs),
                Err(error) => Outcome::Err(error),
            }
        }
        Outcome::Err(err) => Outcome::Err(err),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

async fn execute_statements<C: Connection>(
    cx: &Cx,
    conn: &C,
    statements: &[String],
) -> Outcome<(), SqlError> {
    for sql in statements {
        match conn.execute(cx, sql, &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }
    Outcome::Ok(())
}

async fn execute_checked_multi_statement_migration<C: Connection>(
    cx: &Cx,
    conn: &C,
    migration: &Migration,
) -> Outcome<(), SqlError> {
    let rows = match conn.query(cx, PROJECT_EVENT_SCHEMA_SQL, &[]).await {
        Outcome::Ok(rows) => rows,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    if let Err(error) = validate_multi_statement_migration_schema(migration, &rows) {
        return Outcome::Err(error);
    }
    let statements = migration_sql_statements(migration)
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    execute_statements(cx, conn, &statements).await
}

async fn v15_owned_cursor_delete_trigger<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Option<String>, SqlError> {
    let rows = match conn
        .query(
            cx,
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE LOWER(name) = 'trg_inbox_delivery_cursor_delete'",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    match owned_cursor_delete_trigger(&rows) {
        Ok(sql) => Outcome::Ok(sql),
        Err(error) => Outcome::Err(error),
    }
}

async fn execute_v15_add_recipients_json_to_messages<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    const DROP_TRIGGERS: [&str; 11] = [
        "DROP TRIGGER IF EXISTS fts_messages_ai",
        "DROP TRIGGER IF EXISTS fts_messages_ad",
        "DROP TRIGGER IF EXISTS fts_messages_au",
        "DROP TRIGGER IF EXISTS messages_ai",
        "DROP TRIGGER IF EXISTS messages_ad",
        "DROP TRIGGER IF EXISTS messages_au",
        "DROP TRIGGER IF EXISTS trg_inbox_stats_insert",
        "DROP TRIGGER IF EXISTS trg_inbox_stats_mark_read",
        "DROP TRIGGER IF EXISTS trg_inbox_stats_ack",
        // GH#238: this trigger references `messages`, which this legacy
        // migration drops and recreates below. Drop it before the rebuild;
        // recreate it after only when the event table exists (v25 may not yet
        // have run on a historical database).
        "DROP TRIGGER IF EXISTS trg_inbox_delivery_events_recipient_insert",
        "DROP TRIGGER IF EXISTS trg_messages_default_recipients_json",
    ];
    const V15_INDEXES: [&str; 8] = [
        "CREATE INDEX IF NOT EXISTS idx_messages_project_created ON messages(project_id, created_ts)",
        "CREATE INDEX IF NOT EXISTS idx_messages_project_sender_created ON messages(project_id, sender_id, created_ts)",
        "CREATE INDEX IF NOT EXISTS idx_messages_thread_id ON messages(thread_id)",
        "CREATE INDEX IF NOT EXISTS idx_messages_importance ON messages(importance)",
        "CREATE INDEX IF NOT EXISTS idx_messages_created_ts ON messages(created_ts)",
        "CREATE INDEX IF NOT EXISTS idx_msg_thread_created ON messages(thread_id, created_ts)",
        "CREATE INDEX IF NOT EXISTS idx_msg_project_importance_created ON messages(project_id, importance, created_ts)",
        "CREATE INDEX IF NOT EXISTS idx_messages_ack_required_id ON messages(ack_required, id)",
    ];

    // On a legacy (Python-shaped) mailbox the base pass defers this migration
    // to the canonical pass, after later migrations have already added
    // columns, indexes and triggers to `messages` and recorded them as
    // applied. Rebuilding from the v15 column list alone silently dropped them
    // (br-t31jg: topic, archive_metadata_json and their data, the topic index,
    // the lexical-clock triggers), leaving a mailbox the startup schema gate
    // refuses. Carry every later column that has an authored definition, and
    // every index and trigger still on the table, across the rebuild.
    let columns = match conn.query(cx, "PRAGMA table_xinfo(messages)", &[]).await {
        Outcome::Ok(columns) => columns,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let mut later_columns = Vec::new();
    let mut python_reply_parents = false;
    for column in columns {
        let name = match column.get_named::<String>("name") {
            Ok(name) => name,
            Err(error) => return Outcome::Err(error),
        };
        // SQLite's seventh table_xinfo value is `hidden`. The runtime
        // adapter currently labels it `_c6`; decode its required position
        // strictly on both engines rather than defaulting missing metadata.
        let hidden = match column.get_as::<i64>(6) {
            Ok(hidden) => hidden,
            Err(error) => return Outcome::Err(error),
        };
        if hidden != 0 {
            return Outcome::Err(SqlError::Custom(format!(
                "v15 rebuild refuses unsupported generated or hidden messages column {name}; preserve or migrate this schema before retrying"
            )));
        }
        if V15_MESSAGES_COLUMNS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        if name.eq_ignore_ascii_case(PYTHON_REPLY_COLUMN) {
            python_reply_parents = true;
            continue;
        }
        let Some(definition) = authored_messages_column_definition(&name) else {
            return Outcome::Err(SqlError::Custom(format!(
                "v15 rebuild refuses unsupported messages column {name}; preserve or migrate this schema before retrying"
            )));
        };
        later_columns.push((name, definition));
    }
    // A Python reply parent moves to the column this schema keeps it in. That
    // column is already there when the base pass ran first.
    let mut metadata_value = ARCHIVE_METADATA_COLUMN.to_string();
    if python_reply_parents {
        if later_columns
            .iter()
            .any(|(name, _)| name == ARCHIVE_METADATA_COLUMN)
        {
            metadata_value =
                format!("COALESCE({ARCHIVE_METADATA_COLUMN}, {PYTHON_REPLY_METADATA_SQL})");
        } else if let Some(definition) =
            authored_messages_column_definition(ARCHIVE_METADATA_COLUMN)
        {
            later_columns.push((ARCHIVE_METADATA_COLUMN.to_string(), definition));
            metadata_value = PYTHON_REPLY_METADATA_SQL.to_string();
        }
    }
    let external_cursor_delete = match v15_owned_cursor_delete_trigger(cx, conn).await {
        Outcome::Ok(sql) => sql,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    // The base pass can install v36 and v38 before this deferred canonical
    // rebuild. Their agent/project and receipt triggers live on other tables
    // but reference messages; SQLite validates those references during
    // ALTER TABLE ... RENAME.
    let schema_rows = match conn.query(cx, PROJECT_EVENT_SCHEMA_SQL, &[]).await {
        Outcome::Ok(rows) => rows,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let external_lexical = match owned_lexical_identity_triggers(&schema_rows) {
        Ok(triggers) => triggers,
        Err(error) => return Outcome::Err(error),
    };
    let external_receipts = match owned_recovery_receipt_triggers(&schema_rows) {
        Ok(triggers) => triggers,
        Err(error) => return Outcome::Err(error),
    };
    match conn
        .query(
            cx,
            "SELECT name FROM sqlite_master WHERE LOWER(name) = 'messages_v15_rebuild'",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) if rows.is_empty() => {}
        Outcome::Ok(_) => {
            return Outcome::Err(SqlError::Custom(
                "v15 rebuild refuses an occupied messages_v15_rebuild slot; preserve this schema before retrying"
                    .to_string(),
            ));
        }
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    }

    let mut drops = DROP_TRIGGERS.map(String::from).to_vec();
    if external_cursor_delete.is_some() {
        // This trigger lives on another table and references messages. Remove
        // only its verified authored definition during the DROP/RENAME gap.
        drops.push("DROP TRIGGER trg_inbox_delivery_cursor_delete".to_string());
    }
    for (name, _) in external_lexical.iter().chain(&external_receipts) {
        drops.push(format!("DROP TRIGGER {name}"));
    }
    match execute_statements(cx, conn, &drops).await {
        Outcome::Ok(()) => {}
        other => return other,
    }
    let mut dependents = match query_text_pairs(
        cx,
        conn,
        "SELECT name, sql FROM sqlite_master \
         WHERE tbl_name = 'messages' AND type IN ('index', 'trigger') AND sql IS NOT NULL \
         ORDER BY type, name",
        "name",
        "sql",
    )
    .await
    {
        Outcome::Ok(dependents) => dependents,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    if python_reply_parents {
        dependents.retain(|(name, _)| name != PYTHON_REPLY_INDEX);
    }
    if let Some(sql) = external_cursor_delete {
        dependents.push(("trg_inbox_delivery_cursor_delete".to_string(), sql));
    }
    dependents.extend(external_lexical);
    dependents.extend(external_receipts);

    let mut carried = String::new();
    let mut carried_values = String::new();
    for (name, _) in &later_columns {
        carried.push_str(", ");
        carried.push_str(name);
        carried_values.push_str(", ");
        carried_values.push_str(if name == ARCHIVE_METADATA_COLUMN {
            &metadata_value
        } else {
            name
        });
    }
    let mut rebuild = vec![
        "CREATE TABLE messages_v15_rebuild (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            project_id INTEGER NOT NULL,\
            sender_id INTEGER NOT NULL,\
            thread_id TEXT,\
            subject TEXT NOT NULL,\
            body_md TEXT NOT NULL,\
            importance TEXT NOT NULL DEFAULT 'normal',\
            ack_required INTEGER NOT NULL DEFAULT 0,\
            created_ts INTEGER NOT NULL,\
            recipients_json TEXT NOT NULL DEFAULT '{}',\
            attachments TEXT NOT NULL DEFAULT '[]'\
        )"
        .to_string(),
    ];
    rebuild.extend(later_columns.iter().map(|(_, definition)| {
        format!("ALTER TABLE messages_v15_rebuild ADD COLUMN {definition}")
    }));
    rebuild.push(format!(
        "INSERT INTO messages_v15_rebuild \
            (id, project_id, sender_id, thread_id, subject, body_md, importance, \
             ack_required, created_ts, recipients_json, attachments{carried}) \
         SELECT id, project_id, sender_id, thread_id, subject, body_md, \
                COALESCE(NULLIF(importance, ''), 'normal'), \
                COALESCE(ack_required, 0), \
                created_ts, \
                '{{}}', \
                COALESCE(NULLIF(attachments, ''), '[]'){carried_values} \
         FROM messages"
    ));
    rebuild.push("DROP TABLE messages".to_string());
    rebuild.push("ALTER TABLE messages_v15_rebuild RENAME TO messages".to_string());
    rebuild.extend(V15_INDEXES.map(String::from));
    rebuild.push("DROP TABLE IF EXISTS messages_v15_rebuild".to_string());
    match execute_statements(cx, conn, &rebuild).await {
        Outcome::Ok(()) => {}
        other => return other,
    }

    // DROP TABLE removed every index and trigger on `messages`; recreate the
    // ones the v15 shape above did not.
    for (name, sql) in dependents {
        let present = match conn
            .query(
                cx,
                "SELECT 1 FROM sqlite_master WHERE name = ?",
                &[Value::Text(name.clone())],
            )
            .await
        {
            Outcome::Ok(rows) => !rows.is_empty(),
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        };
        if !present {
            match execute_statements(cx, conn, &[sql]).await {
                Outcome::Ok(()) => {}
                other => return other,
            }
        }
    }

    ensure_inbox_delivery_events_recipient_insert_trigger(cx, conn).await
}

async fn ensure_inbox_delivery_events_recipient_insert_trigger<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    let table_rows = match conn
        .query(
            cx,
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'inbox_delivery_events' LIMIT 1",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    if table_rows.is_empty() {
        return Outcome::Ok(());
    }

    match conn
        .execute(cx, TRG_INBOX_DELIVERY_EVENTS_RECIPIENT_INSERT_SQL, &[])
        .await
    {
        Outcome::Ok(_) => Outcome::Ok(()),
        Outcome::Err(error) => Outcome::Err(error),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

async fn execute_v3b_rebuild_projects_created_at_integer_affinity<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    const REBUILD_SQL: [&str; 7] = [
        "DROP TABLE IF EXISTS projects_v3b_rebuild",
        "CREATE TABLE projects_v3b_rebuild (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            slug TEXT NOT NULL UNIQUE,\
            human_key TEXT NOT NULL,\
            created_at INTEGER NOT NULL\
        )",
        "INSERT INTO projects_v3b_rebuild (id, slug, human_key, created_at) \
         SELECT id, slug, human_key, \
                CASE \
                    WHEN typeof(created_at) = 'integer' THEN created_at \
                    WHEN typeof(created_at) = 'real' THEN CAST(created_at AS INTEGER) \
                    WHEN typeof(created_at) = 'text' AND trim(created_at) <> '' \
                         AND trim(created_at) NOT GLOB '*[^0-9]*' \
                    THEN CAST(trim(created_at) AS INTEGER) \
                    ELSE CAST(strftime('%s', created_at) AS INTEGER) * 1000000 + \
                         CASE WHEN instr(created_at, '.') > 0 \
                              THEN CAST(substr(created_at || '000000', instr(created_at, '.') + 1, 6) AS INTEGER) \
                              ELSE 0 \
                         END \
                END \
         FROM projects",
        "DROP TABLE projects",
        "ALTER TABLE projects_v3b_rebuild RENAME TO projects",
        "CREATE INDEX IF NOT EXISTS idx_projects_slug ON projects(slug)",
        "CREATE INDEX IF NOT EXISTS idx_projects_human_key ON projects(human_key)",
    ];

    for sql in REBUILD_SQL {
        match conn.execute(cx, sql, &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }

    match conn
        .execute(
            cx,
            "CREATE INDEX IF NOT EXISTS idx_projects_created_id_desc ON projects(created_at DESC, id DESC)",
            &[],
        )
        .await
    {
        Outcome::Ok(_) => Outcome::Ok(()),
        Outcome::Err(err) => Outcome::Err(err),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

/// Execute the `v3_fix_messages_text_timestamps` conversion while working around
/// a sqlmodel-frankensqlite UPDATE-cursor defect (GH#181).
///
/// An in-place `UPDATE messages SET created_ts = ...` on a legacy Python-era
/// store that carries many accumulated secondary indexes aborts with
/// "database disk image is malformed: table_seek called on index page ... cursor
/// is_table flag likely incorrect" while the engine maintains those index btrees
/// during the row walk. Canonical SQLite runs the identical UPDATE cleanly and
/// the store passes `integrity_check` / `quick_check` (the abort even survives a
/// `VACUUM INTO` rebuild), so the data is valid — this is an engine defect, not
/// corruption.
///
/// Sidestep the buggy index-maintenance path deterministically and
/// page-layout-independently: snapshot and DROP every secondary index on
/// `messages`, run the timestamp-conversion UPDATE with no index btrees to
/// maintain, then rebuild each captured index from its original DDL. A fresh
/// `CREATE INDEX` scans the table and builds the btree bottom-up; it does not
/// exercise the UPDATE-cursor path, which is the same reason the `v3b` /`v15`
/// table rebuilds already work on these stores.
///
/// On a canonical/fresh DB (no TEXT `created_ts`) this is a no-op guarded by a
/// cheap `COUNT` so it never churns the `messages` indexes.
async fn execute_v3_fix_messages_text_timestamps<C: Connection>(
    cx: &Cx,
    conn: &C,
    update_sql: &str,
) -> Outcome<(), SqlError> {
    // 0. Only legacy stores have TEXT timestamps; skip entirely otherwise so a
    //    fresh-DB bootstrap pays only one COUNT and no index rebuild.
    let text_count_rows = match conn
        .query(
            cx,
            "SELECT COUNT(*) AS n FROM messages WHERE typeof(created_ts) = 'text'",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let text_count = text_count_rows
        .first()
        .and_then(|row| row.get_named::<i64>("n").ok())
        .unwrap_or(0);
    if text_count == 0 {
        return Outcome::Ok(());
    }

    // 1. Snapshot the secondary-index DDL for `messages`. Auto-indexes (PK /
    //    UNIQUE constraints) have a NULL `sql` and are excluded — they are not
    //    droppable and are not implicated in the UPDATE-cursor abort.
    let index_rows = match conn
        .query(
            cx,
            "SELECT name, sql FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = 'messages' AND sql IS NOT NULL",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let mut indexes: Vec<(String, String)> = Vec::with_capacity(index_rows.len());
    for row in index_rows {
        let name = match row.get_named::<String>("name") {
            Ok(name) => name,
            Err(err) => return Outcome::Err(err),
        };
        let sql = match row.get_named::<String>("sql") {
            Ok(sql) => sql,
            Err(err) => return Outcome::Err(err),
        };
        indexes.push((name, sql));
    }

    // 2. DROP each captured index so the UPDATE maintains no secondary btrees.
    for (name, _sql) in &indexes {
        let drop_sql = format!("DROP INDEX IF EXISTS \"{}\"", name.replace('"', "\"\""));
        match conn.execute(cx, &drop_sql, &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }

    // 3. Run the timestamp-conversion UPDATE (identical SQL the migration would
    //    have run in-place), now with no index maintenance to trip the engine.
    match conn.execute(cx, update_sql, &[]).await {
        Outcome::Ok(_) => {}
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    }

    // 4. Rebuild each captured index from its original DDL (a fresh, safe build).
    for (_name, sql) in &indexes {
        match conn.execute(cx, sql, &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }

    Outcome::Ok(())
}

async fn execute_v10a_dedup_agents_case_insensitive<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    let rows = match conn
        .query(
            cx,
            "SELECT id, project_id, name FROM agents ORDER BY project_id, id",
            &[],
        )
        .await
    {
        Outcome::Ok(rows) => rows,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };

    let mut seen = HashSet::new();
    let mut duplicate_ids = Vec::new();
    for row in rows {
        let id = match row.get_named::<i64>("id") {
            Ok(id) => id,
            Err(err) => return Outcome::Err(err),
        };
        let project_id = match row.get_named::<i64>("project_id") {
            Ok(project_id) => project_id,
            Err(err) => return Outcome::Err(err),
        };
        let name = match row.get_named::<String>("name") {
            Ok(name) => name,
            Err(err) => return Outcome::Err(err),
        };

        if !seen.insert((project_id, name.to_ascii_lowercase())) {
            duplicate_ids.push(id);
        }
    }

    for duplicate_id in duplicate_ids {
        match conn
            .execute(
                cx,
                "DELETE FROM agents WHERE id = $1",
                &[Value::BigInt(duplicate_id)],
            )
            .await
        {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }

    Outcome::Ok(())
}

async fn cleanup_legacy_message_fts_artifacts<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<(), SqlError> {
    const CLEANUP_SQL: [&str; 7] = [
        "DROP TRIGGER IF EXISTS fts_messages_ai",
        "DROP TRIGGER IF EXISTS fts_messages_ad",
        "DROP TRIGGER IF EXISTS fts_messages_au",
        "DROP TRIGGER IF EXISTS messages_ai",
        "DROP TRIGGER IF EXISTS messages_ad",
        "DROP TRIGGER IF EXISTS messages_au",
        "DROP TABLE IF EXISTS fts_messages",
    ];

    for sql in CLEANUP_SQL {
        match execute_migration_ddl_with_lock_retry(
            cx,
            conn,
            sql,
            "cleanup legacy message fts artifacts",
        )
        .await
        {
            Outcome::Ok(()) => {}
            Outcome::Err(err) => return Outcome::Err(err),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    }

    Outcome::Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_single_migration_with_lock_retry<C: Connection>(
    cx: &Cx,
    conn: &C,
    migration: &Migration,
) -> Outcome<(), SqlError> {
    let record_sql = format!(
        "INSERT OR IGNORE INTO {MIGRATIONS_TABLE_NAME} (id, description, applied_at, checksum) VALUES ($1, $2, $3, $4)"
    );
    let mut retries = 0usize;
    loop {
        match conn.execute(cx, "BEGIN IMMEDIATE", &[]).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => {
                if retries >= MIGRATION_RUN_LOCK_RETRIES || !is_retryable_migration_lock_error(&err)
                {
                    return Outcome::Err(migration_step_error(migration, "BEGIN IMMEDIATE", &err));
                }
                if retries == 0 {
                    tracing::warn!(
                        migration_id = %migration.id,
                        max_retries = MIGRATION_RUN_LOCK_RETRIES,
                        "migration lock contention on BEGIN IMMEDIATE; retrying"
                    );
                }
                std::thread::sleep(migration_retry_delay(retries));
                retries += 1;
                continue;
            }
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }

        // The pending list was read before this write lock. Another startup
        // may already have completed the rebuild; trust its checked ledger
        // record, not a guess based on the new table's appearance. In
        // particular, preserve custom indexes added after the winner finished.
        if matches!(
            migration.id.as_str(),
            PROJECT_EVENT_SCOPE_MIGRATION
                | SHARED_CURSOR_LIFECYCLE_MIGRATION
                | RELEVANT_LEXICAL_IDENTITY_MIGRATION
                | RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION
                | RECOVERY_CONTACT_LOOKUP_MIGRATION
                | RECOVERY_RECEIPT_LOOKUP_MIGRATION
                | RECOVERY_RECEIPT_SKIP_MIGRATION
                | INBOX_DELIVERY_CURSOR_SEEK_MIGRATION
        ) {
            match migration_set_is_complete(cx, conn, std::slice::from_ref(migration)).await {
                Outcome::Ok(false) => {}
                Outcome::Ok(true) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Ok(());
                }
                Outcome::Err(error) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Err(error);
                }
                Outcome::Cancelled(reason) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Cancelled(reason);
                }
                Outcome::Panicked(payload) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Panicked(payload);
                }
            }
        }

        let already_satisfied =
            match migration_preflight_already_satisfied(cx, conn, migration).await {
                Outcome::Ok(value) => value,
                Outcome::Err(err) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Err(migration_step_error(
                        migration,
                        "preflight already-satisfied probe",
                        &err,
                    ));
                }
                Outcome::Cancelled(reason) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Cancelled(reason);
                }
                Outcome::Panicked(payload) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Panicked(payload);
                }
            };

        if already_satisfied {
            // Expected on fresh-DB bootstrap (latest schema already in place) and on
            // idempotent ALTER TABLE migrations that find their column already exists.
            // Operator does not need a WARN; the migration row is still recorded below.
            tracing::info!(
                migration_id = %migration.id,
                "migration preflight found schema already satisfies migration; recording migration without executing DDL"
            );
        } else {
            let statement_result =
                if migration.id == "v3b_rebuild_projects_created_at_integer_affinity" {
                    execute_v3b_rebuild_projects_created_at_integer_affinity(cx, conn).await
                } else if migration.id == "v3_fix_messages_text_timestamps" {
                    execute_v3_fix_messages_text_timestamps(cx, conn, &migration.up).await
                } else if migration.id == "v10a_dedup_agents_case_insensitive" {
                    execute_v10a_dedup_agents_case_insensitive(cx, conn).await
                } else if migration.id == "v15_add_recipients_json_to_messages" {
                    execute_v15_add_recipients_json_to_messages(cx, conn).await
                } else if matches!(
                    migration.id.as_str(),
                    PROJECT_EVENT_SCOPE_MIGRATION
                        | SHARED_CURSOR_LIFECYCLE_MIGRATION
                        | RELEVANT_LEXICAL_IDENTITY_MIGRATION
                        | RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION
                        | RECOVERY_CONTACT_LOOKUP_MIGRATION
                        | RECOVERY_RECEIPT_LOOKUP_MIGRATION
                        | RECOVERY_RECEIPT_SKIP_MIGRATION
                        | INBOX_DELIVERY_CURSOR_SEEK_MIGRATION
                ) {
                    execute_checked_multi_statement_migration(cx, conn, migration).await
                } else {
                    match conn
                        .execute(cx, migration_execution_sql(migration), &[])
                        .await
                    {
                        Outcome::Ok(_) => Outcome::Ok(()),
                        Outcome::Err(err) => Outcome::Err(err),
                        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
                        Outcome::Panicked(payload) => Outcome::Panicked(payload),
                    }
                };

            match statement_result {
                Outcome::Ok(()) => {}
                Outcome::Err(err) => {
                    if migration.id == "v15b_backfill_recipients_json"
                        && is_missing_fts_messages_error(&err)
                    {
                        rollback_migration_txn_quietly(cx, conn).await;
                        match cleanup_legacy_message_fts_artifacts(cx, conn).await {
                            Outcome::Ok(()) => {
                                tracing::warn!(
                                    migration_id = %migration.id,
                                    error = %err,
                                    "migration backfill hit stale legacy FTS artifacts; cleaned them up and retrying"
                                );
                                continue;
                            }
                            Outcome::Err(cleanup_err) => {
                                return Outcome::Err(migration_step_error(
                                    migration,
                                    "legacy fts cleanup",
                                    &cleanup_err,
                                ));
                            }
                            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
                            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
                        }
                    }

                    match migration_statement_already_satisfied(cx, conn, migration, &err).await {
                        Outcome::Ok(true) => {
                            // The ALTER TABLE (or similar DDL) failed because the
                            // schema already has the target object. ROLLBACK the
                            // current transaction to discard any partial schema
                            // mutation from the failed statement, then open a fresh
                            // transaction just for the migration record INSERT.
                            // This path is retained as a last-resort safety net for
                            // races or engines that surface the duplicate only after
                            // execution begins; normal latest-schema bootstrap should
                            // be handled by the preflight above instead.
                            rollback_migration_txn_quietly(cx, conn).await;
                            match conn.execute(cx, "BEGIN IMMEDIATE", &[]).await {
                                Outcome::Ok(_) => {}
                                Outcome::Err(begin_err) => {
                                    return Outcome::Err(migration_step_error(
                                        migration,
                                        "BEGIN after already-satisfied rollback",
                                        &begin_err,
                                    ));
                                }
                                Outcome::Cancelled(r) => return Outcome::Cancelled(r),
                                Outcome::Panicked(p) => return Outcome::Panicked(p),
                            }
                            tracing::warn!(
                                migration_id = %migration.id,
                                error = %err,
                                "migration statement already satisfied by existing schema; recording migration"
                            );
                        }
                        Outcome::Ok(false) => {
                            rollback_migration_txn_quietly(cx, conn).await;
                            if retries >= MIGRATION_RUN_LOCK_RETRIES
                                || !is_retryable_migration_lock_error(&err)
                            {
                                return Outcome::Err(migration_step_error(
                                    migration,
                                    "migration statement",
                                    &err,
                                ));
                            }
                            std::thread::sleep(migration_retry_delay(retries));
                            retries += 1;
                            continue;
                        }
                        Outcome::Err(check_err) => {
                            rollback_migration_txn_quietly(cx, conn).await;
                            return Outcome::Err(migration_step_error(
                                migration,
                                "already-satisfied probe",
                                &check_err,
                            ));
                        }
                        Outcome::Cancelled(reason) => {
                            rollback_migration_txn_quietly(cx, conn).await;
                            return Outcome::Cancelled(reason);
                        }
                        Outcome::Panicked(payload) => {
                            rollback_migration_txn_quietly(cx, conn).await;
                            return Outcome::Panicked(payload);
                        }
                    }
                }
                Outcome::Cancelled(reason) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Cancelled(reason);
                }
                Outcome::Panicked(payload) => {
                    rollback_migration_txn_quietly(cx, conn).await;
                    return Outcome::Panicked(payload);
                }
            }
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or(i64::MAX);
        let record_params = [
            Value::Text(migration.id.clone()),
            Value::Text(migration.description.clone()),
            Value::BigInt(now),
            Value::Text(migration.checksum()),
        ];
        match conn.execute(cx, &record_sql, &record_params).await {
            Outcome::Ok(_) => {}
            Outcome::Err(err) => {
                rollback_migration_txn_quietly(cx, conn).await;
                if retries >= MIGRATION_RUN_LOCK_RETRIES || !is_retryable_migration_lock_error(&err)
                {
                    return Outcome::Err(migration_step_error(
                        migration,
                        "migration record insert",
                        &err,
                    ));
                }
                std::thread::sleep(migration_retry_delay(retries));
                retries += 1;
                continue;
            }
            Outcome::Cancelled(reason) => {
                rollback_migration_txn_quietly(cx, conn).await;
                return Outcome::Cancelled(reason);
            }
            Outcome::Panicked(payload) => {
                rollback_migration_txn_quietly(cx, conn).await;
                return Outcome::Panicked(payload);
            }
        }

        match conn.execute(cx, "COMMIT", &[]).await {
            Outcome::Ok(_) => return Outcome::Ok(()),
            Outcome::Err(err) => {
                rollback_migration_txn_quietly(cx, conn).await;
                if retries >= MIGRATION_RUN_LOCK_RETRIES || !is_retryable_migration_lock_error(&err)
                {
                    return Outcome::Err(migration_step_error(migration, "COMMIT", &err));
                }
                std::thread::sleep(migration_retry_delay(retries));
                retries += 1;
            }
            Outcome::Cancelled(reason) => {
                rollback_migration_txn_quietly(cx, conn).await;
                return Outcome::Cancelled(reason);
            }
            Outcome::Panicked(payload) => {
                rollback_migration_txn_quietly(cx, conn).await;
                return Outcome::Panicked(payload);
            }
        }
    }
}

pub async fn init_migrations_table<C: Connection>(cx: &Cx, conn: &C) -> Outcome<(), SqlError> {
    let sql = format!(
        "CREATE TABLE IF NOT EXISTS {MIGRATIONS_TABLE_NAME} (
            id TEXT PRIMARY KEY,
            description TEXT NOT NULL,
            applied_at INTEGER NOT NULL,
            checksum TEXT NOT NULL DEFAULT ''
        )"
    );
    match execute_migration_ddl_with_lock_retry(cx, conn, &sql, "init migrations table").await {
        Outcome::Ok(()) => {}
        other => return other,
    }
    let columns = match table_column_names(cx, conn, MIGRATIONS_TABLE_NAME).await {
        Outcome::Ok(columns) => columns,
        Outcome::Err(err) => return Outcome::Err(err),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    if columns.contains("checksum") {
        return Outcome::Ok(());
    }
    // Existing installations predate SQLModel's checksum column. Preserve
    // their records as unverifiable (empty), never invent historical hashes.
    let alter =
        format!("ALTER TABLE {MIGRATIONS_TABLE_NAME} ADD COLUMN checksum TEXT NOT NULL DEFAULT ''");
    match execute_migration_ddl_with_lock_retry(cx, conn, &alter, "add migration checksums").await {
        // Another initializer may have added the column after our probe.
        Outcome::Err(err) if is_duplicate_column_error(&err) => Outcome::Ok(()),
        other => other,
    }
}

pub async fn migration_status<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<(String, MigrationStatus)>, SqlError> {
    match init_migrations_table(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    migration_runner().status(cx, conn).await
}

/// SQL expression converting one legacy TEXT timestamp column to i64
/// microseconds.
///
/// Handles both numeric strings (returned verbatim as integers) and ISO-8601
/// datetime strings ("2026-02-04 22:13:11.079199"), preserving fractional
/// microseconds. Shared by the one-shot v3 text-timestamp migrations and the
/// per-boot `file_reservations` repair (GH#265).
#[must_use]
pub fn legacy_text_timestamp_to_micros_sql(col: &str) -> String {
    format!(
        "CASE \
             WHEN trim({col}) <> '' AND trim({col}) NOT GLOB '*[^0-9]*' \
             THEN CAST(trim({col}) AS INTEGER) \
             ELSE CAST(strftime('%s', {col}) AS INTEGER) * 1000000 + \
                  CASE WHEN instr({col}, '.') > 0 \
                       THEN CAST(substr({col} || '000000', instr({col}, '.') + 1, 6) AS INTEGER) \
                       ELSE 0 \
                  END \
         END"
    )
}

/// GH#265: normalize TEXT timestamps in `file_reservations` on every startup,
/// not only in the one-shot `v3_fix_file_reservations_text_timestamps`
/// migration.
///
/// The one-shot migration repairs contamination that exists when it first
/// runs, but it is recorded as applied and never runs again — so TEXT
/// timestamps introduced *after* that point (e.g. a legacy import into an
/// already-migrated database) survive indefinitely. A TEXT `expires_ts` in the
/// INTEGER-affinity column numerically coerces to its leading digits
/// ("2026-08-…" -> 2026) under `expires_ts > <now_micros>`, so `active`/`list`
/// reads silently hide a still-held reservation while `release` (which does
/// not apply that predicate) still finds it.
///
/// The probe is a read-only scan of the small `file_reservations` table; the
/// UPDATE only runs when contamination is actually present, so clean databases
/// pay one cheap SELECT per startup and no write.
///
/// Returns the number of repaired rows.
pub async fn repair_file_reservation_text_timestamps<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<u64, SqlError> {
    const PROBE_SQL: &str = "SELECT COUNT(*) AS contaminated FROM file_reservations \
         WHERE typeof(created_ts) = 'text' \
            OR typeof(expires_ts) = 'text' \
            OR typeof(released_ts) = 'text'";
    let contaminated = match conn.query(cx, PROBE_SQL, &[]).await {
        Outcome::Ok(rows) => rows
            .first()
            .and_then(|row| row.get_named::<i64>("contaminated").ok())
            .unwrap_or(0),
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    };
    if contaminated <= 0 {
        return Outcome::Ok(0);
    }
    let update_sql = format!(
        "UPDATE file_reservations SET \
         created_ts = CASE WHEN typeof(created_ts) = 'text' THEN ({}) ELSE created_ts END, \
         expires_ts = CASE WHEN typeof(expires_ts) = 'text' THEN ({}) ELSE expires_ts END, \
         released_ts = CASE WHEN typeof(released_ts) = 'text' THEN ({}) ELSE released_ts END \
         WHERE typeof(created_ts) = 'text' \
            OR typeof(expires_ts) = 'text' \
            OR typeof(released_ts) = 'text'",
        legacy_text_timestamp_to_micros_sql("created_ts"),
        legacy_text_timestamp_to_micros_sql("expires_ts"),
        legacy_text_timestamp_to_micros_sql("released_ts")
    );
    match conn.execute(cx, &update_sql, &[]).await {
        Outcome::Ok(affected) => Outcome::Ok(affected),
        Outcome::Err(e) => Outcome::Err(e),
        Outcome::Cancelled(r) => Outcome::Cancelled(r),
        Outcome::Panicked(p) => Outcome::Panicked(p),
    }
}

/// Whether a migration pass ends by creating the `trg_inbox_stats_insert`
/// compatibility trigger.
///
/// Callers that migrate without the start-up repairs count on the trigger to
/// keep `inbox_stats` current, so the public entry points create it. Pool
/// initialization runs those repairs straight after migrating, and they drop
/// the trigger again: creating it there only changed the schema twice on every
/// start and every offline command, and each other open connection then had to
/// read the whole schema again (br-n6wsx).
#[derive(Clone, Copy, PartialEq, Eq)]
enum InboxStatsTrigger {
    /// Create the trigger if it is missing.
    Ensure,
    /// Leave the trigger as it is.
    Leave,
}

pub async fn migrate_to_latest<C: Connection>(cx: &Cx, conn: &C) -> Outcome<Vec<String>, SqlError> {
    migrate_full(cx, conn, InboxStatsTrigger::Ensure).await
}

/// [`migrate_to_latest`] for pool initialization, whose start-up repairs drop
/// the `trg_inbox_stats_insert` trigger right after: it leaves the trigger as
/// it is, so a start with nothing to migrate does not change the schema.
pub(crate) async fn migrate_to_latest_for_startup<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<String>, SqlError> {
    migrate_full(cx, conn, InboxStatsTrigger::Leave).await
}

async fn migrate_full<C: Connection>(
    cx: &Cx,
    conn: &C,
    trigger: InboxStatsTrigger,
) -> Outcome<Vec<String>, SqlError> {
    match init_migrations_table(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    let expected = schema_migrations();
    let already_complete = match migration_set_is_complete(cx, conn, &expected).await {
        Outcome::Ok(value) => value,
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    };
    let applied = if already_complete {
        Vec::new()
    } else {
        match run_specific_migrations(cx, conn, expected).await {
            Outcome::Ok(applied) => applied,
            Outcome::Err(e) => return Outcome::Err(e),
            Outcome::Cancelled(r) => return Outcome::Cancelled(r),
            Outcome::Panicked(p) => return Outcome::Panicked(p),
        }
    };
    // GH#265: runs every startup (idempotent, cheap read-only probe on clean
    // databases) so TEXT-timestamp contamination introduced after the one-shot
    // v3 migration cannot silently hide still-held reservations from
    // `active`/`list` reads.
    match repair_file_reservation_text_timestamps(cx, conn).await {
        Outcome::Ok(0) => {}
        Outcome::Ok(repaired) => {
            tracing::info!(
                repaired,
                "normalized legacy TEXT timestamps in file_reservations at startup (GH#265)"
            );
        }
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    finish_with_inbox_stats_trigger(cx, conn, applied, trigger).await
}

async fn finish_with_inbox_stats_trigger<C: Connection>(
    cx: &Cx,
    conn: &C,
    applied: Vec<String>,
    trigger: InboxStatsTrigger,
) -> Outcome<Vec<String>, SqlError> {
    if trigger == InboxStatsTrigger::Leave {
        return Outcome::Ok(applied);
    }
    match ensure_inbox_stats_insert_trigger_compat(cx, conn).await {
        Outcome::Ok(()) => Outcome::Ok(applied),
        Outcome::Err(e) => Outcome::Err(e),
        Outcome::Cancelled(r) => Outcome::Cancelled(r),
        Outcome::Panicked(p) => Outcome::Panicked(p),
    }
}

/// Run only base migrations (no FTS5 virtual tables).
///
/// Use this when the database will be opened by `FrankenConnection`. FTS5
/// shadow table pages in the file would cause `FrankenConnection::open_file`
/// to fail with unsupported virtual-table behavior.
pub async fn migrate_to_latest_base<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<String>, SqlError> {
    migrate_base(cx, conn, MigrationAccess::Shared, InboxStatsTrigger::Ensure).await
}

/// [`migrate_to_latest_base`] for pool initialization: like
/// [`migrate_to_latest_for_startup`], it leaves the `trg_inbox_stats_insert`
/// trigger as it is.
pub(crate) async fn migrate_to_latest_base_for_startup<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<String>, SqlError> {
    migrate_base(cx, conn, MigrationAccess::Shared, InboxStatsTrigger::Leave).await
}

async fn migrate_base<C: Connection>(
    cx: &Cx,
    conn: &C,
    access: MigrationAccess,
    trigger: InboxStatsTrigger,
) -> Outcome<Vec<String>, SqlError> {
    match init_migrations_table(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    let expected = schema_migrations_base();
    let already_complete = match migration_set_is_complete(cx, conn, &expected).await {
        Outcome::Ok(value) => value,
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    };
    let applied = if already_complete {
        Vec::new()
    } else {
        match apply_pending_migrations(cx, conn, expected, access).await {
            Outcome::Ok(applied) => applied,
            Outcome::Err(e) => return Outcome::Err(e),
            Outcome::Cancelled(r) => return Outcome::Cancelled(r),
            Outcome::Panicked(p) => return Outcome::Panicked(p),
        }
    };

    match enforce_base_mode_cleanup_async(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    // GH#265: runs every startup (idempotent, cheap read-only probe on clean
    // databases) so TEXT-timestamp contamination introduced after the one-shot
    // v3 migration cannot silently hide still-held reservations from
    // `active`/`list` reads.
    match repair_file_reservation_text_timestamps(cx, conn).await {
        Outcome::Ok(0) => {}
        Outcome::Ok(repaired) => {
            tracing::info!(
                repaired,
                "normalized legacy TEXT timestamps in file_reservations at startup (GH#265)"
            );
        }
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    finish_with_inbox_stats_trigger(cx, conn, applied, trigger).await
}

pub async fn migrate_runtime_canonical_followup<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<String>, SqlError> {
    migrate_followup(cx, conn, MigrationAccess::Shared).await
}

async fn migrate_followup<C: Connection>(
    cx: &Cx,
    conn: &C,
    access: MigrationAccess,
) -> Outcome<Vec<String>, SqlError> {
    match init_migrations_table(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    let expected = schema_migrations_runtime_canonical_followup();
    let already_complete = match migration_set_is_complete(cx, conn, &expected).await {
        Outcome::Ok(value) => value,
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    };
    if already_complete {
        return Outcome::Ok(Vec::new());
    }
    apply_pending_migrations(cx, conn, expected, access).await
}

/// Only for a newly opened `:memory:` connection before the pool publishes it.
/// All file-backed and general-purpose migration entry points use shared access.
pub(crate) async fn migrate_private_memory(cx: &Cx, conn: &crate::DbConn) -> Outcome<(), SqlError> {
    if conn.path() != ":memory:" {
        return Outcome::Err(SqlError::Custom(
            "private memory migrations require a :memory: connection".into(),
        ));
    }
    match migrate_base(
        cx,
        conn,
        MigrationAccess::PrivateMemory,
        InboxStatsTrigger::Ensure,
    )
    .await
    {
        Outcome::Ok(_) => {}
        Outcome::Err(err) => {
            return Outcome::Err(SqlError::Custom(format!(
                "sqlite memory init stage=migrate_to_latest_base failed: {err}"
            )));
        }
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    }
    match migrate_followup(cx, conn, MigrationAccess::PrivateMemory).await {
        Outcome::Ok(_) => Outcome::Ok(()),
        Outcome::Err(err) => Outcome::Err(SqlError::Custom(format!(
            "sqlite memory init stage=migrate_runtime_canonical_followup failed: {err}"
        ))),
        Outcome::Cancelled(reason) => Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => Outcome::Panicked(payload),
    }
}

pub async fn migrate_atc_runtime_canonical_followup<C: Connection>(
    cx: &Cx,
    conn: &C,
) -> Outcome<Vec<String>, SqlError> {
    match init_migrations_table(cx, conn).await {
        Outcome::Ok(()) => {}
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    }
    let expected = schema_migrations_atc_runtime_canonical_followup();
    let already_complete = match migration_set_is_complete(cx, conn, &expected).await {
        Outcome::Ok(value) => value,
        Outcome::Err(e) => return Outcome::Err(e),
        Outcome::Cancelled(r) => return Outcome::Cancelled(r),
        Outcome::Panicked(p) => return Outcome::Panicked(p),
    };
    if already_complete {
        return Outcome::Ok(Vec::new());
    }
    run_specific_migrations(cx, conn, expected).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbConn;
    use asupersync::runtime::RuntimeBuilder;
    use sqlmodel_core::Value;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn delivery_cursor_index_upgrade_preserves_events_and_retention_state() {
        let conn = crate::guard_db_conn(
            DbConn::open_memory().unwrap(),
            "delivery cursor index upgrade",
        );
        conn.execute_raw(PRAGMA_DB_INIT_SQL).unwrap();
        let index_migration = "v40_inbox_delivery_cursor_seek";
        block_on({
            let conn = &*conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .unwrap();
                let historical = schema_migrations_base()
                    .into_iter()
                    .filter(|migration| migration.id != index_migration)
                    .collect();
                run_specific_migrations(&cx, conn, historical)
                    .await
                    .into_result()
                    .unwrap();
            }
        });
        conn.execute_raw(
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'cursor','/cursor',1); \
             INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(1,1,'Sender','test','test',1,1),(2,1,'Viewer','test','test',1,1); \
             INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
             VALUES(1,1,1,'direct','direct body',2),(2,1,1,'shared','shared body',3); \
             INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(1,2,'to'); \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(2,1,'to',3); \
             INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
             VALUES(1,NULL,2,'project',3); \
             DELETE FROM inbox_delivery_events WHERE agent_id=2",
        )
        .unwrap();
        // The historical schema has no cursor_seq column, so snapshot its
        // authoritative ledger and retention state before using the new reader.
        let retained = || {
            conn.query_sync(
                "SELECT seq, message_id, kind, delivered_ts FROM inbox_delivery_events \
                 ORDER BY seq",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get_named::<i64>("seq").unwrap(),
                    row.get_named::<i64>("message_id").unwrap(),
                    row.get_named::<String>("kind").unwrap(),
                    row.get_named::<i64>("delivered_ts").unwrap(),
                )
            })
            .collect::<Vec<_>>()
        };
        let retention = || {
            conn.query_sync(
                "SELECT scope, scope_id, tail_seq, pruned_through_seq \
                 FROM inbox_delivery_cursor_state ORDER BY scope, scope_id",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get_named::<String>("scope").unwrap(),
                    row.get_named::<i64>("scope_id").unwrap(),
                    row.get_named::<i64>("tail_seq").unwrap(),
                    row.get_named::<i64>("pruned_through_seq").unwrap(),
                )
            })
            .collect::<Vec<_>>()
        };
        let before_events = retained();
        let before_retention = retention();

        let applied = block_on({
            let conn = &*conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });
        assert_eq!(applied, vec![index_migration.to_string()]);
        assert_eq!(retained(), before_events);
        assert_eq!(retention(), before_retention);
        let page = crate::sync::inbox_delivery_events_from_conn(&*conn, 1, 2, None, 10).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].message_id, 2);
        assert_eq!(page.events[0].seq, 2);
        assert_eq!(page.oldest_available_cursor, Some(2));
        assert_eq!(page.next_cursor, 2);
        assert_eq!(page.tail_cursor, 2);
        assert!(!page.has_more);
        assert!(matches!(
            crate::sync::inbox_delivery_events_from_conn(&*conn, 1, 2, Some(0), 10),
            Err(crate::sync::InboxDeliveryEventError::CursorExpired { .. })
        ));
        let columns = conn
            .query_sync(
                "PRAGMA index_info(idx_inbox_delivery_events_project_kind_cursor_seq)",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| row.get_named::<String>("name").unwrap())
            .collect::<Vec<_>>();
        assert_eq!(columns, ["project_id", "kind", "cursor_seq"]);
        conn.execute_raw(
            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
             VALUES(3,1,1,'after upgrade','future body',4); \
             INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(3,2,'to')",
        )
        .unwrap();
        let future =
            crate::sync::inbox_delivery_events_from_conn(&*conn, 1, 2, Some(2), 10).unwrap();
        assert_eq!(future.events.len(), 1);
        assert_eq!(future.events[0].message_id, 3);
        assert_eq!(future.events[0].seq, 3);
        assert_eq!(future.tail_cursor, 3);
        let repeated = block_on({
            let conn = &*conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });
        assert_eq!(repeated, [] as [String; 0]);
    }

    #[test]
    fn recovery_source_upgrades_preserve_historical_checksums() {
        let migrations = schema_migrations_base();
        // As mailboxes have recorded them. A later correction is a new migration.
        for (id, checksum) in [
            ("v38_trg_recovery_direct_receipt_insert", "5ddc382dd4ba5be3"),
            ("v38_trg_recovery_shared_receipt_insert", "4e5a0e2744ccbea7"),
            ("v38_trg_recovery_direct_receipt_update", "b5f3b6f3883bb12c"),
            ("v38_trg_recovery_shared_receipt_update", "5e016007f72d4b34"),
            ("v38_trg_recovery_contact_insert", "086d42fcaba0c21e"),
            ("v38_trg_recovery_contact_update", "91193e94dbd1c543"),
            (RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION, "ea7ead43982e7523"),
            (RECOVERY_CONTACT_LOOKUP_MIGRATION, "fca1c0300a6d950f"),
            (RECOVERY_RECEIPT_LOOKUP_MIGRATION, "3085df431899756e"),
        ] {
            let migration = migrations.iter().find(|item| item.id == id).unwrap();
            assert_eq!(migration.checksum(), checksum, "{id}");
        }
        for (id, count) in [
            (RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION, 4),
            (RECOVERY_CONTACT_LOOKUP_MIGRATION, 4),
            (RECOVERY_RECEIPT_LOOKUP_MIGRATION, 8),
            (RECOVERY_RECEIPT_SKIP_MIGRATION, 8),
        ] {
            let replacement = migrations.iter().find(|item| item.id == id).unwrap();
            let statements = migration_sql_statements(replacement);
            assert_eq!(statements.len(), count);
            assert_eq!(statements.join(";\n"), replacement.up);
        }
    }

    async fn assert_product_recovery_outbox<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let migrations = schema_migrations_base()
            .into_iter()
            .filter(|migration| {
                matches!(
                    migration.id.as_str(),
                    "v1_create_table_projects"
                        | "v1_create_table_products"
                        | "v1_create_table_product_project_links"
                        | "v1_create_table_recovery_product_outbox"
                ) || migration.id.starts_with("v41_trg_recovery_product")
            })
            .collect();
        run_specific_migrations(cx, conn, migrations)
            .await
            .into_result()
            .unwrap();
        for sql in [
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(41,'project','/project',1)",
            "INSERT INTO products(id,product_uid,name,created_at) VALUES(700,'uid-product','Product',20)",
            "INSERT INTO product_project_links(product_id,project_id,created_at) VALUES(700,41,30)",
        ] {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
        }
        let snapshot = || {
            conn.query_sync(
                "SELECT version,product_id,product_uid,product_name,product_created_at, \
             project_id,project_slug,project_human_key,link_created_at \
             FROM recovery_product_outbox ORDER BY project_id",
                &[],
            )
            .unwrap()
        };
        let inserted = snapshot();
        assert_eq!(inserted.len(), 2);
        assert_eq!(inserted[0].get_named::<i64>("project_id").unwrap(), 0);
        assert_eq!(inserted[1].get_named::<i64>("project_id").unwrap(), 41);
        assert_eq!(
            inserted[1].get_named::<String>("project_slug").unwrap(),
            "project"
        );
        assert_eq!(
            inserted[1]
                .get_named::<String>("project_human_key")
                .unwrap(),
            "/project"
        );
        for row in &inserted {
            assert_eq!(row.get_named::<i64>("product_id").unwrap(), 700);
            assert_eq!(
                row.get_named::<String>("product_uid").unwrap(),
                "uid-product"
            );
            assert_eq!(row.get_named::<String>("product_name").unwrap(), "Product");
        }

        // Outer OR IGNORE cannot retain the older snapshot, and refreshing a
        // product must update the embedded product in each link snapshot.
        conn.execute(
            cx,
            "UPDATE OR IGNORE products SET created_at=21 WHERE id=700",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let updated = snapshot();
        for (old, new) in inserted.iter().zip(&updated) {
            let old_version = old.get_named::<i64>("version").unwrap();
            assert!(new.get_named::<i64>("version").unwrap() > old_version);
            assert_eq!(new.get_named::<i64>("product_created_at").unwrap(), 21);
            conn.execute(
                cx,
                "DELETE FROM recovery_product_outbox WHERE version=?",
                &[Value::BigInt(old_version)],
            )
            .await
            .into_result()
            .unwrap();
        }
        assert_eq!(
            snapshot().len(),
            2,
            "late acknowledgement cannot erase new debt"
        );

        conn.execute(cx, "BEGIN IMMEDIATE", &[])
            .await
            .into_result()
            .unwrap();
        conn.execute(
            cx,
            "UPDATE product_project_links SET created_at=99 WHERE product_id=700",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        assert_eq!(
            snapshot()[1].get_named::<i64>("link_created_at").unwrap(),
            99
        );
        conn.execute(cx, "ROLLBACK", &[])
            .await
            .into_result()
            .unwrap();
        let rolled_back = snapshot();
        assert_eq!(
            rolled_back[1].get_named::<i64>("link_created_at").unwrap(),
            30
        );
        assert_eq!(
            rolled_back[1].get_named::<i64>("version").unwrap(),
            updated[1].get_named::<i64>("version").unwrap()
        );

        conn.execute(cx, "PRAGMA foreign_keys=OFF", &[])
            .await
            .into_result()
            .unwrap();
        let missing = conn.execute(cx,
            "INSERT OR IGNORE INTO product_project_links(product_id,project_id,created_at) VALUES(700,999,31)", &[],
        ).await.into_result().expect_err("missing source identity must abort instead of silently losing debt");
        assert!(
            missing
                .to_string()
                .contains("recovery product link source identity is missing"),
            "{missing}"
        );
        assert_eq!(snapshot().len(), 2);
        for sql in ["DELETE FROM product_project_links", "DELETE FROM products"] {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
        }
        assert_eq!(
            snapshot().len(),
            2,
            "committed snapshots survive source cleanup"
        );
    }

    #[test]
    fn product_recovery_outbox_is_transactional_and_versioned_on_both_engines() {
        block_on(|cx| async move {
            let canonical = crate::CanonicalDbConn::open_memory().unwrap();
            assert_product_recovery_outbox(&cx, &canonical).await;
            let native = DbConn::open_memory().unwrap();
            assert_product_recovery_outbox(&cx, &native).await;
            crate::close_db_conn(native, "product recovery outbox regression");
        });
    }

    fn recovery_contact_source_join_snapshot(
        conn: &impl crate::pool::SyncQuery,
    ) -> (i64, Vec<Value>) {
        let rows = conn
            .query_sync(
                "SELECT version, contact_id, status, reason, created_ts, updated_ts, expires_ts, \
                 from_agent_id, from_agent_name, from_project_id, from_project_slug, from_project_human_key, \
                 to_agent_id, to_agent_name, to_project_id, to_project_slug, to_project_human_key \
                 FROM recovery_contact_outbox ORDER BY version",
                &[],
            )
            .expect("inspect the complete committed contact outbox");
        assert_eq!(rows.len(), 1);
        (
            rows[0].get_named::<i64>("version").unwrap(),
            rows[0]
                .values()
                .skip(1)
                .map(|value| match value {
                    Value::Int(value) => Value::BigInt(i64::from(*value)),
                    value => value.clone(),
                })
                .collect(),
        )
    }

    async fn assert_recovery_contact_source_join_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) -> (i64, Vec<Value>) {
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let migrations = schema_migrations_base()
            .into_iter()
            .filter(|migration| {
                matches!(
                    migration.id.as_str(),
                    "v1_create_table_projects"
                        | "v1_create_table_agents"
                        | "v1_create_table_agent_links"
                        | "v1_create_table_recovery_contact_outbox"
                        | "v38_trg_recovery_contact_insert"
                        | "v38_trg_recovery_contact_update"
                        | RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(migrations.len(), 7);
        let historical = migrations
            .iter()
            .filter(|migration| migration.id != RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION)
            .cloned()
            .collect();
        run_specific_migrations(cx, conn, historical)
            .await
            .into_result()
            .expect("install and record the historical v38 contact triggers");
        let legacy_ledger_sql = format!(
            "SELECT id, description, applied_at, checksum FROM {MIGRATIONS_TABLE_NAME} \
             WHERE id LIKE 'v38_trg_recovery_contact_%' ORDER BY id"
        );
        let legacy_before = conn
            .query_sync(&legacy_ledger_sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.values().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(legacy_before.len(), 2);
        for (row, (id, checksum)) in legacy_before.iter().zip([
            ("v38_trg_recovery_contact_insert", "086d42fcaba0c21e"),
            ("v38_trg_recovery_contact_update", "91193e94dbd1c543"),
        ]) {
            assert_eq!(row[0], Value::Text(id.into()));
            assert_eq!(row[3], Value::Text(checksum.into()));
        }
        for sql in [
            "INSERT INTO projects(id,slug,human_key,created_at) \
             VALUES(7,'sender-project','/work/sender',1),(19,'recipient-project','/work/recipient',1)",
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(17,7,'BlueLake','test','test',1,1),(29,19,'RedFox','test','test',1,1)",
        ] {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
        }

        // Fail the ledger write only after the production dispatcher has
        // executed every replacement statement. Its transaction must restore
        // the exact historical definitions, not leave a partial upgrade.
        for sql in [
            "CREATE TABLE contact_upgrade_fault(enabled INTEGER NOT NULL)".to_string(),
            "INSERT INTO contact_upgrade_fault VALUES(1)".to_string(),
            format!(
                "CREATE TRIGGER refuse_contact_upgrade_ledger BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
                 WHEN NEW.id IN ('{RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION}', '{RECOVERY_CONTACT_LOOKUP_MIGRATION}') \
                 AND (SELECT enabled FROM contact_upgrade_fault)=1 \
                 BEGIN SELECT RAISE(ABORT,'fixture contact upgrade ledger failure'); END"
            ),
        ] {
            conn.execute(cx, &sql, &[]).await.into_result().unwrap();
        }
        let trigger_sql = "SELECT name, sql FROM sqlite_master WHERE type='trigger' \
             AND name IN ('trg_recovery_contact_insert','trg_recovery_contact_update') ORDER BY name";
        let ledger_sql = format!(
            "SELECT id, description, applied_at, checksum FROM {MIGRATIONS_TABLE_NAME} ORDER BY id"
        );
        let migration_snapshot = || {
            [trigger_sql, ledger_sql.as_str()].map(|sql| {
                conn.query_sync(sql, &[])
                    .unwrap()
                    .into_iter()
                    .map(|row| row.values().cloned().collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        let before_failure = migration_snapshot();
        assert_eq!(before_failure[0].len(), 2);
        assert_eq!(before_failure[1].len(), 6);
        let error = run_specific_migrations(cx, conn, migrations.clone())
            .await
            .into_result()
            .expect_err("the planted v39 ledger failure must abort the whole upgrade");
        let detail = error.to_string();
        assert!(
            detail.contains("fixture contact upgrade ledger failure"),
            "{detail}"
        );
        assert!(detail.contains("migration record insert"), "{detail}");
        assert_eq!(migration_snapshot(), before_failure);
        let queued = conn
            .query_sync("SELECT COUNT(*) AS n FROM recovery_contact_outbox", &[])
            .unwrap();
        assert_eq!(queued[0].get_named::<i64>("n").unwrap(), 0);
        conn.execute(cx, "UPDATE contact_upgrade_fault SET enabled=0", &[])
            .await
            .into_result()
            .expect("disable the fault without removing its regression fixture");

        assert_eq!(
            run_specific_migrations(cx, conn, migrations.clone())
                .await
                .into_result()
                .expect("upgrade through the production migration dispatcher"),
            vec![RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION.to_string()]
        );
        let triggers = conn
            .query_sync(
                "SELECT name, sql FROM sqlite_master WHERE type='trigger' \
                 AND name IN ('trg_recovery_contact_insert','trg_recovery_contact_update') ORDER BY name",
                &[],
            )
            .unwrap();
        assert_eq!(
            triggers.len(),
            2,
            "both replacement triggers must be installed"
        );
        for (row, update) in triggers.iter().zip([false, true]) {
            let suffix = if update { "update" } else { "insert" };
            assert_eq!(
                row.get_named::<String>("name").unwrap(),
                format!("trg_recovery_contact_{suffix}")
            );
            assert!(same_owned_creation_sql(
                &row.get_named::<String>("sql").unwrap(),
                &recovery_contact_outbox_trigger(update, RECOVERY_CONTACT_SOURCE_V39_SQL),
                "TRIGGER",
            ));
        }
        let legacy_after = conn
            .query_sync(&legacy_ledger_sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.values().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(
            legacy_after, legacy_before,
            "v38 ledger bytes must survive upgrade"
        );
        let ledger_before = conn
            .query_sync(&ledger_sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.values().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(ledger_before.len(), migrations.len());
        let replacement = migrations
            .iter()
            .find(|migration| migration.id == RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION)
            .unwrap();
        let recorded = ledger_before.last().unwrap();
        assert_eq!(recorded[0], Value::Text(replacement.id.clone()));
        assert_eq!(recorded[1], Value::Text(replacement.description.clone()));
        assert_eq!(recorded[3], Value::Text(replacement.checksum()));

        conn.execute(
            cx,
            "INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id, \
             status,reason,created_ts,updated_ts,expires_ts) \
             VALUES(93,7,17,19,29,'pending','upgrade request',30,40,900)",
            &[],
        )
        .await
        .into_result()
        .expect("the upgraded insert trigger must retain a valid cross-project contact");
        let inserted = recovery_contact_source_join_snapshot(conn);
        assert!(inserted.0 > 0);
        let mut expected = vec![
            Value::BigInt(93),
            Value::Text("pending".into()),
            Value::Text("upgrade request".into()),
            Value::BigInt(30),
            Value::BigInt(40),
            Value::BigInt(900),
            Value::BigInt(17),
            Value::Text("BlueLake".into()),
            Value::BigInt(7),
            Value::Text("sender-project".into()),
            Value::Text("/work/sender".into()),
            Value::BigInt(29),
            Value::Text("RedFox".into()),
            Value::BigInt(19),
            Value::Text("recipient-project".into()),
            Value::Text("/work/recipient".into()),
        ];
        assert_eq!(inserted.1, expected);
        conn.execute(
            cx,
            "UPDATE agent_links SET status='blocked',reason='upgrade decision',updated_ts=7,expires_ts=NULL WHERE id=93",
            &[],
        ).await.into_result().expect("the upgraded update trigger must replace the complete snapshot");
        let updated = recovery_contact_source_join_snapshot(conn);
        assert!(updated.0 > inserted.0);
        expected[1] = Value::Text("blocked".into());
        expected[2] = Value::Text("upgrade decision".into());
        expected[4] = Value::BigInt(7);
        expected[5] = Value::Null;
        assert_eq!(updated.1, expected);

        assert_eq!(
            run_specific_migrations(cx, conn, migrations)
                .await
                .into_result()
                .expect("repeated production migration must be idempotent"),
            [] as [String; 0]
        );
        assert_eq!(recovery_contact_source_join_snapshot(conn), updated);
        let ledger_after = conn
            .query_sync(&ledger_sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.values().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(ledger_after, ledger_before);
        // Upgrade a real recorded v39 mailbox with an unpublished decision.
        // A failed ledger write must roll back both replacements together.
        let lookup = schema_migrations_base()
            .into_iter()
            .find(|m| m.id == RECOVERY_CONTACT_LOOKUP_MIGRATION)
            .unwrap();
        let before_lookup = migration_snapshot();
        conn.execute(cx, "UPDATE contact_upgrade_fault SET enabled=1", &[])
            .await
            .into_result()
            .unwrap();
        let error = run_specific_migrations(cx, conn, vec![lookup.clone()])
            .await
            .into_result()
            .expect_err("v42 ledger failure must restore both v39 triggers");
        assert!(
            error
                .to_string()
                .contains("fixture contact upgrade ledger failure"),
            "{error}"
        );
        assert_eq!(migration_snapshot(), before_lookup);
        assert_eq!(recovery_contact_source_join_snapshot(conn), updated);
        conn.execute(cx, "UPDATE contact_upgrade_fault SET enabled=0", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            run_specific_migrations(cx, conn, vec![lookup.clone()])
                .await
                .into_result()
                .unwrap(),
            [RECOVERY_CONTACT_LOOKUP_MIGRATION]
        );
        assert_eq!(recovery_contact_source_join_snapshot(conn), updated);
        let installed = migration_snapshot();
        assert_eq!(&installed[1][..ledger_before.len()], &ledger_before);
        assert_eq!(installed[0].len(), 2);
        for row in &installed[0] {
            let Value::Text(sql) = &row[1] else {
                panic!("expected trigger SQL")
            };
            assert!(!sql.to_ascii_uppercase().contains(" JOIN "), "{sql}");
        }
        assert_eq!(
            run_specific_migrations(cx, conn, vec![lookup])
                .await
                .into_result()
                .unwrap(),
            Vec::<String>::new()
        );

        // Both projects exist. A mismatched endpoint must fail independently
        // of foreign-key enforcement, without losing the pending decision.
        for sql in [
            "UPDATE agent_links SET a_project_id=19 WHERE id=93",
            "UPDATE agent_links SET b_project_id=7 WHERE id=93",
            "INSERT INTO agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id,created_ts,updated_ts) \
             VALUES(7,29,19,17,1,1)",
        ] {
            let error = conn.execute(cx, sql, &[]).await.into_result().unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("recovery contact source identity is missing"),
                "{error}"
            );
            assert_eq!(recovery_contact_source_join_snapshot(conn), updated);
        }
        // Exercise both trigger paths at the GH#427 roster size. Keep this
        // after the installed SQL check so a reintroduced cross join fails
        // before a native test worker can materialize millions of pairs.
        for start in (100..2750).step_by(50) {
            let batch = (start..start + 50)
                .map(|id| format!("({id},7,'Other{id}','test','test',1,1)"))
                .collect::<Vec<_>>()
                .join(",");
            conn.execute(cx, &format!(
                "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES {batch}"
            ), &[]).await.into_result().unwrap();
        }
        conn.execute(cx, "DELETE FROM agent_links WHERE id=93", &[])
            .await
            .into_result()
            .unwrap();
        conn.execute(
            cx,
            "INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id, \
             status,reason,created_ts,updated_ts,expires_ts) \
             VALUES(93,7,17,19,29,'pending','upgrade request',30,40,900)",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let fresh = recovery_contact_source_join_snapshot(conn);
        assert!(fresh.0 > updated.0);
        assert_eq!(fresh.1, inserted.1);
        conn.execute(
            cx,
            "UPDATE agent_links SET status='pending' WHERE id=93",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        assert_eq!(recovery_contact_source_join_snapshot(conn), fresh);
        conn.execute(cx,
            "UPDATE agent_links SET status='blocked',reason='upgrade decision',updated_ts=7,expires_ts=NULL WHERE id=93",
            &[],
        ).await.into_result().unwrap();
        let decision = recovery_contact_source_join_snapshot(conn);
        assert!(decision.0 > fresh.0);
        assert_eq!(decision.1, updated.1);
        decision
    }

    #[test]
    fn recovery_contact_source_join_upgrades_recorded_v38_on_both_engines() {
        let directory = tempfile::tempdir().unwrap();
        block_on(|cx| async move {
            let canonical_path = directory.path().join("canonical.sqlite3");
            let canonical =
                crate::CanonicalDbConn::open_file(canonical_path.to_str().unwrap()).unwrap();
            let expected = assert_recovery_contact_source_join_upgrade(&cx, &canonical).await;
            drop(canonical);
            let reopened =
                crate::CanonicalDbConn::open_file(canonical_path.to_str().unwrap()).unwrap();
            assert_eq!(recovery_contact_source_join_snapshot(&reopened), expected);
            drop(reopened);

            let native_path = directory.path().join("native.sqlite3");
            let native = DbConn::open_file(native_path.to_str().unwrap()).unwrap();
            let expected = assert_recovery_contact_source_join_upgrade(&cx, &native).await;
            crate::close_db_conn(native, "contact source upgrade regression");
            let reopened = DbConn::open_file(native_path.to_str().unwrap()).unwrap();
            assert_eq!(recovery_contact_source_join_snapshot(&reopened), expected);
            crate::close_db_conn(reopened, "contact source upgrade regression reopened");
        });
    }

    fn receipt_outbox(conn: &impl crate::pool::SyncQuery) -> Vec<Vec<Value>> {
        conn.query_sync(
            "SELECT message_id, agent_id, shared, read_ts, ack_ts, message_created_ts, \
             message_subject, message_project_id, message_project_slug, message_project_human_key, \
             agent_name, project_id, project_slug, project_human_key \
             FROM recovery_receipt_outbox ORDER BY message_id, agent_id, shared",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| {
            row.values()
                .map(|value| match value {
                    Value::Int(value) => Value::BigInt(i64::from(*value)),
                    value => value.clone(),
                })
                .collect()
        })
        .collect()
    }

    /// Record one receipt through each of the four triggers, for the messages
    /// numbered from `base`, and return the snapshots they must leave.
    fn record_receipts(conn: &impl crate::pool::SyncQuery, base: i64) -> Vec<Vec<Value>> {
        let [inserted, updated, shared_inserted, shared_updated] =
            [base + 1, base + 2, base + 3, base + 4];
        conn.execute_raw(&format!(
            "INSERT INTO message_recipients(message_id,agent_id,kind,read_ts) VALUES({inserted},29,'to',11); \
             UPDATE message_recipients SET read_ts=21,ack_ts=22 WHERE message_id={updated} AND agent_id=29; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,ack_ts) VALUES({shared_inserted},29,31); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id) VALUES({shared_updated},29); \
             UPDATE project_mailbox_receipts SET read_ts=41 WHERE message_id={shared_updated} AND agent_id=29"
        ))
        .unwrap();
        let snapshot = |message: i64, shared: i64, read: Option<i64>, ack: Option<i64>| {
            // The updated direct message came from another project.
            let (project, slug, key) = if message == updated {
                (7, "sender", "/work/sender")
            } else {
                (19, "receiver", "/work/receiver")
            };
            vec![
                Value::BigInt(message),
                Value::BigInt(29),
                Value::BigInt(shared),
                read.map_or(Value::Null, Value::BigInt),
                ack.map_or(Value::Null, Value::BigInt),
                Value::BigInt(message * 10),
                Value::Text(format!("subject {message}")),
                Value::BigInt(project),
                Value::Text(slug.into()),
                Value::Text(key.into()),
                Value::Text("RedFox".into()),
                Value::BigInt(19),
                Value::Text("receiver".into()),
                Value::Text("/work/receiver".into()),
            ]
        };
        vec![
            snapshot(inserted, 0, Some(11), None),
            snapshot(updated, 0, Some(21), Some(22)),
            snapshot(shared_inserted, 1, None, Some(31)),
            snapshot(shared_updated, 1, Some(41), None),
        ]
    }

    /// A receipt whose message, agent or project is missing, or which claims a
    /// project delivery its agent never had, is refused and changes nothing.
    fn assert_receipts_without_a_source_are_refused(conn: &impl crate::pool::SyncQuery) {
        let before = receipt_outbox(conn);
        for (table, message, agent, reason) in [
            ("message_recipients", 900, 29, "message"),
            ("message_recipients", 105, 29, "message project"),
            ("message_recipients", 106, 900, "agent"),
            ("message_recipients", 106, 37, "agent project"),
            ("project_mailbox_receipts", 900, 29, "message"),
            ("project_mailbox_receipts", 106, 29, "project delivery"),
            (
                "project_mailbox_receipts",
                107,
                29,
                "delivery to its project",
            ),
            ("project_mailbox_receipts", 103, 17, "agent of the project"),
        ] {
            let error = conn
                .execute_raw(&format!(
                    "UPDATE {table} SET read_ts=5 WHERE message_id={message} AND agent_id={agent}"
                ))
                .expect_err(reason);
            assert!(
                error
                    .to_string()
                    .contains("recovery receipt source identity is missing"),
                "{table} without its {reason}: {error}"
            );
            let unread = conn
                .query_sync(
                    &format!(
                        "SELECT COUNT(*) AS n FROM {table} \
                         WHERE message_id={message} AND agent_id={agent} AND read_ts IS NULL"
                    ),
                    &[],
                )
                .unwrap();
            assert_eq!(unread[0].get_named::<i64>("n").unwrap(), 1, "{reason}");
            assert_eq!(receipt_outbox(conn), before, "{table} without its {reason}");
        }
    }

    async fn assert_receipt_lookup_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let migrations = schema_migrations_base();
        let historical = migrations
            .iter()
            .filter(|migration| {
                matches!(
                    migration.id.as_str(),
                    "v1_create_table_projects"
                        | "v1_create_table_agents"
                        | "v1_create_table_messages"
                        | "v1_create_table_message_recipients"
                        | "v1_create_table_project_mailbox_deliveries"
                        | "v1_create_table_project_mailbox_receipts"
                        | "v1_create_table_recovery_receipt_outbox"
                        | "v38_trg_recovery_direct_receipt_insert"
                        | "v38_trg_recovery_shared_receipt_insert"
                        | "v38_trg_recovery_direct_receipt_update"
                        | "v38_trg_recovery_shared_receipt_update"
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(historical.len(), 11);
        run_specific_migrations(cx, conn, historical)
            .await
            .into_result()
            .expect("install and record the historical v38 receipt triggers");
        // Messages 105 to 107 and agent 37 exist only for the refusals.
        conn.execute_raw(
            "PRAGMA foreign_keys=OFF; \
             INSERT INTO projects(id,slug,human_key,created_at) \
             VALUES(7,'sender','/work/sender',1),(19,'receiver','/work/receiver',1); \
             INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(17,7,'BlueLake','test','test',1,1),(29,19,'RedFox','test','test',1,1), \
                   (37,901,'GrayOwl','test','test',1,1)",
        )
        .unwrap();
        for (message, project) in [
            (101, 19),
            (102, 7),
            (103, 19),
            (104, 19),
            (105, 901),
            (106, 19),
            (107, 19),
            (201, 19),
            (202, 7),
            (203, 19),
            (204, 19),
            (301, 19),
            (302, 7),
            (303, 19),
            (304, 19),
        ] {
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES({message},{project},17,'subject {message}','body',{message}0)"
            ))
            .unwrap();
        }
        conn.execute_raw(
            "INSERT INTO message_recipients(message_id,agent_id) \
             VALUES(102,29),(202,29),(302,29),(900,29),(105,29),(106,900),(106,37); \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,delivered_ts) \
             VALUES(103,19,1),(104,19,1),(107,7,1),(203,19,1),(204,19,1), \
                   (303,19,1),(304,19,1); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id) \
             VALUES(900,29),(106,29),(107,29),(103,17)",
        )
        .unwrap();
        let mut expected = record_receipts(conn, 100);
        assert_eq!(receipt_outbox(conn), expected);
        assert_receipts_without_a_source_are_refused(conn);

        for (id, first_message) in [
            (RECOVERY_RECEIPT_LOOKUP_MIGRATION, 200),
            (RECOVERY_RECEIPT_SKIP_MIGRATION, 300),
        ] {
            let upgrade = migrations
                .iter()
                .find(|migration| migration.id == id)
                .unwrap();
            assert_receipt_triggers_replaced(cx, conn, upgrade, first_message, &mut expected).await;
        }
    }

    /// `upgrade` replaces the four receipt triggers in one piece or not at all,
    /// and the new ones record what the old ones did.
    async fn assert_receipt_triggers_replaced<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        upgrade: &Migration,
        first_message: i64,
        expected: &mut Vec<Vec<Value>>,
    ) {
        let ledger_sql =
            format!("SELECT id, checksum, applied_at FROM {MIGRATIONS_TABLE_NAME} ORDER BY id");
        let installed = || {
            [
                "SELECT name, sql FROM sqlite_master WHERE type='trigger' \
                 AND name LIKE 'trg_recovery_%' ORDER BY name",
                ledger_sql.as_str(),
            ]
            .map(|sql| {
                conn.query_sync(sql, &[])
                    .unwrap()
                    .iter()
                    .map(|row| row.values().cloned().collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        // Fail only the ledger write, after every trigger has been replaced.
        conn.execute_raw(&format!(
            "CREATE TRIGGER refuse_receipt_upgrade BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
             WHEN NEW.id = '{}' \
             BEGIN SELECT RAISE(ABORT,'fixture receipt upgrade ledger failure'); END",
            upgrade.id
        ))
        .unwrap();
        let before = installed();
        assert_eq!(before[0].len(), 4);
        let error = run_specific_migrations(cx, conn, vec![upgrade.clone()])
            .await
            .into_result()
            .expect_err("the planted ledger failure must abort the whole upgrade");
        assert!(
            error
                .to_string()
                .contains("fixture receipt upgrade ledger failure"),
            "{error}"
        );
        assert_eq!(installed(), before);
        conn.execute_raw("DROP TRIGGER refuse_receipt_upgrade")
            .unwrap();

        assert_eq!(
            run_specific_migrations(cx, conn, vec![upgrade.clone()])
                .await
                .into_result()
                .unwrap(),
            [upgrade.id.as_str()]
        );
        let after = installed();
        assert_eq!(after[0].len(), 4);
        for (row, old) in after[0].iter().zip(&before[0]) {
            assert_eq!(row[0], old[0]);
            assert_ne!(row[1], old[1]);
            let Value::Text(sql) = &row[1] else {
                panic!("expected trigger SQL")
            };
            assert!(!sql.to_ascii_uppercase().contains(" JOIN "), "{sql}");
        }
        assert!(before[1].iter().all(|entry| after[1].contains(entry)));
        // A legacy v15 rebuild must still recognize them as its own.
        let schema = conn.query_sync(PROJECT_EVENT_SCHEMA_SQL, &[]).unwrap();
        assert_eq!(owned_recovery_receipt_triggers(&schema).unwrap().len(), 4);
        assert_eq!(receipt_outbox(conn), *expected);

        expected.extend(record_receipts(conn, first_message));
        assert_eq!(receipt_outbox(conn), *expected);
        assert_receipts_without_a_source_are_refused(conn);
        assert_eq!(
            run_specific_migrations(cx, conn, vec![upgrade.clone()])
                .await
                .into_result()
                .unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn recovery_receipt_lookups_replace_recorded_v38_on_both_engines() {
        let directory = tempfile::tempdir().unwrap();
        block_on(|cx| async move {
            let path = directory.path().join("canonical.sqlite3");
            let canonical = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
            assert_receipt_lookup_upgrade(&cx, &canonical).await;
            drop(canonical);

            let path = directory.path().join("native.sqlite3");
            let native = DbConn::open_file(path.to_str().unwrap()).unwrap();
            assert_receipt_lookup_upgrade(&cx, &native).await;
            crate::close_db_conn(native, "receipt lookup upgrade regression");
        });
    }

    #[test]
    fn owned_creation_sql_only_normalizes_the_authored_creation_prefix() {
        assert!(same_owned_creation_sql(
            V36_SENDER_INDEX_SQL,
            V36_SENDER_INDEX_SQL,
            "INDEX"
        ));
        assert!(same_owned_creation_sql(
            "CREATE INDEX idx_messages_sender_id ON messages(sender_id)",
            V36_SENDER_INDEX_SQL,
            "INDEX"
        ));
        for unsupported in [
            "CREATE INDEX idx_messages_sender_id ON messages(project_id)",
            "CREATE UNIQUE INDEX idx_messages_sender_id ON messages(sender_id)",
            "CREATE INDEX idx_messages_sender_id ON messages(sender_id) WHERE sender_id > 0",
        ] {
            assert!(
                !same_owned_creation_sql(unsupported, V36_SENDER_INDEX_SQL, "INDEX"),
                "customized schema must not be treated as owned: {unsupported}"
            );
        }
        assert!(
            !same_owned_creation_sql("DROP INDEX first", "DROP INDEX second", "INDEX"),
            "two missing creation prefixes cannot establish schema ownership"
        );
    }

    #[test]
    fn thread_assignment_migration_upgrades_existing_mail_without_rewriting_it() {
        fn assert_upgrade(conn: &impl crate::pool::SyncQuery, sql: &str) {
            conn.execute_raw(
                "CREATE TABLE messages(id INTEGER PRIMARY KEY, thread_id TEXT); \
                 INSERT INTO messages VALUES(7, 'original')",
            )
            .unwrap();
            conn.execute_raw(sql).unwrap();
            conn.execute_raw(sql).unwrap();
            let rows = conn
                .query_sync("SELECT thread_id FROM messages WHERE id = 7", &[])
                .unwrap();
            assert_eq!(
                rows[0].get_named::<String>("thread_id").unwrap(),
                "original"
            );
            conn.execute_raw("INSERT INTO message_thread_assignments VALUES(7, '{}'); DELETE FROM messages WHERE id = 7").unwrap();
            assert_eq!(
                conn.query_sync("SELECT message_id FROM message_thread_assignments", &[])
                    .unwrap()
                    .len(),
                1,
                "retention must preserve overlays for still-archived messages"
            );
        }
        let migration = schema_migrations_base()
            .into_iter()
            .find(|migration| migration.id == "v1_create_table_message_thread_assignments")
            .expect("the additive ledger must participate in normal existing-DB migration");
        assert_upgrade(
            &crate::CanonicalDbConn::open_memory().unwrap(),
            &migration.up,
        );
        assert_upgrade(&DbConn::open_memory().unwrap(), &migration.up);
    }

    fn block_on<F, Fut, T>(f: F) -> T
    where
        F: FnOnce(Cx) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let cx = Cx::for_testing();
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(f(cx))
    }

    fn gh382_lexical_clock<C: crate::pool::SyncQuery>(conn: &C) -> (i64, i64) {
        let rows = conn
            .query_sync(
                "SELECT revision, rewrite_revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap();
        (
            rows[0].get_as::<i64>(0).unwrap(),
            rows[0].get_as::<i64>(1).unwrap(),
        )
    }

    async fn gh382_seed_lexical_upgrade<C: Connection>(cx: &Cx, conn: &C) -> Migration {
        init_migrations_table(cx, conn).await.into_result().unwrap();
        execute_statements(
            cx,
            conn,
            &[
                "CREATE TABLE projects(id INTEGER PRIMARY KEY, slug TEXT NOT NULL)".into(),
                "CREATE TABLE agents(id INTEGER PRIMARY KEY, name TEXT NOT NULL)".into(),
                "CREATE TABLE messages(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL)".into(),
                "CREATE INDEX idx_messages_project_id ON messages(project_id)".into(),
                "INSERT INTO projects VALUES(1,'existing')".into(),
                "INSERT INTO agents VALUES(1,'ExistingSender')".into(),
                "INSERT INTO messages VALUES(1,1,1)".into(),
            ],
        ).await.into_result().unwrap();
        let historical = schema_migrations()
            .into_iter()
            .filter(|migration| migration.id.starts_with("v29_"))
            .collect();
        run_specific_migrations(cx, conn, historical)
            .await
            .into_result()
            .unwrap();
        schema_migrations_base()
            .into_iter()
            .find(|migration| migration.id == RELEVANT_LEXICAL_IDENTITY_MIGRATION)
            .expect("v36 belongs to the native runtime migration lane")
    }

    #[allow(clippy::too_many_lines)]
    async fn gh382_assert_relevant_lexical_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        already_new: bool,
        index_only: bool,
    ) {
        let migration = gh382_seed_lexical_upgrade(cx, conn).await;
        if index_only {
            conn.execute(cx, V36_SENDER_INDEX_SQL, &[])
                .await
                .into_result()
                .unwrap();
        }
        let historical_sql = format!(
            "SELECT id,description,applied_at,checksum FROM {MIGRATIONS_TABLE_NAME} \
             WHERE id <> '{RELEVANT_LEXICAL_IDENTITY_MIGRATION}' ORDER BY id"
        );
        let historical = v15_fixture_rows(conn, &historical_sql);
        if already_new {
            execute_statements(
                cx,
                conn,
                &RELEVANT_LEXICAL_IDENTITY_STATEMENTS
                    .iter()
                    .map(|sql| (*sql).to_string())
                    .collect::<Vec<_>>(),
            )
            .await
            .into_result()
            .unwrap();
        }
        conn.execute(
            cx,
            &format!(
                "CREATE TRIGGER reject_lexical_ledger BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
                 WHEN NEW.id = '{RELEVANT_LEXICAL_IDENTITY_MIGRATION}' BEGIN \
                 SELECT RAISE(ABORT, 'lexical ledger failure'); END"
            ),
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let before = v15_fixture_snapshot(conn);
        let error = run_specific_migrations(cx, conn, vec![migration.clone()])
            .await
            .into_result()
            .expect_err("index, all triggers and ledger must roll back together");
        assert!(
            error.to_string().contains("lexical ledger failure"),
            "{error}"
        );
        assert_eq!(v15_fixture_snapshot(conn), before);
        conn.execute(cx, "DROP TRIGGER reject_lexical_ledger", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration.clone()])
                .await
                .into_result()
                .unwrap(),
            [RELEVANT_LEXICAL_IDENTITY_MIGRATION.to_string()]
        );
        assert_eq!(v15_fixture_rows(conn, &historical_sql), historical);
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration])
                .await
                .into_result()
                .unwrap(),
            Vec::<String>::new()
        );
        let columns = conn
            .query(cx, "PRAGMA index_info(idx_messages_sender_id)", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            columns
                .iter()
                .map(|row| row.get_as::<String>(2).unwrap())
                .collect::<Vec<_>>(),
            ["sender_id"]
        );

        let initial = gh382_lexical_clock(conn);
        for sql in [
            "INSERT INTO projects VALUES(2,'unused')",
            "INSERT INTO agents VALUES(2,'UnusedSender')",
            "UPDATE agents SET name='AnotherUnusedSender' WHERE id=2",
            "UPDATE projects SET slug='another-unused' WHERE id=2",
            "UPDATE agents SET id=id,name=name WHERE id=1",
            "UPDATE projects SET id=id,slug=slug WHERE id=1",
            "DELETE FROM agents WHERE id=2",
            "DELETE FROM projects WHERE id=2",
        ] {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
            assert_eq!(
                gh382_lexical_clock(conn),
                initial,
                "unrelated/no-op identity: {sql}"
            );
        }
        for sql in [
            "UPDATE agents SET name='RenamedSender' WHERE id=1",
            "UPDATE projects SET slug='renamed' WHERE id=1",
            "DELETE FROM agents WHERE id=1",
            "INSERT INTO agents VALUES(1,'RestoredSender')",
            "DELETE FROM projects WHERE id=1",
            "INSERT INTO projects VALUES(1,'restored')",
        ] {
            let before = gh382_lexical_clock(conn);
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
            assert_eq!(
                gh382_lexical_clock(conn),
                (before.0 + 1, before.1 + 1),
                "{sql}"
            );
        }
        // Both directions of a primary-key move matter. An imported orphan
        // becomes searchable by its restored identity even without a message edit.
        for sql in [
            "INSERT INTO messages VALUES(2,9,9)",
            "INSERT INTO agents VALUES(9,'OrphanSender')",
            "INSERT INTO projects VALUES(9,'orphan-project')",
            "UPDATE agents SET id=10 WHERE id=9",
            "UPDATE agents SET id=9 WHERE id=10",
            "UPDATE projects SET id=10 WHERE id=9",
            "UPDATE projects SET id=9 WHERE id=10",
            "UPDATE messages SET sender_id=1 WHERE id=2",
            "DELETE FROM messages WHERE id=2",
        ] {
            let before = gh382_lexical_clock(conn);
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
            let rewrites = i64::from(!sql.starts_with("INSERT INTO messages"));
            assert_eq!(
                gh382_lexical_clock(conn),
                (before.0 + 1, before.1 + rewrites),
                "{sql}"
            );
        }
        let before = gh382_lexical_clock(conn);
        conn.execute(cx, "BEGIN", &[]).await.into_result().unwrap();
        conn.execute(cx, "UPDATE agents SET name='RolledBack' WHERE id=1", &[])
            .await
            .into_result()
            .unwrap();
        assert_ne!(gh382_lexical_clock(conn), before);
        conn.execute(cx, "ROLLBACK", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(gh382_lexical_clock(conn), before);
    }

    #[test]
    fn gh382_relevant_identity_migration_preserves_clocks_orphans_and_rollback_on_both_engines() {
        block_on(|cx| async move {
            for (already_new, index_only) in [(false, false), (true, false), (false, true)] {
                let canonical = crate::CanonicalDbConn::open_memory().unwrap();
                gh382_assert_relevant_lexical_upgrade(&cx, &canonical, already_new, index_only)
                    .await;
                let runtime = DbConn::open_memory().unwrap();
                gh382_assert_relevant_lexical_upgrade(&cx, &runtime, already_new, index_only).await;
            }
        });
    }

    async fn gh382_assert_custom_lexical_schema_preserved<
        C: Connection + crate::pool::SyncQuery,
    >(
        cx: &Cx,
        conn: &C,
        custom_index: bool,
    ) {
        let migration = gh382_seed_lexical_upgrade(cx, conn).await;
        if custom_index {
            conn.execute(
                cx,
                "CREATE INDEX idx_messages_sender_id ON messages(project_id)",
                &[],
            )
            .await
            .into_result()
            .unwrap();
        } else {
            conn.execute(cx, "DROP TRIGGER trg_lexical_clock_agents_insert", &[])
                .await
                .into_result()
                .unwrap();
            conn.execute(
                cx,
                "CREATE TRIGGER trg_lexical_clock_agents_insert AFTER INSERT ON agents BEGIN SELECT 1; END",
                &[],
            ).await.into_result().unwrap();
        }
        let before = v15_fixture_snapshot(conn);
        let error = run_specific_migrations(cx, conn, vec![migration])
            .await
            .into_result()
            .expect_err("custom definitions are not owned by this migration");
        assert!(
            error.to_string().contains("refuses unsupported definition"),
            "{error}"
        );
        assert_eq!(v15_fixture_snapshot(conn), before);
    }

    #[test]
    fn gh382_relevant_identity_migration_preserves_custom_schema_on_both_engines() {
        block_on(|cx| async move {
            for custom_index in [false, true] {
                let canonical = crate::CanonicalDbConn::open_memory().unwrap();
                gh382_assert_custom_lexical_schema_preserved(&cx, &canonical, custom_index).await;
                let runtime = DbConn::open_memory().unwrap();
                gh382_assert_custom_lexical_schema_preserved(&cx, &runtime, custom_index).await;
            }
        });
    }

    #[test]
    fn shared_cursor_lifecycle_keeps_historical_v34_checksums() {
        // Calculated from the exact bc7ab35 migration SQL, before the shared
        // read predicate acquired its authoritative deregistration exclusion.
        for (id, checksum) in [
            ("v34_create_inbox_delivery_cursor_state", "236c995455fdac96"),
            (
                "v34_backfill_inbox_delivery_cursor_state",
                "61c34eed4bef065c",
            ),
            ("v34_trg_inbox_delivery_cursor_insert", "620ea5a3cb5245e3"),
            ("v34_trg_inbox_delivery_cursor_delete", "ae4b27dd0ac6c7dd"),
            (
                "v34_trg_messages_cascade_inbox_delivery_events",
                "a5a4337178368795",
            ),
        ] {
            let migration = schema_migrations()
                .into_iter()
                .find(|m| m.id == id)
                .unwrap();
            assert_eq!(migration.checksum(), checksum, "{id}");
        }
        // Keep read and persisted deletion policy aligned without making the
        // applied v35 SQL depend on an evolving macro again.
        assert_eq!(
            V35_CURSOR_DELETE_TRIGGER_SQL,
            cursor_delete_trigger_sql!(crate::project_mailbox::visible_to_viewer_sql!())
        );
    }

    async fn seed_shared_cursor_lifecycle<C: Connection>(cx: &Cx, conn: &C) -> Migration {
        let statements = [
            "CREATE TABLE projects(id INTEGER PRIMARY KEY)",
            "CREATE TABLE agents(id INTEGER PRIMARY KEY, project_id INTEGER, retired_at INTEGER, inception_ts INTEGER, contact_policy TEXT, task_description TEXT)",
            "CREATE TABLE agent_deregistrations(agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER)",
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, project_id INTEGER, sender_id INTEGER, created_ts INTEGER)",
            "CREATE TABLE message_recipients(message_id INTEGER, agent_id INTEGER)",
            "CREATE TABLE project_mailbox_deliveries(message_id INTEGER PRIMARY KEY, project_id INTEGER)",
            "CREATE TABLE inbox_delivery_events(seq INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER, agent_id INTEGER, message_id INTEGER, kind TEXT)",
            "CREATE INDEX operator_event_kind ON inbox_delivery_events(kind)",
        ]
        .map(String::from);
        execute_statements(cx, conn, &statements)
            .await
            .into_result()
            .unwrap();
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let historical = schema_migrations_base()
            .into_iter()
            .filter(|m| m.id.starts_with("v34_"))
            .collect();
        run_specific_migrations(cx, conn, historical)
            .await
            .into_result()
            .unwrap();
        let rows = [
            "INSERT INTO projects VALUES(1),(2)",
            "INSERT INTO agents VALUES(1,1,NULL,0,'auto','sender'),(2,1,NULL,0,'auto','active'),(3,1,NULL,0,'auto','ordinary description'),(4,1,1,0,'auto','retired'),(5,1,NULL,0,'block_all','blocked'),(6,1,NULL,1000,'auto','new viewer'),(7,2,NULL,0,'auto','foreign project')",
            "INSERT INTO agent_deregistrations VALUES(3,50)",
            "INSERT INTO messages VALUES(1,1,1,100),(2,1,1,200),(3,1,1,300)",
            "INSERT INTO project_mailbox_deliveries VALUES(1,1),(2,1)",
            "INSERT INTO message_recipients VALUES(3,3)",
            "INSERT INTO inbox_delivery_events VALUES(100,1,NULL,1,'project'),(101,1,NULL,2,'project'),(102,1,3,3,'to')",
            "DELETE FROM inbox_delivery_events WHERE seq=100",
        ]
        .map(String::from);
        execute_statements(cx, conn, &rows)
            .await
            .into_result()
            .unwrap();
        schema_migrations_base()
            .into_iter()
            .find(|m| m.id == SHARED_CURSOR_LIFECYCLE_MIGRATION)
            .expect("lifecycle upgrade must run in the runtime migration lane")
    }

    #[allow(clippy::too_many_lines)]
    async fn assert_shared_cursor_lifecycle_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        already_new: bool,
    ) {
        let migration = seed_shared_cursor_lifecycle(cx, conn).await;
        if already_new {
            execute_statements(
                cx,
                conn,
                &SHARED_CURSOR_LIFECYCLE_STATEMENTS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
            )
            .await
            .into_result()
            .unwrap();
        }
        assert!(
            v15_owned_cursor_delete_trigger(cx, conn)
                .await
                .into_result()
                .unwrap()
                .is_some()
        );
        let ledger_sql = format!(
            "SELECT id,description,applied_at,checksum FROM {MIGRATIONS_TABLE_NAME} WHERE id <> '{SHARED_CURSOR_LIFECYCLE_MIGRATION}' ORDER BY id"
        );
        let historical = v15_fixture_rows(conn, &ledger_sql);
        conn.execute(
            cx,
            &format!(
                "CREATE TRIGGER reject_lifecycle_ledger BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
                 WHEN NEW.id = '{SHARED_CURSOR_LIFECYCLE_MIGRATION}' BEGIN \
                 SELECT RAISE(ABORT, 'lifecycle ledger failure'); END"
            ),
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let before = v15_fixture_snapshot(conn);
        let error = run_specific_migrations(cx, conn, vec![migration.clone()])
            .await
            .into_result()
            .expect_err("trigger replacement and ledger must roll back together");
        assert!(
            error.to_string().contains("lifecycle ledger failure"),
            "{error}"
        );
        assert_eq!(v15_fixture_snapshot(conn), before);
        conn.execute(cx, "DROP TRIGGER reject_lifecycle_ledger", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration.clone()])
                .await
                .into_result()
                .unwrap(),
            [SHARED_CURSOR_LIFECYCLE_MIGRATION.to_string()]
        );
        assert_eq!(v15_fixture_rows(conn, &ledger_sql), historical);
        let installed = v15_owned_cursor_delete_trigger(cx, conn)
            .await
            .into_result()
            .unwrap()
            .unwrap();
        assert!(
            installed == V35_CURSOR_DELETE_TRIGGER_SQL
                || installed.strip_prefix("CREATE TRIGGER ")
                    == V35_CURSOR_DELETE_TRIGGER_SQL.strip_prefix("CREATE TRIGGER IF NOT EXISTS ")
        );

        conn.execute(cx, "DELETE FROM inbox_delivery_events WHERE seq=101", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            conn.query_sync("SELECT scope_id,pruned_through_seq FROM inbox_delivery_cursor_state WHERE scope='agent' ORDER BY scope_id", &[])
                .unwrap().iter().map(|row| (row.get_as::<i64>(0).unwrap(), row.get_as::<i64>(1).unwrap())).collect::<Vec<_>>(),
            [(2, 101), (3, 100)]
        );
        // An authoritative lifecycle row excludes shared loss even when the
        // description lacks a tombstone. Preserve historical/direct loss.
        conn.execute(cx, "DELETE FROM inbox_delivery_events WHERE seq=102", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            conn.query_sync("SELECT pruned_through_seq FROM inbox_delivery_cursor_state WHERE scope='agent' AND scope_id=3", &[])
                .unwrap()[0].get_as::<i64>(0).unwrap(),
            102
        );
        let unchanged = v15_fixture_snapshot(conn);
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration.clone()])
                .await
                .into_result()
                .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(v15_fixture_snapshot(conn), unchanged);

        // A second startup may have observed Pending before the first one
        // finished. Its under-lock ledger check must preserve subsequent
        // operator changes, while still rejecting a changed applied checksum.
        execute_statements(cx, conn, &[
            "DROP TRIGGER trg_inbox_delivery_cursor_delete".to_string(),
            "CREATE TRIGGER trg_inbox_delivery_cursor_delete AFTER DELETE ON inbox_delivery_events BEGIN SELECT 1; END".to_string(),
        ]).await.into_result().unwrap();
        let custom = v15_fixture_snapshot(conn);
        run_single_migration_with_lock_retry(cx, conn, &migration)
            .await
            .into_result()
            .unwrap();
        assert_eq!(v15_fixture_snapshot(conn), custom);
        let mut changed = migration;
        changed.up.push_str(" -- changed after application");
        let error = run_single_migration_with_lock_retry(cx, conn, &changed)
            .await
            .into_result()
            .unwrap_err();
        assert!(
            error.to_string().contains("changed after application"),
            "{error}"
        );
        assert_eq!(v15_fixture_snapshot(conn), custom);
    }

    #[test]
    fn shared_cursor_lifecycle_upgrade_rolls_back_and_preserves_history_on_both_engines() {
        for already_new in [false, true] {
            block_on(|cx| async move {
                let canonical = crate::CanonicalDbConn::open_memory().unwrap();
                assert_shared_cursor_lifecycle_upgrade(&cx, &canonical, already_new).await;
                let runtime = DbConn::open_memory().unwrap();
                assert_shared_cursor_lifecycle_upgrade(&cx, &runtime, already_new).await;
            });
        }
    }

    async fn assert_shared_cursor_lifecycle_refusal<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        replacement: Option<&str>,
    ) {
        let migration = seed_shared_cursor_lifecycle(cx, conn).await;
        conn.execute(cx, "DROP TRIGGER trg_inbox_delivery_cursor_delete", &[])
            .await
            .into_result()
            .unwrap();
        if let Some(sql) = replacement {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
        }
        let before = v15_fixture_snapshot(conn);
        run_specific_migrations(cx, conn, vec![migration])
            .await
            .into_result()
            .expect_err("missing or unknown trigger authority must refuse before DDL");
        assert_eq!(v15_fixture_snapshot(conn), before);
    }

    #[test]
    fn shared_cursor_lifecycle_refuses_missing_or_custom_owned_names() {
        for replacement in [
            None,
            Some(V34_CURSOR_DELETE_TRIGGER_SQL.replace("'block_all'", "'BLOCK_ALL'")),
            Some(V35_CURSOR_DELETE_TRIGGER_SQL.replace("lifecycle.agent_id = viewer.id", "lifecycle.agent_id <> viewer.id")),
            Some("CREATE TRIGGER trg_inbox_delivery_cursor_delete AFTER DELETE ON messages BEGIN SELECT 1; END".to_string()),
            Some("CREATE TABLE trg_inbox_delivery_cursor_delete(payload TEXT)".to_string()),
        ] {
            let replacement = replacement.as_deref();
            block_on(|cx| async move {
                let canonical = crate::CanonicalDbConn::open_memory().unwrap();
                assert_shared_cursor_lifecycle_refusal(&cx, &canonical, replacement).await;
                let runtime = DbConn::open_memory().unwrap();
                assert_shared_cursor_lifecycle_refusal(&cx, &runtime, replacement).await;
            });
        }
    }

    async fn assert_project_thread_index_upgrade<C: Connection>(cx: &Cx, conn: &C) {
        conn.execute(
            cx,
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, \
             thread_id TEXT, created_ts INTEGER NOT NULL)",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        conn.execute(
            cx,
            "INSERT INTO messages VALUES (1, 1, NULL, 10), (2, 1, '1', 20), (3, 2, '1', 30)",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let migration = schema_migrations_base()
            .into_iter()
            .find(|migration| {
                migration.id == "v1_create_index_idx_messages_project_thread_activity"
            })
            .expect("conversation index runs on the runtime migration lane");
        for _ in 0..2 {
            run_specific_migrations(cx, conn, vec![migration.clone()])
                .await
                .into_result()
                .unwrap();
        }
        let rows = conn
            .query(
                cx,
                "SELECT id, project_id, thread_id, created_ts FROM messages ORDER BY id",
                &[],
            )
            .await
            .into_result()
            .unwrap();
        let retained = rows
            .iter()
            .map(|row| {
                (
                    row.get_as::<i64>(0).unwrap(),
                    row.get_as::<i64>(1).unwrap(),
                    row.get_as::<Option<String>>(2).unwrap(),
                    row.get_as::<i64>(3).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            retained,
            [
                (1, 1, None, 10),
                (2, 1, Some("1".into()), 20),
                (3, 2, Some("1".into()), 30)
            ]
        );
        let columns = conn
            .query(
                cx,
                "PRAGMA index_info(idx_messages_project_thread_activity)",
                &[],
            )
            .await
            .into_result()
            .unwrap();
        assert_eq!(
            columns
                .iter()
                .map(|row| row.get_as::<String>(2).unwrap())
                .collect::<Vec<_>>(),
            ["project_id", "thread_id", "created_ts", "id"]
        );
        let ledger = conn
            .query(
                cx,
                &format!("SELECT COUNT(*) FROM {MIGRATIONS_TABLE_NAME} WHERE id = ?"),
                &[Value::Text(migration.id)],
            )
            .await
            .into_result()
            .unwrap();
        assert_eq!(ledger[0].get_as::<i64>(0).unwrap(), 1);
    }

    #[test]
    fn project_thread_index_upgrades_existing_mailboxes_idempotently_on_both_engines() {
        block_on(|cx| async move {
            let canonical = crate::CanonicalDbConn::open_memory().unwrap();
            assert_project_thread_index_upgrade(&cx, &canonical).await;
            let runtime = DbConn::open_memory().unwrap();
            assert_project_thread_index_upgrade(&cx, &runtime).await;
        });
    }

    async fn seed_legacy_project_events<C: Connection>(cx: &Cx, conn: &C) -> Migration {
        init_migrations_table(cx, conn)
            .await
            .into_result()
            .expect("initialize migration ledger");
        let mut migrations = schema_migrations_base();
        let position = migrations
            .iter()
            .position(|migration| migration.id == PROJECT_EVENT_SCOPE_MIGRATION)
            .expect("v33 migration");
        let migration = migrations.remove(position);
        migrations.retain(|migration| {
            !migration.id.starts_with("v34_")
                && migration.id != SHARED_CURSOR_LIFECYCLE_MIGRATION
                && migration.id != INBOX_DELIVERY_CURSOR_SEEK_MIGRATION
        });
        run_specific_migrations(cx, conn, migrations)
            .await
            .into_result()
            .expect("apply historical base migrations");
        let statements = [
            "PRAGMA foreign_keys = OFF",
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'events','/events',1)",
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(1,1,'BlueLake','test','test',1,1),(2,1,'RedStone','test','test',1,1)",
            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
             VALUES(1,1,1,'direct','body',10),(2,1,1,'shared','body',20),\
                   (3,1,1,'pruned','body',30),(4,1,1,'next','body',40)",
            "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(1,2,'to')",
            "UPDATE inbox_delivery_events SET seq = 41 WHERE message_id = 1",
            "INSERT INTO inbox_delivery_events(seq,project_id,agent_id,message_id,kind,delivered_ts) \
             VALUES(42,1,0,2,'project',20),(700,1,0,3,'project',30)",
            "DELETE FROM inbox_delivery_events WHERE seq = 700",
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(2,1,'to',20),(4,1,'to',40)",
        ].map(str::to_string);
        execute_statements(cx, conn, &statements)
            .await
            .into_result()
            .expect("seed genuine legacy sentinel events and pruned high-water mark");
        migration
    }

    #[allow(clippy::too_many_lines)]
    async fn assert_project_events_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        prune_all: bool,
    ) {
        let migration = seed_legacy_project_events(cx, conn).await;
        if prune_all {
            conn.execute(cx, "DELETE FROM inbox_delivery_events", &[])
                .await
                .into_result()
                .expect("prune entire ledger");
        }
        let applied = run_specific_migrations(cx, conn, vec![migration.clone()])
            .await
            .into_result()
            .expect("atomically upgrade project events");
        assert_eq!(applied, vec![PROJECT_EVENT_SCOPE_MIGRATION.to_string()]);
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration])
                .await
                .into_result()
                .expect("idempotent restart migration"),
            Vec::<String>::new()
        );
        let cursor_migrations: Vec<_> = schema_migrations_base()
            .into_iter()
            .filter(|migration| {
                migration.id.starts_with("v34_")
                    || migration.id == SHARED_CURSOR_LIFECYCLE_MIGRATION
                    || migration.id == INBOX_DELIVERY_CURSOR_SEEK_MIGRATION
            })
            .collect();
        run_specific_migrations(cx, conn, cursor_migrations.clone())
            .await
            .into_result()
            .expect("upgrade durable cursor state after the historical event rebuild");
        assert_eq!(
            run_specific_migrations(cx, conn, cursor_migrations)
                .await
                .into_result()
                .expect("cursor state migration is idempotent"),
            Vec::<String>::new()
        );
        let upgraded_tail = crate::sync::inbox_delivery_events_from_conn(conn, 1, 2, Some(700), 10)
            .expect("an issued cursor remains valid even when its old event was pruned");
        assert_eq!(upgraded_tail.tail_cursor, 700);
        assert_eq!(
            upgraded_tail.events,
            [] as [crate::sync::InboxDeliveryEvent; 0]
        );
        let rows = conn
            .query_sync(
                "SELECT seq, agent_id FROM inbox_delivery_events ORDER BY seq",
                &[],
            )
            .expect("migrated events");
        if prune_all {
            assert_eq!(rows.len(), 0);
        } else {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].get_named::<i64>("seq").unwrap(), 41);
            assert_eq!(
                rows[0].get_named::<Option<i64>>("agent_id").unwrap(),
                Some(2)
            );
            assert_eq!(rows[1].get_named::<i64>("seq").unwrap(), 42);
            assert_eq!(rows[1].get_named::<Option<i64>>("agent_id").unwrap(), None);
            let page = crate::sync::inbox_delivery_events_from_conn(conn, 1, 2, Some(41), 10)
                .expect("resume an issued pre-upgrade cursor");
            assert_eq!(
                page.events
                    .iter()
                    .map(|event| event.seq)
                    .collect::<Vec<_>>(),
                vec![42]
            );
        }
        let floor = conn
            .query_sync(
                "SELECT seq FROM sqlite_sequence WHERE name = 'inbox_delivery_events'",
                &[],
            )
            .expect("read retained sequence floor");
        assert_eq!(floor[0].get_named::<i64>("seq").unwrap(), 700);
        let parameters = [Value::BigInt(1), Value::BigInt(4), Value::BigInt(40)];
        for _ in 0..2 {
            conn.execute(
                cx,
                crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                &parameters,
            )
            .await
            .into_result()
            .expect("append and replay project delivery");
        }
        let rows = conn
            .query_sync(
                "SELECT seq FROM inbox_delivery_events WHERE message_id = 4",
                &[],
            )
            .expect("project replay is deduplicated despite NULL agent");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].get_named::<i64>("seq").unwrap() > 700);
        conn.execute(
            cx,
            "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(3,2,'cc')",
            &[],
        )
        .await
        .into_result()
        .expect("recipient trigger survives rebuild");
        let page = crate::sync::inbox_delivery_events_from_conn(conn, 1, 2, Some(700), 10)
            .expect("new direct and shared delivery events");
        assert_eq!(
            page.events
                .iter()
                .map(|event| (event.message_id, event.kind.as_str()))
                .collect::<Vec<_>>(),
            vec![(4, "project"), (3, "cc")]
        );
        conn.execute(cx, "DELETE FROM messages WHERE id = 4", &[])
            .await
            .into_result()
            .expect("delete project message");
        assert_eq!(
            conn.query_sync(
                "SELECT seq FROM inbox_delivery_events WHERE message_id = 4",
                &[]
            )
            .unwrap()
            .len(),
            0,
            "updated cascade removes the NULL-scoped event"
        );
    }

    #[test]
    fn project_event_scope_upgrade_canonical_preserves_cursors_and_foreign_keys() {
        for prune_all in [false, true] {
            let conn = crate::CanonicalDbConn::open_memory().expect("canonical database");
            let conn_ref = &conn;
            block_on(|cx| async move {
                assert_project_events_upgrade(&cx, conn_ref, prune_all).await;
            });
            assert_eq!(
                conn.query_sync("PRAGMA foreign_key_check", &[])
                    .unwrap()
                    .len(),
                0
            );
            conn.execute_raw("PRAGMA foreign_keys = ON").unwrap();
            let error = conn.execute_raw(
                "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) \
                 VALUES(1,999,2,'to',20)"
            ).expect_err("direct delivery still requires a real agent");
            assert!(
                error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("foreign key")
            );
            for values in ["(1,NULL,2,'to',20)", "(1,2,2,'project',20)"] {
                conn.execute_raw(&format!(
                    "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) VALUES{values}"
                )).expect_err("scope CHECK rejects ambiguous project/direct ownership");
            }
        }
    }

    #[test]
    fn project_event_scope_upgrade_runtime_survives_reopen_and_empty_ledger() {
        for prune_all in [false, true] {
            let directory = tempfile::tempdir().expect("test directory");
            let path = directory.path().join("events.sqlite3");
            let conn = DbConn::open_file(path.display().to_string()).expect("runtime database");
            let conn_ref = &conn;
            block_on(|cx| async move {
                assert_project_events_upgrade(&cx, conn_ref, prune_all).await;
            });
            drop(conn);
            let reopened =
                DbConn::open_file(path.display().to_string()).expect("reopen runtime database");
            // The shared event for message 4 was deleted after v34, so
            // cursor 700 missed it even if older direct events still survive.
            let expired =
                crate::sync::inbox_delivery_events_from_conn(&reopened, 1, 2, Some(700), 10)
                    .expect_err("cursor before pruned cascade deletion is expired");
            let after_cursor = match expired {
                crate::sync::InboxDeliveryEventError::CursorExpired {
                    after: 700,
                    oldest_available,
                } => oldest_available.saturating_sub(1),
                other => panic!("expected CursorExpired, got {other:?}"),
            };
            let page = crate::sync::inbox_delivery_events_from_conn(
                &reopened,
                1,
                2,
                Some(after_cursor),
                10,
            )
            .expect("persisted cursor works after reopen");
            assert_eq!(page.events.len(), 1);
            assert_eq!(page.events[0].message_id, 3);
            assert!(page.events[0].seq > 700);
            reopened
                .execute_sync(
                    "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                 VALUES(5,1,1,'after restart','body',50)",
                    &[],
                )
                .expect("persist a new message after restart");
            reopened.execute_sync(
                "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
                 VALUES(5,1,'to',50)",
                &[],
            )
            .unwrap();
            for _ in 0..2 {
                reopened
                    .execute_sync(
                        crate::project_mailbox::INSERT_PROJECT_MAILBOX_EVENT_SQL,
                        &[Value::BigInt(1), Value::BigInt(5), Value::BigInt(50)],
                    )
                    .expect("insert and replay a project event after restart");
            }
            let next = crate::sync::inbox_delivery_events_from_conn(
                &reopened,
                1,
                2,
                Some(page.next_cursor),
                10,
            )
            .expect("continue the saved cursor with a newly inserted event");
            assert_eq!(next.events.len(), 1);
            assert_eq!(next.events[0].message_id, 5);
            assert!(next.events[0].seq > page.next_cursor);
        }
    }

    async fn assert_project_event_rebuild_rollback<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        let migration = seed_legacy_project_events(cx, conn).await;
        conn.execute(
            cx,
            &format!(
                "CREATE TRIGGER reject_migration_record BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
             BEGIN SELECT RAISE(ABORT, 'injected ledger write failure'); END"
            ),
            &[],
        )
        .await
        .into_result()
        .expect("inject failure after all rebuild DDL");
        let error = run_specific_migrations(cx, conn, vec![migration.clone()])
            .await
            .into_result()
            .expect_err("ledger failure rolls back complete rebuild");
        assert!(
            error.to_string().contains("injected ledger write failure"),
            "{error}"
        );
        let rows = conn
            .query_sync(
                "SELECT seq,agent_id FROM inbox_delivery_events ORDER BY seq",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].get_named::<i64>("seq").unwrap(), 42);
        assert_eq!(rows[1].get_named::<i64>("agent_id").unwrap(), 0);
        assert_eq!(
            conn.query_sync(
                "SELECT seq FROM sqlite_sequence WHERE name = 'inbox_delivery_events'",
                &[]
            )
            .unwrap()[0]
                .get_named::<i64>("seq")
                .unwrap(),
            700
        );
        assert_eq!(
            conn.query_sync(
                "SELECT name FROM sqlite_master WHERE name = 'inbox_delivery_events_v33'",
                &[]
            )
            .unwrap()
            .len(),
            0
        );
        conn.execute(cx, "DROP TRIGGER reject_migration_record", &[])
            .await
            .into_result()
            .expect("remove injected failure");
        assert_eq!(
            run_specific_migrations(cx, conn, vec![migration])
                .await
                .into_result()
                .expect("failed migration remains retryable"),
            vec![PROJECT_EVENT_SCOPE_MIGRATION.to_string()]
        );
    }

    #[test]
    fn project_event_scope_rebuild_and_ledger_rollback_together() {
        let canonical = crate::CanonicalDbConn::open_memory().expect("canonical database");
        block_on(|cx| async move {
            assert_project_event_rebuild_rollback(&cx, &canonical).await;
        });
        let directory = tempfile::tempdir().expect("test directory");
        let runtime = DbConn::open_file(
            directory
                .path()
                .join("rollback.sqlite3")
                .display()
                .to_string(),
        )
        .expect("runtime database");
        block_on(|cx| async move {
            assert_project_event_rebuild_rollback(&cx, &runtime).await;
        });
    }

    async fn assert_project_event_stale_pending<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        let migration = seed_legacy_project_events(cx, conn).await;
        run_specific_migrations(cx, conn, vec![migration.clone()])
            .await
            .into_result()
            .unwrap();
        conn.execute(
            cx,
            "CREATE INDEX operator_event_kind ON inbox_delivery_events(kind)",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        // Simulate a second initializer that observed Pending before the
        // winner acquired its transaction, without relying on scheduling.
        run_single_migration_with_lock_retry(cx, conn, &migration)
            .await
            .into_result()
            .expect("the under-lock ledger witness wins over a stale pending observation");
        assert_eq!(
            conn.query_sync(
                "SELECT name FROM sqlite_master WHERE name = 'operator_event_kind'",
                &[],
            )
            .unwrap()
            .len(),
            1
        );
        let mut drifted = migration;
        drifted.up.push_str(" -- changed after application");
        let error = run_single_migration_with_lock_retry(cx, conn, &drifted)
            .await
            .into_result()
            .expect_err("an applied record must still reject checksum drift under the lock");
        assert!(
            error.to_string().contains("changed after application"),
            "{error}"
        );
    }

    #[test]
    fn project_event_scope_stale_pending_checks_the_locked_ledger() {
        let canonical = crate::CanonicalDbConn::open_memory().unwrap();
        block_on(|cx| async move {
            assert_project_event_stale_pending(&cx, &canonical).await;
        });
        let directory = tempfile::tempdir().unwrap();
        let runtime =
            DbConn::open_file(directory.path().join("stale.sqlite3").display().to_string())
                .unwrap();
        block_on(|cx| async move {
            assert_project_event_stale_pending(&cx, &runtime).await;
        });
    }

    #[test]
    fn project_event_scope_refuses_custom_dependencies_without_dropping_them() {
        for custom in [
            "CREATE INDEX custom_event_time ON inbox_delivery_events(delivered_ts)",
            "CREATE TRIGGER custom_event_delete AFTER DELETE ON inbox_delivery_events BEGIN SELECT 1; END",
            "CREATE VIEW custom_events AS SELECT seq FROM inbox_delivery_events",
            "CREATE TABLE custom_child(event_seq INTEGER REFERENCES inbox_delivery_events(seq))",
            "ALTER TABLE inbox_delivery_events ADD COLUMN custom_payload TEXT",
            "DROP TRIGGER trg_inbox_delivery_events_recipient_insert; \
             CREATE TRIGGER trg_inbox_delivery_events_recipient_insert \
             AFTER INSERT ON message_recipients BEGIN SELECT 1; END",
            "DROP TRIGGER trg_messages_cascade_project_mailbox; \
             CREATE TRIGGER trg_messages_cascade_project_mailbox \
             AFTER DELETE ON messages BEGIN SELECT 1; END",
        ] {
            let conn = crate::CanonicalDbConn::open_memory().expect("canonical database");
            block_on(|cx| async move {
                let migration = seed_legacy_project_events(&cx, &conn).await;
                conn.execute_raw(custom)
                    .expect("install custom schema dependency");
                let snapshot = || {
                    conn.query_sync(
                        "SELECT name,sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name",
                        &[],
                    )
                    .unwrap()
                    .iter()
                    .map(|row| {
                        (
                            row.get_named::<String>("name").unwrap(),
                            row.get_named::<String>("sql").unwrap(),
                        )
                    })
                    .collect::<Vec<_>>()
                };
                let before = snapshot();
                let error = run_specific_migrations(&cx, &conn, vec![migration])
                    .await
                    .into_result()
                    .expect_err("custom schema needs explicit migration");
                assert!(
                    error.to_string().contains("refuses unsupported"),
                    "{custom}: {error}"
                );
                assert_eq!(
                    snapshot(),
                    before,
                    "custom schema must remain intact: {custom}"
                );
                assert_eq!(
                    conn.query_sync(
                        "SELECT agent_id FROM inbox_delivery_events WHERE seq = 42",
                        &[]
                    )
                    .unwrap()[0]
                        .get_named::<i64>("agent_id")
                        .unwrap(),
                    0
                );
            });
        }
    }

    #[test]
    fn migration_checksums_upgrade_legacy_table_without_rewriting_history() {
        let conn = crate::CanonicalDbConn::open_memory().expect("open canonical database");
        conn.execute_raw(&format!(
            "CREATE TABLE {MIGRATIONS_TABLE_NAME} (id TEXT PRIMARY KEY, description TEXT NOT NULL, applied_at INTEGER NOT NULL); \
             INSERT INTO {MIGRATIONS_TABLE_NAME} VALUES ('legacy', 'original description', 123)"
        ))
        .expect("seed legacy tracking table");
        block_on({
            let conn = &conn;
            move |cx| async move {
                for _ in 0..2 {
                    init_migrations_table(&cx, conn)
                        .await
                        .into_result()
                        .expect("initialize checksums idempotently");
                }
                let legacy = Migration::new("legacy", "current description", "SELECT 1", "");
                assert!(
                    migration_set_is_complete(&cx, conn, &[legacy])
                        .await
                        .into_result()
                        .unwrap()
                );
            }
        });
        let rows = conn
            .query_sync(&format!("SELECT * FROM {MIGRATIONS_TABLE_NAME}"), &[])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<String>("checksum").unwrap(), "");
        assert_eq!(rows[0].get_named::<i64>("applied_at").unwrap(), 123);
        assert_eq!(
            rows[0].get_named::<String>("description").unwrap(),
            "original description"
        );
    }

    #[test]
    fn migration_checksums_record_and_reject_drift_before_pending_work() {
        let conn = crate::CanonicalDbConn::open_memory().expect("open canonical database");
        block_on(|cx| async move {
            init_migrations_table(&cx, &conn)
                .await
                .into_result()
                .unwrap();
            let original = Migration::new(
                "original",
                "create table",
                "CREATE TABLE witness(id INT)",
                "",
            );
            run_specific_migrations(&cx, &conn, vec![original.clone()])
                .await
                .into_result()
                .unwrap();
            let rows = conn
                .query_sync(
                    &format!("SELECT checksum FROM {MIGRATIONS_TABLE_NAME}"),
                    &[],
                )
                .unwrap();
            assert_eq!(
                rows[0].get_named::<String>("checksum").unwrap(),
                original.checksum()
            );
            assert!(
                migration_set_is_complete(&cx, &conn, std::slice::from_ref(&original))
                    .await
                    .into_result()
                    .unwrap()
            );
            let changed =
                Migration::new("original", "changed", "CREATE TABLE witness(other INT)", "");
            assert!(
                migration_set_is_complete(&cx, &conn, std::slice::from_ref(&changed))
                    .await
                    .into_result()
                    .is_err()
            );
            let pending = Migration::new(
                "pending",
                "must not run",
                "CREATE TABLE forbidden(id INT)",
                "",
            );
            let error = run_specific_migrations(&cx, &conn, vec![pending, changed])
                .await
                .into_result()
                .expect_err("reject changed migration before any pending SQL");
            assert!(error.to_string().contains("changed after application"));
            assert!(
                conn.query_sync(
                    "SELECT name FROM sqlite_master WHERE name = 'forbidden'",
                    &[]
                )
                .unwrap()
                .is_empty()
            );
        });
    }

    fn insert_inbox_stats_test_project(conn: &DbConn) {
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("inbox-stats-proj".to_string()),
                Value::Text("/tmp/inbox-stats-proj".to_string()),
                Value::BigInt(1),
            ],
        )
        .expect("insert project");
    }

    fn insert_inbox_stats_test_agent(conn: &DbConn, name: &str) {
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::Text(name.to_string()),
                Value::Text("test".to_string()),
                Value::Text("test".to_string()),
                Value::Text(String::new()),
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Text("auto".to_string()),
                Value::Text("auto".to_string()),
            ],
        )
        .expect("insert agent");
    }

    fn insert_inbox_stats_test_message(conn: &DbConn, message_id: i64, created_ts: i64) {
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(message_id),
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Null,
                Value::Text("subject".to_string()),
                Value::Text("body".to_string()),
                Value::Text("normal".to_string()),
                Value::BigInt(0),
                Value::BigInt(created_ts),
                Value::Text("[]".to_string()),
            ],
        )
        .expect("insert message");

        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) VALUES (?, ?, ?, NULL, NULL)",
            &[
                Value::BigInt(message_id),
                Value::BigInt(2),
                Value::Text("to".to_string()),
            ],
        )
        .expect("insert message recipient");
    }

    fn create_identity_fts_objects(conn: &DbConn) {
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS projects (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                slug TEXT NOT NULL UNIQUE,\
                human_key TEXT NOT NULL,\
                created_at INTEGER NOT NULL\
            )",
            &[],
        )
        .expect("create projects table");
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS agents (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                project_id INTEGER NOT NULL,\
                name TEXT NOT NULL,\
                program TEXT NOT NULL,\
                model TEXT NOT NULL,\
                task_description TEXT NOT NULL DEFAULT '',\
                inception_ts INTEGER NOT NULL,\
                last_active_ts INTEGER NOT NULL,\
                attachments_policy TEXT NOT NULL DEFAULT 'auto',\
                contact_policy TEXT NOT NULL DEFAULT 'auto',\
                reaper_exempt INTEGER NOT NULL DEFAULT 0,\
                registration_token TEXT,\
                UNIQUE(project_id, name)\
            )",
            &[],
        )
        .expect("create agents table");
        conn.execute_sync(
            "CREATE VIRTUAL TABLE IF NOT EXISTS fts_agents USING fts5(\
                agent_id UNINDEXED, project_id UNINDEXED, name, task_description, program, model\
            )",
            &[],
        )
        .expect("create fts_agents table");
        conn.execute_sync(
            "CREATE VIRTUAL TABLE IF NOT EXISTS fts_projects USING fts5(\
                project_id UNINDEXED, slug, human_key\
            )",
            &[],
        )
        .expect("create fts_projects table");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS agents_ai AFTER INSERT ON agents BEGIN \
                 INSERT INTO fts_agents(rowid, agent_id, project_id, name, task_description, program, model) \
                 VALUES (NEW.id, NEW.id, NEW.project_id, NEW.name, NEW.task_description, NEW.program, NEW.model); \
             END",
            &[],
        )
        .expect("create agents_ai trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS agents_ad AFTER DELETE ON agents BEGIN \
                 DELETE FROM fts_agents WHERE rowid = OLD.id; \
             END",
            &[],
        )
        .expect("create agents_ad trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS agents_au AFTER UPDATE ON agents BEGIN \
                 DELETE FROM fts_agents WHERE rowid = OLD.id; \
                 INSERT INTO fts_agents(rowid, agent_id, project_id, name, task_description, program, model) \
                 VALUES (NEW.id, NEW.id, NEW.project_id, NEW.name, NEW.task_description, NEW.program, NEW.model); \
             END",
            &[],
        )
        .expect("create agents_au trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS projects_ai AFTER INSERT ON projects BEGIN \
                 INSERT INTO fts_projects(rowid, project_id, slug, human_key) \
                 VALUES (NEW.id, NEW.id, NEW.slug, NEW.human_key); \
             END",
            &[],
        )
        .expect("create projects_ai trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS projects_ad AFTER DELETE ON projects BEGIN \
                 DELETE FROM fts_projects WHERE rowid = OLD.id; \
             END",
            &[],
        )
        .expect("create projects_ad trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS projects_au AFTER UPDATE ON projects BEGIN \
                 DELETE FROM fts_projects WHERE rowid = OLD.id; \
                 INSERT INTO fts_projects(rowid, project_id, slug, human_key) \
                 VALUES (NEW.id, NEW.id, NEW.slug, NEW.human_key); \
             END",
            &[],
        )
        .expect("create projects_au trigger");
    }

    #[test]
    fn migrations_apply_and_are_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migrations_apply.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        // First run applies all schema migrations.
        let applied = block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest(&cx, conn).await.into_result().unwrap() }
        });
        assert!(
            !applied.is_empty(),
            "fresh DB should apply at least one migration"
        );

        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'clock-test', '/clock-test', 1)",
            &[],
        )
        .expect("create an unreferenced project");
        let unused_revision = conn
            .query_sync(
                "SELECT revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named::<i64>("revision")
            .unwrap();
        assert_eq!(
            unused_revision, 0,
            "unreferenced metadata has no message projection"
        );
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, model, inception_ts, last_active_ts) \
             VALUES (1, 1, 'ClockSender', 'test', 'test', 1, 1)",
            &[],
        )
        .expect("create the message sender");
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (1, 1, 1, 'clock', 'native projection witness', 1)",
            &[],
        )
        .expect("exercise the installed message projection trigger");
        let revision_before = conn
            .query_sync(
                "SELECT revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named::<i64>("revision")
            .unwrap();
        assert!(revision_before > 0, "the native trigger must actually fire");

        // Second run is a no-op (already applied).
        let applied2 = block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest(&cx, conn).await.into_result().unwrap() }
        });
        assert!(
            applied2.is_empty(),
            "second migrate call should be idempotent"
        );
        let revision_after = conn
            .query_sync(
                "SELECT revision FROM lexical_change_clock WHERE id = 1",
                &[],
            )
            .unwrap()[0]
            .get_named::<i64>("revision")
            .unwrap();
        assert_eq!(
            revision_after, revision_before,
            "migration cannot reset a live clock"
        );
    }

    #[test]
    fn migrations_preserve_existing_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migrations_preserve.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        // Simulate an older DB with only `projects` table.
        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, human_key TEXT NOT NULL, created_at INTEGER NOT NULL)",
            &[],
        )
        .expect("create projects table");
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("proj".to_string()),
                Value::Text("/abs/path".to_string()),
                Value::BigInt(123),
            ],
        )
        .expect("insert project row");

        // Migrating should not delete existing rows.
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        let rows = conn
            .query_sync("SELECT slug, human_key, created_at FROM projects", &[])
            .expect("query projects");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_named::<String>("slug").unwrap_or_default(),
            "proj"
        );
    }

    #[test]
    fn repair_normalizes_text_file_reservation_timestamps_every_boot() {
        // GH#265: TEXT timestamps introduced AFTER the one-shot v3 migration
        // ran (e.g. by a legacy import into an already-migrated database) must
        // be normalized on the next startup, restoring the schema's INTEGER
        // invariant that the `active`/`list` predicates rely on.
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("gh265_text_expires_repair.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");
        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");

        // First boot: full schema + migrations. The one-shot text-timestamp
        // migration is recorded as applied from here on.
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("gh265-proj".to_string()),
                Value::Text("/tmp/gh265-proj".to_string()),
                Value::BigInt(1),
            ],
        )
        .expect("insert project");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, task_description, \
             inception_ts, last_active_ts, attachments_policy, contact_policy) \
             VALUES (1, 'CoralMarsh', 'test', 'test', '', 1, 1, 'auto', 'auto')",
            &[],
        )
        .expect("insert agent");
        // Contaminated row: ISO-8601 TEXT in the INTEGER-affinity columns.
        conn.execute_raw(
            "INSERT INTO file_reservations \
             (project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts, released_ts) \
             VALUES (1, 1, 'src/**', 1, 'gh265', '2026-02-24 15:33:00', '2027-12-24 15:33:00.500000', NULL)",
        )
        .expect("insert contaminated reservation");

        // The row is stored as TEXT — the contamination GH#265 reports.
        // Engines differ on how an INTEGER-affinity comparison treats a
        // non-numeric TEXT value (canonical SQLite orders TEXT above every
        // INTEGER, while numeric coercion hides the row), and typed i64
        // decodes of the row are broken either way — so the repaired
        // invariant, not any one comparison outcome, is the contract here.
        let contaminated = conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM file_reservations WHERE typeof(expires_ts) = 'text'",
                &[],
            )
            .expect("probe contaminated reservation");
        assert_eq!(
            contaminated[0].get_named::<i64>("c").unwrap_or(-1),
            1,
            "fixture must store a TEXT expires_ts before repair"
        );

        // Second boot: the migration set is already complete, but the per-boot
        // repair must still normalize the contaminated row.
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        let rows = conn
            .query_sync(
                "SELECT typeof(created_ts) AS t_created, typeof(expires_ts) AS t_expires, \
                 expires_ts FROM file_reservations",
                &[],
            )
            .expect("query repaired reservation");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_named::<String>("t_created").unwrap_or_default(),
            "integer"
        );
        assert_eq!(
            rows[0].get_named::<String>("t_expires").unwrap_or_default(),
            "integer"
        );
        let expires = rows[0].get_named::<i64>("expires_ts").unwrap_or(0);
        assert!(
            (1_820_000_000_000_000..1_860_000_000_000_000).contains(&expires),
            "repaired expires_ts should be 2027-12-24 in epoch micros, got {expires}"
        );
        assert_eq!(
            expires % 1_000_000,
            500_000,
            "fractional microseconds must be preserved, got {expires}"
        );

        // The active-reservation read predicate now sees the held reservation.
        let visible = conn
            .query_sync(
                "SELECT COUNT(*) AS c FROM file_reservations WHERE expires_ts > ?",
                &[Value::BigInt(1_700_000_000_000_000)],
            )
            .expect("probe repaired reservation");
        assert_eq!(
            visible[0].get_named::<i64>("c").unwrap_or(-1),
            1,
            "repaired reservation must be visible to the active predicate"
        );
    }

    #[test]
    fn add_column_migration_records_when_column_already_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migrations_duplicate_column_reconcile.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                recipients_json TEXT NOT NULL DEFAULT '{}',\
                attachments TEXT NOT NULL DEFAULT '[]'\
            )",
        )
        .expect("create messages table");

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                run_single_migration_with_lock_retry(
                    &cx,
                    conn,
                    &Migration::new(
                        "v15_add_recipients_json_to_messages".to_string(),
                        "add recipients_json column to messages table".to_string(),
                        "ALTER TABLE messages ADD COLUMN recipients_json TEXT".to_string(),
                        String::new(),
                    ),
                )
                .await
                .into_result()
                .expect("reconcile duplicate add-column migration");
            }
        });

        let rows = conn
            .query_sync(
                &format!("SELECT id FROM {MIGRATIONS_TABLE_NAME} WHERE id = $1"),
                &[Value::Text(
                    "v15_add_recipients_json_to_messages".to_string(),
                )],
            )
            .expect("query migration row");
        assert_eq!(rows.len(), 1, "expected migration row to be recorded");
    }

    /// A Python-era mailbox (no migration ledger, `messages` without the later
    /// columns) runs the FrankenSQLite base pass first, which adds and records
    /// the later columns (v27 topic, v30 archive_metadata_json) and their
    /// index and triggers but defers v15 to the canonical pass. v15 rebuilds
    /// `messages`; it must carry all of that, and the data, across instead of
    /// rebuilding from the v15 column list (br-t31jg: the rebuild dropped them
    /// and the startup schema gate then refused the mailbox).
    #[test]
    fn v15_rebuild_after_the_base_pass_keeps_later_columns_data_indexes_and_triggers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy_python.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");
        for stmt in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, human_key TEXT NOT NULL, created_at DATETIME NOT NULL)",
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, task_description TEXT NOT NULL, inception_ts DATETIME NOT NULL, last_active_ts DATETIME NOT NULL, attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT)",
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, body_md TEXT NOT NULL, importance TEXT NOT NULL, ack_required INTEGER NOT NULL, created_ts DATETIME NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
            "CREATE TABLE message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, kind TEXT NOT NULL, read_ts DATETIME, ack_ts DATETIME, PRIMARY KEY (message_id, agent_id, kind))",
            "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, path_pattern TEXT NOT NULL, exclusive INTEGER NOT NULL, reason TEXT, created_ts DATETIME NOT NULL, expires_ts DATETIME NOT NULL, released_ts DATETIME)",
        ] {
            conn.execute_raw(stmt).expect("seed legacy table");
        }
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .expect("base migration pass")
            }
        });

        const DEPENDENTS: &str = "SELECT name FROM sqlite_master \
             WHERE tbl_name = 'messages' AND type IN ('index', 'trigger') AND sql IS NOT NULL";
        conn.execute_raw("PRAGMA foreign_keys = OFF")
            .expect("fixture rows without parents");
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, \
             importance, ack_required, created_ts, attachments, topic, archive_metadata_json) \
             VALUES (1, 1, 1, 'br-1', 'kept', 'body', 'normal', 0, 1, '[]', 'Release', '{}')",
        )
        .expect("write data into the later columns");
        let before: std::collections::BTreeSet<String> = conn
            .query_sync(DEPENDENTS, &[])
            .expect("list indexes and triggers")
            .iter()
            .filter_map(|row| row.get_named::<String>("name").ok())
            .collect();
        for later in [
            "idx_messages_project_topic",
            "trg_messages_cascade_recipients",
            "trg_lexical_clock_messages_insert",
        ] {
            assert!(before.contains(later), "fixture lacks {later}: {before:?}");
        }
        drop(conn);

        let canonical = crate::CanonicalDbConn::open_file(db_path.display().to_string())
            .expect("open canonical connection");
        let applied = block_on({
            let canonical = &canonical;
            move |cx| async move {
                migrate_to_latest(&cx, canonical)
                    .await
                    .into_result()
                    .expect("canonical migration pass")
            }
        });
        assert!(
            applied
                .iter()
                .any(|id| id == "v15_add_recipients_json_to_messages"),
            "the canonical pass must be the one that rebuilds messages: {applied:?}"
        );

        let rows = canonical
            .query_sync(
                "SELECT topic, archive_metadata_json, recipients_json FROM messages \
                 WHERE id = 1 AND topic = 'release'",
                &[],
            )
            .expect("read the carried row through the NOCASE topic");
        assert_eq!(
            rows.len(),
            1,
            "the row must survive and match case-insensitively"
        );
        let row = &rows[0];
        assert_eq!(row.get_named::<String>("topic").unwrap(), "Release");
        assert_eq!(
            row.get_named::<String>("archive_metadata_json").unwrap(),
            "{}"
        );
        assert_eq!(row.get_named::<String>("recipients_json").unwrap(), "{}");
        let table_sql = canonical
            .query_sync(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
                &[],
            )
            .expect("read messages DDL")[0]
            .get_named::<String>("sql")
            .unwrap();
        assert!(
            table_sql.contains("topic TEXT COLLATE NOCASE"),
            "{table_sql}"
        );
        let after: std::collections::BTreeSet<String> = canonical
            .query_sync(DEPENDENTS, &[])
            .expect("list indexes and triggers")
            .iter()
            .filter_map(|row| row.get_named::<String>("name").ok())
            .collect();
        let lost: Vec<&String> = before.difference(&after).collect();
        assert!(lost.is_empty(), "the v15 rebuild dropped {lost:?}");
    }

    /// Python-era tables and rows: `messages` predates `recipients_json`, so
    /// only these mailboxes reach the deferred v15 rebuild.
    const PYTHON_ERA_MAILBOX_SQL: [&str; 10] = [
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, human_key TEXT NOT NULL, created_at DATETIME NOT NULL)",
        "CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, task_description TEXT NOT NULL, inception_ts DATETIME NOT NULL, last_active_ts DATETIME NOT NULL, attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT)",
        "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, body_md TEXT NOT NULL, importance TEXT NOT NULL, ack_required INTEGER NOT NULL, created_ts DATETIME NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
        "CREATE TABLE message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, kind TEXT NOT NULL, read_ts DATETIME, ack_ts DATETIME, PRIMARY KEY (message_id, agent_id, kind))",
        "CREATE TABLE file_reservations (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, path_pattern TEXT NOT NULL, exclusive INTEGER NOT NULL, reason TEXT, created_ts DATETIME NOT NULL, expires_ts DATETIME NOT NULL, released_ts DATETIME)",
        "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'python-era', '/tmp/python-era', '2026-02-24 15:30:00.123456')",
        "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES (1, 1, 'LegacySender', 'python', 'legacy', 'sender', '2026-02-24 15:30:01', '2026-02-24 15:30:02')",
        "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES (2, 1, 'LegacyReceiver', 'python', 'legacy', 'receiver', '2026-02-24 15:31:01', '2026-02-24 15:31:02')",
        "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) VALUES (1, 1, 1, 'python-thread', 'Python-era message', 'from the python mailbox', 'high', 1, '2026-02-24 15:32:00.654321', '[]')",
        "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) VALUES (1, 2, 'to', NULL, NULL)",
    ];

    fn migration_version(id: &str) -> u32 {
        id.trim_start_matches('v')
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .expect("authored migration ids start with v<number>")
    }

    /// Seed a Python-era mailbox; with `through`, record the authored
    /// migrations up to that version on it, as an earlier release did.
    fn seed_python_era_mailbox(path: &str, through: Option<u32>) -> Result<(), String> {
        let canonical = crate::CanonicalDbConn::open_file(path.to_string())
            .map_err(|error| format!("open seed connection: {error:?}"))?;
        for statement in PYTHON_ERA_MAILBOX_SQL {
            canonical
                .execute_raw(statement)
                .map_err(|error| format!("seed `{statement}`: {error:?}"))?;
        }
        if let Some(through) = through {
            let earlier: Vec<Migration> = schema_migrations()
                .into_iter()
                .take_while(|migration| migration_version(&migration.id) <= through)
                .collect();
            let canonical = &canonical;
            block_on(move |cx| async move {
                init_migrations_table(&cx, canonical)
                    .await
                    .into_result()
                    .map_err(|error| format!("create ledger: {error:?}"))?;
                run_specific_migrations(&cx, canonical, earlier)
                    .await
                    .into_result()
                    .map_err(|error| format!("earlier release through v{through}: {error:?}"))
            })?;
        }
        drop(canonical);
        Ok(())
    }

    /// Startup order from `pool.rs`: the native base pass, then the canonical
    /// pass, which runs the deferred v15 rebuild.
    fn upgrade_like_startup(path: &str) -> Result<crate::CanonicalDbConn, String> {
        let native = DbConn::open_file(path.to_string())
            .map_err(|error| format!("open native connection: {error:?}"))?;
        native
            .execute_raw(PRAGMA_DB_INIT_SQL)
            .map_err(|error| format!("native pragmas: {error:?}"))?;
        {
            let native = &native;
            block_on(move |cx| async move {
                migrate_to_latest_base(&cx, native)
                    .await
                    .into_result()
                    .map_err(|error| format!("native base pass: {error:?}"))
            })?;
        }
        native
            .close_sync()
            .map_err(|error| format!("close native connection: {error:?}"))?;

        let canonical = crate::CanonicalDbConn::open_file(path.to_string())
            .map_err(|error| format!("open canonical connection: {error:?}"))?;
        canonical
            .execute_raw(PRAGMA_DB_INIT_SQL)
            .map_err(|error| format!("canonical pragmas: {error:?}"))?;
        let applied = {
            let canonical = &canonical;
            block_on(move |cx| async move {
                migrate_to_latest(&cx, canonical)
                    .await
                    .into_result()
                    .map_err(|error| format!("canonical pass: {error:?}"))
            })?
        };
        if !applied
            .iter()
            .any(|id| id == "v15_add_recipients_json_to_messages")
        {
            return Err(format!("the canonical pass did not run v15: {applied:?}"));
        }
        Ok(canonical)
    }

    /// The upgraded mailbox keeps its rows, carries the exact v38
    /// receipt-recovery triggers across the rebuild, and they still record a
    /// receipt written after the upgrade.
    fn check_upgraded_python_era_mailbox(canonical: &crate::CanonicalDbConn) -> Result<(), String> {
        let text = |row: &sqlmodel_core::Row, column: &str| {
            row.get_named::<String>(column)
                .map_err(|error| format!("decode {column}: {error:?}"))
        };
        let rows = canonical
            .query_sync("SELECT subject, body_md FROM messages ORDER BY id", &[])
            .map_err(|error| format!("read messages: {error:?}"))?;
        let mut kept = Vec::new();
        for row in &rows {
            kept.push((text(row, "subject")?, text(row, "body_md")?));
        }
        if kept
            != [(
                "Python-era message".to_string(),
                "from the python mailbox".to_string(),
            )]
        {
            return Err(format!("messages changed: {kept:?}"));
        }
        let schema = canonical
            .query_sync(PROJECT_EVENT_SCHEMA_SQL, &[])
            .map_err(|error| format!("read schema: {error:?}"))?;
        let receipts = owned_recovery_receipt_triggers(&schema)
            .map_err(|error| format!("receipt-recovery triggers: {error:?}"))?;
        if receipts.len() != 4 {
            let names: Vec<&String> = receipts.iter().map(|(name, _)| name).collect();
            return Err(format!(
                "receipt-recovery triggers after upgrade: {names:?}"
            ));
        }
        canonical
            .execute_raw(
                "UPDATE message_recipients SET read_ts = 1771947000000000 \
                 WHERE message_id = 1 AND agent_id = 2",
            )
            .map_err(|error| format!("receipt written after the upgrade: {error:?}"))?;
        let outbox = canonical
            .query_sync(
                "SELECT message_subject, agent_name FROM recovery_receipt_outbox \
                 WHERE message_id = 1 AND agent_id = 2 AND shared = 0",
                &[],
            )
            .map_err(|error| format!("read recovery outbox: {error:?}"))?;
        let recorded = outbox
            .iter()
            .map(|row| Ok((text(row, "message_subject")?, text(row, "agent_name")?)))
            .collect::<Result<Vec<_>, String>>()?;
        if recorded
            != [(
                "Python-era message".to_string(),
                "LegacyReceiver".to_string(),
            )]
        {
            return Err(format!("recovery outbox after the upgrade: {recorded:?}"));
        }
        Ok(())
    }

    /// A Python-era mailbox can reach this release with no migration ledger,
    /// or with the authored migrations through any pre-v15 version recorded
    /// by an earlier release. Either way the base pass installs the v38
    /// receipt-recovery triggers, which read `messages`, before the canonical
    /// pass rebuilds `messages` for v15. The rebuild must carry them across
    /// its DROP/RENAME gap instead of failing startup with "error in trigger
    /// `trg_recovery_direct_receipt_insert`: no such table: main.messages".
    #[test]
    fn v15_rebuild_upgrades_python_era_mailboxes_at_every_pre_v15_ledger_version() {
        let authored = schema_migrations();
        let v15 = authored
            .iter()
            .position(|migration| migration.id == "v15_add_recipients_json_to_messages")
            .expect("v15 is authored");
        let mut versions: Vec<u32> = authored[..v15]
            .iter()
            .map(|migration| migration_version(&migration.id))
            .collect();
        versions.sort_unstable();
        versions.dedup();
        // A ledger "through vN" is the authored prefix before the first later
        // version (derived v1 triggers follow v2). Through the newest pre-v15
        // version, that prefix is every migration authored before v15.
        let newest = *versions.last().expect("migrations precede v15");
        assert_eq!(
            authored
                .iter()
                .take_while(|migration| migration_version(&migration.id) <= newest)
                .count(),
            v15,
            "pre-v15 versions: {versions:?}"
        );
        let mut failures = Vec::new();
        for through in std::iter::once(None).chain(versions.into_iter().map(Some)) {
            let label = through.map_or_else(
                || "no ledger".to_string(),
                |version| format!("ledger through v{version}"),
            );
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("python_era.sqlite3").display().to_string();
            let outcome = seed_python_era_mailbox(&path, through)
                .and_then(|()| upgrade_like_startup(&path))
                .and_then(|canonical| check_upgraded_python_era_mailbox(&canonical));
            match outcome {
                Ok(()) => eprintln!("pre-v15 upgrade ok: {label}"),
                Err(error) => failures.push(format!("{label}: {error}")),
            }
        }
        assert!(
            failures.is_empty(),
            "pre-v15 Python-era mailboxes failed to upgrade:\n{}",
            failures.join("\n")
        );
    }

    /// Python 0.3.5 records a reply's parent in `messages.reply_to`. v0.3.40
    /// and v0.3.41 refused that column, so no mailbox from a current Python
    /// server could be moved here.
    #[test]
    fn python_reply_parents_survive_the_v15_rebuild() {
        // Python 0.3.5 at startup, then a reply, a reply whose parent is gone
        // and an index of the operator's own.
        const PYTHON_035_SQL: [&str; 6] = [
            "ALTER TABLE messages ADD COLUMN topic VARCHAR(64) DEFAULT NULL",
            "ALTER TABLE messages ADD COLUMN reply_to INTEGER DEFAULT NULL",
            "CREATE INDEX ix_messages_reply_to ON messages (reply_to)",
            "CREATE INDEX operator_subject ON messages (subject)",
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments, topic, reply_to) VALUES (2, 1, 2, 'python-thread', 'Re: Python-era message', 'an answer', 'normal', 0, '2026-02-24 15:33:00.000000', '[]', 'Release', 1)",
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments, reply_to) VALUES (3, 1, 2, '77', 'Re: deleted', 'too late', 'normal', 0, '2026-02-24 15:34:00.000000', '[]', 77)",
        ];
        // A server start runs v15 after the base pass has added
        // archive_metadata_json; the full pass runs v15 before v30 adds it.
        for base_pass_first in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("python_035.sqlite3").display().to_string();
            seed_python_era_mailbox(&path, None).unwrap();
            let python = crate::CanonicalDbConn::open_file(path.clone()).unwrap();
            for statement in PYTHON_035_SQL {
                python.execute_raw(statement).expect(statement);
            }
            drop(python);
            let canonical = if base_pass_first {
                upgrade_like_startup(&path).unwrap()
            } else {
                let canonical = crate::CanonicalDbConn::open_file(path.clone()).unwrap();
                canonical.execute_raw(PRAGMA_DB_INIT_SQL).unwrap();
                let connection = &canonical;
                block_on(move |cx| async move {
                    migrate_to_latest(&cx, connection)
                        .await
                        .into_result()
                        .expect("the full pass");
                });
                canonical
            };

            let text = |value: &str| Value::Text(value.to_string());
            assert_eq!(
                v15_fixture_rows(
                    &canonical,
                    "SELECT id, thread_id, subject, topic, archive_metadata_json \
                     FROM messages ORDER BY id",
                ),
                [
                    vec![
                        Value::Int(1),
                        text("python-thread"),
                        text("Python-era message"),
                        Value::Null,
                        Value::Null,
                    ],
                    vec![
                        Value::Int(2),
                        text("python-thread"),
                        text("Re: Python-era message"),
                        text("Release"),
                        text("{\"reply_to\":1}"),
                    ],
                    vec![
                        Value::Int(3),
                        text("77"),
                        text("Re: deleted"),
                        Value::Null,
                        text("{\"reply_to\":77}"),
                    ],
                ],
                "base pass first: {base_pass_first}"
            );
            assert_eq!(
                v15_fixture_rows(
                    &canonical,
                    "SELECT name FROM pragma_table_info('messages') WHERE name = 'reply_to' \
                     UNION ALL SELECT name FROM sqlite_master \
                     WHERE name IN ('ix_messages_reply_to', 'operator_subject')",
                ),
                [vec![text("operator_subject")]],
                "base pass first: {base_pass_first}"
            );
        }
    }

    async fn seed_v15_owned_trigger_fixture<C: Connection>(cx: &Cx, conn: &C) {
        let pragmas = PRAGMA_DB_INIT_SQL
            .split(';')
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        execute_statements(cx, conn, &pragmas)
            .await
            .into_result()
            .expect("apply the actual runtime/canonical-follow-up startup policy");
        let foreign_keys = conn
            .query(cx, "PRAGMA foreign_keys", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(foreign_keys.len(), 1);
        assert_eq!(foreign_keys[0].get_as::<i64>(0).unwrap(), 0);
        conn.execute(
            cx,
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, \
                sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, \
                body_md TEXT NOT NULL, importance TEXT NOT NULL DEFAULT 'normal', \
                ack_required INTEGER NOT NULL DEFAULT 0, created_ts INTEGER NOT NULL, \
                attachments TEXT NOT NULL DEFAULT '[]')",
            &[],
        )
        .await
        .into_result()
        .expect("create legacy messages without recipients_json");
        migrate_to_latest_base(cx, conn)
            .await
            .into_result()
            .expect("install real base migrations including v34 cursor authority");
        let statements = [
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'v15','/v15',0)",
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts,contact_policy) \
             VALUES(1,1,'Sender','test','test',0,0,'auto'),\
                   (2,1,'Viewer','test','test',0,0,'auto'),\
                   (3,1,'Blocked','test','test',0,0,'block_all')",
            "INSERT INTO messages(id,project_id,sender_id,thread_id,subject,body_md,importance,ack_required,created_ts,attachments,topic,archive_metadata_json) \
             VALUES(1,1,1,'direct','direct subject','direct body','high',1,100,'[]','Release','{}'),\
                   (2,1,1,'shared','shared subject','shared body','normal',0,200,'[]','Release','{\"reply_to\":1}')",
            "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(1,2,'to')",
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) VALUES(2,1,'to',200)",
            "INSERT INTO inbox_delivery_events(project_id,agent_id,message_id,kind,delivered_ts) VALUES(1,NULL,2,'project',200)",
            "CREATE TABLE v15_custom_audit(message_id INTEGER, body TEXT)",
            "CREATE INDEX v15_custom_subject ON messages(subject)",
            "CREATE TRIGGER v15_custom_message_update AFTER UPDATE ON messages BEGIN \
             INSERT INTO v15_custom_audit(message_id,body) VALUES(NEW.id,NEW.body_md); END",
        ]
        .map(String::from);
        execute_statements(cx, conn, &statements)
            .await
            .into_result()
            .expect("seed rows, later-column data, custom index and trigger");
    }

    fn v15_fixture_rows<C: crate::pool::SyncQuery>(conn: &C, sql: &str) -> Vec<Vec<Value>> {
        conn.query_sync(sql, &[])
            .unwrap_or_else(|error| panic!("snapshot query {sql}: {error}"))
            .iter()
            .map(|row| row.values().cloned().collect())
            .collect()
    }

    fn v15_fixture_snapshot<C: crate::pool::SyncQuery>(conn: &C) -> Vec<(String, Vec<Vec<Value>>)> {
        let mut snapshot = vec![(
            "sqlite_master".to_string(),
            v15_fixture_rows(
                conn,
                "SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name",
            ),
        )];
        for row in conn
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
                &[],
            )
            .expect("enumerate every persisted fixture table")
        {
            let table = row.get_named::<String>("name").unwrap();
            let quoted = table.replace('"', "\"\"");
            let mut rows = v15_fixture_rows(conn, &format!("SELECT * FROM \"{quoted}\""));
            rows.sort_by_cached_key(|row| format!("{row:?}"));
            snapshot.push((table, rows));
        }
        snapshot
    }

    async fn assert_v15_owned_trigger_rollback_and_retry<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        seed_v15_owned_trigger_fixture(cx, conn).await;
        assert!(
            conn.query_sync("PRAGMA table_xinfo(messages)", &[])
                .unwrap()
                .iter()
                .all(|row| row.get_named::<String>("name").unwrap() != "recipients_json")
        );
        let migration = schema_migrations()
            .into_iter()
            .find(|migration| migration.id == "v15_add_recipients_json_to_messages")
            .unwrap();
        conn.execute(
            cx,
            &format!(
                "CREATE TRIGGER reject_v15_ledger BEFORE INSERT ON {MIGRATIONS_TABLE_NAME} \
                 WHEN NEW.id = 'v15_add_recipients_json_to_messages' BEGIN \
                 SELECT RAISE(ABORT, 'v15 ledger failure'); END"
            ),
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let before_failure = v15_fixture_snapshot(conn);
        let error = run_single_migration_with_lock_retry(cx, conn, &migration)
            .await
            .into_result()
            .expect_err("ledger failure must follow the real table and trigger rebuild");
        assert!(error.to_string().contains("v15 ledger failure"), "{error}");
        assert_eq!(
            v15_fixture_snapshot(conn),
            before_failure,
            "complete schema and data roll back"
        );
        conn.execute(cx, "DROP TRIGGER reject_v15_ledger", &[])
            .await
            .into_result()
            .unwrap();

        const MESSAGE_DATA: &str = "SELECT id,project_id,sender_id,thread_id,subject,body_md,importance,ack_required,created_ts,attachments,topic,archive_metadata_json FROM messages ORDER BY id";
        const OBJECTS: &str = "SELECT type,name,tbl_name,sql FROM sqlite_master \
             WHERE type IN ('index','trigger') AND sql IS NOT NULL \
             AND name NOT IN ('trg_inbox_stats_insert','trg_inbox_stats_mark_read','trg_inbox_stats_ack') \
             ORDER BY type,name";
        let messages = v15_fixture_rows(conn, MESSAGE_DATA);
        let objects = v15_fixture_rows(conn, OBJECTS);
        let children: Vec<_> = v15_fixture_snapshot(conn)
            .into_iter()
            .filter(|(table, _)| {
                table != "sqlite_master" && table != "messages" && table != MIGRATIONS_TABLE_NAME
            })
            .collect();
        run_single_migration_with_lock_retry(cx, conn, &migration)
            .await
            .into_result()
            .expect("the original pending v15 migration must genuinely retry");
        assert_eq!(v15_fixture_rows(conn, MESSAGE_DATA), messages);
        assert_eq!(
            v15_fixture_rows(conn, OBJECTS),
            objects,
            "every other index/trigger retains its exact SQL"
        );
        let after_children: Vec<_> = v15_fixture_snapshot(conn)
            .into_iter()
            .filter(|(table, _)| {
                table != "sqlite_master" && table != "messages" && table != MIGRATIONS_TABLE_NAME
            })
            .collect();
        assert_eq!(
            after_children, children,
            "all other persisted rows survive the rebuild"
        );
        let migrated = conn
            .query_sync(
                "SELECT recipients_json FROM messages WHERE topic='release' ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(
            migrated.len(),
            2,
            "the authored NOCASE topic definition survives"
        );
        assert!(
            migrated
                .iter()
                .all(|row| row.get_named::<String>("recipients_json").unwrap() == "{}")
        );
        assert_v15_restored_trigger_effects(cx, conn).await;
    }

    async fn assert_v15_restored_trigger_effects<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        let shared_seq = conn
            .query_sync(
                "SELECT seq FROM inbox_delivery_events WHERE message_id=2 AND agent_id IS NULL",
                &[],
            )
            .unwrap()[0]
            .get_named::<i64>("seq")
            .unwrap();
        conn.execute(
            cx,
            "DELETE FROM inbox_delivery_events WHERE message_id=2",
            &[],
        )
        .await
        .into_result()
        .expect("exercise the restored external cursor-delete trigger");
        let loss = conn
            .query_sync(
                "SELECT pruned_through_seq FROM inbox_delivery_cursor_state \
                 WHERE project_id=1 AND scope='agent' AND scope_id=2",
                &[],
            )
            .unwrap();
        assert_eq!(
            loss[0].get_named::<i64>("pruned_through_seq").unwrap(),
            shared_seq
        );
        assert!(
            conn.query_sync(
                "SELECT scope_id FROM inbox_delivery_cursor_state \
                 WHERE project_id=1 AND scope='agent' AND scope_id=3",
                &[],
            )
            .unwrap()
            .is_empty(),
            "the authored trigger must keep blocked viewers excluded"
        );
        conn.execute(
            cx,
            "UPDATE messages SET body_md='updated after rebuild' WHERE id=1",
            &[],
        )
        .await
        .into_result()
        .unwrap();
        let audit = conn
            .query_sync("SELECT message_id,body FROM v15_custom_audit", &[])
            .unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].get_named::<i64>("message_id").unwrap(), 1);
        assert_eq!(
            audit[0].get_named::<String>("body").unwrap(),
            "updated after rebuild"
        );
        // The restored v36 definitions must still distinguish unrelated
        // identity activity from changes to indexed message metadata.
        let initial = gh382_lexical_clock(conn);
        conn.execute(cx, "UPDATE agents SET name=name WHERE id=1", &[])
            .await
            .into_result()
            .unwrap();
        conn.execute(cx, "UPDATE agents SET name='UnusedViewer' WHERE id=3", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(gh382_lexical_clock(conn), initial);
        conn.execute(cx, "UPDATE agents SET name='RenamedSender' WHERE id=1", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(gh382_lexical_clock(conn), (initial.0 + 1, initial.1 + 1));
        conn.execute(cx, "UPDATE projects SET slug='v15-renamed' WHERE id=1", &[])
            .await
            .into_result()
            .unwrap();
        assert_eq!(gh382_lexical_clock(conn), (initial.0 + 2, initial.1 + 2));
    }

    #[test]
    fn v15_owned_external_cursor_trigger_survives_canonical_and_runtime_rollback_retry() {
        let canonical = crate::CanonicalDbConn::open_memory().unwrap();
        block_on(|cx| async move {
            assert_v15_owned_trigger_rollback_and_retry(&cx, &canonical).await;
        });
        let runtime = DbConn::open_memory().unwrap();
        block_on(|cx| async move {
            assert_v15_owned_trigger_rollback_and_retry(&cx, &runtime).await;
        });
    }

    #[test]
    fn v15_foreign_key_enforced_rebuild_refuses_and_preserves_complete_state() {
        let canonical = crate::CanonicalDbConn::open_memory().unwrap();
        block_on(|cx| async move {
            seed_v15_owned_trigger_fixture(&cx, &canonical).await;
            canonical
                .execute(&cx, "PRAGMA foreign_keys = ON", &[])
                .await
                .into_result()
                .unwrap();
            assert_eq!(
                canonical.query_sync("PRAGMA foreign_keys", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1
            );
            let before = v15_fixture_snapshot(&canonical);
            let migration = schema_migrations()
                .into_iter()
                .find(|migration| migration.id == "v15_add_recipients_json_to_messages")
                .unwrap();
            let error = run_single_migration_with_lock_retry(&cx, &canonical, &migration)
                .await
                .into_result()
                .expect_err("an FK-enforced rebuild must retain its real refusal");
            assert!(
                error.to_string().contains("FOREIGN KEY constraint failed"),
                "{error}"
            );
            assert_eq!(v15_fixture_snapshot(&canonical), before);
            assert_eq!(
                canonical.query_sync("PRAGMA foreign_keys", &[]).unwrap()[0]
                    .get_as::<i64>(0)
                    .unwrap(),
                1,
                "migration must never disable enforcement to bypass a refusal"
            );
        });
    }

    async fn assert_v15_unsupported_schema_is_retained<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
        mutations: &[String],
        expected: &str,
    ) {
        seed_v15_owned_trigger_fixture(cx, conn).await;
        execute_statements(cx, conn, mutations)
            .await
            .into_result()
            .unwrap();
        let before = v15_fixture_snapshot(conn);
        let migration = schema_migrations()
            .into_iter()
            .find(|migration| migration.id == "v15_add_recipients_json_to_messages")
            .unwrap();
        let error = run_single_migration_with_lock_retry(cx, conn, &migration)
            .await
            .into_result()
            .expect_err("unknown authority must refuse before destructive DDL");
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(
            v15_fixture_snapshot(conn),
            before,
            "unknown schema and every populated row remain authoritative"
        );
    }

    #[test]
    fn gh382_v15_refuses_custom_lexical_trigger_without_modification() {
        block_on(|cx| async move {
            let mutations = [
                "DROP TRIGGER trg_lexical_clock_agents_insert".to_string(),
                "CREATE TRIGGER trg_lexical_clock_agents_insert AFTER INSERT ON agents BEGIN SELECT 1; END".to_string(),
            ];
            let canonical = crate::CanonicalDbConn::open_memory().unwrap();
            assert_v15_unsupported_schema_is_retained(
                &cx,
                &canonical,
                &mutations,
                "unsupported definition of trg_lexical_clock_agents_insert",
            )
            .await;
            let runtime = DbConn::open_memory().unwrap();
            assert_v15_unsupported_schema_is_retained(
                &cx,
                &runtime,
                &mutations,
                "unsupported definition of trg_lexical_clock_agents_insert",
            )
            .await;
        });
    }

    #[test]
    fn v15_refuses_unknown_columns_trigger_definitions_and_occupied_rebuild_slots() {
        let authored = schema_migrations()
            .into_iter()
            .find(|migration| migration.id == "v34_trg_inbox_delivery_cursor_delete")
            .unwrap()
            .up;
        for (mutations, expected) in [
            (
                vec![
                    "ALTER TABLE messages ADD COLUMN custom_payload TEXT".to_string(),
                    "UPDATE messages SET custom_payload='retained custom data'".to_string(),
                ],
                "unsupported messages column custom_payload",
            ),
            (
                vec!["ALTER TABLE messages ADD COLUMN custom_projection TEXT GENERATED ALWAYS AS (subject || body_md) VIRTUAL".to_string()],
                "unsupported generated or hidden messages column custom_projection",
            ),
            (
                vec![
                    "DROP TRIGGER trg_inbox_delivery_cursor_delete".to_string(),
                    authored.replace("'block_all'", "'BLOCK_ALL'"),
                ],
                "unsupported definition of trg_inbox_delivery_cursor_delete",
            ),
            (
                vec![
                    "CREATE TABLE messages_v15_rebuild(payload BLOB)".to_string(),
                    "INSERT INTO messages_v15_rebuild VALUES(X'00FF01')".to_string(),
                ],
                "occupied messages_v15_rebuild slot",
            ),
        ] {
            let mutations = mutations.as_slice();
            let canonical = crate::CanonicalDbConn::open_memory().unwrap();
            block_on(|cx| async move {
                assert_v15_unsupported_schema_is_retained(&cx, &canonical, mutations, expected).await;
            });
            let runtime = DbConn::open_memory().unwrap();
            block_on(|cx| async move {
                assert_v15_unsupported_schema_is_retained(&cx, &runtime, mutations, expected).await;
            });
        }
    }

    async fn assert_reservation_revision_upgrade<C: Connection + crate::pool::SyncQuery>(
        cx: &Cx,
        conn: &C,
    ) {
        const V37: &str = "v37_file_reservations_revision";
        // Independent FNV-1a witness from the pre-revision v1 table SQL.
        const OLD_V1_CHECKSUM: &str = "38e75b648df1fff5";
        init_migrations_table(cx, conn).await.into_result().unwrap();
        let old = schema_migrations()
            .into_iter()
            .filter(|migration| migration.id != V37)
            .collect::<Vec<_>>();
        assert_eq!(
            old.iter()
                .find(|migration| migration.id == "v1_create_table_file_reservations")
                .unwrap()
                .checksum(),
            OLD_V1_CHECKSUM
        );
        run_specific_migrations(cx, conn, old)
            .await
            .into_result()
            .unwrap();
        let columns = conn
            .query_sync("PRAGMA table_info(file_reservations)", &[])
            .unwrap();
        assert!(
            columns
                .iter()
                .all(|column| column.get_named::<String>("name").unwrap() != "revision")
        );
        for sql in [
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'old','/old',1)",
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES(1,1,'BlueLake','test','test',1,1)",
            "INSERT INTO file_reservations(id,project_id,agent_id,path_pattern,exclusive,reason,created_ts,expires_ts,released_ts) VALUES(1,1,1,'src/**',1,'legacy active',10,1000,NULL),(2,1,1,'docs/**',0,'legacy released',20,2000,30)",
        ] {
            conn.execute(cx, sql, &[]).await.into_result().unwrap();
        }
        let ledger_sql = format!(
            "SELECT checksum, applied_at FROM {MIGRATIONS_TABLE_NAME} WHERE id = 'v1_create_table_file_reservations'"
        );
        let before = conn.query_sync(&ledger_sql, &[]).unwrap();
        let applied = run_specific_migrations(cx, conn, schema_migrations())
            .await
            .into_result()
            .unwrap();
        assert_eq!(applied, vec![V37.to_string()]);
        let after = conn.query_sync(&ledger_sql, &[]).unwrap();
        assert_eq!(
            after[0].get_named::<String>("checksum").unwrap(),
            OLD_V1_CHECKSUM
        );
        assert_eq!(
            after[0].get_named::<i64>("applied_at").unwrap(),
            before[0].get_named::<i64>("applied_at").unwrap()
        );
        let rows = conn
            .query_sync(
                "SELECT reason, revision, released_ts FROM file_reservations ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].get_named::<String>("reason").unwrap(),
            "legacy active"
        );
        assert_eq!(rows[0].get_named::<i64>("revision").unwrap(), 0);
        assert_eq!(
            rows[0].get_named::<Option<i64>>("released_ts").unwrap(),
            None
        );
        assert_eq!(
            rows[1].get_named::<String>("reason").unwrap(),
            "legacy released"
        );
        assert_eq!(rows[1].get_named::<i64>("revision").unwrap(), 0);
        assert_eq!(
            rows[1].get_named::<Option<i64>>("released_ts").unwrap(),
            Some(30)
        );
        assert_eq!(
            run_specific_migrations(cx, conn, schema_migrations())
                .await
                .into_result()
                .unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reservation_revision_upgrade_preserves_existing_ledgers_and_leases() {
        let canonical = crate::CanonicalDbConn::open_memory().unwrap();
        block_on(|cx| async move { assert_reservation_revision_upgrade(&cx, &canonical).await });
        let runtime = DbConn::open_memory().unwrap();
        block_on(|cx| async move { assert_reservation_revision_upgrade(&cx, &runtime).await });
    }

    #[test]
    fn archive_metadata_upgrade_preserves_the_complete_pre_v30_migration_ledger() {
        const V30: &str = "v30_add_archive_metadata_json_to_messages";
        const V31: &str = "v31_materialize_archive_metadata_json_on_messages";
        // FNV-1a witness independently calculated from the pre-change v1 SQL.
        // Deriving both the old ledger and assertion from mutable latest DDL
        // would miss the upgrade-blocking checksum drift this test prevents.
        const OLD_V1_CHECKSUM: &str = "2ffd052cfb02efea";
        let conn = crate::CanonicalDbConn::open_memory().expect("open canonical database");
        block_on(|cx| async move {
            init_migrations_table(&cx, &conn)
                .await
                .into_result()
                .expect("initialize old migration ledger");
            let old = schema_migrations()
                .into_iter()
                .filter(|migration| migration.id != V30 && migration.id != V31)
                .collect::<Vec<_>>();
            let original = old
                .iter()
                .find(|migration| migration.id == "v1_create_table_messages")
                .unwrap();
            assert_eq!(original.checksum(), OLD_V1_CHECKSUM);
            run_specific_migrations(&cx, &conn, old)
                .await
                .into_result()
                .expect("apply the complete pre-v30 migration ledger");
            let columns = conn.query_sync("PRAGMA table_info(messages)", &[]).unwrap();
            assert!(columns.iter().all(
                |column| column.get_named::<String>("name").unwrap() != "archive_metadata_json"
            ));
            conn.execute_raw(
                "INSERT INTO projects(id,slug,human_key,created_at) VALUES(1,'old','/old',1); \
                 INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                 VALUES(1,1,'BlueLake','test','test',1,1); \
                 INSERT INTO messages(id,project_id,sender_id,thread_id,subject,body_md,created_ts) \
                 VALUES(1,1,1,'unknown-parent','legacy mail','preserve body',1)"
            ).unwrap();
            let before = conn.query_sync(&format!("SELECT checksum, applied_at FROM {MIGRATIONS_TABLE_NAME} WHERE id = 'v1_create_table_messages'"), &[]).unwrap();
            assert_eq!(
                before[0].get_named::<String>("checksum").unwrap(),
                OLD_V1_CHECKSUM
            );
            let applied = run_specific_migrations(&cx, &conn, schema_migrations())
                .await
                .into_result()
                .expect("upgrade old checked ledger without checksum drift");
            assert_eq!(applied, vec![V30.to_string(), V31.to_string()]);
            let after = conn.query_sync(&format!("SELECT checksum, applied_at FROM {MIGRATIONS_TABLE_NAME} WHERE id = 'v1_create_table_messages'"), &[]).unwrap();
            assert_eq!(
                after[0].get_named::<String>("checksum").unwrap(),
                OLD_V1_CHECKSUM
            );
            assert_eq!(
                after[0].get_named::<i64>("applied_at").unwrap(),
                before[0].get_named::<i64>("applied_at").unwrap()
            );
            let rows = conn
                .query_sync(
                    "SELECT body_md, archive_metadata_json FROM messages WHERE id = 1",
                    &[],
                )
                .unwrap();
            assert_eq!(
                rows[0].get_named::<String>("body_md").unwrap(),
                "preserve body"
            );
            assert!(
                rows[0]
                    .get_named::<Option<String>>("archive_metadata_json")
                    .unwrap()
                    .is_none()
            );
            let repeated = run_specific_migrations(&cx, &conn, schema_migrations())
                .await
                .into_result()
                .unwrap();
            assert!(
                repeated.is_empty(),
                "completed migrations must not run again: {repeated:?}"
            );
        });
    }

    /// Stored field count of every record in the `messages` table, read from
    /// the database file itself. SQL cannot observe this: SQLite fills absent
    /// trailing fields from the schema. Handles the small fixture below only:
    /// a single leaf root page and no overflow.
    fn messages_record_field_counts(path: &str) -> Vec<(i64, usize)> {
        messages_record_layout(path)
            .into_iter()
            .map(|(rowid, fields, _ipk_serial_type)| (rowid, fields))
            .collect()
    }

    /// Like [`messages_record_field_counts`], plus the serial type stored in
    /// the INTEGER PRIMARY KEY slot (field 0): SQLite writes NULL (0) there,
    /// FrankenSQLite 0.3.x wrote the rowid (an integer serial type).
    fn messages_record_layout(path: &str) -> Vec<(i64, usize, u64)> {
        fn varint(bytes: &[u8], at: &mut usize) -> u64 {
            let mut value = 0_u64;
            for i in 0..9 {
                let byte = bytes[*at];
                *at += 1;
                if i == 8 {
                    return (value << 8) | u64::from(byte);
                }
                value = (value << 7) | u64::from(byte & 0x7f);
                if byte & 0x80 == 0 {
                    return value;
                }
            }
            value
        }
        let root = {
            let conn = crate::CanonicalDbConn::open_file(path).expect("open for rootpage");
            let rows = conn
                .query_sync(
                    "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
                    &[],
                )
                .expect("read messages rootpage");
            let root = rows[0].get_named::<i64>("rootpage").unwrap();
            crate::queries::close_canonical_db_conn(conn, "v31 record probe");
            usize::try_from(root).unwrap()
        };
        assert!(
            !std::path::Path::new(&format!("{path}-wal")).exists(),
            "the probe reads a checkpointed file"
        );
        let file = std::fs::read(path).expect("read database file");
        let page_size = match u16::from_be_bytes([file[16], file[17]]) {
            1 => 65_536,
            size => usize::from(size),
        };
        let page = &file[(root - 1) * page_size..root * page_size];
        let header = if root == 1 { 100 } else { 0 };
        assert_eq!(page[header], 0x0d, "fixture root must be a table leaf page");
        let cells = usize::from(u16::from_be_bytes([page[header + 3], page[header + 4]]));
        let mut counts = Vec::with_capacity(cells);
        for cell in 0..cells {
            let pointer = header + 8 + cell * 2;
            let mut at = usize::from(u16::from_be_bytes([page[pointer], page[pointer + 1]]));
            let payload = usize::try_from(varint(page, &mut at)).unwrap();
            let rowid = i64::try_from(varint(page, &mut at)).unwrap();
            assert!(
                at + payload <= page.len(),
                "fixture records must not overflow"
            );
            let header_start = at;
            let header_size = usize::try_from(varint(page, &mut at)).unwrap();
            let mut fields = 0;
            let mut ipk_serial_type = 0;
            while at < header_start + header_size {
                let serial_type = varint(page, &mut at);
                if fields == 0 {
                    ipk_serial_type = serial_type;
                }
                fields += 1;
            }
            counts.push((rowid, fields, ipk_serial_type));
        }
        counts.sort_unstable();
        counts
    }

    /// br-2hpuk: rows written before v30 keep 12-field records after the ADD
    /// COLUMN, and on a live mailbox FrankenSQLite decoded those short records
    /// shifted by one column. v31 must rewrite them through C SQLite as full
    /// 13-field records (checked physically, since this small fixture does not
    /// trigger the misread) whose values the runtime engine reads unchanged.
    #[test]
    fn v31_materializes_pre_v30_messages_for_the_runtime_engine() {
        const V30: &str = "v30_add_archive_metadata_json_to_messages";
        const V31: &str = "v31_materialize_archive_metadata_json_on_messages";
        assert!(
            !schema_migrations_base().iter().any(|m| m.id == V31),
            "a FrankenSQLite UPDATE would persist the shifted decode"
        );
        assert!(
            schema_migrations_runtime_canonical_followup()
                .iter()
                .any(|m| m.id == V31)
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir
            .path()
            .join("pre_v30_messages.sqlite3")
            .display()
            .to_string();
        {
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("open canonical database");
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    init_migrations_table(&cx, conn)
                        .await
                        .into_result()
                        .expect("initialize migration ledger");
                    let pre_v30 = schema_migrations()
                        .into_iter()
                        .filter(|m| m.id != V30 && m.id != V31)
                        .collect::<Vec<_>>();
                    run_specific_migrations(&cx, conn, pre_v30)
                        .await
                        .into_result()
                        .expect("apply the pre-v30 ledger");
                }
            });
            let columns = canonical
                .query_sync("PRAGMA table_info(messages)", &[])
                .expect("read pre-v30 columns");
            assert_eq!(columns.len(), 12, "pre-v30 messages rows have 12 fields");
            canonical
                .execute_raw(
                    "INSERT INTO projects(id,slug,human_key,created_at) VALUES(7,'p','/p',1); \
                     INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                     VALUES(11,7,'BlueLake','test','test',1,1); \
                     INSERT INTO messages(id,project_id,sender_id,thread_id,topic,subject,body_md,\
                     importance,ack_required,created_ts,recipients_json,attachments) VALUES \
                     (42900,7,11,'t-1',NULL,'first subject','first body','high',1,100,'{\"to\":[\"A\"]}','[]'), \
                     (42901,7,11,NULL,'release','second subject','second body','normal',0,200,'{}','[]')",
                )
                .expect("seed pre-v30 rows");
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    let through_v30 = schema_migrations()
                        .into_iter()
                        .filter(|m| m.id != V31)
                        .collect::<Vec<_>>();
                    let applied = run_specific_migrations(&cx, conn, through_v30)
                        .await
                        .into_result()
                        .expect("upgrade through v30");
                    assert_eq!(applied, vec![V30.to_string()]);
                }
            });
            crate::queries::close_canonical_db_conn(canonical, "v31 regression canonical");
        }
        assert_eq!(
            messages_record_field_counts(&path),
            vec![(42900, 12), (42901, 12)],
            "ADD COLUMN leaves the pre-v30 records short"
        );
        {
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("reopen canonical database");
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    let applied = run_specific_migrations(&cx, conn, schema_migrations())
                        .await
                        .into_result()
                        .expect("upgrade through v31");
                    assert_eq!(applied, vec![V31.to_string()]);
                }
            });
            crate::queries::close_canonical_db_conn(canonical, "v31 regression canonical");
        }
        assert_eq!(
            messages_record_field_counts(&path),
            vec![(42900, 13), (42901, 13)],
            "v31 must store every legacy row as a full record"
        );

        let runtime = DbConn::open_file(&path).expect("open runtime engine");
        let rows = runtime
            .query_sync(
                "SELECT id, project_id, sender_id, thread_id, topic, subject, body_md, importance, \
                 ack_required, created_ts, recipients_json, attachments, archive_metadata_json \
                 FROM messages ORDER BY id",
                &[],
            )
            .expect("runtime engine reads migrated rows");
        // Split in two: tuples implement Debug/PartialEq up to 12 fields.
        let identity = rows
            .iter()
            .map(|row| {
                (
                    row.get_named::<i64>("id").unwrap(),
                    row.get_named::<i64>("project_id").unwrap(),
                    row.get_named::<i64>("sender_id").unwrap(),
                    row.get_named::<Option<String>>("thread_id").unwrap(),
                    row.get_named::<Option<String>>("topic").unwrap(),
                    row.get_named::<String>("subject").unwrap(),
                    row.get_named::<String>("body_md").unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let rest = rows
            .iter()
            .map(|row| {
                (
                    row.get_named::<String>("importance").unwrap(),
                    row.get_named::<i64>("ack_required").unwrap(),
                    row.get_named::<i64>("created_ts").unwrap(),
                    row.get_named::<String>("recipients_json").unwrap(),
                    row.get_named::<String>("attachments").unwrap(),
                    row.get_named::<Option<String>>("archive_metadata_json")
                        .unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            identity,
            vec![
                (
                    42900,
                    7,
                    11,
                    Some("t-1".to_string()),
                    None,
                    "first subject".to_string(),
                    "first body".to_string(),
                ),
                (
                    42901,
                    7,
                    11,
                    None,
                    Some("release".to_string()),
                    "second subject".to_string(),
                    "second body".to_string(),
                ),
            ]
        );
        assert_eq!(
            rest,
            vec![
                (
                    "high".to_string(),
                    1,
                    100,
                    "{\"to\":[\"A\"]}".to_string(),
                    "[]".to_string(),
                    None,
                ),
                (
                    "normal".to_string(),
                    0,
                    200,
                    "{}".to_string(),
                    "[]".to_string(),
                    None,
                ),
            ]
        );
    }

    const MESSAGES_SNAPSHOT_SQL: &str = "SELECT id, project_id, sender_id, thread_id, topic, \
        subject, body_md, importance, ack_required, created_ts, recipients_json, attachments, \
        archive_metadata_json FROM messages ORDER BY id";

    /// Every row as Debug strings of the decoded values, so a shifted decode
    /// shows up as a value diff instead of a type error. Integer widths are
    /// unified: the two drivers report the same SQLite integer as `Int` or
    /// `BigInt`.
    fn messages_snapshot(rows: &[sqlmodel_core::Row]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| {
                row.values()
                    .map(|value| match value {
                        Value::TinyInt(v) => format!("Integer({v})"),
                        Value::SmallInt(v) => format!("Integer({v})"),
                        Value::Int(v) => format!("Integer({v})"),
                        Value::BigInt(v) => format!("Integer({v})"),
                        other => format!("{other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    fn canonical_messages_snapshot(path: &str) -> Vec<Vec<String>> {
        let conn = crate::CanonicalDbConn::open_file(path).expect("open canonical reader");
        let rows = conn
            .query_sync(MESSAGES_SNAPSHOT_SQL, &[])
            .expect("C SQLite reads messages");
        crate::queries::close_canonical_db_conn(conn, "legacy slot oracle");
        messages_snapshot(&rows)
    }

    /// Read through the runtime engine from a copy, so the probed file keeps
    /// no runtime-engine sidecars.
    fn runtime_messages_snapshot(path: &str, label: &str) -> Vec<Vec<String>> {
        let copy = format!("{path}.{label}");
        std::fs::copy(path, &copy).expect("copy for the runtime read");
        let conn = DbConn::open_file(&copy).expect("open runtime engine");
        let rows = conn
            .query_sync(MESSAGES_SNAPSHOT_SQL, &[])
            .expect("runtime engine reads messages");
        messages_snapshot(&rows)
    }

    /// br-2hpuk, the live failure mode. FrankenSQLite 0.3.x (am <= v0.3.36)
    /// stored each row's rowid in the INTEGER PRIMARY KEY slot, where SQLite
    /// stores NULL. After v30's ADD COLUMN those 12-field records are short,
    /// and FrankenSQLite 0.4.4 decoded them as a legacy layout without the
    /// slot: every column shifted by one, so inboxes and search came back
    /// empty. The fixture writes that layout with C SQLite (`id` declared as a
    /// plain INTEGER while the rows go in, then retyped through
    /// writable_schema, like the upstream engine oracle) and compares the
    /// runtime engine with C SQLite on the same file twice: after v30 alone,
    /// which needs the engine's short-record decoder fix (FrankenSQLite
    /// a2398978a, released in 0.4.8), and after v31, which rewrites every row
    /// as a full canonical record.
    #[test]
    fn v30_legacy_rowid_slot_records_read_correctly_before_and_after_v31() {
        const V30: &str = "v30_add_archive_metadata_json_to_messages";
        const V31: &str = "v31_materialize_archive_metadata_json_on_messages";
        const IPK: &str = "id INTEGER PRIMARY KEY AUTOINCREMENT,";
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir
            .path()
            .join("legacy_rowid_slot.sqlite3")
            .display()
            .to_string();
        let set_messages_sql = |conn: &crate::CanonicalDbConn, sql: &str| {
            conn.execute_raw(&format!(
                "PRAGMA writable_schema = ON; \
                 UPDATE sqlite_master SET sql = '{}' WHERE type = 'table' AND name = 'messages'; \
                 PRAGMA writable_schema = OFF",
                sql.replace('\'', "''")
            ))
            .expect("rewrite the stored messages DDL");
        };
        let original_sql = {
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("open canonical database");
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    init_migrations_table(&cx, conn)
                        .await
                        .into_result()
                        .expect("initialize migration ledger");
                    let pre_v30 = schema_migrations()
                        .into_iter()
                        .filter(|m| m.id != V30 && m.id != V31)
                        .collect::<Vec<_>>();
                    run_specific_migrations(&cx, conn, pre_v30)
                        .await
                        .into_result()
                        .expect("apply the pre-v30 ledger");
                }
            });
            let sql = canonical
                .query_sync(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
                    &[],
                )
                .expect("read messages DDL")[0]
                .get_named::<String>("sql")
                .unwrap();
            assert!(sql.contains(IPK), "unexpected messages DDL: {sql}");
            set_messages_sql(&canonical, &sql.replace(IPK, "id INTEGER,"));
            crate::queries::close_canonical_db_conn(canonical, "legacy slot fixture");
            sql
        };
        {
            // A fresh connection loads the retyped schema, so `id` is stored
            // in the record like the legacy engine stored it. While `id` is not
            // the key, child tables' foreign keys have no parent key to check.
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("reopen canonical database");
            canonical
                .execute_raw(
                    "PRAGMA foreign_keys = OFF; \
                     INSERT INTO projects(id,slug,human_key,created_at) VALUES(7,'p','/p',1); \
                     INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                     VALUES(11,7,'IcyBay','test','test',1,1); \
                     INSERT INTO messages(rowid,id,project_id,sender_id,thread_id,topic,subject,\
                     body_md,importance,ack_required,created_ts,recipients_json,attachments) VALUES \
                     (42900,42900,7,11,'t-1',NULL,'first subject','first body','high',1,100,\
                     '{\"to\":[\"ChartreuseCarp\"]}','[]'), \
                     (42901,42901,7,11,NULL,'release','second subject','second body','normal',0,\
                     200,'{}','[]')",
                )
                .expect("seed legacy-layout rows");
            set_messages_sql(&canonical, &original_sql);
            crate::queries::close_canonical_db_conn(canonical, "legacy slot fixture");
        }
        {
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("reopen canonical database");
            let check = canonical
                .query_sync("PRAGMA integrity_check", &[])
                .expect("integrity_check");
            assert_eq!(
                check[0].get_as::<String>(0).unwrap(),
                "ok",
                "C SQLite accepts the legacy layout, as on the live mailbox"
            );
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    let through_v30 = schema_migrations()
                        .into_iter()
                        .filter(|m| m.id != V31)
                        .collect::<Vec<_>>();
                    let applied = run_specific_migrations(&cx, conn, through_v30)
                        .await
                        .into_result()
                        .expect("upgrade through v30");
                    assert_eq!(applied, vec![V30.to_string()]);
                }
            });
            crate::queries::close_canonical_db_conn(canonical, "legacy slot fixture");
        }
        let layout = messages_record_layout(&path);
        assert_eq!(
            layout
                .iter()
                .map(|(rowid, fields, _)| (*rowid, *fields))
                .collect::<Vec<_>>(),
            vec![(42900, 12), (42901, 12)],
            "v30 leaves the legacy records short"
        );
        assert!(
            layout.iter().all(|(_, _, ipk)| *ipk != 0),
            "the fixture must store the rowid in the INTEGER PRIMARY KEY slot: {layout:?}"
        );

        let expected = canonical_messages_snapshot(&path);
        assert_eq!(expected.len(), 2);
        assert!(
            expected[0].iter().any(|v| v.contains("first subject"))
                && expected[0].iter().any(|v| v.contains("ChartreuseCarp"))
                && expected[1].iter().any(|v| v.contains("release")),
            "C SQLite oracle: {expected:?}"
        );
        assert_eq!(
            runtime_messages_snapshot(&path, "after-v30"),
            expected,
            "the runtime engine must decode short legacy records like C SQLite"
        );

        {
            let canonical =
                crate::CanonicalDbConn::open_file(&path).expect("reopen canonical database");
            block_on({
                let conn = &canonical;
                move |cx| async move {
                    let applied = run_specific_migrations(&cx, conn, schema_migrations())
                        .await
                        .into_result()
                        .expect("upgrade through v31");
                    assert_eq!(applied, vec![V31.to_string()]);
                }
            });
            crate::queries::close_canonical_db_conn(canonical, "legacy slot fixture");
        }
        assert_eq!(
            messages_record_layout(&path),
            vec![(42900, 13, 0), (42901, 13, 0)],
            "v31 stores every legacy row as a full canonical record"
        );
        assert_eq!(
            canonical_messages_snapshot(&path),
            expected,
            "v31 must not change any value"
        );
        assert_eq!(
            runtime_messages_snapshot(&path, "after-v31"),
            expected,
            "the runtime engine reads v31-materialized rows like C SQLite"
        );
    }
    #[test]
    fn archive_metadata_migration_preserves_unknown_legacy_lineage_and_known_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("archive_metadata_migration.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open connection");
        conn.execute_raw("CREATE TABLE messages (id INTEGER PRIMARY KEY, thread_id TEXT)")
            .expect("create legacy table");
        conn.execute_raw("INSERT INTO messages (id, thread_id) VALUES (1, 'legacy-thread')")
            .expect("seed legacy message");
        let migration = schema_migrations()
            .into_iter()
            .find(|migration| migration.id == "v30_add_archive_metadata_json_to_messages")
            .expect("archive metadata migration");
        assert!(
            schema_migrations_base()
                .iter()
                .any(|candidate| candidate.id == migration.id),
            "the live runtime must apply the new column migration"
        );
        block_on({
            let conn = &conn;
            let migration = &migration;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("initialize migrations table");
                run_single_migration_with_lock_retry(&cx, conn, migration)
                    .await
                    .into_result()
                    .expect("apply archive metadata migration");
            }
        });
        conn.execute_raw(
            "INSERT INTO messages (id, thread_id, archive_metadata_json) \
             VALUES (2, 'fresh-thread', '{}'), (3, 'fresh-thread', '{\"reply_to\":2}')",
        )
        .expect("insert known lineage");
        block_on({
            let conn = &conn;
            let migration = &migration;
            move |cx| async move {
                run_single_migration_with_lock_retry(&cx, conn, migration)
                    .await
                    .into_result()
                    .expect("reapply migration without resetting metadata");
            }
        });
        let rows = conn
            .query_sync(
                "SELECT archive_metadata_json FROM messages ORDER BY id",
                &[],
            )
            .expect("read migrated lineage");
        let actual = rows
            .iter()
            .map(|row| row.get_as::<Option<String>>(0).expect("nullable metadata"))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![None, Some("{}".into()), Some("{\"reply_to\":2}".into())]
        );
    }

    #[test]
    fn topic_migrations_upgrade_legacy_messages_and_filter_case_insensitively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("topic_migration.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open connection");

        conn.execute_raw(
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                project_id INTEGER NOT NULL,\
                subject TEXT NOT NULL\
            )",
        )
        .expect("create legacy messages table");

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                for migration in [
                    Migration::new(
                        "v27_add_topic_to_messages".to_string(),
                        "add optional topic tag to messages".to_string(),
                        "ALTER TABLE messages ADD COLUMN topic TEXT COLLATE NOCASE".to_string(),
                        String::new(),
                    ),
                    Migration::new(
                        "v27_idx_messages_project_topic".to_string(),
                        "index message topics by project".to_string(),
                        "CREATE INDEX IF NOT EXISTS idx_messages_project_topic \
                         ON messages(project_id, topic)"
                            .to_string(),
                        String::new(),
                    ),
                ] {
                    run_single_migration_with_lock_retry(&cx, conn, &migration)
                        .await
                        .into_result()
                        .expect("apply topic migration");
                }
            }
        });

        conn.execute_raw(
            "INSERT INTO messages (project_id, subject, topic) \
             VALUES (7, 'migration witness', 'Br-Abc.1')",
        )
        .expect("insert topic witness");

        let topic_columns = conn
            .query_sync("PRAGMA table_info(messages)", &[])
            .expect("inspect message columns");
        assert!(
            topic_columns
                .iter()
                .any(|row| { row.get_named::<String>("name").ok().as_deref() == Some("topic") }),
            "topic column should exist after migration"
        );

        let indexes = conn
            .query_sync("PRAGMA index_list(messages)", &[])
            .expect("inspect message indexes");
        assert!(
            indexes.iter().any(|row| {
                row.get_named::<String>("name").ok().as_deref()
                    == Some("idx_messages_project_topic")
            }),
            "topic lookup index should exist after migration"
        );

        let matching = conn
            .query_sync(
                "SELECT id FROM messages \
                 WHERE project_id = $1 AND topic = $2 COLLATE NOCASE",
                &[Value::BigInt(7), Value::Text("br-abc.1".to_string())],
            )
            .expect("query topic case-insensitively");
        assert_eq!(matching.len(), 1, "topic lookup should ignore ASCII case");
    }

    #[test]
    fn column_dependent_generated_indexes_follow_column_migrations() {
        let ordered_ids: Vec<String> = schema_migrations()
            .into_iter()
            .map(|migration| migration.id)
            .collect();

        for (column_migration_id, index_migration_id) in [
            (
                "v27_add_topic_to_messages",
                "v27_idx_messages_project_topic",
            ),
            (
                "v27_add_topic_to_messages",
                "v1_create_index_idx_messages_project_topic",
            ),
            (
                "v28_add_retired_at_to_agents",
                "v28_idx_agents_project_active",
            ),
            (
                "v28_add_retired_at_to_agents",
                "v1_create_index_idx_agents_project_active",
            ),
        ] {
            let column_position = ordered_ids
                .iter()
                .position(|id| id == column_migration_id)
                .unwrap_or_else(|| panic!("missing column migration {column_migration_id}"));
            let index_position = ordered_ids
                .iter()
                .position(|id| id == index_migration_id)
                .unwrap_or_else(|| panic!("missing index migration {index_migration_id}"));
            assert!(
                column_position < index_position,
                "{column_migration_id} must precede {index_migration_id}"
            );
        }
    }

    #[test]
    fn deferring_base_sql_initializes_a_legacy_canonical_db_before_migrations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.sqlite3");
        let path = path.to_string_lossy().to_string();
        let conn = crate::CanonicalDbConn::open_file(&path).expect("open canonical connection");
        // The Python-era shapes of the two tables: every column the base DDL
        // indexes except `messages.topic` (v27) and `agents.retired_at` (v28).
        conn.execute_raw(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, \
             human_key TEXT NOT NULL, created_at DATETIME NOT NULL); \
             CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, \
             name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, \
             task_description TEXT NOT NULL, inception_ts DATETIME NOT NULL, \
             last_active_ts DATETIME NOT NULL, \
             attachments_policy TEXT NOT NULL DEFAULT 'auto', \
             contact_policy TEXT NOT NULL DEFAULT 'auto', \
             reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT); \
             CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, \
             sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, \
             body_md TEXT NOT NULL, importance TEXT NOT NULL, ack_required INTEGER NOT NULL, \
             created_ts DATETIME NOT NULL, attachments TEXT NOT NULL DEFAULT '[]');",
        )
        .expect("legacy tables");

        // Planted negative: the whole base blob trips over the missing columns.
        let full = conn
            .execute_raw(&init_schema_sql_base())
            .expect_err("full base DDL must fail on a pre-v27 schema")
            .to_string();
        assert!(full.contains("no such column"), "unexpected error: {full}");

        let deferred = init_schema_sql_base_deferring_column_dependent_indexes();
        assert!(!deferred.contains("idx_messages_project_topic"));
        assert!(!deferred.contains("idx_agents_project_active"));
        let statements = |sql: &str| sql.split(';').filter(|s| !s.trim().is_empty()).count();
        assert_eq!(
            statements(&init_schema_sql_base()),
            statements(&deferred) + COLUMN_DEPENDENT_INDEX_MIGRATION_IDS.len(),
            "only the column-dependent indexes may be dropped from the blob"
        );
        conn.execute_raw(&deferred)
            .expect("deferring base DDL initializes a legacy database");

        // Exercise the production executor, including atomic multi-step
        // rebuilds: column migrations precede their deferred indexes.
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .expect("migrate the legacy schema with deferred indexes");
            }
        });
        let indexes = conn
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type = 'index' \
                 AND name IN ('idx_messages_project_topic', 'idx_agents_project_active')",
                &[],
            )
            .expect("list indexes");
        assert_eq!(
            indexes.len(),
            2,
            "both deferred indexes exist after migrations"
        );
    }

    /// Canonical `ALTER TABLE ... ADD COLUMN` splices the new column into the
    /// stored `CREATE TABLE` text at an offset computed from the canonical
    /// prefix. Earlier FrankenSQLite versions retained `IF NOT EXISTS`,
    /// causing canonical SQLite to splice at the wrong offset. Keep this
    /// native-create/canonical-alter contract in the normal suite (br-ivf5p).
    #[test]
    fn runtime_engine_created_table_text_is_alterable_by_canonical_sqlite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("engine-ddl.sqlite3");
        let path = path.to_string_lossy().to_string();
        let engine = crate::DbConn::open_file(&path).expect("open runtime engine connection");
        engine
            .execute_raw(
                "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY, \
                 project_id INTEGER NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
            )
            .expect("create table through the runtime engine");
        drop(engine);

        let conn = crate::CanonicalDbConn::open_file(&path).expect("open canonical connection");
        let rows = conn
            .query_sync(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
                &[],
            )
            .expect("read stored table text");
        let stored: String = rows
            .first()
            .and_then(|row| row.get_named::<String>("sql").ok())
            .expect("stored CREATE TABLE text");
        assert!(
            stored.starts_with("CREATE TABLE messages"),
            "stored table text must use the canonical prefix, got: {stored}"
        );
        conn.execute_raw("ALTER TABLE messages ADD COLUMN topic TEXT COLLATE NOCASE")
            .expect("canonical ADD COLUMN on a runtime-engine-created table");
    }

    #[test]
    fn lifecycle_migrations_preserve_legacy_tombstones_and_add_active_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("lifecycle_migration.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open connection");
        conn.execute_raw(
            "CREATE TABLE agents (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                project_id INTEGER NOT NULL,\
                name TEXT NOT NULL,\
                task_description TEXT COLLATE NOCASE NOT NULL,\
                last_active_ts INTEGER NOT NULL\
            )",
        )
        .expect("create legacy agents table");
        conn.execute_raw(
            "INSERT INTO agents \
             (project_id, name, task_description, last_active_ts) VALUES \
             (7, 'BlueLake', '[DEREGISTERED 2026-08-24T03:22:36Z] completed', 424242),\
             (7, 'GreenCastle', 'active', 434343),\
             (7, 'LowerCase', '[deregistered note] ordinary work', 444444),\
             (7, 'MixedCase', '[Deregistered deployment] ordinary work', 454545),\
             (7, 'LeadingSpace', ' [DEREGISTERED 2026-08-24T03:22:36Z] quoted', 464646),\
             (7, 'NoSeparator', '[DEREGISTERED] ordinary work', 474747),\
             (7, 'PythonAt', '[DEREGISTERED at 2026-08-24T03:22:36Z] completed', 484848),\
             (7, 'NamespaceOnly', '[DEREGISTERED ', 494949),\
             (7, 'EmbeddedMarker', 'note [DEREGISTERED 2026-08-24T03:22:36Z] quoted', 505050),\
             (7, 'TabSeparator', '[DEREGISTERED\t2026-08-24T03:22:36Z] ordinary work', 515151)",
        )
        .expect("insert legacy lifecycle witnesses");
        conn.execute_raw(
            "CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY REFERENCES agents(id), deregistered_at INTEGER NOT NULL); \
             INSERT INTO agent_deregistrations VALUES (2, 999999); \
             CREATE TABLE messages (id INTEGER PRIMARY KEY, sender_id INTEGER REFERENCES agents(id), body_md TEXT); \
             INSERT INTO messages VALUES (41, 3, 'Retain historical mail'); \
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER); \
             INSERT INTO message_recipients VALUES (41, 2, 12, 13);",
        )
        .expect("seed independent lifecycle and message history");
        let source_sql =
            "SELECT id, project_id, name, task_description, last_active_ts FROM agents ORDER BY id";
        let source_before = conn
            .query_sync(source_sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.values().cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                for migration in schema_migrations_base()
                    .into_iter()
                    .filter(|migration| migration.id.starts_with("v28_"))
                {
                    run_single_migration_with_lock_retry(&cx, conn, &migration)
                        .await
                        .into_result()
                        .expect("apply lifecycle migration");
                }
                let lifecycle = schema_migrations_base()
                    .into_iter()
                    .filter(|migration| migration.id.starts_with("v28_"))
                    .collect();
                assert_eq!(
                    run_specific_migrations(&cx, conn, lifecycle)
                        .await
                        .into_result()
                        .expect("already-applied lifecycle migrations remain compatible"),
                    Vec::<String>::new()
                );
            }
        });

        let columns = conn
            .query_sync("PRAGMA table_info(agents)", &[])
            .expect("inspect agent columns");
        assert!(
            columns.iter().any(|row| {
                row.get_named::<String>("name").ok().as_deref() == Some("retired_at")
            })
        );
        let ledger = conn
            .query_sync(
                "SELECT d.deregistered_at \
                 FROM agent_deregistrations d JOIN agents a ON a.id = d.agent_id \
                 WHERE a.name = 'BlueLake'",
                &[],
            )
            .expect("read lifecycle ledger");
        assert_eq!(ledger.len(), 1);
        assert_eq!(
            ledger[0].get_named::<i64>("deregistered_at").unwrap(),
            424_242
        );
        let all_ledger = conn
            .query_sync(
                "SELECT agent_id, deregistered_at FROM agent_deregistrations ORDER BY agent_id",
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| (row.get_as::<i64>(0).unwrap(), row.get_as::<i64>(1).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            all_ledger,
            [(1, 424_242), (2, 999_999), (7, 484_848), (8, 494_949)]
        );
        assert_eq!(
            conn.query_sync(source_sql, &[])
                .unwrap()
                .into_iter()
                .map(|row| row.values().cloned().collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            source_before,
            "migration must not rewrite agent descriptions or activity"
        );
        let history = conn.query_sync(
            "SELECT m.sender_id, m.body_md, r.agent_id, r.read_ts, r.ack_ts FROM messages m JOIN message_recipients r ON r.message_id = m.id WHERE m.id = 41",
            &[],
        ).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].get_as::<i64>(0).unwrap(), 3);
        assert_eq!(
            history[0].get_as::<String>(1).unwrap(),
            "Retain historical mail"
        );
        assert_eq!(history[0].get_as::<i64>(2).unwrap(), 2);
        assert_eq!(history[0].get_as::<i64>(3).unwrap(), 12);
        assert_eq!(history[0].get_as::<i64>(4).unwrap(), 13);
        let indexes = conn
            .query_sync("PRAGMA index_list(agents)", &[])
            .expect("inspect agent indexes");
        assert!(indexes.iter().any(|row| {
            row.get_named::<String>("name").ok().as_deref() == Some("idx_agents_project_active")
        }));
    }

    #[test]
    fn lifecycle_backfill_preserves_applied_checksums_and_refuses_drift() {
        // Independently calculated from the exact historical v28 statement,
        // before adding its case-sensitive compatibility execution.
        const OLD_CHECKSUM: &str = "59728dee81d3969a";
        let conn = crate::CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, task_description TEXT, last_active_ts INTEGER); \
             INSERT INTO agents VALUES (1, '[DEREGISTERED at 2026-08-24T03:22:36Z] completed', 100), \
                                       (2, '[deregistered note] ordinary work', 200); \
             CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER); \
             INSERT INTO agent_deregistrations VALUES (1, 100), (2, 200);",
        )
        .unwrap();
        block_on(|cx| async move {
            init_migrations_table(&cx, &conn)
                .await
                .into_result()
                .unwrap();
            let migration = schema_migrations_base()
                .into_iter()
                .find(|migration| migration.id == V28_AGENT_DEREGISTRATION_BACKFILL)
                .unwrap();
            assert_eq!(migration.checksum(), OLD_CHECKSUM);
            conn.execute_sync(
                &format!("INSERT INTO {MIGRATIONS_TABLE_NAME} (id, description, applied_at, checksum) VALUES (?, 'historical lifecycle upgrade', 123, ?)"),
                &[Value::Text(migration.id.clone()), Value::Text(OLD_CHECKSUM.into())],
            ).unwrap();
            assert_eq!(
                run_specific_migrations(&cx, &conn, vec![migration.clone()])
                    .await
                    .into_result()
                    .unwrap(),
                Vec::<String>::new()
            );
            assert!(
                migration_set_is_complete(&cx, &conn, std::slice::from_ref(&migration))
                    .await
                    .into_result()
                    .unwrap()
            );
            let history = conn
                .query_sync(
                    &format!(
                        "SELECT description, applied_at, checksum FROM {MIGRATIONS_TABLE_NAME}"
                    ),
                    &[],
                )
                .unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(
                history[0].get_as::<String>(0).unwrap(),
                "historical lifecycle upgrade"
            );
            assert_eq!(history[0].get_as::<i64>(1).unwrap(), 123);
            assert_eq!(history[0].get_as::<String>(2).unwrap(), OLD_CHECKSUM);
            // Existing ledger entries cannot be attributed safely to a past
            // LIKE backfill. Preserve even this ambiguous historical witness.
            let ledger = conn
                .query_sync(
                    "SELECT agent_id, deregistered_at FROM agent_deregistrations ORDER BY agent_id",
                    &[],
                )
                .unwrap();
            assert_eq!(
                ledger
                    .iter()
                    .map(|row| (row.get_as::<i64>(0).unwrap(), row.get_as::<i64>(1).unwrap()))
                    .collect::<Vec<_>>(),
                [(1, 100), (2, 200)]
            );

            conn.execute_raw(&format!(
                "UPDATE {MIGRATIONS_TABLE_NAME} SET checksum = 'unexpected-checksum'"
            ))
            .unwrap();
            let pending = Migration::new(
                "pending-after-v28",
                "must not run",
                "CREATE TABLE forbidden_lifecycle_upgrade (id INTEGER)",
                "",
            );
            let error = run_specific_migrations(&cx, &conn, vec![pending, migration])
                .await
                .into_result()
                .expect_err("historical compatibility must not accept arbitrary checksum drift");
            assert!(error.to_string().contains("changed after application"));
            assert!(
                conn.query_sync(
                    "SELECT name FROM sqlite_master WHERE name = 'forbidden_lifecycle_upgrade'",
                    &[]
                )
                .unwrap()
                .is_empty()
            );
        });
    }

    #[test]
    fn lifecycle_backfill_reconstruction_uses_exact_tombstones() {
        let conn = crate::CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(
            "CREATE TABLE agents (id INTEGER PRIMARY KEY, task_description TEXT COLLATE NOCASE, last_active_ts INTEGER); \
             INSERT INTO agents VALUES (1, '[DEREGISTERED at 2026-08-24T03:22:36Z] completed', 100), \
                                       (2, '[deregistered note] ordinary work', 200), \
                                       (3, '[Deregistered deployment] ordinary work', 300); \
             CREATE TABLE agent_deregistrations (agent_id INTEGER PRIMARY KEY, deregistered_at INTEGER);",
        )
        .unwrap();
        let migration = schema_migrations_base()
            .into_iter()
            .find(|migration| migration.id == V28_AGENT_DEREGISTRATION_BACKFILL)
            .unwrap();
        for sql in migration_sql_statements(&migration) {
            conn.execute_raw(sql).unwrap();
        }
        let rows = conn
            .query_sync(
                "SELECT agent_id, deregistered_at FROM agent_deregistrations ORDER BY agent_id",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_as::<i64>(0).unwrap(), 1);
        assert_eq!(rows[0].get_as::<i64>(1).unwrap(), 100);
    }

    #[test]
    fn analyze_migration_records_when_target_table_is_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("analyze_missing_atc_table.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                run_single_migration_with_lock_retry(
                    &cx,
                    conn,
                    &Migration::new(
                        "v16_analyze_atc_experiences".to_string(),
                        "analyze ATC experiences after adding indexes".to_string(),
                        "ANALYZE atc_experiences".to_string(),
                        String::new(),
                    ),
                )
                .await
                .into_result()
                .expect("missing statistics target is vacuously satisfied");
            }
        });

        let rows = conn
            .query_sync(
                &format!("SELECT id FROM {MIGRATIONS_TABLE_NAME} WHERE id = $1"),
                &[Value::Text("v16_analyze_atc_experiences".to_string())],
            )
            .expect("query migration row");
        assert_eq!(
            rows.len(),
            1,
            "missing ANALYZE target should still record the migration"
        );
    }

    #[test]
    fn recipients_column_rebuild_drops_stale_inbox_triggers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir
            .path()
            .join("migrations_rebuild_stale_inbox_triggers.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                project_id INTEGER NOT NULL,\
                sender_id INTEGER NOT NULL,\
                thread_id TEXT,\
                subject TEXT NOT NULL,\
                body_md TEXT NOT NULL,\
                importance TEXT NOT NULL,\
                ack_required INTEGER NOT NULL,\
                created_ts INTEGER NOT NULL,\
                attachments TEXT NOT NULL DEFAULT '[]'\
            )",
        )
        .expect("create legacy messages table");
        conn.execute_raw(
            "CREATE TABLE message_recipients (\
                message_id INTEGER NOT NULL,\
                agent_id INTEGER NOT NULL,\
                kind TEXT NOT NULL DEFAULT 'to',\
                read_ts INTEGER,\
                ack_ts INTEGER,\
                PRIMARY KEY(message_id, agent_id)\
            )",
        )
        .expect("create message_recipients table");
        conn.execute_raw(
            "CREATE TABLE inbox_stats (\
                agent_id INTEGER PRIMARY KEY,\
                total_count INTEGER NOT NULL DEFAULT 0,\
                unread_count INTEGER NOT NULL DEFAULT 0,\
                ack_pending_count INTEGER NOT NULL DEFAULT 0,\
                last_message_ts INTEGER\
            )",
        )
        .expect("create inbox_stats table");
        conn.execute_raw(
            "INSERT INTO messages \
                (project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) \
             VALUES (1, 1, 'thread', 'subject', 'body', 'normal', 0, 123, '[]')",
        )
        .expect("insert legacy message row");
        conn.execute_raw(TRG_INBOX_STATS_INSERT_COMPAT_SQL)
            .expect("create stale inbox trigger");

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                run_single_migration_with_lock_retry(
                    &cx,
                    conn,
                    &Migration::new(
                        "v15_add_recipients_json_to_messages".to_string(),
                        "add recipients_json column to messages table".to_string(),
                        "ALTER TABLE messages ADD COLUMN recipients_json TEXT".to_string(),
                        String::new(),
                    ),
                )
                .await
                .into_result()
                .expect("rebuild messages table with stale inbox trigger present");
            }
        });

        let rows = conn
            .query_sync("SELECT recipients_json FROM messages WHERE id = 1", &[])
            .expect("query messages");
        assert_eq!(
            rows[0]
                .get_named::<String>("recipients_json")
                .expect("recipients_json value"),
            "{}"
        );

        let trigger_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name = 'trg_inbox_stats_insert'",
                &[],
            )
            .expect("query trigger existence");
        assert!(
            trigger_rows.is_empty(),
            "expected stale inbox trigger to be removed"
        );
    }

    #[test]
    fn recipients_backfill_recovers_from_stale_fts_triggers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir
            .path()
            .join("migrations_reconcile_stale_fts_triggers.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                recipients_json TEXT,\
                attachments TEXT NOT NULL DEFAULT '[]'\
            )",
        )
        .expect("create messages table");
        conn.execute_raw("INSERT INTO messages (recipients_json) VALUES (NULL)")
            .expect("insert legacy message row");
        conn.execute_raw(
            "CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN \
                INSERT INTO fts_messages(message_id, subject, body) VALUES (NEW.id, '', ''); \
            END",
        )
        .expect("create stale update trigger");

        block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");
                run_single_migration_with_lock_retry(
                    &cx,
                    conn,
                    &Migration::new(
                        "v15b_backfill_recipients_json".to_string(),
                        "backfill recipients_json with empty object for existing rows".to_string(),
                        "UPDATE messages SET recipients_json = '{}' WHERE recipients_json IS NULL OR recipients_json = ''"
                            .to_string(),
                        String::new(),
                    ),
                )
                .await
                .into_result()
                .expect("retry recipients_json backfill after stale trigger cleanup");
            }
        });

        let rows = conn
            .query_sync("SELECT recipients_json FROM messages WHERE id = 1", &[])
            .expect("query messages");
        assert_eq!(
            rows[0]
                .get_named::<String>("recipients_json")
                .expect("recipients_json value"),
            "{}"
        );

        let trigger_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name = 'messages_au'",
                &[],
            )
            .expect("query trigger existence");
        assert!(
            trigger_rows.is_empty(),
            "expected stale messages_au trigger to be removed"
        );
    }

    #[test]
    fn inbox_stats_trigger_handles_repeated_recipient_deliveries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("inbox_stats_trigger_repeated_recipient.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest(&cx, conn).await.into_result().unwrap() }
        });

        insert_inbox_stats_test_project(&conn);
        insert_inbox_stats_test_agent(&conn, "Sender");
        insert_inbox_stats_test_agent(&conn, "Recipient");

        for (message_id, created_ts) in [(1_i64, 100_i64), (2_i64, 200_i64)] {
            insert_inbox_stats_test_message(&conn, message_id, created_ts);
        }

        let rows = conn
            .query_sync(
                "SELECT total_count, unread_count, ack_pending_count, last_message_ts \
                 FROM inbox_stats WHERE agent_id = ?",
                &[Value::BigInt(2)],
            )
            .expect("query inbox stats");
        assert_eq!(rows.len(), 1, "expected inbox_stats row for recipient");
        let row = &rows[0];
        assert_eq!(
            row.get_named::<i64>("total_count")
                .expect("total_count value"),
            2
        );
        assert_eq!(
            row.get_named::<i64>("unread_count")
                .expect("unread_count value"),
            2
        );
        assert_eq!(
            row.get_named::<i64>("ack_pending_count")
                .expect("ack_pending_count value"),
            0
        );
        assert_eq!(
            row.get_named::<i64>("last_message_ts")
                .expect("last_message_ts value"),
            200
        );
    }

    #[test]
    fn v20_already_satisfied_is_detected_without_schema_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("v20_preflight_short_circuit.sqlite3");
        let path = db_path.to_string_lossy().to_string();
        let conn = DbConn::open_file(&path).expect("open sqlite connection");

        // Bootstrap the full latest schema: agents already has
        // registration_token and idx_agents_registration_token exists.
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .expect("initial base migration");
            }
        });

        // Forget the v20 ledger rows so the runner must re-evaluate them
        // against a schema that already satisfies them.
        conn.execute_sync(
            &format!(
                "DELETE FROM {MIGRATIONS_TABLE_NAME} WHERE id IN \
                 ('v20_agents_registration_token', 'v20_idx_agents_registration_token')"
            ),
            &[],
        )
        .expect("delete v20 ledger rows");

        let migrations: Vec<Migration> = schema_migrations_base()
            .into_iter()
            .filter(|migration| {
                matches!(
                    migration.id.as_str(),
                    "v20_agents_registration_token" | "v20_idx_agents_registration_token"
                )
            })
            .collect();
        assert_eq!(migrations.len(), 2, "both v20 migrations must exist");

        // The CREATE INDEX shape must be recognized by the structural parser.
        let index_migration = migrations
            .iter()
            .find(|m| m.id == "v20_idx_agents_registration_token")
            .expect("v20 index migration");
        assert_eq!(
            parse_create_index(&index_migration.up),
            Some((
                "agents".to_string(),
                "idx_agents_registration_token".to_string()
            ))
        );

        // Structural pre-probes (PRAGMA table_info / PRAGMA index_list) must
        // report both migrations as already satisfied. This is the branch that
        // records the migration WITHOUT executing its DDL, so no ALTER TABLE /
        // CREATE INDEX statement — and therefore no engine schema reload — is
        // issued for the already-present column and index.
        for migration in &migrations {
            let satisfied = block_on({
                let conn = &conn;
                move |cx| async move {
                    migration_preflight_already_satisfied(&cx, conn, migration)
                        .await
                        .into_result()
                        .expect("preflight probe")
                }
            });
            assert!(
                satisfied,
                "preflight must detect {} as already satisfied structurally",
                migration.id
            );
        }

        // The full runner path completes and re-records both ids.
        let applied = block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .expect("re-run base migration with satisfied v20 schema")
            }
        });
        assert!(
            applied
                .iter()
                .any(|id| id == "v20_agents_registration_token"),
            "v20 column migration should be recorded on re-run: {applied:?}"
        );
        assert!(
            applied
                .iter()
                .any(|id| id == "v20_idx_agents_registration_token"),
            "v20 index migration should be recorded on re-run: {applied:?}"
        );

        let rows = conn
            .query_sync(
                &format!(
                    "SELECT id FROM {MIGRATIONS_TABLE_NAME} WHERE id IN \
                     ('v20_agents_registration_token', 'v20_idx_agents_registration_token')"
                ),
                &[],
            )
            .expect("query ledger");
        assert_eq!(rows.len(), 2, "both v20 ledger rows must be re-recorded");
    }

    #[test]
    fn base_migrations_include_message_fts_trigger_cleanup() {
        use std::collections::HashSet;

        let ids: HashSet<String> = schema_migrations_base().into_iter().map(|m| m.id).collect();
        assert!(ids.contains("base_v1_drop_legacy_fts_messages_ai"));
        assert!(ids.contains("base_v1_drop_legacy_fts_messages_ad"));
        assert!(ids.contains("base_v1_drop_legacy_fts_messages_au"));
        assert!(ids.contains("base_v1_drop_rust_messages_ai"));
        assert!(ids.contains("base_v1_drop_rust_messages_ad"));
        assert!(ids.contains("base_v1_drop_rust_messages_au"));
        assert!(ids.contains("base_v2_drop_fts_agents_insert_trigger"));
        assert!(ids.contains("base_v2_drop_fts_agents_delete_trigger"));
        assert!(ids.contains("base_v2_drop_fts_agents_update_trigger"));
        assert!(ids.contains("base_v2_drop_fts_projects_insert_trigger"));
        assert!(ids.contains("base_v2_drop_fts_projects_delete_trigger"));
        assert!(ids.contains("base_v2_drop_fts_projects_update_trigger"));
        assert!(ids.contains("base_v2_drop_fts_agents_table"));
        assert!(ids.contains("base_v2_drop_fts_projects_table"));

        // FTS table/trigger ledger entries must still be excluded from base
        // migrations. Base mode uses its own cleanup IDs above so canonical
        // startup can later run the official v11 drop IDs after any pending v7
        // FTS creation IDs.
        assert!(!ids.contains("v1_create_trigger_messages_ai"));
        assert!(!ids.contains("v1_create_trigger_messages_ad"));
        assert!(!ids.contains("v1_create_trigger_messages_au"));
        assert!(!ids.contains("v5_create_fts_with_porter"));
        assert!(!ids.contains("v7_create_fts_agents"));
        assert!(!ids.contains("v7_create_fts_projects"));
        assert!(!ids.contains("v11_drop_trigger_messages_ai"));
        assert!(!ids.contains("v11_drop_trigger_messages_ad"));
        assert!(!ids.contains("v11_drop_trigger_messages_au"));
        assert!(!ids.contains("v11_drop_fts_messages_table"));
        assert!(!ids.contains("v11_drop_trigger_agents_ai"));
        assert!(!ids.contains("v11_drop_trigger_agents_ad"));
        assert!(!ids.contains("v11_drop_trigger_agents_au"));
        assert!(!ids.contains("v11_drop_fts_agents_table"));
        assert!(!ids.contains("v11_drop_trigger_projects_ai"));
        assert!(!ids.contains("v11_drop_trigger_projects_ad"));
        assert!(!ids.contains("v11_drop_trigger_projects_au"));
        assert!(!ids.contains("v11_drop_fts_projects_table"));
        // ANALYZE creates sqlite_stat1, which currently trips FrankenSQLite's
        // planner/schema-refresh path after startup.
        assert!(!ids.contains("v4_analyze_after_indexes"));
        assert!(!ids.contains("v13_analyze_after_poller_indexes"));
        assert!(!ids.contains("v16_analyze_atc_experiences"));
        // Inbox trigger DDL is skipped in base mode (runtime tries best-effort compat creation).
        assert!(!ids.contains("v6_trg_inbox_stats_insert"));
        assert!(!ids.contains("v6_trg_inbox_stats_mark_read"));
        assert!(!ids.contains("v6_trg_inbox_stats_ack"));
        // ATC schema DDL/ALTERs are canonical-only for file-backed runtimes:
        // ATC writes already bypass FrankenConnection after repeated
        // corruption reports, so base mode must leave that schema family to the
        // canonical follow-up runner.
        assert!(!ids.contains("v16_create_atc_experiences"));
        assert!(!ids.contains("v17_create_atc_leader_lease"));
        assert!(!ids.contains("v17_atc_experiences_add_contained_suspected_secret"));
        assert!(!ids.contains("v17_atc_experiences_add_privacy_classification"));
        assert!(!ids.contains("v17_create_atc_rollup_snapshots"));
        assert!(!ids.contains("v17_idx_atc_rollup_snapshots_captured"));
        assert!(!ids.contains("v18_rollup_ewma_loss"));
        assert!(!ids.contains("v21_atc_experiences_add_feature_schema_version"));
        assert!(ids.contains("v19_agents_reaper_exempt"));
        assert!(ids.contains("v20_agents_registration_token"));
        assert!(ids.contains("v20_idx_agents_registration_token"));
    }

    #[test]
    fn runtime_canonical_followup_includes_atc_schema_family() {
        use std::collections::HashSet;

        let ordered_ids: Vec<String> = schema_migrations_runtime_canonical_followup()
            .into_iter()
            .map(|m| m.id)
            .collect();
        let ids: HashSet<String> = ordered_ids.iter().cloned().collect();

        assert!(ids.contains("v10a_dedup_agents_case_insensitive"));
        assert!(ids.contains("v15_add_recipients_json_to_messages"));
        assert!(!ids.contains("v1_create_trigger_messages_ai"));
        assert!(!ids.contains("v1_create_trigger_messages_ad"));
        assert!(!ids.contains("v1_create_trigger_messages_au"));
        assert!(ids.contains("v16_create_atc_experiences"));
        assert!(ids.contains("v17_create_atc_leader_lease"));
        assert!(ids.contains("v18_rollup_ewma_loss"));
        assert!(ids.contains("v21_atc_experiences_add_feature_schema_version"));
        assert!(!ids.contains("v16_analyze_atc_experiences"));
        assert!(!ids.contains("v19_agents_reaper_exempt"));

        let v15_pos = ordered_ids
            .iter()
            .position(|id| id == "v15_add_recipients_json_to_messages")
            .expect("v15 migration is present");
        let trigger_pos = ordered_ids
            .iter()
            .position(|id| id == "v6_trg_inbox_stats_insert")
            .expect("runtime trigger migration is present");
        assert!(
            v15_pos < trigger_pos,
            "table-shape migrations must run before trigger DDL"
        );
    }

    #[test]
    fn runtime_canonical_followup_keeps_franken_runtime_openable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime_followup_openable.sqlite3");
        let path = db_path.to_string_lossy().to_string();

        {
            let conn = DbConn::open_file(&path).expect("open base sqlite connection");
            block_on({
                let conn = &conn;
                move |cx| async move {
                    migrate_to_latest_base(&cx, conn)
                        .await
                        .into_result()
                        .expect("base migrations");
                }
            });
        }

        for migration in schema_migrations_runtime_canonical_followup() {
            let migration_id = migration.id.clone();
            {
                let conn =
                    crate::CanonicalDbConn::open_file(&path).expect("open canonical connection");
                let apply_migration_id = migration_id.clone();
                block_on({
                    let conn = &conn;
                    move |cx| async move {
                        run_specific_migrations(&cx, conn, vec![migration])
                            .await
                            .into_result()
                            .unwrap_or_else(|err| {
                                panic!(
                                    "apply runtime follow-up migration {apply_migration_id}: {err}"
                                )
                            });
                    }
                });
            }

            DbConn::open_file(&path).unwrap_or_else(|err| {
                panic!("franken runtime open after migration {migration_id}: {err}")
            });
        }
    }

    #[test]
    fn migration_set_is_complete_requires_all_expected_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migration_set_is_complete_requires_ids.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        let is_complete = block_on({
            let conn = &conn;
            move |cx| async move {
                init_migrations_table(&cx, conn)
                    .await
                    .into_result()
                    .expect("init migrations table");

                let full = schema_migrations();
                let missing_id = "v15_add_recipients_json_to_messages";
                let record_sql = format!(
                    "INSERT INTO {MIGRATIONS_TABLE_NAME} (id, description, applied_at) VALUES ($1, $2, $3)"
                );

                for migration in &full {
                    if migration.id == missing_id {
                        continue;
                    }
                    conn.execute(
                        &cx,
                        &record_sql,
                        &[
                            Value::Text(migration.id.clone()),
                            Value::Text(migration.description.clone()),
                            Value::BigInt(1),
                        ],
                    )
                    .await
                    .into_result()
                    .expect("insert migration row");
                }

                for idx in 0..3 {
                    conn.execute(
                        &cx,
                        &record_sql,
                        &[
                            Value::Text(format!("base_test_extra_{idx}")),
                            Value::Text("extra row".to_string()),
                            Value::BigInt(1),
                        ],
                    )
                    .await
                    .into_result()
                    .expect("insert extra migration row");
                }

                migration_set_is_complete(&cx, conn, &full)
                    .await
                    .into_result()
                    .expect("check migration completeness")
            }
        });

        assert!(
            !is_complete,
            "migration completeness must fail when any expected migration id is missing"
        );
    }

    #[test]
    fn schema_gate_refuses_newer_user_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("future_schema.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open sqlite");
        conn.execute_raw(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
            .expect("set future user_version");

        let err = block_on({
            let conn = &conn;
            move |cx| async move {
                refuse_newer_schema_version(&cx, conn, "future_schema.db")
                    .await
                    .into_result()
                    .expect_err("newer schema must be refused")
            }
        });
        let message = err.to_string();
        assert!(
            message.contains("upgrade binary"),
            "future-schema refusal should tell the operator to upgrade binary: {message}"
        );
        assert!(
            message.contains(&format!("user_version={}", SCHEMA_VERSION + 1)),
            "future-schema refusal should include the on-disk version: {message}"
        );
    }

    #[test]
    fn startup_schema_gate_accepts_latest_migrated_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("latest_gate.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open sqlite");

        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest(&cx, conn)
                    .await
                    .into_result()
                    .expect("migrate latest schema");
                enforce_runtime_fts_cleanup(conn).expect("runtime fts cleanup");
                validate_startup_schema_gate(&cx, conn)
                    .await
                    .into_result()
                    .expect("latest schema should pass startup gate");
            }
        });
    }

    #[test]
    fn startup_schema_gate_reports_missing_recipients_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("missing_recipients_json.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open sqlite");
        conn.execute_raw(
            "CREATE TABLE messages (\
                id INTEGER PRIMARY KEY,\
                project_id INTEGER NOT NULL,\
                sender_id INTEGER NOT NULL,\
                thread_id TEXT,\
                subject TEXT NOT NULL,\
                body_md TEXT NOT NULL,\
                importance TEXT NOT NULL DEFAULT 'normal',\
                ack_required INTEGER NOT NULL DEFAULT 0,\
                created_ts INTEGER NOT NULL,\
                attachments TEXT NOT NULL DEFAULT '[]'\
            )",
        )
        .expect("create legacy messages table");

        let err = block_on({
            let conn = &conn;
            move |cx| async move {
                validate_startup_schema_gate(&cx, conn)
                    .await
                    .into_result()
                    .expect_err("missing recipients_json should fail schema gate")
            }
        });
        let message = err.to_string();
        assert!(
            message.contains("messages.recipients_json"),
            "schema gate should name the missing column: {message}"
        );
        assert!(
            message.contains("am migrate"),
            "schema gate should provide the exact migration command: {message}"
        );
    }

    #[test]
    fn startup_schema_gate_reports_missing_required_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("missing_required_tables.db");
        let conn = DbConn::open_file(db_path.display().to_string()).expect("open sqlite");
        conn.execute_raw("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .expect("create unrelated metadata table");

        let err = block_on({
            let conn = &conn;
            move |cx| async move {
                validate_startup_schema_gate(&cx, conn)
                    .await
                    .into_result()
                    .expect_err("missing required tables should fail schema gate")
            }
        });
        let message = err.to_string();
        for expected in ["projects", "agents", "messages", "message_recipients"] {
            assert!(
                message.contains(expected),
                "schema gate should name missing table {expected}: {message}"
            );
        }
        assert!(
            message.contains("am migrate"),
            "schema gate should provide the exact migration command: {message}"
        );
    }

    #[test]
    fn trigger_instability_classifier_catches_known_backend_failures() {
        assert!(is_known_trigger_engine_instability_message(
            "Query error: out of memory"
        ));
        assert!(is_known_trigger_engine_instability_message(
            "internal error: cursor stack is empty"
        ));
        assert!(is_known_trigger_engine_instability_message(
            "called `Option::unwrap()` on a `None` value"
        ));
        assert!(is_known_trigger_engine_instability_message(
            "internal error while compiling trigger"
        ));
        assert!(!is_known_trigger_engine_instability_message(
            "near \"TRIGGER\": syntax error"
        ));
    }

    #[test]
    fn base_migrations_drop_existing_message_fts_triggers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("base_drop_fts_triggers.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS messages (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                project_id INTEGER NOT NULL,\
                sender_id INTEGER NOT NULL,\
                thread_id TEXT,\
                subject TEXT NOT NULL,\
                body_md TEXT NOT NULL,\
                importance TEXT NOT NULL DEFAULT 'normal',\
                ack_required INTEGER NOT NULL DEFAULT 0,\
                created_ts INTEGER NOT NULL,\
                attachments_json TEXT NOT NULL DEFAULT ''\
            )",
            &[],
        )
        .expect("create messages table");
        conn.execute_sync(
            "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(message_id UNINDEXED, subject, body)",
            &[],
        )
        .expect("create fts_messages table");

        // Legacy Python trigger names.
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS fts_messages_ai AFTER INSERT ON messages BEGIN \
                 INSERT INTO fts_messages(rowid, message_id, subject, body) \
                 VALUES (NEW.id, NEW.id, NEW.subject, NEW.body_md); \
             END",
            &[],
        )
        .expect("create legacy ai trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS fts_messages_ad AFTER DELETE ON messages BEGIN \
                 DELETE FROM fts_messages WHERE rowid = OLD.id; \
             END",
            &[],
        )
        .expect("create legacy ad trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS fts_messages_au AFTER UPDATE ON messages BEGIN \
                 DELETE FROM fts_messages WHERE rowid = OLD.id; \
                 INSERT INTO fts_messages(rowid, message_id, subject, body) \
                 VALUES (NEW.id, NEW.id, NEW.subject, NEW.body_md); \
             END",
            &[],
        )
        .expect("create legacy au trigger");

        // Current Rust trigger names.
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN \
                 INSERT INTO fts_messages(message_id, subject, body) \
                 VALUES (NEW.id, NEW.subject, NEW.body_md); \
             END",
            &[],
        )
        .expect("create rust ai trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN \
                 DELETE FROM fts_messages WHERE message_id = OLD.id; \
             END",
            &[],
        )
        .expect("create rust ad trigger");
        conn.execute_sync(
            "CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN \
                 DELETE FROM fts_messages WHERE message_id = OLD.id; \
                 INSERT INTO fts_messages(message_id, subject, body) \
                 VALUES (NEW.id, NEW.subject, NEW.body_md); \
             END",
            &[],
        )
        .expect("create rust au trigger");

        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        let rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='trigger' AND name IN (\
                     'fts_messages_ai', 'fts_messages_ad', 'fts_messages_au', \
                     'messages_ai', 'messages_ad', 'messages_au'\
                 )",
                &[],
            )
            .expect("query remaining trigger names");
        assert!(
            rows.is_empty(),
            "base migrations should remove all message->fts triggers"
        );
    }

    #[test]
    fn enforce_base_mode_cleanup_drops_identity_fts_objects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("base_cleanup_identity_fts.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");
        create_identity_fts_objects(&conn);

        enforce_base_mode_cleanup(&conn).expect("base cleanup");

        let trigger_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='trigger' AND name IN (\
                     'agents_ai', 'agents_ad', 'agents_au',\
                     'projects_ai', 'projects_ad', 'projects_au'\
                 )",
                &[],
            )
            .expect("query trigger names");
        assert!(
            trigger_rows.is_empty(),
            "base cleanup should remove identity FTS triggers"
        );

        let fts_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='table' AND name IN ('fts_agents', 'fts_projects')",
                &[],
            )
            .expect("query fts table names");
        assert!(
            fts_rows.is_empty(),
            "base cleanup should remove identity FTS tables"
        );
    }

    #[test]
    fn enforce_runtime_fts_cleanup_drops_all_fts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime_cleanup_all_fts.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(PRAGMA_DB_INIT_SQL).expect("apply PRAGMAs");
        let conn_ref = &conn;
        block_on(|cx| async move {
            migrate_to_latest(&cx, conn_ref)
                .await
                .into_result()
                .expect("apply full migrations");
        });

        enforce_runtime_fts_cleanup(&conn).expect("runtime fts cleanup");

        // All message FTS triggers should be dropped (Tantivy handles search now)
        let message_trigger_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='trigger' AND name IN ('messages_ai', 'messages_ad', 'messages_au')",
                &[],
            )
            .expect("query message trigger names");
        assert!(
            message_trigger_rows.is_empty(),
            "runtime cleanup should remove ALL FTS triggers (Search V3 decommission)"
        );

        // All identity FTS triggers should also be dropped
        let identity_trigger_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='trigger' AND name IN (\
                     'agents_ai', 'agents_ad', 'agents_au',\
                     'projects_ai', 'projects_ad', 'projects_au'\
                 )",
                &[],
            )
            .expect("query identity trigger names");
        assert!(
            identity_trigger_rows.is_empty(),
            "runtime cleanup should remove identity FTS triggers"
        );

        // All FTS tables should be dropped
        let fts_rows = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type='table' AND name IN ('fts_messages', 'fts_agents', 'fts_projects')",
                &[],
            )
            .expect("query fts table names");
        assert!(
            fts_rows.is_empty(),
            "runtime cleanup should remove ALL FTS tables"
        );
    }

    #[test]
    fn v3_migration_preserves_distinct_per_row_timestamps() {
        // Regression for #153 defect 2: every migrated reservation collapsed to
        // a single constant `expires_ts`. The v3 conversion must preserve each
        // row's distinct legacy DATETIME value, not fold them to one instant.
        use sqlmodel_core::Value;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("v3_multi_row_ts.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");
        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, human_key TEXT NOT NULL, created_at DATETIME NOT NULL)",
            &[],
        )
        .expect("create legacy projects table");
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("legacy-proj".to_string()),
                Value::Text("/data/legacy".to_string()),
                Value::Text("2026-02-04 22:13:11.079199".to_string()),
            ],
        )
        .expect("insert legacy project");

        // The migration's v23 orphan-scrub deletes file_reservations whose
        // holder agent is gone (`DELETE FROM file_reservations WHERE agent_id
        // NOT IN (SELECT id FROM agents)`). A real legacy DB always carries the
        // holder agents, so the parent agent (id=1) for the reservations below
        // must exist or all three rows are scrubbed before the conversion is
        // ever asserted (the row-count assert then fails 0 != 3).
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS agents (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, task_description TEXT NOT NULL DEFAULT '', inception_ts DATETIME NOT NULL, last_active_ts DATETIME NOT NULL, attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT, UNIQUE(project_id, name))",
            &[],
        )
        .expect("create legacy agents table");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, inception_ts, last_active_ts) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::Text("BlueLake".to_string()),
                Value::Text("claude-code".to_string()),
                Value::Text("opus".to_string()),
                Value::Text("2026-02-05 00:06:44.082288".to_string()),
                Value::Text("2026-02-05 01:30:00.000000".to_string()),
            ],
        )
        .expect("insert legacy agent");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS file_reservations (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, path_pattern TEXT NOT NULL, exclusive INTEGER NOT NULL DEFAULT 1, reason TEXT NOT NULL DEFAULT '', created_ts DATETIME NOT NULL, expires_ts DATETIME NOT NULL, released_ts DATETIME)",
            &[],
        )
        .expect("create legacy file_reservations table");

        // Distinct per-row ISO-8601 DATETIME values, mirroring the issue's repro.
        let legacy_rows = [
            ("2026-06-17 23:00:00.111111", "2026-06-17 23:12:21.295382"),
            ("2026-06-17 23:01:00.222222", "2026-06-17 23:12:02.904292"),
            ("2026-06-17 23:02:00.333333", "2026-06-18 00:03:49.589340"),
        ];
        for (created, expires) in legacy_rows {
            conn.execute_sync(
                "INSERT INTO file_reservations (project_id, agent_id, path_pattern, created_ts, expires_ts) VALUES (?, ?, ?, ?, ?)",
                &[
                    Value::BigInt(1),
                    Value::BigInt(1),
                    Value::Text("src/**".to_string()),
                    Value::Text(created.to_string()),
                    Value::Text(expires.to_string()),
                ],
            )
            .expect("insert legacy file_reservation");
        }

        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        let rows = conn
            .query_sync(
                "SELECT typeof(expires_ts) AS t, expires_ts FROM file_reservations ORDER BY id",
                &[],
            )
            .expect("query file_reservations");
        assert_eq!(rows.len(), 3, "all three reservations should survive");

        let mut values: Vec<i64> = Vec::new();
        for row in &rows {
            assert_eq!(
                row.get_named::<String>("t").unwrap(),
                "integer",
                "expires_ts must convert to integer microseconds"
            );
            values.push(row.get_named::<i64>("expires_ts").unwrap());
        }

        // The per-row values canonical SQLite produces for these inputs (the
        // truncating `strftime('%s')` whole-second epoch + the 6-digit
        // fractional micros). The migration runs on the bespoke engine, whose
        // `strftime('%s')` rounds the whole-second component to nearest instead
        // of truncating, so a fractional component >= 0.5s lands one second
        // (1_000_000 us) high relative to canonical SQLite. That ~1s engine
        // divergence is tracked with the other frankensqlite strftime/integrity
        // divergences (#151/#152) and is orthogonal to defect 2 (the per-row
        // value must not collapse to a shared constant). Assert each row stayed
        // anchored to its own canonical instant within that 1s tolerance rather
        // than pinning one engine's rounding.
        let canonical_expected = [
            1_781_737_941_295_382_i64, // ...23:12:21.295382 (frac < 0.5 -> exact)
            1_781_737_922_904_292_i64, // ...23:12:02.904292 (frac >= 0.5 -> +1s on bespoke)
            1_781_741_029_589_340_i64, // ...00:03:49.589340 (frac >= 0.5 -> +1s on bespoke)
        ];
        const SECOND_US: i64 = 1_000_000;
        for (got, expected) in values.iter().zip(canonical_expected.iter()) {
            assert!(
                (got - expected).abs() <= SECOND_US,
                "each reservation must keep its own converted expiry, not a shared \
                 constant: got {got}, expected ~{expected} (within {SECOND_US}us)"
            );
        }

        let distinct: std::collections::HashSet<i64> = values.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            3,
            "expires_ts collapsed to a constant across rows (got {values:?})"
        );
    }

    #[test]
    fn v3_migration_converts_text_timestamps_to_integer() {
        use sqlmodel_core::Value;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("v3_text_ts.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");

        // Simulate a legacy Python database with DATETIME timestamps (NUMERIC affinity).
        // Python/SQLAlchemy creates columns as DATETIME which stores ISO-8601 text strings.
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, human_key TEXT NOT NULL, created_at DATETIME NOT NULL)",
            &[],
        ).expect("create legacy projects table");
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("legacy-proj".to_string()),
                Value::Text("/data/legacy".to_string()),
                Value::Text("2026-02-04 22:13:11.079199".to_string()),
            ],
        )
        .expect("insert legacy project");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS agents (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, task_description TEXT NOT NULL DEFAULT '', inception_ts DATETIME NOT NULL, last_active_ts DATETIME NOT NULL, attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT, UNIQUE(project_id, name))",
            &[],
        ).expect("create legacy agents table");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, inception_ts, last_active_ts) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::Text("BlueLake".to_string()),
                Value::Text("claude-code".to_string()),
                Value::Text("opus".to_string()),
                Value::Text("2026-02-05 00:06:44.082288".to_string()),
                Value::Text("2026-02-05 01:30:00.000000".to_string()),
            ],
        ).expect("insert legacy agent");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, body_md TEXT NOT NULL, importance TEXT NOT NULL DEFAULT 'normal', ack_required INTEGER NOT NULL DEFAULT 0, created_ts DATETIME NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
            &[],
        ).expect("create legacy messages table");
        conn.execute_sync(
            "INSERT INTO messages (project_id, sender_id, subject, body_md, created_ts) VALUES (?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Text("Hello".to_string()),
                Value::Text("Test body".to_string()),
                Value::Text("2026-02-04 22:15:00.500000".to_string()),
            ],
        ).expect("insert legacy message");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS file_reservations (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, path_pattern TEXT NOT NULL, exclusive INTEGER NOT NULL DEFAULT 1, reason TEXT NOT NULL DEFAULT '', created_ts DATETIME NOT NULL, expires_ts DATETIME NOT NULL, released_ts DATETIME)",
            &[],
        ).expect("create legacy file_reservations table");
        conn.execute_sync(
            "INSERT INTO file_reservations (project_id, agent_id, path_pattern, created_ts, expires_ts, released_ts) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Text("src/**".to_string()),
                Value::Text("2026-02-04 22:20:00.123456".to_string()),
                Value::Text("2026-02-04 23:20:00.654321".to_string()),
                Value::Text("2026-02-04 23:25:00.000000".to_string()),
            ],
        ).expect("insert legacy file_reservation");

        // Create legacy products table with TEXT timestamps.
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS products (id INTEGER PRIMARY KEY AUTOINCREMENT, product_uid TEXT NOT NULL UNIQUE, name TEXT NOT NULL UNIQUE, created_at DATETIME NOT NULL)",
            &[],
        ).expect("create legacy products table");
        conn.execute_sync(
            "INSERT INTO products (product_uid, name, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("uid-001".to_string()),
                Value::Text("MyProduct".to_string()),
                Value::Text("2026-02-04 22:30:00.999999".to_string()),
            ],
        )
        .expect("insert legacy product");

        // Create legacy product_project_links table with TEXT timestamps.
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS product_project_links (id INTEGER PRIMARY KEY AUTOINCREMENT, product_id INTEGER NOT NULL, project_id INTEGER NOT NULL, created_at DATETIME NOT NULL, UNIQUE(product_id, project_id))",
            &[],
        ).expect("create legacy product_project_links table");
        conn.execute_sync(
            "INSERT INTO product_project_links (product_id, project_id, created_at) VALUES (?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Text("2026-02-04 22:35:00.500000".to_string()),
            ],
        ).expect("insert legacy product_project_link");

        // Run migrations (v3 should convert TEXT timestamps).
        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        // Verify projects.created_at is now INTEGER
        let rows = conn
            .query_sync(
                "SELECT typeof(created_at) as t, created_at FROM projects",
                &[],
            )
            .expect("query projects");
        assert_eq!(rows[0].get_named::<String>("t").unwrap(), "integer");
        let created_at: i64 = rows[0].get_named("created_at").unwrap();
        assert!(
            created_at > 1_700_000_000_000_000,
            "created_at should be microseconds: {created_at}"
        );

        // Verify agents timestamps are now INTEGER
        let rows = conn
            .query_sync(
                "SELECT typeof(inception_ts) as t1, typeof(last_active_ts) as t2 FROM agents",
                &[],
            )
            .expect("query agents");
        assert_eq!(rows[0].get_named::<String>("t1").unwrap(), "integer");
        assert_eq!(rows[0].get_named::<String>("t2").unwrap(), "integer");

        // Verify messages.created_ts is now INTEGER
        let rows = conn
            .query_sync("SELECT typeof(created_ts) as t FROM messages", &[])
            .expect("query messages");
        assert_eq!(rows[0].get_named::<String>("t").unwrap(), "integer");

        // Verify file_reservations timestamps are now INTEGER (including released_ts)
        let rows = conn
            .query_sync(
                "SELECT typeof(created_ts) as t1, typeof(expires_ts) as t2, typeof(released_ts) as t3 FROM file_reservations",
                &[],
            )
            .expect("query file_reservations");
        assert_eq!(rows[0].get_named::<String>("t1").unwrap(), "integer");
        assert_eq!(rows[0].get_named::<String>("t2").unwrap(), "integer");
        assert_eq!(rows[0].get_named::<String>("t3").unwrap(), "integer");

        // Verify products.created_at is now INTEGER
        let rows = conn
            .query_sync(
                "SELECT typeof(created_at) as t, created_at FROM products",
                &[],
            )
            .expect("query products");
        assert_eq!(rows[0].get_named::<String>("t").unwrap(), "integer");
        let products_created: i64 = rows[0].get_named("created_at").unwrap();
        assert!(
            products_created > 1_700_000_000_000_000,
            "products.created_at should be microseconds: {products_created}"
        );

        // Verify product_project_links.created_at is now INTEGER
        let rows = conn
            .query_sync(
                "SELECT typeof(created_at) as t, created_at FROM product_project_links",
                &[],
            )
            .expect("query product_project_links");
        assert_eq!(rows[0].get_named::<String>("t").unwrap(), "integer");
        let link_created: i64 = rows[0].get_named("created_at").unwrap();
        assert!(
            link_created > 1_700_000_000_000_000,
            "product_project_links.created_at should be microseconds: {link_created}"
        );
    }

    #[test]
    fn migrate_to_latest_base_handles_sqlite_seeded_legacy_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("legacy_seeded.sqlite3");

        let seed_sql = r"
PRAGMA foreign_keys = OFF;

CREATE TABLE IF NOT EXISTS projects (
  id INTEGER PRIMARY KEY,
  slug TEXT NOT NULL,
  human_key TEXT NOT NULL,
  created_at DATETIME NOT NULL
);

CREATE TABLE IF NOT EXISTS agents (
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL,
  name TEXT NOT NULL,
  program TEXT NOT NULL,
  model TEXT NOT NULL,
  task_description TEXT NOT NULL,
  inception_ts DATETIME NOT NULL,
  last_active_ts DATETIME NOT NULL,
  attachments_policy TEXT NOT NULL DEFAULT 'auto',
  contact_policy TEXT NOT NULL DEFAULT 'auto'
);

CREATE TABLE IF NOT EXISTS messages (
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL,
  sender_id INTEGER NOT NULL,
  thread_id TEXT,
  subject TEXT NOT NULL,
  body_md TEXT NOT NULL,
  importance TEXT NOT NULL,
  ack_required INTEGER NOT NULL,
  created_ts DATETIME NOT NULL,
  attachments TEXT NOT NULL DEFAULT '[]'
);

CREATE TABLE IF NOT EXISTS message_recipients (
  message_id INTEGER NOT NULL,
  agent_id INTEGER NOT NULL,
  kind TEXT NOT NULL,
  read_ts DATETIME,
  ack_ts DATETIME,
  PRIMARY KEY (message_id, agent_id, kind)
);

CREATE TABLE IF NOT EXISTS file_reservations (
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL,
  agent_id INTEGER NOT NULL,
  path_pattern TEXT NOT NULL,
  exclusive INTEGER NOT NULL,
  reason TEXT,
  created_ts DATETIME NOT NULL,
  expires_ts DATETIME NOT NULL,
  released_ts DATETIME
);

INSERT INTO projects (id, slug, human_key, created_at)
VALUES (1, 'legacy-project', '/tmp/legacy-project', '2026-02-24 15:30:00.123456');

INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy)
VALUES
  (1, 1, 'LegacySender', 'python', 'legacy', 'sender', '2026-02-24 15:30:01', '2026-02-24 15:30:02', 'auto', 'auto'),
  (2, 1, 'LegacyReceiver', 'python', 'legacy', 'receiver', '2026-02-24 15:31:01', '2026-02-24 15:31:02', 'auto', 'auto');

INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments)
VALUES (1, 1, 1, 'br-28mgh.8.2', 'Legacy migration message', 'from python db', 'high', 1, '2026-02-24 15:32:00.654321', '[]');

INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts)
VALUES (1, 2, 'to', NULL, NULL);

INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts)
VALUES (1, 1, 1, 'src/legacy/**', 1, 'legacy reservation', '2026-02-24 15:33:00', '2026-12-24 15:33:00', NULL);
";
        let seed_db_path = db_path.to_string_lossy();
        let seed_conn = DbConn::open_file(seed_db_path.as_ref()).expect("open seed db");
        for statement in seed_sql
            .split(';')
            .map(str::trim)
            .filter(|stmt| !stmt.is_empty())
        {
            seed_conn
                .execute_raw(statement)
                .unwrap_or_else(|error| panic!("seed statement failed: {statement}: {error}"));
        }
        drop(seed_conn);

        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        let result = block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest_base(&cx, conn).await.into_result() }
        });
        if let Err(err) = &result {
            panic!("migrate_to_latest_base failed: {err}");
        }

        let rows = conn
            .query_sync(
                "SELECT typeof(created_at) AS t FROM projects WHERE id = 1",
                &[],
            )
            .expect("query projects");
        assert_eq!(
            rows[0]
                .get_named::<String>("t")
                .expect("projects.created_at type"),
            "integer"
        );

        for (table, column) in [("messages", "topic"), ("agents", "retired_at")] {
            let columns = conn
                .query_sync(&format!("PRAGMA table_info({table})"), &[])
                .unwrap_or_else(|error| panic!("inspect {table} columns: {error}"));
            assert!(
                columns
                    .iter()
                    .any(|row| { row.get_named::<String>("name").ok().as_deref() == Some(column) }),
                "{table}.{column} must exist after the full legacy upgrade"
            );
        }

        for (table, index) in [
            ("messages", "idx_messages_project_topic"),
            ("agents", "idx_agents_project_active"),
            ("agent_deregistrations", "idx_agent_deregistrations_ts"),
        ] {
            let indexes = conn
                .query_sync(&format!("PRAGMA index_list({table})"), &[])
                .unwrap_or_else(|error| panic!("inspect {table} indexes: {error}"));
            assert!(
                indexes
                    .iter()
                    .any(|row| { row.get_named::<String>("name").ok().as_deref() == Some(index) }),
                "{index} must exist after the full legacy upgrade"
            );
        }

        let lifecycle_table = conn
            .query_sync(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name = 'agent_deregistrations'",
                &[],
            )
            .expect("inspect lifecycle table");
        assert_eq!(
            lifecycle_table.len(),
            1,
            "agent_deregistrations must exist after the full legacy upgrade"
        );

        let ledger_rows = conn
            .query_sync(&format!("SELECT id FROM {MIGRATIONS_TABLE_NAME}"), &[])
            .expect("read migration ledger");
        let ledger_ids: std::collections::HashSet<String> = ledger_rows
            .iter()
            .filter_map(|row| row.get_named::<String>("id").ok())
            .collect();
        for required_id in [
            "v1_create_index_idx_agents_project_active",
            "v1_create_table_agent_deregistrations",
            "v1_create_index_idx_agent_deregistrations_ts",
            "v1_create_index_idx_messages_project_topic",
            "v27_add_topic_to_messages",
            "v27_idx_messages_project_topic",
            "v28_add_retired_at_to_agents",
            "v28_create_agent_deregistrations",
            "v28_idx_agents_project_active",
            "v28_idx_agent_deregistrations_ts",
            "v28_backfill_agent_deregistrations",
        ] {
            assert!(
                ledger_ids.contains(required_id),
                "migration ledger must contain {required_id}"
            );
        }

        for (table, expected_count) in [
            ("agents", 2_i64),
            ("messages", 1_i64),
            ("message_recipients", 1_i64),
            ("file_reservations", 1_i64),
        ] {
            let rows = conn
                .query_sync(&format!("SELECT COUNT(*) AS n FROM {table}"), &[])
                .unwrap_or_else(|error| panic!("count {table}: {error}"));
            assert_eq!(
                rows[0].get_named::<i64>("n").expect("row count"),
                expected_count,
                "legacy rows in {table} must survive the upgrade"
            );
        }

        let integrity = conn
            .query_sync("PRAGMA integrity_check", &[])
            .expect("integrity_check");
        let verdicts: Vec<String> = integrity
            .iter()
            .filter_map(|row| row.get_as::<String>(0).ok())
            .collect();
        assert_eq!(verdicts, vec!["ok".to_string()]);
    }

    #[test]
    fn v3_migration_accepts_stringified_microseconds_in_text_columns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("stringified_micros.sqlite3");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(
            "\
            CREATE TABLE IF NOT EXISTS projects (\
                id INTEGER PRIMARY KEY,\
                slug TEXT NOT NULL,\
                human_key TEXT NOT NULL,\
                created_at TEXT NOT NULL\
            )",
        )
        .expect("create legacy projects table");
        conn.execute_raw(
            "\
            INSERT INTO projects (id, slug, human_key, created_at) \
            VALUES (1, 'legacy-stringified-micros', '/tmp/legacy', '1772368496123456')",
        )
        .expect("insert stringified micros project");

        block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        let rows = conn
            .query_sync(
                "SELECT typeof(created_at) AS t, created_at FROM projects WHERE id = 1",
                &[],
            )
            .expect("query migrated project");
        assert_eq!(
            rows[0]
                .get_named::<String>("t")
                .expect("projects.created_at type"),
            "integer"
        );
        assert_eq!(
            rows[0]
                .get_named::<i64>("created_at")
                .expect("projects.created_at value"),
            1_772_368_496_123_456
        );
    }

    #[test]
    fn v4_migration_creates_composite_indexes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("v4_indexes.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        // Apply all migrations and verify v4 index migrations ran.
        let applied = block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest(&cx, conn).await.into_result().unwrap() }
        });
        for id in [
            "v4_idx_mr_agent_ack",
            "v4_idx_msg_thread_created",
            "v4_idx_msg_project_importance_created",
            "v4_idx_al_a_agent_status",
            "v4_idx_al_b_agent_status",
        ] {
            assert!(
                applied.iter().any(|applied_id| applied_id == id),
                "missing applied migration {id} in {applied:?}"
            );
        }
    }

    #[test]
    fn v4_indexes_applied_to_existing_db() {
        use sqlmodel_core::Value;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("v4_existing.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        conn.execute_raw(PRAGMA_SETTINGS_SQL)
            .expect("apply PRAGMAs");

        // Create minimal schema (pre-v4) with some data.
        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, human_key TEXT NOT NULL, created_at INTEGER NOT NULL)",
            &[],
        ).expect("create projects table");
        conn.execute_sync(
            "INSERT INTO projects (slug, human_key, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text("test".to_string()),
                Value::Text("/test".to_string()),
                Value::BigInt(100),
            ],
        )
        .expect("insert project");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS agents (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, name TEXT NOT NULL, program TEXT NOT NULL, model TEXT NOT NULL, task_description TEXT NOT NULL DEFAULT '', inception_ts INTEGER NOT NULL, last_active_ts INTEGER NOT NULL, attachments_policy TEXT NOT NULL DEFAULT 'auto', contact_policy TEXT NOT NULL DEFAULT 'auto', reaper_exempt INTEGER NOT NULL DEFAULT 0, registration_token TEXT, UNIQUE(project_id, name))",
            &[],
        ).expect("create agents table");
        conn.execute_sync(
            "INSERT INTO agents (project_id, name, program, model, inception_ts, last_active_ts) VALUES (?, ?, ?, ?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::Text("BlueLake".to_string()),
                Value::Text("cc".to_string()),
                Value::Text("opus".to_string()),
                Value::BigInt(100),
                Value::BigInt(100),
            ],
        )
        .expect("insert agent");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL, sender_id INTEGER NOT NULL, thread_id TEXT, subject TEXT NOT NULL, body_md TEXT NOT NULL, importance TEXT NOT NULL DEFAULT 'normal', ack_required INTEGER NOT NULL DEFAULT 0, created_ts INTEGER NOT NULL, attachments TEXT NOT NULL DEFAULT '[]')",
            &[],
        ).expect("create messages table");
        conn.execute_sync(
            "INSERT INTO messages (project_id, sender_id, thread_id, subject, body_md, importance, created_ts) \
             VALUES (1, 1, 't1', 'Hi', 'body', 'urgent', 200)",
            &[],
        )
        .expect("insert message");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS message_recipients (message_id INTEGER NOT NULL, agent_id INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'to', read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id))",
            &[],
        ).expect("create message_recipients table");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind) VALUES (?, ?, ?)",
            &[
                Value::BigInt(1),
                Value::BigInt(1),
                Value::Text("to".to_string()),
            ],
        )
        .expect("insert recipient");

        conn.execute_sync(
            "CREATE TABLE IF NOT EXISTS agent_links (id INTEGER PRIMARY KEY AUTOINCREMENT, a_project_id INTEGER NOT NULL, a_agent_id INTEGER NOT NULL, b_project_id INTEGER NOT NULL, b_agent_id INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', reason TEXT NOT NULL DEFAULT '', created_ts INTEGER NOT NULL, updated_ts INTEGER NOT NULL, expires_ts INTEGER, UNIQUE(a_project_id, a_agent_id, b_project_id, b_agent_id))",
            &[],
        ).expect("create agent_links table");

        // Now run migrations — v4 should create indexes on existing tables.
        let applied = block_on({
            let conn = &conn;
            move |cx| async move {
                migrate_to_latest_base(&cx, conn)
                    .await
                    .into_result()
                    .unwrap()
            }
        });

        // v4 indexes should be among applied migrations.
        assert!(
            applied.iter().any(|id| id == "v4_idx_mr_agent_ack"),
            "v4_idx_mr_agent_ack should be applied: {applied:?}"
        );
        // Verify representative queries over indexed columns still work.
        let rows = conn
            .query_sync(
                "SELECT agent_id FROM message_recipients WHERE agent_id = 1 AND ack_ts IS NULL",
                &[],
            )
            .expect("query using idx_mr_agent_ack");
        assert_eq!(rows.len(), 1);

        let rows = conn
            .query_sync("SELECT id FROM messages", &[])
            .expect("query over messages");
        assert_eq!(rows.len(), 1);

        let rows = conn
            .query_sync(
                "SELECT id FROM messages WHERE importance = ?",
                &[Value::Text("urgent".to_string())],
            )
            .expect("query using idx_msg_project_importance_created");
        assert_eq!(rows.len(), 1);
    }

    // NOTE: v5_fts_porter_stemming_and_prefix removed — FTS5 decommissioned
    // in Search V3 cutover (br-2tnl.8.4).  Tantivy handles stemming/prefix.

    // NOTE: v7_fts_agents_and_projects_backfill_and_triggers_work removed —
    // identity FTS tables and triggers dropped by v11 migrations (br-2tnl.8.4).
    // Tantivy handles full-text search for agents and projects now.

    #[test]
    fn schema_migrations_include_tool_metrics_snapshot_table() {
        let ids: std::collections::HashSet<String> =
            schema_migrations().into_iter().map(|m| m.id).collect();
        assert!(ids.contains("v9_create_tool_metrics_snapshots"));
        assert!(ids.contains("v9_idx_tool_metrics_snapshots_tool_ts"));
        assert!(ids.contains("v9_idx_tool_metrics_snapshots_collected_ts"));
    }

    #[test]
    fn corrupted_migrations_table_yields_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("migrations_corrupt.db");
        let conn =
            DbConn::open_file(db_path.display().to_string()).expect("open sqlite connection");

        // Create a tracking table with the right name but wrong schema.
        conn.execute_sync(
            &format!("CREATE TABLE {MIGRATIONS_TABLE_NAME} (id INTEGER PRIMARY KEY)"),
            &[],
        )
        .expect("create corrupted migrations table");

        let outcome = block_on({
            let conn = &conn;
            move |cx| async move { migrate_to_latest(&cx, conn).await }
        });
        assert!(outcome.is_err(), "corrupted migrations table should error");
    }

    // ── br-3h13.17.3: SQL schema extraction tests (JadeCave) ──────────

    #[test]
    fn extract_ident_create_table() {
        let result = extract_ident_after_keyword(
            "CREATE TABLE IF NOT EXISTS foo (id INT)",
            "create table if not exists ",
        );
        assert_eq!(result, Some("foo".to_string()));
    }

    #[test]
    fn extract_ident_create_index() {
        let result = extract_ident_after_keyword(
            "CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages (ts)",
            "create index if not exists ",
        );
        assert_eq!(result, Some("idx_messages_ts".to_string()));
    }

    #[test]
    fn extract_ident_create_trigger() {
        let result = extract_ident_after_keyword(
            "CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN ... END;",
            "create trigger if not exists ",
        );
        assert_eq!(result, Some("messages_ai".to_string()));
    }

    #[test]
    fn extract_ident_create_virtual_table() {
        let result = extract_ident_after_keyword(
            "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5(subject, body_md)",
            "create virtual table if not exists ",
        );
        assert_eq!(result, Some("fts_messages".to_string()));
    }

    #[test]
    fn extract_ident_keyword_not_found() {
        let result =
            extract_ident_after_keyword("SELECT * FROM foo", "create table if not exists ");
        assert_eq!(result, None);
    }

    #[test]
    fn extract_ident_empty_sql() {
        assert_eq!(extract_ident_after_keyword("", "create table "), None);
    }

    #[test]
    fn extract_ident_keyword_at_end() {
        // Keyword found but nothing after it
        let result = extract_ident_after_keyword(
            "CREATE TABLE IF NOT EXISTS ",
            "create table if not exists ",
        );
        assert_eq!(result, None);
    }

    #[test]
    fn extract_ident_case_insensitive() {
        let result = extract_ident_after_keyword(
            "create table if not exists MyTable (id INT)",
            "create table if not exists ",
        );
        assert_eq!(result, Some("MyTable".to_string()));
    }

    #[test]
    fn extract_ident_multiple_spaces() {
        let result = extract_ident_after_keyword(
            "CREATE TABLE IF NOT EXISTS    spaced_table  (id INT)",
            "create table if not exists ",
        );
        assert_eq!(result, Some("spaced_table".to_string()));
    }

    #[test]
    fn extract_ident_underscore_name() {
        let result = extract_ident_after_keyword(
            "CREATE TABLE IF NOT EXISTS _private_table (id INT)",
            "create table if not exists ",
        );
        assert_eq!(result, Some("_private_table".to_string()));
    }

    #[test]
    fn extract_trigger_statements_single() {
        let sql = "CREATE TRIGGER IF NOT EXISTS trg_ai AFTER INSERT ON t BEGIN SELECT 1; END;";
        let stmts = extract_trigger_statements(sql);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].contains("trg_ai"));
    }

    #[test]
    fn extract_trigger_statements_multiple() {
        let sql = "\
            CREATE TRIGGER IF NOT EXISTS trg_ai AFTER INSERT ON t BEGIN SELECT 1; END;\n\
            CREATE TRIGGER IF NOT EXISTS trg_ad AFTER DELETE ON t BEGIN SELECT 2; END;";
        let stmts = extract_trigger_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("trg_ai"));
        assert!(stmts[1].contains("trg_ad"));
    }

    #[test]
    fn extract_trigger_statements_empty() {
        assert_eq!(extract_trigger_statements(""), [] as [&str; 0]);
    }

    #[test]
    fn extract_trigger_statements_no_triggers() {
        let sql = "CREATE TABLE foo (id INT); CREATE INDEX idx ON foo (id);";
        assert_eq!(extract_trigger_statements(sql), [] as [&str; 0]);
    }

    #[test]
    fn extract_trigger_statements_mixed_with_non_trigger() {
        let sql = "\
            CREATE TABLE foo (id INT);\n\
            CREATE TRIGGER IF NOT EXISTS trg_ai AFTER INSERT ON foo BEGIN INSERT INTO bar VALUES (NEW.id); END;\n\
            CREATE INDEX idx ON foo (id);";
        let stmts = extract_trigger_statements(sql);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].starts_with("CREATE TRIGGER"));
    }

    #[test]
    fn derive_migration_id_table() {
        let result = derive_migration_id_and_description(
            "CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY)",
        );
        assert_eq!(
            result,
            Some((
                "v1_create_table_messages".to_string(),
                "create table messages".to_string()
            ))
        );
    }

    #[test]
    fn derive_migration_id_index() {
        let result = derive_migration_id_and_description(
            "CREATE INDEX IF NOT EXISTS idx_ts ON messages (ts)",
        );
        assert_eq!(
            result,
            Some((
                "v1_create_index_idx_ts".to_string(),
                "create index idx_ts".to_string()
            ))
        );
    }

    #[test]
    fn derive_migration_id_unknown_returns_none() {
        assert_eq!(derive_migration_id_and_description("SELECT 1"), None);
        assert_eq!(derive_migration_id_and_description(""), None);
    }

    // ── br-3h13.17.3 addendum: additional edge case (RubyPrairie) ──────

    #[test]
    fn extract_ident_stops_at_parenthesis() {
        // No space between identifier and parenthesis
        let sql = "CREATE TABLE IF NOT EXISTS tbl(id INT)";
        assert_eq!(
            extract_ident_after_keyword(sql, "create table if not exists "),
            Some("tbl".into())
        );
    }
}
