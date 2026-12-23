//! MCP Resources for MCP Agent Mail
//!
//! Resources provide read-only access to project data:
//! - Configuration resources
//! - Identity resources
//! - Tooling resources
//! - Project resources
//! - Message & thread resources
//! - View resources
//! - File reservation resources

use fastmcp::McpErrorCode;
use fastmcp::prelude::*;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbError, iso_to_micros, micros_to_iso};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{
    tool_cluster,
    tool_util::{
        db_error_to_mcp_error, db_outcome_to_mcp_result, ensure_request_live,
        parse_attachment_metadata_json, parse_recipients_json_value,
    },
};

#[cfg(test)]
use crate::tool_util::get_db_pool;

fn split_param_and_query(input: &str) -> (String, HashMap<String, String>) {
    if let Some((base, query)) = input.split_once('?') {
        (percent_decode_path_component(base), parse_query(query))
    } else {
        (percent_decode_path_component(input), HashMap::new())
    }
}

/// Parse a boolean query parameter, accepting the same truthy values as Python:
/// `"1"`, `"true"`, `"t"`, `"yes"`, `"y"` (case-insensitive, whitespace-trimmed).
fn parse_bool_param(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "t" | "yes" | "y"
    )
}

/// Maximum number of rows a resource endpoint will return.
const RESOURCE_LIMIT_MAX: usize = 10_000;
/// Default number of rows when no `limit` query parameter is supplied.
const RESOURCE_LIMIT_DEFAULT: usize = 20;
/// Largest supported offset for resource pagination.  Keeping this bounded
/// avoids turning an untrusted URI into a pathological SQLite scan.
const RESOURCE_OFFSET_MAX: usize = 1_000_000;
/// Reservation entries require per-pattern activity enrichment, so their
/// resource page is intentionally much smaller than generic list resources.
const FILE_RESERVATION_RESOURCE_LIMIT_MAX: usize = 250;

/// Parse the `limit` query parameter from a resource URI.
///
/// Returns [`RESOURCE_LIMIT_DEFAULT`] when the key is absent, unparseable,
/// zero, or negative.  Positive values are clamped to
/// `[1, RESOURCE_LIMIT_MAX]`.
fn parse_resource_limit(query: &HashMap<String, String>) -> usize {
    query
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .map_or(RESOURCE_LIMIT_DEFAULT, |v| {
            if v <= 0 {
                RESOURCE_LIMIT_DEFAULT
            } else {
                usize::try_from(v).map_or(RESOURCE_LIMIT_MAX, |u| u.min(RESOURCE_LIMIT_MAX))
            }
        })
}

/// Parse the optional zero-based `offset` for resource pagination.
///
/// Missing, malformed, and negative offsets fall back to the first page;
/// positive offsets are clamped to a deliberately finite scan window.
fn parse_resource_offset(query: &HashMap<String, String>) -> usize {
    query
        .get("offset")
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
        .min(RESOURCE_OFFSET_MAX)
}

fn parse_resource_since_ts(query: &HashMap<String, String>) -> McpResult<Option<i64>> {
    match query.get("since_ts") {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => iso_to_micros(raw).map(Some).ok_or_else(|| {
            McpError::new(
                McpErrorCode::InvalidParams,
                format!("Invalid since_ts value: {raw}"),
            )
        }),
    }
}

fn resource_sync_db_error_to_mcp_error(message: String) -> McpError {
    let db_error = if mcp_agent_mail_db::is_lock_error(&message) {
        DbError::ResourceBusy(message)
    } else {
        DbError::Sqlite(message)
    };
    db_error_to_mcp_error(db_error)
}

fn resource_project_not_found_error() -> McpError {
    McpError::new(McpErrorCode::InvalidParams, "Project not found")
}

fn is_missing_projects_table_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no such table") && lower.contains("projects")
}

#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ResourceReconcileInventory {
    projects: usize,
    agents: usize,
    messages: usize,
    max_message_id: i64,
    project_identities: std::collections::BTreeSet<mcp_agent_mail_db::MailboxProjectIdentity>,
}

#[cfg(test)]
fn query_resource_db_inventory(
    conn: &mcp_agent_mail_db::DbConn,
) -> Result<ResourceReconcileInventory, String> {
    let present = conn
        .query_sync(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            &[],
        )
        .map_err(|err| err.to_string())?
        .into_iter()
        .filter_map(|row| row.get_named::<String>("name").ok())
        .collect::<std::collections::BTreeSet<_>>();

    let query_count = |sql: &str, alias: &str| -> Result<usize, String> {
        let rows = conn.query_sync(sql, &[]).map_err(|err| err.to_string())?;
        let Some(row) = rows.first() else {
            return Err(format!(
                "no rows returned from resource inventory query for {alias}"
            ));
        };
        Ok(row
            .get_named::<i64>(alias)
            .ok()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0))
    };

    let projects = if present.contains("projects") {
        query_count(
            "SELECT COUNT(*) AS project_count FROM projects",
            "project_count",
        )?
    } else {
        0
    };
    let agents = if present.contains("agents") {
        query_count("SELECT COUNT(*) AS agent_count FROM agents", "agent_count")?
    } else {
        0
    };
    let (messages, max_message_id) = if present.contains("messages") {
        let rows = conn
            .query_sync(mcp_agent_mail_db::pool::MESSAGE_COUNT_AND_NEWEST_SQL, &[])
            .map_err(|err| err.to_string())?;
        let Some(row) = rows.first() else {
            return Err("no rows returned from resource message inventory query".to_string());
        };
        (
            row.get_named::<i64>("message_count")
                .ok()
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0),
            row.get_named::<i64>("max_id").unwrap_or(0),
        )
    } else {
        (0, 0)
    };
    let project_identities = if present.contains("projects") {
        mcp_agent_mail_db::collect_db_project_identities(conn).map_err(|err| err.to_string())?
    } else {
        std::collections::BTreeSet::new()
    };

    Ok(ResourceReconcileInventory {
        projects,
        agents,
        messages,
        max_message_id,
        project_identities,
    })
}

#[cfg(test)]
fn resource_archive_is_ahead(
    storage_root: &Path,
    sqlite_path: &Path,
    conn: &mcp_agent_mail_db::DbConn,
) -> Result<bool, String> {
    if !crate::tool_util::archive_storage_root_is_authoritative_for_sqlite_path(
        storage_root,
        sqlite_path,
    ) {
        return Ok(false);
    }

    let archive = crate::tool_util::read_archive_inventory(storage_root);
    if archive.projects == 0 && archive.agents == 0 && archive.unique_message_ids == 0 {
        return Ok(false);
    }

    let db_inventory = query_resource_db_inventory(conn)?;
    let archive_message_count = archive.unique_message_ids;
    let archive_max_id = archive.latest_message_id.unwrap_or(0);
    let missing_archive_projects = mcp_agent_mail_db::archive_missing_project_identities(
        &archive,
        &db_inventory.project_identities,
    );

    let archive_metadata_ahead = mcp_agent_mail_db::pool::archive_metadata_advantage_is_decisive(
        archive.projects,
        archive.agents,
        archive_message_count,
        archive.latest_message_id,
        db_inventory.projects,
        db_inventory.agents,
        db_inventory.messages,
        db_inventory.max_message_id,
        &missing_archive_projects,
    );

    Ok(archive_message_count > db_inventory.messages
        || archive_max_id > db_inventory.max_message_id
        || archive_metadata_ahead)
}

struct ResourceReadPool {
    pool: mcp_agent_mail_db::DbPool,
    _snapshot: Option<Arc<crate::archive_read::SharedSnapshot>>,
}

impl ResourceReadPool {
    const fn live(pool: mcp_agent_mail_db::DbPool) -> Self {
        Self {
            pool,
            _snapshot: None,
        }
    }

    #[cfg(test)]
    fn snapshot(snapshot: Arc<crate::archive_read::SharedSnapshot>) -> Self {
        Self {
            pool: snapshot.pool(),
            _snapshot: Some(snapshot),
        }
    }
}

impl std::ops::Deref for ResourceReadPool {
    type Target = mcp_agent_mail_db::DbPool;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

#[cfg(test)]
fn open_resource_read_pool(
    cx: &asupersync::Cx,
) -> Result<Option<ResourceReadPool>, crate::archive_read::AcquireError> {
    if cx.is_cancel_requested() {
        return Err(crate::archive_read::AcquireError::Cancelled);
    }
    let config = Config::from_env();
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url) {
        return Ok(None);
    }

    let sqlite_path = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&config.database_url)
        .map_err(|error| crate::archive_read::AcquireError::Failed(error.to_string()))?
        .canonical_path;
    if sqlite_path == ":memory:" {
        return Ok(None);
    }

    let resolved_path = PathBuf::from(&sqlite_path);
    if !crate::tool_util::archive_storage_root_is_authoritative_for_sqlite_path(
        &config.storage_root,
        &resolved_path,
    ) {
        return Ok(None);
    }
    crate::archive_read::acquire_if_needed(
        &config.storage_root,
        &resolved_path,
        &config.database_url,
        cx,
    )
    .map(|snapshot| snapshot.map(ResourceReadPool::snapshot))
}

fn open_live_resource_read_pool() -> McpResult<ResourceReadPool> {
    let config = Config::from_env();
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url) {
        return crate::tool_util::get_live_read_db_pool().map(ResourceReadPool::live);
    }

    let resolved = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&config.database_url)
        .map_err(|err| resource_sync_db_error_to_mcp_error(err.to_string()))?;
    let resolved_path = PathBuf::from(&resolved.canonical_path);
    if !resolved_path.exists() {
        // A live DB that never existed AND an archive with no durable state
        // is an EMPTY mailbox, not a database failure: serve lookups from an
        // empty in-memory schema so each resource reports its own natural
        // not-found (e.g. "Project not found") instead of a generic
        // DATABASE_ERROR. Resource reads must never create the live file.
        if resource_live_database_missing_without_archive_state() {
            let empty = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig {
                database_url: "sqlite:///:memory:".to_string(),
                min_connections: 1,
                max_connections: 1,
                run_migrations: false,
                warmup_connections: 0,
                ..Default::default()
            })
            .map_err(|err| resource_sync_db_error_to_mcp_error(err.to_string()))?;
            return Ok(ResourceReadPool::live(empty));
        }
        return Err(resource_sync_db_error_to_mcp_error(format!(
            "resource read-only sqlite source not found: {}",
            resolved_path.display()
        )));
    }

    let mut pool_config = crate::tool_util::live_read_pool_config(&config);
    // Resource handlers are read surfaces. They may inspect an existing live
    // mailbox, but must not perform startup migrations or archive reconciliation.
    pool_config.database_url =
        if resolved.used_absolute_fallback || Path::new(&resolved.canonical_path).is_absolute() {
            mcp_agent_mail_core::disk::sqlite_url_from_path(&resolved_path)
        } else {
            config.database_url
        };
    // Shared across resource reads: a per-read pool leaked one live-mailbox
    // descriptor per read wherever the engine cannot reuse it (GH#333).
    mcp_agent_mail_db::get_or_create_live_query_only_pool(&pool_config)
        .map(ResourceReadPool::live)
        .map_err(|err| resource_sync_db_error_to_mcp_error(err.to_string()))
}

fn resource_live_database_missing_without_archive_state() -> bool {
    let config = Config::from_env();
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&config.database_url) {
        return false;
    }

    let Ok(resolved) = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&config.database_url)
    else {
        return false;
    };
    let resolved_path = PathBuf::from(&resolved.canonical_path);
    if !crate::tool_util::archive_storage_root_is_authoritative_for_sqlite_path(
        &config.storage_root,
        &resolved_path,
    ) {
        return !resolved_path.exists();
    }

    let archive = crate::tool_util::read_archive_inventory(&config.storage_root);
    // An unreadable authoritative archive is unknown, not an empty mailbox.
    !resolved_path.exists()
        && archive.parse_errors == 0
        && !crate::tool_util::read_archive_inventory_has_state(&archive)
}

// Intentionally async despite containing no awaits: this is the resource
// handlers' pool contract and every caller awaits it. Resource reads always
// use the existing live query-only lane; they never acquire the archive-read
// gate or wait behind an archive/write coalescer.
#[allow(clippy::unused_async)]
async fn get_resource_db_pool(cx: &asupersync::Cx) -> McpResult<ResourceReadPool> {
    if cx.is_cancel_requested() {
        return Err(McpError::request_cancelled());
    }
    open_live_resource_read_pool()
}

async fn acquire_resource_conn(
    cx: &asupersync::Cx,
    pool: &mcp_agent_mail_db::DbPool,
) -> McpResult<impl std::ops::Deref<Target = mcp_agent_mail_db::DbConn>> {
    match pool.acquire(cx).await {
        Outcome::Ok(conn) => Ok(conn),
        Outcome::Err(err) => Err(db_error_to_mcp_error(DbError::Pool(err.to_string()))),
        Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
        Outcome::Panicked(panic) => Err(McpError::internal_error(format!(
            "Internal panic: {}",
            panic.message()
        ))),
    }
}

fn parse_attachment_metadata(input: &str) -> Vec<serde_json::Value> {
    parse_attachment_metadata_json(input)
}

fn parse_recipients_json(input: &str) -> Value {
    parse_recipients_json_value(input)
}

fn recipient_names(recipients: &Value, key: &str) -> Vec<String> {
    recipients
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

const fn redacted_bcc_recipients() -> Vec<String> {
    // These resources are project-scoped rather than caller-scoped, so they
    // cannot safely determine when BCC visibility is allowed.
    Vec::new()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = percent_decode_query_component(key);
        let value = percent_decode_query_component(value);
        params.insert(key, value);
    }
    params
}

/// The `?{query}` aliases of the static tooling/config resources document a
/// single parameter, `format`, and only `json` is produced. Refuse anything
/// else instead of silently discarding it, so a caller who passes
/// `?project=` or `?format=yaml` learns the parameter did nothing.
/// The metrics aliases have always accepted `?window=<seconds>` alongside
/// `format=json`. The counters are cumulative since process start, so a
/// window cannot be applied; instead of dropping the parameter silently the
/// response reports it back with `window_applied: false`.
fn metrics_query_window(resource: &str, query: &str) -> McpResult<Option<u64>> {
    let params = parse_query(query);
    let mut window = None;
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    for key in keys {
        let value = params[key].as_str();
        match key.as_str() {
            "format" if value.is_empty() || value.eq_ignore_ascii_case("json") => {}
            "format" => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!("{resource}: unsupported format {value:?}; only json is available"),
                ));
            }
            "window" => {
                window = Some(value.trim().parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                    McpError::new(
                        McpErrorCode::InvalidParams,
                        format!("{resource}: window must be a positive integer number of seconds, got {value:?}"),
                    )
                })?);
            }
            other => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "{resource} does not accept query parameter {other:?}; supported: window, format"
                    ),
                ));
            }
        }
    }
    Ok(window)
}

fn annotate_unapplied_metrics_window(raw: &str, window_seconds: Option<u64>) -> McpResult<String> {
    let Some(window_seconds) = window_seconds else {
        return Ok(raw.to_string());
    };
    let mut value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "window_seconds".to_string(),
            serde_json::json!(window_seconds),
        );
        object.insert("window_applied".to_string(), serde_json::json!(false));
        object.insert(
            "window_note".to_string(),
            serde_json::json!(
                "counters are cumulative since process start; windowed metrics are not implemented, use resource://tooling/recent/<window_seconds> for recent calls"
            ),
        );
    }
    serde_json::to_string(&value)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

fn reject_unsupported_query(resource: &str, query: &str) -> McpResult<()> {
    let params = parse_query(query);
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    for key in keys {
        let value = params[key].as_str();
        match key.as_str() {
            "format" if value.is_empty() || value.eq_ignore_ascii_case("json") => {}
            "format" => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!("{resource}: unsupported format {value:?}; only json is available"),
                ));
            }
            other => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "{resource} does not accept query parameter {other:?}; only format=json is supported"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn percent_decode_path_component(input: &str) -> String {
    percent_decode_component(input, false)
}

fn percent_decode_query_component(input: &str) -> String {
    percent_decode_component(input, true)
}

fn percent_decode_component(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = bytes[i + 1];
                let lo = bytes[i + 2];
                let hex = [hi, lo];
                if let Ok(hex_str) = std::str::from_utf8(&hex)
                    && let Ok(value) = u8::from_str_radix(hex_str, 16)
                {
                    out.push(value);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn workspace_root_from(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let cargo_toml = dir.join("Cargo.toml");
        if !cargo_toml.exists() {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&cargo_toml)
            && content.contains("[workspace]")
        {
            return Some(dir.to_path_buf());
        }
    }
    None
}

fn tool_filter_allows(config: &Config, tool_name: &str) -> bool {
    tool_cluster(tool_name).is_some_and(|cluster| config.should_expose_tool(tool_name, cluster))
}

/// Every caller reads mail as this agent. Apply the same session identity
/// restriction here so alternate mailbox views cannot bypass inbox admission.
async fn resolve_resource_agent(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_id: i64,
    agent_name: &str,
) -> McpResult<mcp_agent_mail_db::AgentRow> {
    let agent_name_norm = mcp_agent_mail_core::models::normalize_agent_name(agent_name)
        .unwrap_or_else(|| agent_name.to_string());

    let conn = acquire_resource_conn(ctx.cx(), pool).await?;
    let rows = conn
        .query_sync(
            "SELECT id FROM agents \
             WHERE project_id = ? AND name = ? COLLATE NOCASE \
             ORDER BY id ASC LIMIT 2",
            &[
                mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id),
                mcp_agent_mail_db::sqlmodel::Value::Text(agent_name_norm.clone()),
            ],
        )
        .map_err(|err| resource_sync_db_error_to_mcp_error(err.to_string()))?;

    if rows.len() > 1 {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!(
                "Ambiguous agent name '{agent_name_norm}' in project {project_id}; run `am migrate` to deduplicate legacy case-duplicate rows"
            ),
        ));
    }

    let Some(agent_id) = rows.first().and_then(|row| row.get_named::<i64>("id").ok()) else {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Agent not found",
        ));
    };

    // Release the name lookup before acquiring the fresh row, including for
    // one-slot pools. Cached identity may predate a rename or reused row ID.
    drop(conn);
    match mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), pool, agent_id).await {
        Outcome::Ok(agent) => {
            if agent.project_id != project_id || !agent.name.eq_ignore_ascii_case(&agent_name_norm)
            {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    "Agent identity changed during resource resolution",
                ));
            }
            crate::session_identity::authorize_actor(ctx, &agent, false, "read mail")?;
            Ok(agent)
        }
        Outcome::Err(err) => Err(db_error_to_mcp_error(err)),
        Outcome::Cancelled(_) => Err(McpError::request_cancelled()),
        Outcome::Panicked(p) => Err(McpError::internal_error(format!(
            "Internal panic: {}",
            p.message()
        ))),
    }
}

async fn resolve_existing_resource_project(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project_key: &str,
) -> McpResult<mcp_agent_mail_db::ProjectRow> {
    let project_key = project_key.trim();
    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let conn = acquire_resource_conn(ctx.cx(), pool).await?;
    let sql = "\
        SELECT id, slug, human_key, created_at \
          FROM projects \
         WHERE slug = ? COLLATE NOCASE OR human_key = ? \
         ORDER BY CASE \
                    WHEN slug = ? THEN 0 \
                    WHEN slug = ? COLLATE NOCASE THEN 1 \
                    ELSE 2 \
                  END, id \
         LIMIT 1";
    let params = [
        mcp_agent_mail_db::sqlmodel::Value::Text(project_key.to_string()),
        mcp_agent_mail_db::sqlmodel::Value::Text(project_key.to_string()),
        mcp_agent_mail_db::sqlmodel::Value::Text(project_key.to_string()),
        mcp_agent_mail_db::sqlmodel::Value::Text(project_key.to_string()),
    ];
    let rows = conn.query_sync(sql, &params).map_err(|err| {
        let message = err.to_string();
        if is_missing_projects_table_error(&message) {
            resource_project_not_found_error()
        } else {
            resource_sync_db_error_to_mcp_error(message)
        }
    })?;

    let Some(row) = rows.first() else {
        return Err(resource_project_not_found_error());
    };
    decode_resource_project_row(row)
}

fn decode_resource_project_row(
    row: &mcp_agent_mail_db::sqlmodel::Row,
) -> McpResult<mcp_agent_mail_db::ProjectRow> {
    let slug = row
        .get_named::<String>("slug")
        .map_err(|err| McpError::internal_error(format!("Malformed project row: {err}")))?;
    let human_key = row
        .get_named::<String>("human_key")
        .map_err(|err| McpError::internal_error(format!("Malformed project row: {err}")))?;
    let created_at = row
        .get_named::<i64>("created_at")
        .map_err(|err| McpError::internal_error(format!("Malformed project row: {err}")))?;

    Ok(mcp_agent_mail_db::ProjectRow {
        id: row.get_named::<i64>("id").ok(),
        slug,
        human_key,
        created_at,
    })
}

/// Resolve a working directory without the Git identity discovery used when
/// registering projects. Resource reads must not create worktree markers.
fn resource_project_ancestor_paths(project_key: &str) -> McpResult<Vec<String>> {
    if project_key.len() > 32_768
        || project_key.contains('\0')
        || !Path::new(project_key).is_absolute()
    {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "ancestor project resolution requires an absolute path of at most 32768 bytes",
        ));
    }
    let path = mcp_agent_mail_core::resolve_project_path(project_key);
    // Canonicalization can fail for missing paths. Do not let an unresolved
    // `..` make an unrelated directory look like an ancestor, and do not
    // normalize it lexically across a potentially symlinked component.
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "ancestor project resolution cannot resolve parent traversal in this path",
        ));
    }
    let ancestors = path
        .ancestors()
        .take(257)
        .map(|ancestor| ancestor.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if ancestors.len() > 256 {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "ancestor project resolution supports at most 256 path components",
        ));
    }
    Ok(ancestors)
}

async fn resolve_nearest_resource_project(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    ancestor_paths: &[String],
) -> McpResult<mcp_agent_mail_db::ProjectRow> {
    // One fresh query observes all candidate ancestors together. A cached
    // project lookup, slug match, or capped project list cannot establish which
    // registered human key is currently nearest to the working directory.
    let placeholders = vec!["?"; ancestor_paths.len()].join(", ");
    let sql = format!(
        "SELECT id, slug, human_key, created_at FROM projects \
         WHERE human_key IN ({placeholders}) \
         ORDER BY length(human_key) DESC, id LIMIT 2"
    );
    let params = ancestor_paths
        .iter()
        .cloned()
        .map(mcp_agent_mail_db::sqlmodel::Value::Text)
        .collect::<Vec<_>>();
    let conn = acquire_resource_conn(ctx.cx(), pool).await?;
    let rows = conn.query_sync(&sql, &params).map_err(|err| {
        let message = err.to_string();
        if is_missing_projects_table_error(&message) {
            resource_project_not_found_error()
        } else {
            resource_sync_db_error_to_mcp_error(message)
        }
    })?;
    let Some(row) = rows.first() else {
        return Err(resource_project_not_found_error());
    };
    let project = decode_resource_project_row(row)?;
    if let Some(other) = rows.get(1)
        && decode_resource_project_row(other)?.human_key == project.human_key
    {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Nearest project human key is ambiguous",
        ));
    }
    Ok(project)
}

// Float -> int casts saturate, but we treat out-of-range values as invalid timestamps.
// Use numeric literals to avoid clippy cast_precision_loss warnings.
const I64_MIN_F64: f64 = -9_223_372_036_854_775_808.0;
const I64_MAX_F64: f64 = 9_223_372_036_854_775_807.0;

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn ts_f64_to_rfc3339(t: f64) -> Option<String> {
    if !t.is_finite() {
        return None;
    }
    // Use floor decomposition so negative fractional timestamps map correctly.
    // Example: -0.5 => 1969-12-31T23:59:59.5+00:00 (not 1970-01-01T00:00:00.5+00:00).
    let secs_f = t.floor();
    if !(I64_MIN_F64..=I64_MAX_F64).contains(&secs_f) {
        return None;
    }
    let secs = secs_f as i64;
    let nanos = ((t - secs_f) * 1e9).clamp(0.0, 999_999_999.0) as u32;
    chrono::DateTime::from_timestamp(secs, nanos).map(|dt| dt.to_rfc3339())
}

// ============================================================================
// Configuration Resources
// ============================================================================

/// Environment configuration snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentSnapshot {
    pub environment: String,
    pub database_url: String,
    pub storage_root: String,
    #[serde(default)]
    pub project_path_resolution: String,
    #[serde(default)]
    pub inbox_priority_snapshot: String,
    #[serde(default)]
    pub search_recipient_kind: String,
    #[serde(default)]
    pub search_cursor_scope: String,
    #[serde(default)]
    pub timeline_snapshot: String,
    #[serde(default)]
    pub overview_counts: String,
    #[serde(default)]
    pub overview_snapshot: String,
    pub http: HttpSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpSnapshot {
    pub host: String,
    pub port: u16,
    pub path: String,
}

fn redact_database_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://")
        && let Some((_creds, host)) = rest.rsplit_once('@')
    {
        return format!("{scheme}://****@{host}");
    }
    url.to_string()
}

/// Get environment configuration snapshot.
#[resource(
    uri = "resource://config/environment",
    description = "Inspect the server's current environment and HTTP settings.\n\nWhen to use\n-----------\n- Debugging client connection issues (wrong host/port/path).\n- Verifying which environment (dev/stage/prod) the server is running in.\n\nNotes\n-----\n- This surfaces configuration only; it does not perform live health checks.\n\nReturns\n-------\ndict\n    {\n      \"environment\": str,\n      \"database_url\": str,\n      \"http\": { \"host\": str, \"port\": int, \"path\": str }\n    }\n\nExample (JSON-RPC)\n------------------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r1\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://config/environment\"}}\n```"
)]
pub fn config_environment(_ctx: &McpContext) -> McpResult<String> {
    use mcp_agent_mail_core::Config;
    let config = &Config::get();

    let snapshot = EnvironmentSnapshot {
        environment: config.app_environment.to_string(),
        database_url: redact_database_url(&config.database_url),
        storage_root: config.storage_root.to_string_lossy().into_owned(),
        project_path_resolution: "nearest_ancestor_v1".to_string(),
        inbox_priority_snapshot: "priority_v1".to_string(),
        search_recipient_kind: "delivery_v1".to_string(),
        search_cursor_scope:
            mcp_agent_mail_db::search_planner::MessageSearchCursorScope::CAPABILITY.to_string(),
        timeline_snapshot: mcp_agent_mail_db::sync::PROJECT_TIMELINE_CAPABILITY.to_string(),
        overview_counts: mcp_agent_mail_db::overview::OVERVIEW_COUNTS_CAPABILITY.to_string(),
        overview_snapshot: mcp_agent_mail_db::overview::OVERVIEW_SNAPSHOT_CAPABILITY.to_string(),
        http: HttpSnapshot {
            host: config.http_host.clone(),
            port: config.http_port,
            path: config.http_path.clone(),
        },
    };

    serde_json::to_string(&snapshot)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get environment configuration snapshot (query-aware variant).
#[resource(
    uri = "resource://config/environment?{query}",
    description = "Inspect the server's current environment and HTTP settings.\n\nWhen to use\n-----------\n- Debugging client connection issues (wrong host/port/path).\n- Verifying which environment (dev/stage/prod) the server is running in.\n\nNotes\n-----\n- This surfaces configuration only; it does not perform live health checks.\n\nReturns\n-------\ndict\n    {\n      \"environment\": str,\n      \"database_url\": str,\n      \"http\": { \"host\": str, \"port\": int, \"path\": str }\n    }\n\nExample (JSON-RPC)\n------------------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r1\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://config/environment\"}}\n```"
)]
pub fn config_environment_query(ctx: &McpContext, query: String) -> McpResult<String> {
    reject_unsupported_query("resource://config/environment", &query)?;
    config_environment(ctx)
}

// ============================================================================
// Identity Resources
// ============================================================================

/// Get Git identity resolution for a project.
#[resource(
    uri = "resource://identity/{project}",
    description = "Inspect identity resolution for a given project path. Returns the slug actually used,\nthe identity mode in effect, canonical path for the selected mode, and git repo facts."
)]
pub fn identity_project(_ctx: &McpContext, project: String) -> McpResult<String> {
    let (project_ref, _query) = split_param_and_query(&project);
    // Legacy parity: resolve relative refs against current directory first so
    // slug/project_uid are derived from a stable absolute path.
    let resolved_human_key = {
        let path = std::path::PathBuf::from(&project_ref);
        if path.is_absolute() {
            path
        } else {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let base = workspace_root_from(&cwd).unwrap_or(cwd);
            base.join(path)
        }
    };
    let resolved = resolved_human_key.to_string_lossy().to_string();
    let identity = mcp_agent_mail_core::resolve_project_identity(&resolved);

    serde_json::to_string(&identity)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Agent profile summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSummary {
    pub name: String,
    pub program: String,
    pub model: String,
    pub task_description: String,
    pub last_active_ts: String,
    pub contact_policy: String,
}

/// Agent list entry with unread count
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentListEntry {
    pub id: i64,
    pub name: String,
    pub program: String,
    pub model: String,
    pub task_description: String,
    pub inception_ts: Option<String>,
    pub last_active_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<String>,
    pub project_id: i64,
    pub attachments_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_count: Option<i64>,
}

/// Project reference for agents list
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRef {
    pub slug: String,
    pub human_key: String,
}

/// Agents list response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentsListResponse {
    pub project: ProjectRef,
    pub agents: Vec<AgentListEntry>,
    pub retired_agents: Vec<AgentListEntry>,
}

/// List agents in a project.
#[resource(
    uri = "resource://agents/{project_key}",
    description = "List registered agents in a project for agent discovery.\n\nWhen to use\n-----------\n- At the start of a coding session to discover available recipients.\n- Before sending a message or requesting contact.\n- For frequent roster polling, use unread=false to skip message and receipt reads.\n\nParameters\n----------\nproject_key : str\n    Project slug or human key (both work).\nunread : bool\n    Defaults to true. Only literal true or false is accepted. With false, unread_count is omitted from every entry; it is not reported as zero. With true, exact direct and eligible shared unread counts are computed within a bounded scan budget. If that budget is exceeded, the read fails and recommends unread=false.\n\nReturns\n-------\ndict\n    { project: { slug, human_key }, agents: [...], retired_agents: [...] }. Entries include id, name, program, model, task_description, inception_ts, last_active_ts, project_id, attachments_policy, and optional unread_count and retired_at. Canonical identities are returned completely or the read fails; no truncated roster or partial count is returned.\n\nLimits\n------\nAt most 10000 stored project profiles, 64 KiB of text per profile, 4 MiB of profile text in total, and 4 MiB of JSON. These limits also apply with unread=false. Reads observe cancellation and request deadlines between bounded database statements.\n\nExample\n-------\nresource://agents/backend-abc123?unread=false&format=json\n\nNotes\n-----\n- Agent names are NOT the same as your program name or user name.\n- Use the returned names when calling tools like whois(), request_contact(), send_message().\n- Agents in different projects cannot see each other - project isolation is enforced."
)]
pub async fn agents_list(ctx: &McpContext, project_key: String) -> McpResult<String> {
    ensure_request_live(ctx)?;
    let (project_key, query) = split_param_and_query(&project_key);
    // Unread counts remain exact and enabled by default, but discovery-only
    // clients can avoid all message and receipt work explicitly.
    let with_unread = match query.get("unread").map(String::as_str) {
        None | Some("true") => true,
        Some("false") => false,
        Some(_) => return Err(McpError::invalid_params("unread must be true or false")),
    };
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);
    ensure_request_live(ctx)?;

    // Read canonical identity and lifecycle together so discovery agrees with
    // recipient resolution, including imported case-variant identities.
    let agents = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_agent_roster_with_request_liveness(
            ctx.cx(),
            &pool,
            project_id,
            &|| ensure_request_live(ctx).is_ok(),
        )
        .await,
    )?;

    // Direct and eligible shared deliveries must agree with each agent's inbox.
    ensure_request_live(ctx)?;
    let unread_counts = if with_unread {
        let counts = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::project_inbox_unread_counts_with_request_liveness(
                ctx.cx(),
                &pool,
                project_id,
                &|| ensure_request_live(ctx).is_ok(),
            )
            .await,
        )?;
        Some(counts)
    } else {
        None
    };

    let mut active_agents = Vec::new();
    let mut retired_agents = Vec::new();
    for agent in agents {
        ensure_request_live(ctx)?;
        let agent_id = agent.id.unwrap_or(0);
        let retired_at = agent.retired_at.map(micros_to_iso);
        let is_retired = retired_at.is_some();
        let entry = AgentListEntry {
            id: agent_id,
            name: agent.name,
            program: agent.program,
            model: agent.model,
            task_description: agent.task_description,
            inception_ts: Some(micros_to_iso(agent.inception_ts)),
            last_active_ts: Some(micros_to_iso(agent.last_active_ts)),
            retired_at,
            project_id: agent.project_id,
            attachments_policy: agent.attachments_policy,
            unread_count: unread_counts
                .as_ref()
                .map(|counts| *counts.get(&agent_id).unwrap_or(&0)),
        };
        if is_retired {
            retired_agents.push(entry);
        } else {
            active_agents.push(entry);
        }
    }

    let response = AgentsListResponse {
        project: ProjectRef {
            slug: project.slug,
            human_key: project.human_key,
        },
        agents: active_agents,
        retired_agents,
    };

    tracing::debug!("Listing agents in project {}", project_key);

    let json = bounded_roster_json(&response)?;
    ensure_request_live(ctx)?;
    Ok(json)
}

fn bounded_roster_json(value: &impl Serialize) -> McpResult<String> {
    let mut buffer = ResourceJsonBuffer {
        bytes: Vec::new(),
        overflow: false,
        limit: mcp_agent_mail_db::queries::AGENT_ROSTER_MAX_BYTES,
    };
    if let Err(error) = serde_json::to_writer(&mut buffer, value) {
        return Err(if buffer.overflow {
            McpError::invalid_params("complete agent roster exceeds the 4 MiB JSON limit")
        } else {
            McpError::internal_error(format!("agent roster JSON error: {error}"))
        });
    }
    String::from_utf8(buffer.bytes)
        .map_err(|_| McpError::internal_error("agent roster JSON is not UTF-8"))
}

// ============================================================================
// Tooling Resources
// ============================================================================

/// Tool usage example
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUsageExample {
    pub hint: String,
    pub sample: String,
}

/// Tool directory entry (rich format matching Python)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDirectoryEntry {
    pub name: String,
    pub summary: String,
    pub use_when: String,
    pub related: Vec<String>,
    pub expected_frequency: String,
    pub required_capabilities: Vec<String>,
    pub usage_examples: Vec<ToolUsageExample>,
    pub capabilities: Vec<String>,
    pub complexity: String,
}

/// Tool cluster
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCluster {
    pub name: String,
    pub purpose: String,
    pub tools: Vec<ToolDirectoryEntry>,
}

/// Playbook workflow
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playbook {
    pub workflow: String,
    pub sequence: Vec<String>,
}

/// Toon envelope format
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToonEnvelope {
    pub format: String,
    pub data: String,
    pub meta: ToonMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToonMeta {
    pub requested: String,
}

/// Output formats configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputFormats {
    pub default: String,
    pub tool_param: String,
    pub resource_query: String,
    pub values: Vec<String>,
    pub toon_envelope: ToonEnvelope,
}

/// Full tool directory response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDirectory {
    pub generated_at: Option<String>,
    pub metrics_uri: String,
    pub output_formats: OutputFormats,
    pub clusters: Vec<ToolCluster>,
    pub playbooks: Vec<Playbook>,
}

/// Place descriptive entries using the same classification as tool filtering.
///
/// Preserve each section's existing presentation order and append relocated
/// entries. Refuse incomplete or duplicated documentation instead of silently
/// advertising a partial tool inventory.
fn place_directory_tools(clusters: &mut [ToolCluster]) -> McpResult<()> {
    let mut seen = std::collections::BTreeSet::new();
    let mut relocated = Vec::new();
    for cluster in clusters.iter_mut() {
        for tool in std::mem::take(&mut cluster.tools) {
            let spec = crate::tool_spec(&tool.name).ok_or_else(|| {
                McpError::internal_error(format!(
                    "Tool directory has an unknown tool: {}",
                    tool.name
                ))
            })?;
            if !seen.insert(spec.name) {
                return Err(McpError::internal_error(format!(
                    "Tool directory repeats tool: {}",
                    spec.name
                )));
            }
            if spec.directory_section == cluster.name {
                cluster.tools.push(tool);
            } else {
                relocated.push((spec.directory_section, tool));
            }
        }
    }
    for spec in crate::TOOL_SPECS {
        if !seen.contains(spec.name) {
            return Err(McpError::internal_error(format!(
                "Tool directory is missing tool: {}",
                spec.name
            )));
        }
    }
    for (section, tool) in relocated {
        let cluster = clusters
            .iter_mut()
            .find(|cluster| cluster.name == section)
            .ok_or_else(|| {
                McpError::internal_error(format!("Tool directory is missing section: {section}"))
            })?;
        cluster.tools.push(tool);
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn build_tool_directory(config: &Config) -> McpResult<ToolDirectory> {
    let output_formats = OutputFormats {
        default: "json".to_string(),
        tool_param: "format".to_string(),
        resource_query: "format".to_string(),
        values: vec!["json".to_string(), "toon".to_string()],
        toon_envelope: ToonEnvelope {
            format: "toon".to_string(),
            data: "<TOON>".to_string(),
            meta: ToonMeta {
                requested: "toon".to_string(),
            },
        },
    };

    let mut clusters = vec![
        ToolCluster {
            name: "Infrastructure & Workspace Setup".to_string(),
            purpose: "Bootstrap coordination and guardrails before agents begin editing.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "health_check".to_string(),
                    summary: "Report environment and HTTP wiring so orchestrators confirm connectivity.".to_string(),
                    use_when: "Beginning a session or during incident response triage.".to_string(),
                    related: vec!["ensure_project".to_string()],
                    expected_frequency: "Once per agent session or when connectivity is in doubt.".to_string(),
                    required_capabilities: vec!["infrastructure".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Pre-flight".to_string(), sample: "health_check()".to_string() }],
                    capabilities: vec!["infrastructure".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "ensure_project".to_string(),
                    summary: "Ensure project slug, schema, and archive exist for a shared repo identifier.".to_string(),
                    use_when: "First call against a repo or when switching projects.".to_string(),
                    related: vec!["register_agent".to_string(), "file_reservation_paths".to_string()],
                    expected_frequency: "Whenever a new repo/path is encountered.".to_string(),
                    required_capabilities: vec!["infrastructure".to_string(), "storage".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "First action".to_string(), sample: "ensure_project(human_key='/abs/path/backend')".to_string() }],
                    capabilities: vec!["infrastructure".to_string(), "storage".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "install_precommit_guard".to_string(),
                    summary: "Install Git pre-commit hook that enforces advisory file_reservations locally.".to_string(),
                    use_when: "Onboarding a repository into coordinated mode.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "uninstall_precommit_guard".to_string()],
                    expected_frequency: "Infrequent—per repository setup.".to_string(),
                    required_capabilities: vec!["infrastructure".to_string(), "repository".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Onboard".to_string(), sample: "install_precommit_guard(project_key='backend', code_repo_path='/abs/path/repo')".to_string() }],
                    capabilities: vec!["infrastructure".to_string(), "repository".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "uninstall_precommit_guard".to_string(),
                    summary: "Remove the advisory pre-commit hook from a repo.".to_string(),
                    use_when: "Decommissioning or debugging the guard hook.".to_string(),
                    related: vec!["install_precommit_guard".to_string()],
                    expected_frequency: "Rare; only when disabling guard enforcement.".to_string(),
                    required_capabilities: vec!["infrastructure".to_string(), "repository".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Cleanup".to_string(), sample: "uninstall_precommit_guard(code_repo_path='/abs/path/repo')".to_string() }],
                    capabilities: vec!["infrastructure".to_string(), "repository".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Identity & Directory".to_string(),
            purpose: "Register agents, mint unique identities, and inspect directory metadata.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "register_agent".to_string(),
                    summary: "Upsert an agent profile and refresh last_active_ts for a known persona.".to_string(),
                    use_when: "Resuming an identity or updating program/model/task metadata.".to_string(),
                    related: vec!["create_agent_identity".to_string(), "whois".to_string()],
                    expected_frequency: "At the start of each automated work session.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Register privately".to_string(), sample: "register_agent(project_key='/abs/path/backend', program='codex', model='gpt5', return_registration_token=false)".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "create_agent_identity".to_string(),
                    summary: "Always create a new unique agent name (optionally using a sanitized hint).".to_string(),
                    use_when: "Spawning a brand-new helper that should not overwrite existing profiles.".to_string(),
                    related: vec!["register_agent".to_string()],
                    expected_frequency: "When minting fresh, short-lived identities.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "New helper".to_string(), sample: "create_agent_identity(project_key='backend', name_hint='GreenCastle', program='codex', model='gpt5', return_registration_token=false)".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "rotate_agent_token".to_string(),
                    summary: "Replace a bearer credential while preserving the agent profile, history, and sessions.".to_string(),
                    use_when: "Replacing an exposed or aging credential while holding its current value.".to_string(),
                    related: vec!["revoke_agent_token".to_string(), "register_agent".to_string()],
                    expected_frequency: "When a bearer credential needs replacement.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Replace credential".to_string(), sample: "rotate_agent_token(project_key='backend', agent_name='BlueLake', registration_token='<current-token>', return_registration_token=true)".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "revoke_agent_token".to_string(),
                    summary: "Clear a bearer credential without retiring the agent or changing existing sessions.".to_string(),
                    use_when: "Disabling bearer-token access while holding the current credential.".to_string(),
                    related: vec!["rotate_agent_token".to_string(), "register_agent".to_string()],
                    expected_frequency: "When a bearer credential should stop authorizing requests.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Revoke credential".to_string(), sample: "revoke_agent_token(project_key='backend', agent_name='BlueLake', registration_token='<current-token>')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "retire_agent".to_string(),
                    summary: "Temporarily remove an identity from active routing without deleting history.".to_string(),
                    use_when: "Pausing an identity that may resume later.".to_string(),
                    related: vec!["unretire_agent".to_string(), "deregister_agent".to_string()],
                    expected_frequency: "Occasional lifecycle maintenance.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Pause identity".to_string(), sample: "retire_agent(project_key='backend', agent_name='BlueLake', registration_token='<token>')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "unretire_agent".to_string(),
                    summary: "Restore a retired identity to active routing.".to_string(),
                    use_when: "Resuming work with a retired identity.".to_string(),
                    related: vec!["retire_agent".to_string(), "register_agent".to_string()],
                    expected_frequency: "When a retired identity resumes work.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Resume identity".to_string(), sample: "unretire_agent(project_key='backend', agent_name='BlueLake', registration_token='<token>')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "deregister_agent".to_string(),
                    summary: "Permanently remove an identity from active routing while preserving history.".to_string(),
                    use_when: "Ending an agent identity without erasing its audit trail.".to_string(),
                    related: vec!["retire_agent".to_string(), "register_agent".to_string()],
                    expected_frequency: "At the end of short-lived automated sessions.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "End identity".to_string(), sample: "deregister_agent(project_key='backend', agent_name='BlueLake', registration_token='<token>')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "whois".to_string(),
                    summary: "Return enriched profile info plus recent archive commits for an agent.".to_string(),
                    use_when: "Dashboarding, routing coordination messages, or auditing activity.".to_string(),
                    related: vec!["register_agent".to_string()],
                    expected_frequency: "Ad hoc when context about an agent is required.".to_string(),
                    required_capabilities: vec!["audit".to_string(), "identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Directory lookup".to_string(), sample: "whois(project_key='backend', agent_name='BlueLake')".to_string() }],
                    capabilities: vec!["audit".to_string(), "identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "resolve_pane_identity".to_string(),
                    summary: "Resolve the agent name for a tmux pane from the canonical per-pane identity file.".to_string(),
                    use_when: "When a script needs to figure out its own identity without explicitly being passed arguments.".to_string(),
                    related: vec!["register_agent".to_string()],
                    expected_frequency: "Once on script startup.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Self discovery".to_string(), sample: "resolve_pane_identity(project_key='backend')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "cleanup_pane_identities".to_string(),
                    summary: "Remove stale per-pane identity files for tmux panes that no longer exist.".to_string(),
                    use_when: "During system housekeeping or when pane files have accumulated.".to_string(),
                    related: vec!["resolve_pane_identity".to_string()],
                    expected_frequency: "During cleanup cycles.".to_string(),
                    required_capabilities: vec!["identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Garbage collection".to_string(), sample: "cleanup_pane_identities(project_key='backend')".to_string() }],
                    capabilities: vec!["identity".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "list_agents".to_string(),
                    summary: "List all registered agents in a project with name, role, model, task, registration and last-seen timestamps.".to_string(),
                    use_when: "Discovering which agents are active in a project before sending messages or coordinating work.".to_string(),
                    related: vec!["register_agent".to_string(), "whois".to_string()],
                    expected_frequency: "At the start of each session or before sending messages.".to_string(),
                    required_capabilities: vec!["audit".to_string(), "identity".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Discover agents".to_string(), sample: "list_agents(project_key='backend')".to_string() }],
                    capabilities: vec!["audit".to_string(), "identity".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "set_contact_policy".to_string(),
                    summary: "Set inbound contact policy (open, auto, contacts_only, block_all).".to_string(),
                    use_when: "Adjusting how permissive an agent is about unsolicited messages.".to_string(),
                    related: vec!["request_contact".to_string(), "respond_contact".to_string()],
                    expected_frequency: "Occasional configuration change.".to_string(),
                    required_capabilities: vec!["configure".to_string(), "contact".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Restrict inbox".to_string(), sample: "set_contact_policy(project_key='backend', agent_name='BlueLake', policy='contacts_only')".to_string() }],
                    capabilities: vec!["configure".to_string(), "contact".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Messaging Lifecycle".to_string(),
            purpose: "Send, receive, and acknowledge threaded Markdown mail.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "send_message".to_string(),
                    summary: "Deliver a new message with attachments, WebP conversion, and policy enforcement.".to_string(),
                    use_when: "Starting new threads or distributing plans to specific agents across projects.".to_string(),
                    related: vec!["reply_message".to_string(), "request_contact".to_string()],
                    expected_frequency: "Frequent—core write operation.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "write".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "New plan".to_string(), sample: "send_message(project_key='backend', sender_name='GreenCastle', to=['BlueLake'], subject='Plan', body_md='...')".to_string() }],
                    capabilities: vec!["messaging".to_string(), "write".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "reply_message".to_string(),
                    summary: "Reply within an existing thread, inheriting flags and default recipients.".to_string(),
                    use_when: "Continuing discussions or acknowledging decisions.".to_string(),
                    related: vec!["send_message".to_string()],
                    expected_frequency: "Frequent when collaborating inside a thread.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "write".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Thread reply".to_string(), sample: "reply_message(project_key='backend', message_id=42, sender_name='BlueLake', body_md='Got it!')".to_string() }],
                    capabilities: vec!["messaging".to_string(), "write".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "fetch_inbox".to_string(),
                    summary: "Poll recent messages for an agent with filters and record read receipts.".to_string(),
                    use_when: "After each work unit to ingest coordination updates.".to_string(),
                    related: vec!["mark_message_read".to_string(), "acknowledge_message".to_string()],
                    expected_frequency: "Frequent polling in agent loops.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "write".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Poll".to_string(), sample: "fetch_inbox(project_key='backend', agent_name='BlueLake', since_ts='2025-10-24T00:00:00Z')".to_string() }],
                    capabilities: vec!["messaging".to_string(), "write".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "fetch_topic".to_string(),
                    summary: "Fetch all project messages carrying one exact topic tag.".to_string(),
                    use_when: "Reading a topic-scoped workflow across all recipients in a project.".to_string(),
                    related: vec!["fetch_inbox".to_string(), "search_messages".to_string()],
                    expected_frequency: "When resuming or reviewing a topic-scoped coordination stream.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "read".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Read topic".to_string(), sample: "fetch_topic(project_key='backend', topic_name='release.v31')".to_string() }],
                    capabilities: vec!["messaging".to_string(), "read".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "fetch_inbox_events".to_string(),
                    summary: "Read body-free, oldest-first recipient delivery events with a restart-safe cursor.".to_string(),
                    use_when: "Resuming an inbox monitor without replaying or missing prior delivery events.".to_string(),
                    related: vec!["fetch_inbox".to_string(), "acknowledge_message".to_string()],
                    expected_frequency: "Frequent polling by restart-safe monitor loops.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "read".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Resume monitor".to_string(), sample: "fetch_inbox_events(project_key='backend', agent_name='BlueLake', after=41, limit=100)".to_string() }],
                    capabilities: vec!["messaging".to_string(), "read".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "get_message_delivery_receipt".to_string(),
                    summary: "Return message-ID-bound delivery facts: persisted, signaled, and acknowledged per recipient.".to_string(),
                    use_when: "Verifying whether a specific message actually reached each recipient (GH#218) without reading message content.".to_string(),
                    related: vec!["send_message".to_string(), "fetch_inbox_events".to_string()],
                    expected_frequency: "Occasional, when delivery needs proof.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "read".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Verify delivery".to_string(), sample: "get_message_delivery_receipt(project_key='backend', message_id=1482)".to_string() }],
                    capabilities: vec!["messaging".to_string(), "read".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "mark_message_read".to_string(),
                    summary: "Record read_ts for FYI messages without sending acknowledgements.".to_string(),
                    use_when: "Clearing inbox notifications once reviewed.".to_string(),
                    related: vec!["acknowledge_message".to_string()],
                    expected_frequency: "Whenever FYI mail is processed.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "write".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Read receipt".to_string(), sample: "mark_message_read(project_key='backend', agent_name='BlueLake', message_id=42)".to_string() }],
                    capabilities: vec!["messaging".to_string(), "write".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "mark_all_read".to_string(),
                    summary: "Bulk-mark an agent's unread project inbox read in bounded batches (GH#273).".to_string(),
                    use_when: "Clearing a departed agent's backlog or draining aged mail without a browser.".to_string(),
                    related: vec!["mark_message_read".to_string(), "fetch_inbox".to_string()],
                    expected_frequency: "Occasional operator/coordinator cleanup.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "write".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Drain backlog".to_string(), sample: "mark_all_read(project_key='backend', agent_name='BlueLake', older_than_days=7)".to_string() }],
                    capabilities: vec!["messaging".to_string(), "write".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "acknowledge_message".to_string(),
                    summary: "Set read_ts and ack_ts so senders know action items landed.".to_string(),
                    use_when: "Responding to ack_required messages.".to_string(),
                    related: vec!["mark_message_read".to_string()],
                    expected_frequency: "Each time a message requests acknowledgement.".to_string(),
                    required_capabilities: vec!["ack".to_string(), "messaging".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Ack".to_string(), sample: "acknowledge_message(project_key='backend', agent_name='BlueLake', message_id=42)".to_string() }],
                    capabilities: vec!["ack".to_string(), "messaging".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Contact Governance".to_string(),
            purpose: "Manage messaging permissions when policies are not open by default.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "request_contact".to_string(),
                    summary: "Create or refresh a pending AgentLink and notify the target with ack_required intro.".to_string(),
                    use_when: "Requesting permission before messaging another agent.".to_string(),
                    related: vec!["respond_contact".to_string(), "set_contact_policy".to_string()],
                    expected_frequency: "Occasional—when new communication lines are needed.".to_string(),
                    required_capabilities: vec!["contact".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Ask permission".to_string(), sample: "request_contact(project_key='backend', from_agent='OpsBot', to_agent='BlueLake')".to_string() }],
                    capabilities: vec!["contact".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "respond_contact".to_string(),
                    summary: "Approve or block a pending contact request, optionally setting expiry.".to_string(),
                    use_when: "Granting or revoking messaging permissions.".to_string(),
                    related: vec!["request_contact".to_string()],
                    expected_frequency: "As often as requests arrive.".to_string(),
                    required_capabilities: vec!["contact".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Approve".to_string(), sample: "respond_contact(project_key='backend', to_agent='BlueLake', from_agent='OpsBot', accept=True)".to_string() }],
                    capabilities: vec!["contact".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "list_contacts".to_string(),
                    summary: "List outbound contact links, statuses, and expirations for an agent.".to_string(),
                    use_when: "Auditing who an agent may message or rotating expiring approvals.".to_string(),
                    related: vec!["request_contact".to_string(), "respond_contact".to_string()],
                    expected_frequency: "Periodic audits or dashboards.".to_string(),
                    required_capabilities: vec!["audit".to_string(), "contact".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Audit".to_string(), sample: "list_contacts(project_key='backend', agent_name='BlueLake')".to_string() }],
                    capabilities: vec!["audit".to_string(), "contact".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Search & Summaries".to_string(),
            purpose: "Surface signal from large mailboxes and compress long threads.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "search_messages".to_string(),
                    summary: "Run full-text search with structured filters and degraded-mode diagnostics.".to_string(),
                    use_when: "Triage context quickly, then branch on explain/diagnostics when degraded fallback appears.".to_string(),
                    related: vec!["fetch_inbox".to_string(), "summarize_thread".to_string()],
                    expected_frequency: "Regular during investigation phases.".to_string(),
                    required_capabilities: vec!["search".to_string()],
                    usage_examples: vec![
                        ToolUsageExample {
                            hint: "Filtered recency search".to_string(),
                            sample: "search_messages(project_key='backend', query='migration', ranking='recency', sender='BlueLake', importance='high,urgent', date_from='2026-02-01', date_to='2026-02-15', limit=50)".to_string(),
                        },
                        ToolUsageExample {
                            hint: "Explain + diagnostics".to_string(),
                            sample: "search_messages(project_key='backend', query='\"build plan\" AND users', explain=true, limit=20)".to_string(),
                        },
                        ToolUsageExample {
                            hint: "Inline bodies (when fetch_inbox / ReadMcpResourceTool unavailable)".to_string(),
                            sample: "search_messages(project_key='backend', query='deployment plan', include_body_md=true, limit=10)".to_string(),
                        },
                    ],
                    capabilities: vec!["search".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "summarize_thread".to_string(),
                    summary: "Extract participants, key points, and action items for one or more threads.".to_string(),
                    use_when: "Briefing new agents on long discussions, closing loops, or producing digests.".to_string(),
                    related: vec!["search_messages".to_string()],
                    expected_frequency: "When threads exceed quick skim length or at cadence checkpoints.".to_string(),
                    required_capabilities: vec!["search".to_string(), "summarization".to_string()],
                    usage_examples: vec![
                        ToolUsageExample { hint: "Single thread".to_string(), sample: "summarize_thread(project_key='backend', thread_id='TKT-123', include_examples=True)".to_string() },
                        ToolUsageExample { hint: "Multi-thread digest".to_string(), sample: "summarize_thread(project_key='backend', thread_id='TKT-123,UX-42,BUG-99')".to_string() },
                    ],
                    capabilities: vec!["search".to_string(), "summarization".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "File Reservations & Workspace Guardrails".to_string(),
            purpose: "Coordinate file/glob ownership to avoid overwriting concurrent work.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "file_reservation_paths".to_string(),
                    summary: "Issue advisory file_reservations with overlap detection and Git artifacts.".to_string(),
                    use_when: "Before touching high-traffic surfaces or long-lived refactors.".to_string(),
                    related: vec!["release_file_reservations".to_string(), "renew_file_reservations".to_string()],
                    expected_frequency: "Whenever starting work on contested surfaces.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string(), "repository".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Lock file".to_string(), sample: "file_reservation_paths(project_key='backend', agent_name='BlueLake', paths=['src/app.py'], ttl_seconds=7200)".to_string() }],
                    capabilities: vec!["file_reservations".to_string(), "repository".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "check_file_reservation_conflicts".to_string(),
                    summary: "Check paths against active exclusive reservations in one authoritative read-only snapshot.".to_string(),
                    use_when: "Guard-safe pre-edit, pre-commit, or pre-push conflict checks without mutating reservation state.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "release_file_reservations".to_string()],
                    expected_frequency: "Before edits or commits on contested surfaces.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Pre-edit check".to_string(), sample: "check_file_reservation_conflicts(project_key='backend', agent_name='BlueLake', paths=['src/app.py'])".to_string() }],
                    capabilities: vec!["file_reservations".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "release_file_reservations".to_string(),
                    summary: "Release active file_reservations (fully or by subset) and stamp released_ts.".to_string(),
                    use_when: "Finishing work so surfaces become available again.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "renew_file_reservations".to_string()],
                    expected_frequency: "Each time work on a surface completes.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Unlock".to_string(), sample: "release_file_reservations(project_key='backend', agent_name='BlueLake', paths=['src/app.py'])".to_string() }],
                    capabilities: vec!["file_reservations".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "renew_file_reservations".to_string(),
                    summary: "Extend file_reservation expiry windows without allocating new file_reservation IDs.".to_string(),
                    use_when: "Long-running work needs more time but should retain ownership.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "release_file_reservations".to_string()],
                    expected_frequency: "Periodically during multi-hour work items.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Extend".to_string(), sample: "renew_file_reservations(project_key='backend', agent_name='BlueLake', extend_seconds=1800)".to_string() }],
                    capabilities: vec!["file_reservations".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "force_release_file_reservation".to_string(),
                    summary: "Force-release stale reservations after inactivity heuristics and optionally notify prior holders.".to_string(),
                    use_when: "A reservation appears abandoned and is blocking progress.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "release_file_reservations".to_string()],
                    expected_frequency: "Rare; only for stuck reservations.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Recover".to_string(), sample: "force_release_file_reservation(project_key='backend', agent_name='BlueLake', file_reservation_id=101)".to_string() }],
                    capabilities: vec!["file_reservations".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Build Slots".to_string(),
            purpose: "Coordinate exclusive build/CI slots to avoid redundant runs.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "acquire_build_slot".to_string(),
                    summary: "Acquire an exclusive build slot for a project or scope.".to_string(),
                    use_when: "Before starting a heavy build or CI run.".to_string(),
                    related: vec!["renew_build_slot".to_string(), "release_build_slot".to_string()],
                    expected_frequency: "Per build/CI task.".to_string(),
                    required_capabilities: vec!["build".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Acquire".to_string(), sample: "acquire_build_slot(project_key='backend', agent_name='BlueLake')".to_string() }],
                    capabilities: vec!["build".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "renew_build_slot".to_string(),
                    summary: "Extend a build slot lease without re-acquiring.".to_string(),
                    use_when: "Builds run longer than the original TTL.".to_string(),
                    related: vec!["acquire_build_slot".to_string(), "release_build_slot".to_string()],
                    expected_frequency: "As needed for long builds.".to_string(),
                    required_capabilities: vec!["build".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Extend".to_string(), sample: "renew_build_slot(project_key='backend', agent_name='BlueLake', extend_seconds=600)".to_string() }],
                    capabilities: vec!["build".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "release_build_slot".to_string(),
                    summary: "Release a build slot when work is complete.".to_string(),
                    use_when: "After build/CI finishes or is cancelled.".to_string(),
                    related: vec!["acquire_build_slot".to_string(), "renew_build_slot".to_string()],
                    expected_frequency: "At the end of each build/CI run.".to_string(),
                    required_capabilities: vec!["build".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Release".to_string(), sample: "release_build_slot(project_key='backend', agent_name='BlueLake')".to_string() }],
                    capabilities: vec!["build".to_string()],
                    complexity: "low".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Product Bus".to_string(),
            purpose: "Group projects into products and query messages across the product graph.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "ensure_product".to_string(),
                    summary: "Create or fetch a product record by UID or name.".to_string(),
                    use_when: "Establishing a cross-project product grouping.".to_string(),
                    related: vec!["products_link".to_string()],
                    expected_frequency: "Per product setup or migration.".to_string(),
                    required_capabilities: vec!["product".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Create product".to_string(), sample: "ensure_product(product_uid='prod-123', name='Core')".to_string() }],
                    capabilities: vec!["product".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "products_link".to_string(),
                    summary: "Link a product to a project for cross-project views.".to_string(),
                    use_when: "Associating a project with a product.".to_string(),
                    related: vec!["ensure_product".to_string()],
                    expected_frequency: "Occasional; during project onboarding.".to_string(),
                    required_capabilities: vec!["product".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Link".to_string(), sample: "products_link(product_uid='prod-123', project_key='/abs/path/backend')".to_string() }],
                    capabilities: vec!["product".to_string()],
                    complexity: "low".to_string(),
                },
                ToolDirectoryEntry {
                    name: "search_messages_product".to_string(),
                    summary: "Search messages across product-linked projects with filter aliases and diagnostics.".to_string(),
                    use_when: "Cross-repo incident/context search where project-scoped filtering may still be needed.".to_string(),
                    related: vec!["fetch_inbox_product".to_string(), "summarize_thread_product".to_string()],
                    expected_frequency: "Ad hoc during investigation or triage.".to_string(),
                    required_capabilities: vec!["product".to_string(), "search".to_string()],
                    usage_examples: vec![
                        ToolUsageExample {
                            hint: "Product-wide search".to_string(),
                            sample: "search_messages_product(product_key='prod-123', query='outage', sender='BlueLake', importance='high,urgent')".to_string(),
                        },
                        ToolUsageExample {
                            hint: "Scoped inside product".to_string(),
                            sample: "search_messages_product(product_key='prod-123', query='rollback', project_slug='backend', date_from='2026-02-01', date_to='2026-02-15')".to_string(),
                        },
                        ToolUsageExample {
                            hint: "Inline bodies (when fetch_inbox_product / ReadMcpResourceTool unavailable)".to_string(),
                            sample: "search_messages_product(product_key='prod-123', query='deployment plan', include_body_md=true, limit=10)".to_string(),
                        },
                    ],
                    capabilities: vec!["product".to_string(), "search".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "fetch_inbox_product".to_string(),
                    summary: "Fetch inbox messages across all projects linked to a product.".to_string(),
                    use_when: "Aggregating inbox visibility across a product portfolio.".to_string(),
                    related: vec!["search_messages_product".to_string()],
                    expected_frequency: "Ad hoc when monitoring product-wide activity.".to_string(),
                    required_capabilities: vec!["product".to_string(), "messaging".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Inbox".to_string(), sample: "fetch_inbox_product(product_uid='prod-123', agent_name='BlueLake')".to_string() }],
                    capabilities: vec!["product".to_string(), "messaging".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "summarize_thread_product".to_string(),
                    summary: "Summarize a thread across product-linked projects.".to_string(),
                    use_when: "Summarizing multi-project incidents.".to_string(),
                    related: vec!["search_messages_product".to_string()],
                    expected_frequency: "When threads span multiple repos.".to_string(),
                    required_capabilities: vec!["product".to_string(), "summarization".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Summarize".to_string(), sample: "summarize_thread_product(product_uid='prod-123', thread_id='INC-42')".to_string() }],
                    capabilities: vec!["product".to_string(), "summarization".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
        ToolCluster {
            name: "Workflow Macros".to_string(),
            purpose: "Opinionated orchestrations that compose multiple primitives for smaller agents.".to_string(),
            tools: vec![
                ToolDirectoryEntry {
                    name: "macro_start_session".to_string(),
                    summary: "Ensure project, register/update agent, optionally file_reservation surfaces, and return inbox context.".to_string(),
                    use_when: "Kickstarting a focused work session with one call.".to_string(),
                    related: vec!["ensure_project".to_string(), "register_agent".to_string(), "file_reservation_paths".to_string(), "fetch_inbox".to_string()],
                    expected_frequency: "At the beginning of each autonomous session.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string(), "identity".to_string(), "messaging".to_string(), "workflow".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Bootstrap".to_string(), sample: "macro_start_session(human_key='/abs/path/backend', program='codex', model='gpt5', file_reservation_paths=['src/api/*.py'], return_registration_token=false)".to_string() }],
                    capabilities: vec!["file_reservations".to_string(), "identity".to_string(), "messaging".to_string(), "workflow".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "macro_prepare_thread".to_string(),
                    summary: "Register or refresh an agent, summarise a thread, and fetch inbox context in one call.".to_string(),
                    use_when: "Briefing a helper before joining an ongoing discussion.".to_string(),
                    related: vec!["register_agent".to_string(), "summarize_thread".to_string(), "fetch_inbox".to_string()],
                    expected_frequency: "Whenever onboarding a new contributor to an active thread.".to_string(),
                    required_capabilities: vec!["messaging".to_string(), "summarization".to_string(), "workflow".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Join thread".to_string(), sample: "macro_prepare_thread(project_key='backend', thread_id='TKT-123', program='codex', model='gpt5', agent_name='GreenCastle', return_registration_token=false)".to_string() }],
                    capabilities: vec!["messaging".to_string(), "summarization".to_string(), "workflow".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "macro_file_reservation_cycle".to_string(),
                    summary: "FileReservation a set of paths and optionally release them once work is complete.".to_string(),
                    use_when: "Wrapping a focused edit cycle that needs advisory locks.".to_string(),
                    related: vec!["file_reservation_paths".to_string(), "release_file_reservations".to_string(), "renew_file_reservations".to_string()],
                    expected_frequency: "Per guarded work block.".to_string(),
                    required_capabilities: vec!["file_reservations".to_string(), "repository".to_string(), "workflow".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "FileReservation & release".to_string(), sample: "macro_file_reservation_cycle(project_key='backend', agent_name='BlueLake', paths=['src/app.py'], auto_release=true)".to_string() }],
                    capabilities: vec!["file_reservations".to_string(), "repository".to_string(), "workflow".to_string()],
                    complexity: "medium".to_string(),
                },
                ToolDirectoryEntry {
                    name: "macro_contact_handshake".to_string(),
                    summary: "Request contact approval, optionally auto-accept, and send a welcome message.".to_string(),
                    use_when: "Spinning up collaboration between two agents who lack permissions.".to_string(),
                    related: vec!["request_contact".to_string(), "respond_contact".to_string(), "send_message".to_string()],
                    expected_frequency: "When onboarding new agent pairs.".to_string(),
                    required_capabilities: vec!["contact".to_string(), "messaging".to_string(), "workflow".to_string()],
                    usage_examples: vec![ToolUsageExample { hint: "Automated handshake".to_string(), sample: "macro_contact_handshake(project_key='backend', requester='OpsBot', target='BlueLake', auto_accept=true, welcome_subject='Hello', welcome_body='Excited to collaborate!')".to_string() }],
                    capabilities: vec!["contact".to_string(), "messaging".to_string(), "workflow".to_string()],
                    complexity: "medium".to_string(),
                },
            ],
        },
    ];

    place_directory_tools(&mut clusters)?;

    if config.tool_filter.enabled {
        for cluster in &mut clusters {
            cluster.tools.retain_mut(|tool| {
                if !tool_filter_allows(config, &tool.name) {
                    return false;
                }
                tool.related.retain(|name| tool_filter_allows(config, name));
                true
            });
        }
        clusters.retain(|cluster| !cluster.tools.is_empty());
    }

    let mut playbooks = vec![
        Playbook {
            workflow: "Kick off new agent session (macro)".to_string(),
            sequence: vec![
                "health_check".to_string(),
                "macro_start_session".to_string(),
                "summarize_thread".to_string(),
            ],
        },
        Playbook {
            workflow: "Kick off new agent session (manual)".to_string(),
            sequence: vec![
                "health_check".to_string(),
                "ensure_project".to_string(),
                "register_agent".to_string(),
                "fetch_inbox".to_string(),
            ],
        },
        Playbook {
            workflow: "Start focused refactor".to_string(),
            sequence: vec![
                "ensure_project".to_string(),
                "file_reservation_paths".to_string(),
                "send_message".to_string(),
                "fetch_inbox".to_string(),
                "acknowledge_message".to_string(),
            ],
        },
        Playbook {
            workflow: "Join existing discussion".to_string(),
            sequence: vec![
                "macro_prepare_thread".to_string(),
                "reply_message".to_string(),
                "acknowledge_message".to_string(),
            ],
        },
        Playbook {
            workflow: "Manage contact approvals".to_string(),
            sequence: vec![
                "set_contact_policy".to_string(),
                "request_contact".to_string(),
                "respond_contact".to_string(),
                "send_message".to_string(),
            ],
        },
    ];

    if config.tool_filter.enabled {
        // Dropping individual steps could turn a workflow into unsafe advice.
        playbooks.retain(|book| {
            book.sequence
                .iter()
                .all(|name| tool_filter_allows(config, name))
        });
    }

    Ok(ToolDirectory {
        generated_at: None,
        metrics_uri: "resource://tooling/metrics".to_string(),
        output_formats,
        clusters,
        playbooks,
    })
}

/// Get tool directory with cluster/capability metadata.
#[resource(
    uri = "resource://tooling/directory",
    description = "Provide a clustered view of exposed MCP tools to combat option overload.\n\nThe directory groups tools by workflow, outlines primary use cases,\nhighlights nearby alternatives, and shares starter playbooks so agents\ncan focus on the verbs relevant to their immediate task."
)]
pub fn tooling_directory(_ctx: &McpContext) -> McpResult<String> {
    let directory = build_tool_directory(&Config::get())?;

    serde_json::to_string(&directory)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get tool directory with cluster/capability metadata (query-aware variant).
#[resource(
    uri = "resource://tooling/directory?{query}",
    description = "Provide a clustered view of exposed MCP tools to combat option overload.\n\nThe directory groups tools by workflow, outlines primary use cases,\nhighlights nearby alternatives, and shares starter playbooks so agents\ncan focus on the verbs relevant to their immediate task."
)]
pub fn tooling_directory_query(ctx: &McpContext, query: String) -> McpResult<String> {
    reject_unsupported_query("resource://tooling/directory", &query)?;
    tooling_directory(ctx)
}

/// Tool schema shapes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchemaShapes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bcc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub importance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_contact_if_blocked: Option<String>,
}

/// Tool schema aliases
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchemaAliases {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requester: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Vec<String>>,
}

/// Tool schema entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchemaDetails {
    pub required: Vec<String>,
    pub optional: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shapes: Option<ToolSchemaShapes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aliases: Option<ToolSchemaAliases>,
}

/// Tool schemas response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchemasResponse {
    pub generated_at: Option<String>,
    pub global_optional: Vec<String>,
    pub output_formats: OutputFormats,
    pub tools: std::collections::BTreeMap<String, ToolSchemaDetails>,
}

/// Get tool schemas.
#[resource(
    uri = "resource://tooling/schemas",
    description = "Expose JSON-like parameter schemas for tools/macros to prevent drift.\n\nThis is a lightweight, hand-maintained view focusing on the most error-prone\nparameters and accepted aliases to guide clients."
)]
pub fn tooling_schemas(_ctx: &McpContext) -> McpResult<String> {
    let config = &Config::get();
    let output_formats = OutputFormats {
        default: "json".to_string(),
        tool_param: "format".to_string(),
        resource_query: "format".to_string(),
        values: vec!["json".to_string(), "toon".to_string()],
        toon_envelope: ToonEnvelope {
            format: "toon".to_string(),
            data: "<TOON>".to_string(),
            meta: ToonMeta {
                requested: "toon".to_string(),
            },
        },
    };

    let mut tools: std::collections::BTreeMap<String, ToolSchemaDetails> =
        std::collections::BTreeMap::new();

    tools.insert(
        "send_message".to_string(),
        ToolSchemaDetails {
            required: vec![
                "project_key".to_string(),
                "sender_name".to_string(),
                "to".to_string(),
                "subject".to_string(),
                "body_md".to_string(),
            ],
            optional: vec![
                "cc".to_string(),
                "bcc".to_string(),
                "attachment_paths".to_string(),
                "convert_images".to_string(),
                "importance".to_string(),
                "ack_required".to_string(),
                "thread_id".to_string(),
                "auto_contact_if_blocked".to_string(),
            ],
            shapes: Some(ToolSchemaShapes {
                to: Some("list[str]".to_string()),
                cc: Some("list[str] | str".to_string()),
                bcc: Some("list[str] | str".to_string()),
                importance: Some("low|normal|high|urgent".to_string()),
                auto_contact_if_blocked: Some("bool".to_string()),
            }),
            aliases: None,
        },
    );

    tools.insert(
        "macro_contact_handshake".to_string(),
        ToolSchemaDetails {
            required: vec![
                "project_key".to_string(),
                "requester|agent_name".to_string(),
                "target|to_agent".to_string(),
            ],
            optional: vec![
                "reason".to_string(),
                "ttl_seconds".to_string(),
                "auto_accept".to_string(),
                "welcome_subject".to_string(),
                "welcome_body".to_string(),
            ],
            shapes: None,
            aliases: Some(ToolSchemaAliases {
                requester: Some(vec!["agent_name".to_string()]),
                target: Some(vec!["to_agent".to_string()]),
            }),
        },
    );

    if config.tool_filter.enabled {
        tools.retain(|name, _| tool_filter_allows(config, name));
    }

    let response = ToolSchemasResponse {
        generated_at: None,
        global_optional: vec!["format".to_string()],
        output_formats,
        tools,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get tool schemas (query-aware variant).
#[resource(
    uri = "resource://tooling/schemas?{query}",
    description = "Expose JSON-like parameter schemas for tools/macros to prevent drift.\n\nThis is a lightweight, hand-maintained view focusing on the most error-prone\nparameters and accepted aliases to guide clients."
)]
pub fn tooling_schemas_query(ctx: &McpContext, query: String) -> McpResult<String> {
    let params = parse_query(&query);
    let mut cluster: Option<String> = None;
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();
    for key in keys {
        let value = params[key].as_str();
        match key.as_str() {
            "format" if value.is_empty() || value.eq_ignore_ascii_case("json") => {}
            "format" => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "resource://tooling/schemas: unsupported format {value:?}; only json is available"
                    ),
                ));
            }
            "cluster" if !value.trim().is_empty() => cluster = Some(value.trim().to_string()),
            "cluster" => {}
            other => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "resource://tooling/schemas does not accept query parameter {other:?}; supported: cluster, format"
                    ),
                ));
            }
        }
    }
    let raw = tooling_schemas(ctx)?;
    let Some(cluster) = cluster else {
        return Ok(raw);
    };
    let mut known_clusters: Vec<&'static str> =
        crate::TOOL_CLUSTER_MAP.iter().map(|(_, c)| *c).collect();
    known_clusters.sort_unstable();
    known_clusters.dedup();
    if !known_clusters.contains(&cluster.as_str()) {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!(
                "resource://tooling/schemas: unknown cluster {cluster:?}; known clusters: {}",
                known_clusters.join(", ")
            ),
        ));
    }
    let mut response: ToolSchemasResponse = serde_json::from_str(&raw)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
    response
        .tools
        .retain(|name, _| crate::tool_cluster(name) == Some(cluster.as_str()));
    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Tool metrics entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMetricsEntry {
    pub name: String,
    pub calls: u64,
    /// Server-fault errors only (br-315wc).
    pub errors: u64,
    /// Client-side refusals (invalid input, not-found, policy/feature
    /// refusals, idempotency conflicts, cursor misses, auth failures).
    #[serde(default)]
    pub rejections: u64,
    pub cluster: String,
    pub capabilities: Vec<String>,
    pub complexity: String,
    /// Per-tool latency statistics (avg/min/max/p50/p95/p99 in ms). `None`
    /// when the tool has recorded no latency sample. Additive (br-4myjj):
    /// omitted from the JSON when absent, so consumers and fixtures written
    /// before this field existed keep matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<crate::metrics::LatencySnapshot>,
}

/// Tool metrics response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMetricsResponse {
    pub generated_at: Option<String>,
    pub health_level: String,
    pub tools: Vec<ToolMetricsEntry>,
}

/// Get tool usage metrics.
#[resource(
    uri = "resource://tooling/metrics",
    description = "Expose aggregated tool call/error counts for analysis."
)]
pub fn tooling_metrics(_ctx: &McpContext) -> McpResult<String> {
    let config = &Config::get();

    // Use live metrics from the global tracker, showing all known tools.
    let snapshot = crate::metrics::tool_metrics_snapshot_full();

    let mut tools: Vec<ToolMetricsEntry> = snapshot
        .into_iter()
        .map(|e| ToolMetricsEntry {
            name: e.name,
            calls: e.calls,
            errors: e.errors,
            rejections: e.rejections,
            cluster: e.cluster,
            capabilities: e.capabilities,
            complexity: e.complexity,
            latency: e.latency,
        })
        .collect();

    if config.tool_filter.enabled {
        tools.retain(|entry| tool_filter_allows(config, &entry.name));
    }

    let response = ToolMetricsResponse {
        generated_at: None,
        health_level: mcp_agent_mail_core::compute_health_level().to_string(),
        tools,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get tool usage metrics (query-aware variant).
#[resource(
    uri = "resource://tooling/metrics?{query}",
    description = "Expose aggregated tool call/error counts for analysis."
)]
pub fn tooling_metrics_query(ctx: &McpContext, query: String) -> McpResult<String> {
    let window_seconds = metrics_query_window("resource://tooling/metrics", &query)?;
    let raw = tooling_metrics(ctx)?;
    annotate_unapplied_metrics_window(&raw, window_seconds)
}

/// Core system metrics response.
#[derive(Debug, Clone, Serialize)]
pub struct ToolingMetricsCoreResponse {
    pub generated_at: Option<String>,
    pub health_level: String,
    pub metrics: mcp_agent_mail_core::GlobalMetricsSnapshot,
    pub lock_contention: Vec<mcp_agent_mail_core::LockContentionEntry>,
    pub read_cache: ReadCacheMetricsResponse,
}

/// Read-cache telemetry attached to core metrics.
#[derive(Debug, Clone, Serialize)]
pub struct ReadCacheMetricsResponse {
    pub metrics: mcp_agent_mail_db::CacheMetricsSnapshot,
    pub entry_counts: mcp_agent_mail_db::CacheEntryCounts,
}

/// Get core system metrics (HTTP/DB/Storage).
#[resource(
    uri = "resource://tooling/metrics_core",
    description = "Core system metrics (HTTP/DB/Storage)"
)]
pub fn tooling_metrics_core(_ctx: &McpContext) -> McpResult<String> {
    let response = ToolingMetricsCoreResponse {
        generated_at: None,
        health_level: mcp_agent_mail_core::compute_health_level().to_string(),
        metrics: mcp_agent_mail_core::global_metrics().snapshot(),
        lock_contention: mcp_agent_mail_core::lock_contention_snapshot(),
        read_cache: ReadCacheMetricsResponse {
            metrics: mcp_agent_mail_db::cache_metrics().snapshot(),
            entry_counts: mcp_agent_mail_db::read_cache().entry_counts(),
        },
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get core system metrics (query-aware variant).
#[resource(
    uri = "resource://tooling/metrics_core?{query}",
    description = "Core system metrics (HTTP/DB/Storage) (with query)"
)]
pub fn tooling_metrics_core_query(ctx: &McpContext, query: String) -> McpResult<String> {
    let window_seconds = metrics_query_window("resource://tooling/metrics_core", &query)?;
    let raw = tooling_metrics_core(ctx)?;
    annotate_unapplied_metrics_window(&raw, window_seconds)
}

/// Get a comprehensive diagnostic report combining all system health metrics.
///
/// Includes system info, health level, HTTP/DB/storage metrics, per-tool latencies,
/// slow tools, lock contention, and automated recommendations.
#[resource(
    uri = "resource://tooling/diagnostics",
    description = "Comprehensive diagnostic report with health metrics and recommendations"
)]
pub fn tooling_diagnostics(_ctx: &McpContext) -> McpResult<String> {
    // Read counters once so slow tools are a subset of this profile's detail
    // rows even if another request records a call while we build the report.
    let config = Config::get();
    let mut tools_detail = Vec::new();
    let mut slow = Vec::new();
    for entry in crate::metrics::tool_metrics_snapshot() {
        if config.tool_filter.enabled && !tool_filter_allows(&config, &entry.name) {
            continue;
        }
        let is_slow = entry.is_slow();
        let row = serde_json::to_value(entry)
            .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))?;
        if is_slow {
            slow.push(row.clone());
        }
        tools_detail.push(row);
    }

    let report = mcp_agent_mail_core::DiagnosticReport::build(tools_detail, slow);
    Ok(report.to_json())
}

/// Get a comprehensive diagnostic report (query-aware variant).
#[resource(
    uri = "resource://tooling/diagnostics?{query}",
    description = "Comprehensive diagnostic report with health metrics and recommendations (with query)"
)]
pub fn tooling_diagnostics_query(ctx: &McpContext, query: String) -> McpResult<String> {
    reject_unsupported_query("resource://tooling/diagnostics", &query)?;
    tooling_diagnostics(ctx)
}

/// Archive lock info
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveLock {
    pub project_slug: String,
    pub holder: String,
    pub acquired_ts: String,
}

/// Locks summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocksSummary {
    pub total: u64,
    pub active: u64,
    pub stale: u64,
    pub metadata_missing: u64,
}

/// Locks response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocksResponse {
    pub locks: Vec<ArchiveLock>,
    pub summary: LocksSummary,
}

/// Build-slot mutex files retain their inode after unlock and never carry
/// archive-owner metadata. Match only their exact archive-relative location.
fn is_build_slot_coordination_lock(path: &std::path::Path, root: &std::path::Path) -> bool {
    use std::path::Component::Normal;

    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = relative.components();
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ),
        (
            Some(Normal(projects)),
            Some(Normal(_)),
            Some(Normal(slots)),
            Some(Normal(_)),
            Some(Normal(file)),
            None,
        )
            if projects == "projects" && slots == "build_slots" && file == ".slot.lock"
    )
}

/// Recovery publishers retain these flock files after unlocking. They have no
/// archive-owner sidecar, so their presence is not missing lock metadata.
/// Restrict the exception to the two root-level recovery mutex paths; project
/// locks with the same names and other recovery-directory locks stay visible.
fn is_recovery_state_coordination_lock(path: &Path, root: &Path) -> bool {
    use std::path::Component::Normal;

    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = relative.components();
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(Normal(directory)), Some(Normal(file)), None)
            if directory == mcp_agent_mail_db::recovery_state::DIRECTORY
                && (file == ".state.lock" || file == "delivery-cursor.lock")
    )
}

/// Get active archive locks.
#[resource(
    uri = "resource://tooling/locks",
    description = "Return lock metadata from the shared archive storage."
)]
pub fn tooling_locks(_ctx: &McpContext) -> McpResult<String> {
    let config = &mcp_agent_mail_core::Config::get();
    let lock_info = mcp_agent_mail_storage::collect_lock_status(config).unwrap_or_else(|e| {
        tracing::warn!("Failed to collect lock status: {e}");
        serde_json::json!({"archive_root": "", "exists": false, "locks": []})
    });
    serde_json::to_string(&tooling_locks_from_status(&lock_info))
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Classify the storage inventory identically for MCP and local robot navigation.
#[must_use]
pub fn tooling_locks_from_status(lock_info: &serde_json::Value) -> LocksResponse {
    let archive_root = lock_info
        .get("archive_root")
        .and_then(serde_json::Value::as_str);
    let raw_locks: Vec<_> = lock_info
        .get("locks")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|lock| {
            !archive_root
                .zip(lock.get("path").and_then(serde_json::Value::as_str))
                .is_some_and(|(root, path)| {
                    let path = Path::new(path);
                    let root = Path::new(root);
                    is_build_slot_coordination_lock(path, root)
                        || is_recovery_state_coordination_lock(path, root)
                })
        })
        .collect();

    let mut locks: Vec<ArchiveLock> = raw_locks
        .iter()
        .filter_map(|l| {
            // Only include well-formed locks. This keeps output deterministic and
            // avoids "unknown" lock rows when the archive root contains
            // unrelated or partially-written lock files.
            let path = l.get("path").and_then(|v| v.as_str())?;

            // An ancestor of the archive may itself be named "projects".
            let relative = Path::new(path).strip_prefix(archive_root?).ok()?;
            let mut parts = relative.strip_prefix("projects").ok()?.components();
            let std::path::Component::Normal(slug) = parts.next()? else {
                return None;
            };
            if !matches!(parts.next()?, std::path::Component::Normal(_)) {
                return None;
            }
            let project_slug = slug.to_str()?.to_owned();

            let pid = l
                .get("owner")
                .and_then(|o| o.get("pid"))
                .and_then(serde_json::Value::as_u64)?;

            let acquired_ts = l
                .get("owner")
                .and_then(|o| o.get("created_ts"))
                .and_then(serde_json::Value::as_f64)
                .and_then(ts_f64_to_rfc3339)
                .unwrap_or_default();

            Some(ArchiveLock {
                project_slug,
                holder: format!("pid:{pid}"),
                acquired_ts,
            })
        })
        .collect();
    locks.sort_by(|a, b| {
        a.project_slug
            .cmp(&b.project_slug)
            .then(a.holder.cmp(&b.holder))
    });

    let total = locks.len() as u64;

    // Count locks missing owner metadata (filter_map above only keeps those with owner data)
    let total_raw = raw_locks.len() as u64;
    let metadata_missing = total_raw.saturating_sub(total);

    // Count stale locks: PID no longer alive on this host
    let stale = locks
        .iter()
        .filter(|l| {
            l.holder
                .strip_prefix("pid:")
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|pid| {
                    // Check /proc/<pid> on Linux; fall back to conservative (not stale)
                    #[cfg(target_os = "linux")]
                    {
                        !std::path::Path::new(&format!("/proc/{pid}")).exists()
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = pid;
                        false
                    }
                })
        })
        .count() as u64;

    let active = total.saturating_sub(stale);

    LocksResponse {
        locks,
        summary: LocksSummary {
            total,
            active,
            stale,
            metadata_missing,
        },
    }
}

/// Get active archive locks (query-aware variant).
#[resource(
    uri = "resource://tooling/locks?{query}",
    description = "Return lock metadata from the shared archive storage."
)]
pub fn tooling_locks_query(ctx: &McpContext, query: String) -> McpResult<String> {
    reject_unsupported_query("resource://tooling/locks", &query)?;
    tooling_locks(ctx)
}

/// Tooling capabilities snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolingCapabilitiesSnapshot {
    pub agent: String,
    pub project: String,
    pub capabilities: Vec<String>,
    pub generated_at: Option<String>,
}

/// Get tooling capabilities for an agent.
#[resource(
    uri = "resource://tooling/capabilities/{agent}",
    description = "Tooling capabilities for an agent"
)]
pub fn tooling_capabilities(_ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let snapshot = ToolingCapabilitiesSnapshot {
        agent: agent_name,
        project: query.get("project").cloned().unwrap_or_default(),
        capabilities: crate::identity::DEFAULT_AGENT_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        generated_at: None,
    };

    serde_json::to_string(&snapshot)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Recent tool activity entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolingRecentEntry {
    /// RFC 3339 time at which the call finished.
    pub timestamp: Option<String>,
    pub tool: String,
    pub project: String,
    pub agent: String,
    pub cluster: String,
    pub latency_ms: u64,
    pub outcome: crate::metrics::RecentToolCallOutcome,
}

/// Recent tool activity snapshot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolingRecentSnapshot {
    pub generated_at: Option<String>,
    pub window_seconds: u64,
    pub count: usize,
    pub entries: Vec<ToolingRecentEntry>,
}

/// RFC 3339 rendering of a microsecond Unix timestamp, without a lossy
/// float round trip.
fn micros_to_rfc3339(micros: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_micros(micros).map(|dt| dt.to_rfc3339())
}

/// Longest window the recent-activity resource accepts (7 days).
const TOOLING_RECENT_MAX_WINDOW_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Default and hard cap on entries returned per read.
const TOOLING_RECENT_DEFAULT_LIMIT: usize = 100;
const TOOLING_RECENT_MAX_LIMIT: usize = crate::metrics::RECENT_TOOL_CALL_CAPACITY;

/// Get recent tool activity within a time window.
///
/// Reads the server's bounded in-memory ring of finished tool calls (the
/// dispatch wrapper records every call with its `project_key` /
/// `agent_name` arguments). The ring holds the last
/// [`crate::metrics::RECENT_TOOL_CALL_CAPACITY`] calls of this process only;
/// it is not persisted across restarts. Query parameters: `agent` and
/// `project` filter by exact argument value, `limit` caps the entry count
/// (default 100), `format=json` is accepted as a no-op; any other parameter
/// is refused.
#[resource(
    uri = "resource://tooling/recent/{window_seconds}",
    description = "Recent tool activity"
)]
pub fn tooling_recent(_ctx: &McpContext, window_seconds: String) -> McpResult<String> {
    let config = &Config::get();
    let (window_seconds_str, query) = split_param_and_query(&window_seconds);
    let window_seconds: u64 = window_seconds_str
        .trim()
        .parse()
        .ok()
        .filter(|seconds| (1..=TOOLING_RECENT_MAX_WINDOW_SECONDS).contains(seconds))
        .ok_or_else(|| {
            McpError::new(
                McpErrorCode::InvalidParams,
                format!(
                    "resource://tooling/recent/{{window_seconds}}: window_seconds must be an integer between 1 and {TOOLING_RECENT_MAX_WINDOW_SECONDS}, got {window_seconds_str:?}"
                ),
            )
        })?;

    let mut agent = None;
    let mut project = None;
    let mut limit = TOOLING_RECENT_DEFAULT_LIMIT;
    let mut keys: Vec<&String> = query.keys().collect();
    keys.sort();
    for key in keys {
        let value = query[key].as_str();
        match key.as_str() {
            "agent" if !value.trim().is_empty() => agent = Some(value.trim().to_string()),
            "project" if !value.trim().is_empty() => project = Some(value.trim().to_string()),
            "agent" | "project" => {}
            "limit" => {
                limit = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=TOOLING_RECENT_MAX_LIMIT).contains(n))
                    .ok_or_else(|| {
                        McpError::new(
                            McpErrorCode::InvalidParams,
                            format!(
                                "resource://tooling/recent: limit must be an integer between 1 and {TOOLING_RECENT_MAX_LIMIT}, got {value:?}"
                            ),
                        )
                    })?;
            }
            "format" if value.is_empty() || value.eq_ignore_ascii_case("json") => {}
            "format" => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "resource://tooling/recent: unsupported format {value:?}; only json is available"
                    ),
                ));
            }
            other => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!(
                        "resource://tooling/recent does not accept query parameter {other:?}; supported: agent, project, limit, format"
                    ),
                ));
            }
        }
    }

    let now_micros = mcp_agent_mail_core::now_micros();
    let cutoff_micros = now_micros.saturating_sub(
        i64::try_from(window_seconds)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000),
    );
    let entries: Vec<ToolingRecentEntry> = crate::metrics::recent_calls_since(cutoff_micros)
        .into_iter()
        .filter(|call| {
            agent
                .as_deref()
                .is_none_or(|wanted| call.agent.as_deref() == Some(wanted))
        })
        .filter(|call| {
            project
                .as_deref()
                .is_none_or(|wanted| call.project.as_deref() == Some(wanted))
        })
        .filter(|call| !config.tool_filter.enabled || tool_filter_allows(config, &call.tool))
        .take(limit)
        .map(|call| ToolingRecentEntry {
            timestamp: micros_to_rfc3339(call.finished_at_micros),
            cluster: crate::tool_cluster(&call.tool)
                .unwrap_or("unknown")
                .to_string(),
            tool: call.tool,
            project: call.project.unwrap_or_default(),
            agent: call.agent.unwrap_or_default(),
            latency_ms: call.latency_us / 1000,
            outcome: call.outcome,
        })
        .collect();

    let count = entries.len();
    let snapshot = ToolingRecentSnapshot {
        generated_at: micros_to_rfc3339(now_micros),
        window_seconds,
        count,
        entries,
    };

    serde_json::to_string(&snapshot)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

// ============================================================================
// Project Resources
// ============================================================================

/// Project summary (full version with counts)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummaryWithCounts {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
    pub created_at: String,
    pub agent_count: u32,
    pub message_count: u64,
}

/// Project list entry (lightweight)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectListEntry {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ProjectsListQueryOptions {
    limit: Option<usize>,
    contains: Option<String>,
}

fn parse_projects_list_query_options(
    params: &HashMap<String, String>,
) -> McpResult<ProjectsListQueryOptions> {
    if let Some(format) = params.get("format") {
        let normalized = format.trim().to_ascii_lowercase();
        if !normalized.is_empty() && normalized != "json" {
            return Err(McpError::new(
                McpErrorCode::InvalidParams,
                format!("Unsupported projects format '{format}'. Supported values: json"),
            ));
        }
    }

    let limit = params
        .get("limit")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(|raw| {
            raw.parse::<usize>().map_err(|_| {
                McpError::new(
                    McpErrorCode::InvalidParams,
                    format!("Invalid limit '{raw}'. Expected a non-negative integer."),
                )
            })
        })
        .transpose()?;

    let contains = params
        .get("contains")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(str::to_ascii_lowercase);

    Ok(ProjectsListQueryOptions { limit, contains })
}

fn apply_projects_list_query_options(
    mut projects: Vec<ProjectListEntry>,
    options: &ProjectsListQueryOptions,
) -> Vec<ProjectListEntry> {
    if let Some(contains) = options.contains.as_deref() {
        projects.retain(|project| {
            project.slug.to_ascii_lowercase().contains(contains)
                || project.human_key.to_ascii_lowercase().contains(contains)
        });
    }

    if let Some(limit) = options.limit {
        projects.truncate(limit);
    }

    projects
}

/// List all projects.
#[resource(
    uri = "resource://projects",
    description = "List all projects known to the server in creation order.\n\nWhen to use\n-----------\n- Discover available projects when a user provides only an agent name.\n- Build UIs that let operators switch context between projects.\n\nReturns\n-------\nlist[dict]\n    Each: { id, slug, human_key, created_at }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r2\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://projects\"}}\n```"
)]
pub async fn projects_list(ctx: &McpContext) -> McpResult<String> {
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let rows =
        db_outcome_to_mcp_result(mcp_agent_mail_db::queries::list_projects(ctx.cx(), &pool).await)?;

    let projects: Vec<ProjectListEntry> = rows
        .into_iter()
        .take(500) // cap to prevent unbounded response
        .map(|p| ProjectListEntry {
            id: p.id.unwrap_or(0),
            slug: p.slug,
            human_key: p.human_key,
            created_at: Some(micros_to_iso(p.created_at)),
        })
        .collect();

    serde_json::to_string(&projects)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// List all projects (query-aware variant).
#[resource(
    uri = "resource://projects?{query}",
    description = "List all projects known to the server in creation order.\n\nWhen to use\n-----------\n- Discover available projects when a user provides only an agent name.\n- Build UIs that let operators switch context between projects.\n\nReturns\n-------\nlist[dict]\n    Each: { id, slug, human_key, created_at }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r2\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://projects\"}}\n```"
)]
pub async fn projects_list_query(ctx: &McpContext, query: String) -> McpResult<String> {
    let params = parse_query(&query);
    let query_opts = parse_projects_list_query_options(&params)?;
    if let Some(overview) = params.get("overview") {
        if !matches!(overview.as_str(), "counts" | "full")
            || params
                .keys()
                .any(|key| key != "overview" && key != "format")
        {
            return Err(McpError::invalid_params(
                "overview must be counts or full and accepts only format=json; overview always covers the complete mailbox",
            ));
        }
        return overview_resource(ctx, overview == "full").await;
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;
    let rows =
        db_outcome_to_mcp_result(mcp_agent_mail_db::queries::list_projects(ctx.cx(), &pool).await)?;

    let projects = rows
        .into_iter()
        .map(|p| ProjectListEntry {
            id: p.id.unwrap_or(0),
            slug: p.slug,
            human_key: p.human_key,
            created_at: Some(micros_to_iso(p.created_at)),
        })
        .collect();
    let projects = apply_projects_list_query_options(projects, &query_opts);

    serde_json::to_string(&projects)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

async fn overview_resource(ctx: &McpContext, full: bool) -> McpResult<String> {
    ensure_request_live(ctx)?;
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let conn = acquire_resource_conn(ctx.cx(), &pool).await?;
    let json = if full {
        let snapshot =
            db_outcome_to_mcp_result(mcp_agent_mail_db::overview::full_snapshot(ctx.cx(), &*conn))?;
        // The shared collector checked escaped JSON size without allocating
        // it. Serializing this unchanged typed snapshot cannot exceed its cap.
        serde_json::to_string(&snapshot)
    } else {
        let snapshot = db_outcome_to_mcp_result(mcp_agent_mail_db::overview::counts_snapshot(
            ctx.cx(),
            &*conn,
        ))?;
        serde_json::to_string(&snapshot)
    };
    drop(conn);
    ensure_request_live(ctx)?;
    json.map_err(|error| McpError::internal_error(format!("JSON error: {error}")))
}

/// Agent entry for project detail
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectAgentEntry {
    pub id: i64,
    pub name: String,
    pub program: String,
    pub model: String,
    pub task_description: String,
    pub inception_ts: Option<String>,
    pub last_active_ts: Option<String>,
    pub project_id: i64,
    pub attachments_policy: String,
}

/// Project detail with agents
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDetailResponse {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
    pub created_at: Option<String>,
    pub agents: Vec<ProjectAgentEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ProjectPathResolution>,
}

/// Evidence that a project was selected for an implicit working directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectPathResolution {
    pub kind: String,
    pub requested_path: String,
}

const PROJECT_DETAILS_RESOURCE_URI: &str = "resource://project/{slug}";
const PROJECT_DETAILS_RESOURCE_DESCRIPTION: &str = "Fetch a project and its agents by project slug or human key.\n\nWhen to use\n-----------\n- Populate an \"LDAP-like\" directory for agents in tooling UIs.\n- Determine available agent identities and their metadata before addressing mail.\n\nParameters\n----------\nslug : str\n    Project slug (or human key; both resolve to the same target).\n\nReturns\n-------\ndict\n    Project descriptor including { agents: [...] } with agent profiles.\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r3\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://project/backend-abc123\"}}\n```";

/// One project route for both ordinary reads and query-aware resolution.
///
/// Read the original URI so encoded delimiters remain path data until the
/// query is separated. Registering a second query template overlaps this route.
#[derive(Debug, Clone, Copy)]
pub struct ProjectDetailsResource;

impl fastmcp_server::ResourceHandler for ProjectDetailsResource {
    fn definition(&self) -> fastmcp_protocol::Resource {
        fastmcp_protocol::Resource {
            uri: PROJECT_DETAILS_RESOURCE_URI.to_string(),
            name: "project_details".to_string(),
            description: Some(PROJECT_DETAILS_RESOURCE_DESCRIPTION.to_string()),
            mime_type: Some("text/plain".to_string()),
            icon: None,
            version: None,
            tags: Vec::new(),
        }
    }

    fn template(&self) -> Option<fastmcp_protocol::ResourceTemplate> {
        let definition = self.definition();
        Some(fastmcp_protocol::ResourceTemplate {
            uri_template: definition.uri,
            name: definition.name,
            description: definition.description,
            mime_type: definition.mime_type,
            icon: definition.icon,
            version: definition.version,
            tags: definition.tags,
        })
    }

    fn read(&self, _ctx: &McpContext) -> McpResult<Vec<fastmcp_protocol::ResourceContent>> {
        Err(McpError::invalid_params(
            "project resource requires a concrete URI",
        ))
    }

    fn read_async_with_uri<'a>(
        &'a self,
        ctx: &'a McpContext,
        uri: &'a str,
        _params: &'a HashMap<String, String>,
    ) -> fastmcp_server::BoxFuture<
        'a,
        fastmcp_core::McpOutcome<Vec<fastmcp_protocol::ResourceContent>>,
    > {
        Box::pin(async move {
            match project_resource_contents(ctx, uri).await {
                Ok(contents) => fastmcp_core::Outcome::Ok(contents),
                Err(error) => fastmcp_core::Outcome::Err(error),
            }
        })
    }

    fn read_final_async_with_uri<'a>(
        &'a self,
        ctx: &'a McpContext,
        uri: &'a str,
        _params: &'a HashMap<String, String>,
    ) -> fastmcp_server::BoxFuture<
        'a,
        fastmcp_core::McpOutcome<
            fastmcp_protocol::CompleteResult<fastmcp_protocol::FinalReadResourceResult>,
        >,
    > {
        Box::pin(async move {
            match project_resource_contents(ctx, uri)
                .await
                .and_then(fastmcp_server::promote_legacy_resource_contents)
            {
                Ok(contents) => fastmcp_core::Outcome::Ok(contents),
                Err(error) => fastmcp_core::Outcome::Err(error),
            }
        })
    }

    fn read_final_outcome_async_with_uri<'a>(
        &'a self,
        ctx: &'a McpContext,
        uri: &'a str,
        _params: &'a HashMap<String, String>,
    ) -> fastmcp_server::BoxFuture<
        'a,
        fastmcp_core::McpOutcome<
            fastmcp_server::FinalMethodOutcome<fastmcp_protocol::FinalReadResourceResult>,
        >,
    > {
        Box::pin(async move {
            match project_resource_contents(ctx, uri)
                .await
                .and_then(fastmcp_server::promote_legacy_resource_contents)
                .map(fastmcp_server::FinalMethodOutcome::Complete)
            {
                Ok(contents) => fastmcp_core::Outcome::Ok(contents),
                Err(error) => fastmcp_core::Outcome::Err(error),
            }
        })
    }
}

async fn project_resource_contents(
    ctx: &McpContext,
    uri: &str,
) -> McpResult<Vec<fastmcp_protocol::ResourceContent>> {
    let target = uri
        .strip_prefix("resource://project/")
        .ok_or_else(|| McpError::invalid_params("invalid project resource URI"))?;
    let text = project_details(ctx, target.to_string()).await?;
    Ok(vec![fastmcp_protocol::ResourceContent {
        uri: uri.to_string(),
        mime_type: Some("text/plain".to_string()),
        text: Some(text),
        blob: None,
    }])
}

/// Get project details.
pub async fn project_details(ctx: &McpContext, slug: String) -> McpResult<String> {
    let (slug, query) = split_param_and_query(&slug);
    project_details_impl(ctx, slug, query).await
}

/// Resolve a project with query options while preserving the decoded path.
pub async fn project_details_query(
    ctx: &McpContext,
    slug: String,
    query: String,
) -> McpResult<String> {
    // The router splits URI components before percent-decoding them. Parsing
    // the decoded slug again would truncate literal '?' and decode '%' twice.
    project_details_impl(ctx, slug, parse_query(&query)).await
}

async fn project_timeline_resource(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project: &mcp_agent_mail_db::models::ProjectRow,
    since_ts: i64,
    query: &HashMap<String, String>,
) -> McpResult<String> {
    ensure_request_live(ctx)?;
    let conn = acquire_resource_conn(ctx.cx(), pool).await?;
    let snapshot = db_outcome_to_mcp_result(mcp_agent_mail_db::sync::project_timeline_snapshot(
        ctx.cx(),
        &*conn,
        project,
        since_ts,
        query.get("kind").map(String::as_str),
        query.get("source").map(String::as_str),
        &|| !ctx.is_cancelled(),
    ))?;
    drop(conn);
    ensure_request_live(ctx)?;
    let json = serde_json::to_string(&snapshot)
        .map_err(|error| McpError::internal_error(format!("JSON error: {error}")))?;
    if json.len() > mcp_agent_mail_db::sync::PROJECT_TIMELINE_MAX_BYTES {
        return Err(McpError::invalid_params(
            "complete timeline exceeds the 4 MiB JSON limit; narrow --since, --kind, or --source",
        ));
    }
    Ok(json)
}

fn project_flag(query: &HashMap<String, String>, key: &str) -> McpResult<bool> {
    match query.get(key).map(String::as_str) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => Err(McpError::invalid_params(format!(
            "{key} must be true or false"
        ))),
    }
}

fn project_timeline_since(query: &HashMap<String, String>) -> McpResult<Option<i64>> {
    if !project_flag(query, "timeline")? {
        return Ok(None);
    }
    let since = query
        .get("since_ts")
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| {
            McpError::invalid_params("timeline requires since_ts in integer microseconds")
        })?;
    let timeline_kind = query.get("kind").map(String::as_str);
    if timeline_kind.is_some_and(|kind| !matches!(kind, "message" | "reservation" | "agent")) {
        return Err(McpError::invalid_params(
            "timeline kind must be message, reservation, or agent",
        ));
    }
    Ok(Some(since))
}

async fn project_details_impl(
    ctx: &McpContext,
    slug: String,
    query: HashMap<String, String>,
) -> McpResult<String> {
    ensure_request_live(ctx)?;
    let timeline_since = project_timeline_since(&query)?;
    let include_retired = project_flag(&query, "include_retired")?;
    let identity_only = project_flag(&query, "identity_only")?;
    if identity_only && (timeline_since.is_some() || query.contains_key("include_retired")) {
        return Err(McpError::invalid_params(
            "identity_only cannot be combined with timeline or include_retired",
        ));
    }
    // `agent=<name>` narrows the roster to identities with that name (ASCII
    // case-insensitive, as agent names resolve everywhere else). A reader
    // that needs one identity then pays for one row rather than the whole
    // directory, which on a long-lived project exceeds the 4 MiB resource
    // snapshot limit (GH #434). The response keeps the ordinary shape.
    let agent_filter = match query.get("agent").map(|name| name.trim()) {
        None => None,
        Some("") => {
            return Err(McpError::invalid_params("agent must name an agent"));
        }
        Some(_) if identity_only || timeline_since.is_some() => {
            return Err(McpError::invalid_params(
                "agent cannot be combined with identity_only or timeline",
            ));
        }
        Some(name) => Some(name.to_string()),
    };
    let ancestor_paths = match query.get("resolve").map(String::as_str) {
        None | Some("exact") => None,
        Some("ancestors") => Some(resource_project_ancestor_paths(&slug)?),
        Some(_) => {
            return Err(McpError::new(
                McpErrorCode::InvalidParams,
                "resolve must be exact or ancestors",
            ));
        }
    };
    let pool = get_resource_db_pool(ctx.cx()).await?;

    let (project, resolution) = if let Some(paths) = ancestor_paths {
        let project = resolve_nearest_resource_project(ctx, &pool, &paths).await?;
        let resolution = ProjectPathResolution {
            kind: "nearest_ancestor".to_string(),
            requested_path: paths[0].clone(),
        };
        (project, Some(resolution))
    } else {
        (
            resolve_existing_resource_project(ctx, &pool, &slug).await?,
            None,
        )
    };

    let project_id = project.id.unwrap_or(0);

    if let Some(since_ts) = timeline_since {
        return project_timeline_resource(ctx, &pool, &project, since_ts, &query).await;
    }

    // A reservation snapshot already proves the identity of every holder.
    // Preserve the project epoch and path witness without scanning unrelated
    // profiles. Omitting agents distinguishes this from an empty directory.
    if identity_only {
        ensure_request_live(ctx)?;
        let mut identity = serde_json::json!({
            "identity_only": true,
            "id": project_id,
            "slug": project.slug,
            "human_key": project.human_key,
            "created_at": micros_to_iso(project.created_at),
        });
        if let Some(resolution) = resolution {
            identity["resolution"] = serde_json::json!(resolution);
        }
        return bounded_roster_json(&identity);
    }

    // Preserve canonical identity and deregistration rules in both modes.
    // Default discovery advertises active recipients; history readers can
    // explicitly request retired identities without changing their lifecycle.
    ensure_request_live(ctx)?;
    let agents = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_agent_roster_with_request_liveness(
            ctx.cx(),
            &pool,
            project_id,
            &|| ensure_request_live(ctx).is_ok(),
        )
        .await,
    )?;

    let response = ProjectDetailResponse {
        id: project_id,
        slug: project.slug,
        human_key: project.human_key,
        created_at: Some(micros_to_iso(project.created_at)),
        resolution,
        agents: agents
            .into_iter()
            .filter(|agent| include_retired || agent.retired_at.is_none())
            .filter(|agent| {
                agent_filter
                    .as_deref()
                    .is_none_or(|name| agent.name.eq_ignore_ascii_case(name))
            })
            .map(|a| ProjectAgentEntry {
                id: a.id.unwrap_or(0),
                name: a.name,
                program: a.program,
                model: a.model,
                task_description: a.task_description,
                inception_ts: Some(micros_to_iso(a.inception_ts)),
                last_active_ts: Some(micros_to_iso(a.last_active_ts)),
                project_id: a.project_id,
                attachments_policy: a.attachments_policy,
            })
            .collect(),
    };

    tracing::debug!("Getting project details for {}", slug);

    let json = bounded_roster_json(&response)?;
    ensure_request_live(ctx)?;
    Ok(json)
}

/// Product with linked projects
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductDetails {
    pub id: i64,
    pub product_uid: String,
    pub name: String,
    pub created_at: String,
    pub projects: Vec<ProductProjectDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductProjectDetails {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
    pub created_at: String,
}

/// Get product details.
#[resource(
    uri = "resource://product/{key}",
    description = "Inspect product and list linked projects."
)]
pub async fn product_details(ctx: &McpContext, key: String) -> McpResult<String> {
    use mcp_agent_mail_core::Config;

    let config = &Config::get();
    if !config.worktrees_enabled {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Product Bus is disabled. Enable WORKTREES_ENABLED to use this resource.",
        ));
    }

    let (key, _query) = split_param_and_query(&key);
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let product =
        match mcp_agent_mail_db::queries::get_product_by_key(ctx.cx(), &pool, key.trim()).await {
            Outcome::Ok(product) => product,
            Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => {
                return Err(McpError::new(
                    McpErrorCode::InvalidParams,
                    format!("Product '{key}' not found."),
                ));
            }
            other => return Err(db_outcome_to_mcp_result(other).expect_err("non-ok outcome")),
        };

    let product_id = product.id.unwrap_or(0);
    let project_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_product_projects(ctx.cx(), &pool, product_id).await,
    )?;
    let projects = project_rows
        .into_iter()
        .map(|p| ProductProjectDetails {
            id: p.id.unwrap_or(0),
            slug: p.slug,
            human_key: p.human_key,
            created_at: micros_to_iso(p.created_at),
        })
        .collect();

    let out = ProductDetails {
        id: product_id,
        product_uid: product.product_uid,
        name: product.name,
        created_at: micros_to_iso(product.created_at),
        projects,
    };

    serde_json::to_string(&out)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

// ============================================================================
// Message & Thread Resources
// ============================================================================

/// Full message details (matches Python output format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDetails {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub body_md: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

/// Get full message details.
///
/// Opt-in `context=true` returns the versioned,
/// bounded read snapshot used by `am robot message --server`, including
/// acknowledgement counts, sender metadata and neighbouring thread messages.
#[resource(
    uri = "resource://message/{message_id}",
    description = "Read a single message by id within a project.\n\nWhen to use\n-----------\n- Fetch the canonical body/metadata for rendering in a client after list/search.\n- Retrieve attachments and full details for a given message id.\n\nParameters\n----------\nmessage_id : str\n    Numeric id as a string.\nproject : str\n    Project slug or human key (required for disambiguation).\n\nCommon mistakes\n---------------\n- Omitting `project` when a message id might exist in multiple projects.\n\nReturns\n-------\ndict\n    Full message payload including body and sender name.\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r5\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://message/1234?project=/abs/path/backend\"}}\n```"
)]
pub async fn message_details(ctx: &McpContext, message_id: String) -> McpResult<String> {
    let (message_id_str, query) = split_param_and_query(&message_id);
    let msg_id: i64 = message_id_str
        .parse()
        .map_err(|_| McpError::new(McpErrorCode::InvalidParams, "Invalid message ID"))?;

    let project_key = query.get("project").cloned().unwrap_or_default();
    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;
    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;
    let project_id = project.id.unwrap_or(0);

    if query
        .get("context")
        .is_some_and(|value| parse_bool_param(value))
    {
        let snapshot = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::message_context_snapshot(ctx.cx(), &pool, &project, msg_id)
                .await,
        )?;
        return context_snapshot_json(&snapshot);
    }

    // Get message from DB
    let msg = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_message(ctx.cx(), &pool, msg_id).await,
    )?;
    if msg.project_id != project_id {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Message not found",
        ));
    }

    // Get sender name
    let sender_name =
        match mcp_agent_mail_db::queries::get_agent_by_id_fresh(ctx.cx(), &pool, msg.sender_id)
            .await
        {
            Outcome::Ok(agent) => agent.name,
            Outcome::Err(mcp_agent_mail_db::DbError::NotFound { .. }) => {
                format!("[unknown-agent-{}]", msg.sender_id)
            }
            other => return Err(db_outcome_to_mcp_result(other).expect_err("non-ok outcome")),
        };

    let recipients = parse_recipients_json(&msg.recipients_json);
    let to = recipient_names(&recipients, "to");
    let cc = recipient_names(&recipients, "cc");
    let bcc = redacted_bcc_recipients();

    let message = MessageDetails {
        id: msg.id.unwrap_or(0),
        project_id: msg.project_id,
        sender_id: msg.sender_id,
        thread_id: msg.thread_id,
        topic: msg.topic,
        subject: msg.subject,
        body_md: msg.body_md,
        importance: msg.importance,
        ack_required: msg.ack_required != 0,
        created_ts: Some(micros_to_iso(msg.created_ts)),
        attachments: parse_attachment_metadata(&msg.attachments),
        from: sender_name,
        to,
        cc,
        bcc,
    };

    tracing::debug!("Getting message details for {}", msg_id);

    serde_json::to_string(&message)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Thread message entry (matches Python output)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadMessageEntry {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
}

/// Thread details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadDetails {
    pub thread_id: String,
    pub project: String,
    pub limit: usize,
    pub truncated: bool,
    pub messages: Vec<ThreadMessageEntry>,
}

/// Context replies refuse an incomplete or unbounded wire representation.
fn context_snapshot_json(snapshot: &impl Serialize) -> McpResult<String> {
    let json = serde_json::to_string(snapshot).map_err(|error| {
        McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}"))
    })?;
    if json.len() > mcp_agent_mail_db::message_context::MAX_CONTEXT_BYTES {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "complete message context exceeds the 4 MiB response limit; request fewer thread messages or omit bodies",
        ));
    }
    Ok(json)
}

/// Get thread messages.
///
/// Opt-in `context=true` returns a complete, bounded
/// conversation snapshot with newest-window semantics, full-thread participants
/// and receipt counts. It accepts `since_ts` and a displayed limit of 0..=1000;
/// normal resource reads keep their existing oldest-first shape and limits.
#[resource(
    uri = "resource://thread/{thread_id}",
    description = "List messages for a thread within a project.\n\nWhen to use\n-----------\n- Present a conversation view for a given ticket/thread key.\n- Export a thread for summarization or reporting.\n\nParameters\n----------\nthread_id : str\n    Either a string thread key or a numeric message id to seed the thread.\nproject : str\n    Project slug or human key (required).\ninclude_bodies : bool\n    Include message bodies if true (default false).\nlimit : int\n    Max number of messages to return (default 10,000). Selects the newest messages and returns that window in chronological order.\n\nReturns\n-------\ndict\n    { project, thread_id, limit, truncated, messages: [{...}] }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r6\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://thread/TKT-123?project=/abs/path/backend&include_bodies=true\"}}\n```\n\nNumeric seed example (message id as thread seed):\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r6b\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://thread/1234?project=/abs/path/backend\"}}\n```"
)]
pub async fn thread_details(ctx: &McpContext, thread_id: String) -> McpResult<String> {
    let (thread_id_str, query) = split_param_and_query(&thread_id);

    let project_key = query.get("project").cloned().unwrap_or_default();
    let include_bodies = query
        .get("include_bodies")
        .is_some_and(|v| parse_bool_param(v));
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .map_or(RESOURCE_LIMIT_MAX, |value| {
            if value <= 0 {
                RESOURCE_LIMIT_MAX
            } else {
                usize::try_from(value).map_or(RESOURCE_LIMIT_MAX, |u| u.min(RESOURCE_LIMIT_MAX))
            }
        });

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    if query
        .get("context")
        .is_some_and(|value| parse_bool_param(value))
    {
        let limit = query.get("limit").map_or(Ok(200), |value| {
            value.parse::<usize>().map_err(|_| {
                McpError::new(
                    McpErrorCode::InvalidParams,
                    "context limit must be an integer from 0 through 1000",
                )
            })
        })?;
        if limit > mcp_agent_mail_db::message_context::MAX_CONTEXT_MESSAGES {
            return Err(McpError::new(
                McpErrorCode::InvalidParams,
                "context limit must be an integer from 0 through 1000",
            ));
        }
        let since = parse_resource_since_ts(&query)?;
        let snapshot = db_outcome_to_mcp_result(
            mcp_agent_mail_db::queries::thread_context_snapshot(
                ctx.cx(),
                &pool,
                &project,
                &thread_id_str,
                limit,
                since,
                include_bodies,
            )
            .await,
        )?;
        return context_snapshot_json(&snapshot);
    }

    // Get thread messages
    let mut rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_thread_messages(
            ctx.cx(),
            &pool,
            project_id,
            &thread_id_str,
            Some(limit.saturating_add(1)),
        )
        .await,
    )?;
    let truncated = rows.len() > limit;
    if truncated {
        // The query selects the newest rows, then returns them oldest-first.
        // The extra row proves truncation and belongs before the requested
        // window; dropping its tail would hide the newest message instead.
        drop(rows.drain(..rows.len() - limit));
    }

    // Sender names are already materialized by `list_thread_messages`.
    let mut messages: Vec<ThreadMessageEntry> = Vec::with_capacity(rows.len());
    for row in rows {
        let recipients = parse_recipients_json(&row.recipients);
        let to = recipient_names(&recipients, "to");
        let cc = recipient_names(&recipients, "cc");
        let bcc = redacted_bcc_recipients();

        messages.push(ThreadMessageEntry {
            id: row.id,
            project_id: row.project_id,
            sender_id: row.sender_id,
            thread_id: row.thread_id.clone(),
            topic: row.topic.clone(),
            subject: row.subject,
            importance: row.importance,
            ack_required: row.ack_required != 0,
            created_ts: Some(micros_to_iso(row.created_ts)),
            attachments: parse_attachment_metadata(&row.attachments),
            from: row.from,
            to,
            cc,
            bcc,
            body_md: if include_bodies {
                Some(row.body_md)
            } else {
                None
            },
        });
    }

    let thread = ThreadDetails {
        thread_id: thread_id_str.clone(),
        project: project.human_key,
        limit,
        truncated,
        messages,
    };

    tracing::debug!("Getting thread details for {}", thread_id_str);

    serde_json::to_string(&thread)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Commit diff summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffSummary {
    pub excerpt: Vec<String>,
    pub hunks: i64,
}

/// Commit metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitMetadata {
    pub authored_ts: Option<String>,
    pub deletions: i64,
    pub diff_summary: DiffSummary,
    pub hexsha: Option<String>,
    pub insertions: i64,
    pub summary: String,
}

/// Inbox resource message (different from tool's `InboxMessage`)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxResourceMessage {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub from: String,
    pub created_ts: Option<String>,
    pub kind: String,
    /// `"project"` when the message reached this inbox through the project's
    /// shared mailbox (GH#282), exactly as `fetch_inbox` reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_md: Option<String>,
    pub commit: CommitMetadata,
}

/// Inbox resource response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxResourceResponse {
    pub agent: String,
    pub count: usize,
    pub messages: Vec<InboxResourceMessage>,
    pub project: String,
}

fn priority_inbox_bool(query: &HashMap<String, String>, key: &str) -> McpResult<bool> {
    match query.get(key).map(String::as_str) {
        None | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(_) => Err(McpError::new(
            McpErrorCode::InvalidParams,
            format!("priority inbox {key} must be true or false"),
        )),
    }
}

fn priority_inbox_options(
    query: &HashMap<String, String>,
) -> McpResult<mcp_agent_mail_db::sync::InboxPriorityOptions> {
    use mcp_agent_mail_db::sync::{InboxPriorityOptions, MAX_PRIORITY_INBOX_ROWS};

    for key in query.keys() {
        if !matches!(
            key.as_str(),
            "context"
                | "project"
                | "urgent"
                | "ack_overdue"
                | "unread"
                | "all"
                | "limit"
                | "include_bodies"
                | "format"
        ) {
            return Err(McpError::new(
                McpErrorCode::InvalidParams,
                format!("unsupported priority inbox parameter: {key}"),
            ));
        }
    }
    if query.get("format").is_some_and(|format| format != "json") {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "priority inbox format must be json",
        ));
    }
    let limit = query
        .get("limit")
        .map_or(Some(RESOURCE_LIMIT_DEFAULT), |value| {
            value.parse::<usize>().ok()
        });
    let limit = limit
        .filter(|limit| (1..=MAX_PRIORITY_INBOX_ROWS).contains(limit))
        .ok_or_else(|| {
            McpError::new(
                McpErrorCode::InvalidParams,
                "priority inbox limit must be between 1 and 1000",
            )
        })?;
    Ok(InboxPriorityOptions {
        urgent: priority_inbox_bool(query, "urgent")?,
        ack_overdue: priority_inbox_bool(query, "ack_overdue")?,
        unread: priority_inbox_bool(query, "unread")?,
        all: priority_inbox_bool(query, "all")?,
        limit,
        include_bodies: priority_inbox_bool(query, "include_bodies")?,
    })
}

/// The priority response deliberately contains only the identity witness and
/// selected inbox rows. Registration tokens, other recipients and attachments
/// are not part of this read contract.
fn priority_inbox_snapshot_json(
    snapshot: mcp_agent_mail_db::sync::InboxPrioritySnapshot,
    options: mcp_agent_mail_db::sync::InboxPriorityOptions,
) -> McpResult<String> {
    let mut messages = Vec::with_capacity(snapshot.rows.len());
    for row in snapshot.rows {
        let message = row.message;
        if message.id.is_none_or(|id| id <= 0)
            || message.project_id != snapshot.project.id.unwrap_or(0)
            || message.sender_id <= 0
            || row.sender_name.trim().is_empty()
            || !matches!(
                message.importance.as_str(),
                "low" | "normal" | "high" | "urgent"
            )
            || !matches!(message.ack_required, 0 | 1)
            || !matches!(row.kind.as_str(), "to" | "cc" | "bcc" | "project")
        {
            return Err(McpError::internal_error(
                "priority inbox contains invalid message identity or delivery metadata",
            ));
        }
        let mut value = serde_json::json!({
            "id": message.id,
            "project_id": message.project_id,
            "sender_id": message.sender_id,
            "from": row.sender_name,
            "subject": message.subject,
            "thread_id": message.thread_id,
            "topic": message.topic,
            "importance": message.importance,
            "ack_required": message.ack_required != 0,
            "created_ts": micros_to_iso(message.created_ts),
            "read_ts": row.read_ts.map(micros_to_iso),
            "ack_ts": row.ack_ts.map(micros_to_iso),
            "kind": row.kind,
            "via": crate::messaging::inbox_via(&row.kind),
        });
        if options.include_bodies {
            value["body_md"] = Value::String(message.body_md);
        }
        messages.push(value);
    }
    let value = serde_json::json!({
        "schema_version": 1,
        // Complete requested priority top-N, not a claim that the mailbox
        // contains no further messages.
        "complete": true,
        "project": {
            "id": snapshot.project.id,
            "slug": snapshot.project.slug,
            "human_key": snapshot.project.human_key,
            "created_at": micros_to_iso(snapshot.project.created_at),
        },
        "agent": {
            "id": snapshot.agent.id,
            "project_id": snapshot.agent.project_id,
            "name": snapshot.agent.name,
            "inception_ts": micros_to_iso(snapshot.agent.inception_ts),
        },
        "captured_ts": micros_to_iso(snapshot.captured_ts),
        "ack_overdue_before": micros_to_iso(snapshot.ack_overdue_before),
        "urgent": options.urgent,
        "ack_overdue": options.ack_overdue,
        "unread": options.unread,
        "all": options.all,
        "limit": options.limit,
        "include_bodies": options.include_bodies,
        "count": messages.len(),
        "messages": messages,
    });
    let json = serde_json::to_string(&value).map_err(|error| {
        McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}"))
    })?;
    if json.len() > mcp_agent_mail_db::sync::MAX_PRIORITY_INBOX_BYTES {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "priority inbox snapshot exceeds the 4 MiB JSON limit; reduce limit or omit bodies",
        ));
    }
    Ok(json)
}

async fn priority_inbox_resource(
    ctx: &McpContext,
    agent_name: &str,
    query: &HashMap<String, String>,
) -> McpResult<String> {
    let options = priority_inbox_options(query)?;
    let project_key = query
        .get("project")
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| {
            McpError::new(
                McpErrorCode::InvalidParams,
                "project query parameter is required",
            )
        })?;
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let project = resolve_existing_resource_project(ctx, &pool, project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent = resolve_resource_agent(ctx, &pool, project_id, agent_name).await?;
    let conn = acquire_resource_conn(ctx.cx(), &pool).await?;
    let snapshot = mcp_agent_mail_db::sync::priority_inbox_snapshot_from_conn(
        &*conn,
        project_id,
        agent.id.unwrap_or(0),
        options,
    )
    .map_err(db_error_to_mcp_error)?;
    drop(conn);
    if snapshot.project.id != project.id
        || snapshot.project.slug != project.slug
        || snapshot.project.human_key != project.human_key
        || snapshot.project.created_at != project.created_at
        || snapshot.agent.id != agent.id
        || snapshot.agent.project_id != agent.project_id
        || snapshot.agent.name != agent.name
        || snapshot.agent.inception_ts != agent.inception_ts
    {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "Project or agent identity changed during priority inbox resolution",
        ));
    }
    crate::session_identity::authorize_actor(ctx, &snapshot.agent, false, "read mail")?;
    priority_inbox_snapshot_json(snapshot, options)
}

/// Get inbox messages for an agent.
#[allow(clippy::too_many_lines)]
#[resource(
    uri = "resource://inbox/{agent}",
    description = "Read an agent's inbox for a project.\n\nParameters\n----------\nagent : str\n    Agent name.\nproject : str\n    Project slug or human key (required).\nsince_ts : Optional[str]\n    ISO-8601 timestamp string; only messages newer than this are returned.\nurgent_only : bool\n    If true, limits to importance in {high, urgent}.\ninclude_bodies : bool\n    Include message bodies in results (default false).\nlimit : int\n    Maximum number of messages to return (default 20).\n\nReturns\n-------\ndict\n    { project, agent, count, messages: [...] }\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r7\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://inbox/BlueLake?project=/abs/path/backend&limit=10&urgent_only=true\"}}\n```\nIncremental fetch example (using since_ts):\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r7b\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://inbox/BlueLake?project=/abs/path/backend&since_ts=2025-10-23T15:00:00Z\"}}\n```\n\nPriority snapshot (context=true)\n--------------------------------\nWhen config/environment advertises inbox_priority_snapshot=priority_v1, context=true returns schema_version=1 and a complete requested priority top-N from one read-only database snapshot. It includes project and agent identity epochs, captured_ts, the 30-minute ack_overdue_before cutoff, and exact nullable read_ts and ack_ts receipt states. It does not mark messages read, acknowledge them, update activity, or clear notification signals.\nFilter flags accept only true or false, with precedence urgent, ack_overdue, all, unread; when none applies, include unread or unacknowledged ack-required messages. Rows prioritize unread urgent/high, overdue acknowledgements, unread ack-required, other unread, other unacknowledged ack-required, then other read messages; each bucket is newest-first by created_ts and id.\nUse limit=1..1000 (default 20), include_bodies=true to include body_md, and format=json. since_ts and urgent_only are not supported in context mode. Registration tokens, other recipients, and attachments are excluded."
)]
pub async fn inbox(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    if priority_inbox_bool(&query, "context")? {
        return priority_inbox_resource(ctx, &agent_name, &query).await;
    }

    let project_key = query.get("project").cloned().unwrap_or_default();
    let include_bodies = query
        .get("include_bodies")
        .is_some_and(|v| parse_bool_param(v));
    let urgent_only = query
        .get("urgent_only")
        .is_some_and(|v| parse_bool_param(v));
    let since_ts = parse_resource_since_ts(&query)?;
    let limit = parse_resource_limit(&query);

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent = resolve_resource_agent(ctx, &pool, project_id, &agent_name).await?;
    let agent_id = agent.id.unwrap_or(0);
    let agent_name = agent.name;

    // Fetch inbox messages
    let inbox_rows = db_outcome_to_mcp_result(if include_bodies {
        mcp_agent_mail_db::queries::fetch_inbox(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            urgent_only,
            since_ts,
            limit,
        )
        .await
    } else {
        mcp_agent_mail_db::queries::fetch_inbox_metadata(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            urgent_only,
            since_ts,
            limit,
        )
        .await
    })?;

    let messages: Vec<InboxResourceMessage> = inbox_rows
        .into_iter()
        .map(|row| {
            let msg = &row.message;
            let commit_summary = unavailable_commit_summary(
                "received",
                &row.sender_name,
                Some(&agent_name),
                &msg.subject,
            );

            InboxResourceMessage {
                id: msg.id.unwrap_or(0),
                project_id: msg.project_id,
                sender_id: msg.sender_id,
                thread_id: msg.thread_id.clone(),
                topic: msg.topic.clone(),
                subject: msg.subject.clone(),
                importance: msg.importance.clone(),
                ack_required: msg.ack_required != 0,
                from: row.sender_name.clone(),
                created_ts: Some(micros_to_iso(msg.created_ts)),
                kind: row.kind.clone(),
                via: crate::messaging::inbox_via(&row.kind),
                attachments: parse_attachment_metadata(&msg.attachments),
                body_md: if include_bodies {
                    Some(msg.body_md.clone())
                } else {
                    None
                },
                commit: unavailable_inbox_commit_metadata(commit_summary),
            }
        })
        .collect();

    let count = messages.len();

    let response = InboxResourceResponse {
        agent: agent_name.clone(),
        count,
        messages,
        project: project.human_key,
    };

    tracing::debug!(
        "Getting inbox for agent {} in project {}",
        agent_name,
        project_key
    );

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Mailbox commit diff summary
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxDiffSummary {
    pub excerpt: Option<Vec<String>>,
    pub hunks: i64,
}

/// Simple commit metadata (for mailbox resource)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxCommitMetaSimple {
    pub hexsha: Option<String>,
    pub summary: String,
}

/// Full commit metadata (for mailbox-with-commits resource)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxCommitMetaFull {
    pub authored_ts: Option<String>,
    pub deletions: i64,
    pub diff_summary: MailboxDiffSummary,
    pub hexsha: Option<String>,
    pub insertions: i64,
    pub summary: String,
}

/// Mailbox message entry (simple format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxMessageEntrySimple {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub kind: String,
    pub commit: MailboxCommitMetaSimple,
}

/// Mailbox message entry (full commit format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxMessageEntryFull {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub kind: String,
    pub commit: MailboxCommitMetaFull,
}

/// Mailbox response wrapper (simple format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxResponseSimple {
    pub project: String,
    pub agent: String,
    pub count: usize,
    pub messages: Vec<MailboxMessageEntrySimple>,
}

/// Mailbox response wrapper (full commit format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxResponseFull {
    pub project: String,
    pub agent: String,
    pub count: usize,
    pub messages: Vec<MailboxMessageEntryFull>,
}

struct MailboxResourceRequest {
    agent_name: String,
    project_key: String,
    limit: usize,
}

struct ResolvedMailboxResourceRequest {
    project: mcp_agent_mail_db::ProjectRow,
    project_id: i64,
    agent_id: i64,
    agent_name: String,
    limit: usize,
}

struct OutboxLoadOptions<'a> {
    project_id: i64,
    agent_id: i64,
    agent_name: &'a str,
    limit: usize,
    include_bodies: bool,
    since_ts: Option<i64>,
}

fn unavailable_commit_summary(
    direction: &str,
    from: &str,
    counterpart: Option<&str>,
    subject: &str,
) -> String {
    counterpart
        .filter(|value| !value.is_empty())
        .map_or_else(
            || format!("Commit metadata unavailable for {direction} message: {from} | {subject}"),
            |counterpart| {
            format!(
                "Commit metadata unavailable for {direction} message: {from} -> {counterpart} | {subject}"
            )
            },
        )
}

const fn unavailable_inbox_commit_metadata(summary: String) -> CommitMetadata {
    CommitMetadata {
        authored_ts: None,
        deletions: 0,
        diff_summary: DiffSummary {
            excerpt: Vec::new(),
            hunks: 0,
        },
        hexsha: None,
        insertions: 0,
        summary,
    }
}

const fn unavailable_simple_commit_metadata(summary: String) -> MailboxCommitMetaSimple {
    MailboxCommitMetaSimple {
        hexsha: None,
        summary,
    }
}

const fn unavailable_full_commit_metadata(summary: String) -> MailboxCommitMetaFull {
    MailboxCommitMetaFull {
        authored_ts: None,
        deletions: 0,
        diff_summary: MailboxDiffSummary {
            excerpt: None,
            hunks: 0,
        },
        hexsha: None,
        insertions: 0,
        summary,
    }
}

fn parse_mailbox_resource_request(agent: &str) -> McpResult<MailboxResourceRequest> {
    let (agent_name, query) = split_param_and_query(agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    Ok(MailboxResourceRequest {
        agent_name,
        project_key,
        limit: parse_resource_limit(&query),
    })
}

async fn resolve_mailbox_resource_request(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    agent: &str,
) -> McpResult<ResolvedMailboxResourceRequest> {
    let request = parse_mailbox_resource_request(agent)?;
    let project = resolve_existing_resource_project(ctx, pool, &request.project_key).await?;
    let project_id = project.id.unwrap_or(0);
    let agent = resolve_resource_agent(ctx, pool, project_id, &request.agent_name).await?;

    Ok(ResolvedMailboxResourceRequest {
        project,
        project_id,
        agent_id: agent.id.unwrap_or(0),
        agent_name: agent.name,
        limit: request.limit,
    })
}

fn outbox_query(
    options: &OutboxLoadOptions<'_>,
    limit_i64: i64,
) -> (String, Vec<mcp_agent_mail_db::sqlmodel::Value>) {
    use mcp_agent_mail_db::sqlmodel::Value;
    let body_select = if options.include_bodies {
        "m.body_md"
    } else {
        "'' AS body_md"
    };

    // Cross-project mail lives in its destination project while retaining
    // the sender's identity. Scope by that identity's home project, not the
    // message's destination, so an agent can still read its own sent mail.
    // The sender is looked up by key: joined, with this ORDER BY, the pinned
    // engine reads every message in the mailbox (br-nk0bk).
    let mut sql = format!(
        "SELECT m.id, m.project_id, m.sender_id, m.thread_id, m.topic, m.subject, {body_select}, \
                m.importance, m.ack_required, m.created_ts, m.attachments \
         FROM messages m \
         WHERE (SELECT sender.project_id FROM agents sender WHERE sender.id = m.sender_id) = ? \
           AND m.sender_id = ?"
    );
    let mut params = vec![
        Value::BigInt(options.project_id),
        Value::BigInt(options.agent_id),
    ];
    if let Some(since_ts) = options.since_ts {
        sql.push_str(" AND m.created_ts > ?");
        params.push(Value::BigInt(since_ts));
    }
    sql.push_str(" ORDER BY m.created_ts + 0 DESC, m.id DESC LIMIT ?");
    params.push(Value::BigInt(limit_i64));
    (sql, params)
}

fn split_outbox_recipient_lists(
    recip_rows: Vec<mcp_agent_mail_db::sqlmodel::Row>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut to_list: Vec<String> = Vec::with_capacity(4);
    let mut cc_list: Vec<String> = Vec::with_capacity(2);
    let mut bcc_list: Vec<String> = Vec::with_capacity(2);
    for rr in recip_rows {
        let raw_agent_id = rr.get_named::<i64>("raw_agent_id").unwrap_or(0);
        let name = rr
            .get_named::<Option<String>>("name")
            .ok()
            .flatten()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("[unknown-agent-{raw_agent_id}]"));
        let kind: String = rr.get_named("kind").unwrap_or_default();
        match kind.as_str() {
            "cc" => cc_list.push(name),
            "bcc" => bcc_list.push(name),
            _ => to_list.push(name),
        }
    }
    (to_list, cc_list, bcc_list)
}

fn outbox_message_from_row(
    options: &OutboxLoadOptions<'_>,
    row: &mcp_agent_mail_db::sqlmodel::Row,
    to: Vec<String>,
    cc: Vec<String>,
    _bcc: Vec<String>,
) -> OutboxMessageEntry {
    let id: i64 = row.get_as(0).unwrap_or(0);
    let subject: String = row.get_as(5).unwrap_or_default();
    let summary = unavailable_commit_summary(
        "sent",
        options.agent_name,
        to.first().map(String::as_str),
        &subject,
    );

    OutboxMessageEntry {
        id,
        project_id: row.get_as(1).unwrap_or(0),
        sender_id: row.get_as(2).unwrap_or(0),
        thread_id: row.get_as(3).ok(),
        topic: row.get_as(4).ok(),
        subject,
        importance: row.get_as(7).unwrap_or_default(),
        ack_required: row.get_as::<i64>(8).unwrap_or(0) != 0,
        created_ts: Some(micros_to_iso(row.get_as(9).unwrap_or(0))),
        attachments: parse_attachment_metadata(&row.get_as::<String>(10).unwrap_or_default()),
        from: options.agent_name.to_string(),
        body_md: if options.include_bodies {
            row.get_as(6).unwrap_or_default()
        } else {
            String::new()
        },
        to,
        cc,
        bcc: redacted_bcc_recipients(), // Never expose BCC recipients in outbox view
        commit: unavailable_full_commit_metadata(summary),
    }
}

async fn load_outbox_messages(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    options: OutboxLoadOptions<'_>,
) -> McpResult<Vec<OutboxMessageEntry>> {
    use mcp_agent_mail_db::sqlmodel::Value;

    let conn = acquire_resource_conn(ctx.cx(), pool).await?;

    let limit_i64 = i64::try_from(options.limit).unwrap_or(20);
    let (sql, params): (String, Vec<Value>) = outbox_query(&options, limit_i64);

    let start = mcp_agent_mail_db::query_timer();
    let rows = conn.query_sync(&sql, &params);
    mcp_agent_mail_db::record_query(&sql, mcp_agent_mail_db::elapsed_us(start));
    let rows = rows.map_err(|e| resource_sync_db_error_to_mcp_error(e.to_string()))?;

    // Cap at 200 to bound per-message direct-recipient lookups. Shared
    // addresses are validated against each message's actual destination,
    // which can differ from the sender's home project.
    let capped_rows: Vec<_> = rows.into_iter().take(200).collect();
    let mut project_messages: HashMap<i64, Vec<i64>> = HashMap::new();
    for row in &capped_rows {
        let message_id = row
            .get_as(0)
            .map_err(|error| resource_sync_db_error_to_mcp_error(error.to_string()))?;
        let project_id = row
            .get_as(1)
            .map_err(|error| resource_sync_db_error_to_mcp_error(error.to_string()))?;
        project_messages
            .entry(project_id)
            .or_default()
            .push(message_id);
    }
    let mut project_recipients = HashMap::new();
    for (project_id, message_ids) in project_messages {
        project_recipients.extend(
            mcp_agent_mail_db::project_mailbox::project_mailbox_recipients_from_conn(
                &*conn,
                project_id,
                &message_ids,
            )
            .map_err(db_error_to_mcp_error)?,
        );
    }
    let mut messages: Vec<OutboxMessageEntry> = Vec::with_capacity(capped_rows.len());
    for row in capped_rows {
        let id: i64 = row.get_as(0).unwrap_or(0);
        let recip_sql = "SELECT r.agent_id AS raw_agent_id, a.name, r.kind \
                        FROM message_recipients r \
                        LEFT JOIN agents a ON a.id = r.agent_id \
                        WHERE r.message_id = ?";
        let recip_params = [Value::BigInt(id)];
        let recip_start = mcp_agent_mail_db::query_timer();
        let recip_rows = conn.query_sync(recip_sql, &recip_params);
        mcp_agent_mail_db::record_query(recip_sql, mcp_agent_mail_db::elapsed_us(recip_start));
        let recip_rows =
            recip_rows.map_err(|e| resource_sync_db_error_to_mcp_error(e.to_string()))?;
        let (mut to_list, mut cc_list, bcc_list) = split_outbox_recipient_lists(recip_rows);
        if let Some((address, kind)) = project_recipients.remove(&id) {
            if kind == "cc" {
                cc_list.push(address);
            } else {
                to_list.push(address);
            }
        }
        messages.push(outbox_message_from_row(
            &options, &row, to_list, cc_list, bcc_list,
        ));
    }

    Ok(messages)
}

async fn load_mailbox_messages(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    request: &ResolvedMailboxResourceRequest,
) -> McpResult<(
    Vec<mcp_agent_mail_db::queries::InboxRow>,
    Vec<OutboxMessageEntry>,
)> {
    let inbox_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_inbox_metadata(
            ctx.cx(),
            pool,
            request.project_id,
            request.agent_id,
            false,
            None,
            request.limit,
        )
        .await,
    )?;

    let outbox_messages = load_outbox_messages(
        ctx,
        pool,
        OutboxLoadOptions {
            project_id: request.project_id,
            agent_id: request.agent_id,
            agent_name: &request.agent_name,
            limit: request.limit,
            include_bodies: false,
            since_ts: None,
        },
    )
    .await?;

    Ok((inbox_rows, outbox_messages))
}

fn mailbox_created_ts(created_ts: Option<&str>) -> i64 {
    created_ts.and_then(iso_to_micros).unwrap_or(0)
}

fn sort_mailbox_messages<T>(mut messages: Vec<(i64, i64, T)>, limit: usize) -> Vec<T> {
    messages.sort_by(|(left_ts, left_id, _), (right_ts, right_id, _)| {
        right_ts.cmp(left_ts).then_with(|| right_id.cmp(left_id))
    });
    messages
        .into_iter()
        .take(limit)
        .map(|(_, _, message)| message)
        .collect()
}

fn mailbox_simple_messages(
    inbox_rows: Vec<mcp_agent_mail_db::queries::InboxRow>,
    outbox_messages: Vec<OutboxMessageEntry>,
    agent_name: &str,
    limit: usize,
) -> Vec<MailboxMessageEntrySimple> {
    let mut messages: Vec<(i64, i64, MailboxMessageEntrySimple)> = inbox_rows
        .into_iter()
        .map(|row| {
            let msg = row.message;
            let message_id = msg.id.unwrap_or(0);
            let summary = unavailable_commit_summary(
                "received",
                &row.sender_name,
                Some(agent_name),
                &msg.subject,
            );
            (
                msg.created_ts,
                message_id,
                MailboxMessageEntrySimple {
                    id: message_id,
                    project_id: msg.project_id,
                    sender_id: msg.sender_id,
                    thread_id: msg.thread_id,
                    topic: msg.topic,
                    subject: msg.subject,
                    importance: msg.importance,
                    ack_required: msg.ack_required != 0,
                    created_ts: Some(micros_to_iso(msg.created_ts)),
                    attachments: parse_attachment_metadata(&msg.attachments),
                    from: row.sender_name,
                    kind: row.kind,
                    commit: unavailable_simple_commit_metadata(summary),
                },
            )
        })
        .collect();

    messages.extend(outbox_messages.into_iter().map(|row| {
        (
            mailbox_created_ts(row.created_ts.as_deref()),
            row.id,
            MailboxMessageEntrySimple {
                id: row.id,
                project_id: row.project_id,
                sender_id: row.sender_id,
                thread_id: row.thread_id,
                topic: row.topic,
                subject: row.subject,
                importance: row.importance,
                ack_required: row.ack_required,
                created_ts: row.created_ts,
                attachments: row.attachments,
                from: row.from,
                kind: "outbox".to_string(),
                commit: unavailable_simple_commit_metadata(row.commit.summary),
            },
        )
    }));

    sort_mailbox_messages(messages, limit)
}

fn mailbox_full_messages(
    inbox_rows: Vec<mcp_agent_mail_db::queries::InboxRow>,
    outbox_messages: Vec<OutboxMessageEntry>,
    agent_name: &str,
    limit: usize,
) -> Vec<MailboxMessageEntryFull> {
    let mut messages: Vec<(i64, i64, MailboxMessageEntryFull)> = inbox_rows
        .into_iter()
        .map(|row| {
            let msg = row.message;
            let message_id = msg.id.unwrap_or(0);
            let summary = unavailable_commit_summary(
                "received",
                &row.sender_name,
                Some(agent_name),
                &msg.subject,
            );
            (
                msg.created_ts,
                message_id,
                MailboxMessageEntryFull {
                    id: message_id,
                    project_id: msg.project_id,
                    sender_id: msg.sender_id,
                    thread_id: msg.thread_id,
                    topic: msg.topic,
                    subject: msg.subject,
                    importance: msg.importance,
                    ack_required: msg.ack_required != 0,
                    created_ts: Some(micros_to_iso(msg.created_ts)),
                    attachments: parse_attachment_metadata(&msg.attachments),
                    from: row.sender_name,
                    kind: row.kind,
                    commit: unavailable_full_commit_metadata(summary),
                },
            )
        })
        .collect();

    messages.extend(outbox_messages.into_iter().map(|row| {
        (
            mailbox_created_ts(row.created_ts.as_deref()),
            row.id,
            MailboxMessageEntryFull {
                id: row.id,
                project_id: row.project_id,
                sender_id: row.sender_id,
                thread_id: row.thread_id,
                topic: row.topic,
                subject: row.subject,
                importance: row.importance,
                ack_required: row.ack_required,
                created_ts: row.created_ts,
                attachments: row.attachments,
                from: row.from,
                kind: "outbox".to_string(),
                commit: unavailable_full_commit_metadata(row.commit.summary),
            },
        )
    }));

    sort_mailbox_messages(messages, limit)
}

/// Get combined inbox/outbox for an agent.
#[resource(
    uri = "resource://mailbox/{agent}",
    description = "List recent received and sent messages for an agent, including its cross-project sends, with commit metadata fields. The project query identifies the agent's home project; each message retains its destination project_id. When archive commit data is unavailable, the `commit.summary` explicitly says so.\n\nReturns\n-------\ndict\n    { project, agent, count, messages: [{ id, subject, from, created_ts, importance, ack_required, kind, commit: {hexsha, summary} | null }] }"
)]
pub async fn mailbox(ctx: &McpContext, agent: String) -> McpResult<String> {
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let request = resolve_mailbox_resource_request(ctx, &pool, &agent).await?;
    let (inbox_rows, outbox_messages) = load_mailbox_messages(ctx, &pool, &request).await?;
    let messages = mailbox_simple_messages(
        inbox_rows,
        outbox_messages,
        &request.agent_name,
        request.limit,
    );
    let count = messages.len();
    let response = MailboxResponseSimple {
        project: request.project.human_key,
        agent: request.agent_name,
        count,
        messages,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get mailbox with recent commits for an agent.
#[resource(
    uri = "resource://mailbox-with-commits/{agent}",
    description = "List recent received and sent messages for an agent, including its cross-project sends, with commit metadata fields. The project query identifies the agent's home project; each message retains its destination project_id. Includes explicit unavailable markers when no archive commit data is resolved."
)]
pub async fn mailbox_with_commits(ctx: &McpContext, agent: String) -> McpResult<String> {
    let pool = get_resource_db_pool(ctx.cx()).await?;
    let request = resolve_mailbox_resource_request(ctx, &pool, &agent).await?;
    let (inbox_rows, outbox_messages) = load_mailbox_messages(ctx, &pool, &request).await?;
    let messages = mailbox_full_messages(
        inbox_rows,
        outbox_messages,
        &request.agent_name,
        request.limit,
    );
    let count = messages.len();
    let response = MailboxResponseFull {
        project: request.project.human_key,
        agent: request.agent_name,
        count,
        messages,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Outbox message entry (includes `body_md`, to, cc, bcc)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxMessageEntry {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub from: String,
    pub body_md: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub commit: MailboxCommitMetaFull,
}

/// Outbox response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxResponse {
    pub project: String,
    pub agent: String,
    pub count: usize,
    pub messages: Vec<OutboxMessageEntry>,
}

/// Get outbox for an agent.
#[resource(
    uri = "resource://outbox/{agent}",
    description = "List messages sent by the agent with commit metadata fields, including cross-project deliveries. The project query identifies the agent's home project; each message's project_id identifies its destination. When archive commit data is unavailable, the response marks that explicitly instead of fabricating values."
)]
pub async fn outbox(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    let limit = parse_resource_limit(&query);
    let include_bodies = query
        .get("include_bodies")
        .is_some_and(|v| parse_bool_param(v));
    let since_ts = parse_resource_since_ts(&query)?;

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent = resolve_resource_agent(ctx, &pool, project_id, &agent_name).await?;
    let agent_id = agent.id.unwrap_or(0);
    let agent_name = agent.name;

    let messages = load_outbox_messages(
        ctx,
        &pool,
        OutboxLoadOptions {
            project_id,
            agent_id,
            agent_name: &agent_name,
            limit,
            include_bodies,
            since_ts,
        },
    )
    .await?;

    let count = messages.len();
    let response = OutboxResponse {
        project: project.human_key,
        agent: agent_name,
        count,
        messages,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

// ============================================================================
// View Resources
// ============================================================================

/// View message entry (matches Python output format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewMessageEntry {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub kind: String,
}

/// View response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewResponse {
    pub project: String,
    pub agent: String,
    pub count: usize,
    pub messages: Vec<ViewMessageEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
}

/// Get urgent unread messages for an agent.
#[resource(
    uri = "resource://views/urgent-unread/{agent}",
    description = "Convenience view listing urgent and high-importance messages that are unread for an agent.\n\nParameters\n----------\nagent : str\n    Agent name.\nproject : str\n    Project slug or human key (required).\nlimit : int\n    Max number of messages."
)]
pub async fn views_urgent_unread(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    let limit = parse_resource_limit(&query);

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent_id = resolve_resource_agent(ctx, &pool, project_id, &agent_name)
        .await?
        .id
        .unwrap_or(0);

    // Fetch inbox and filter for urgent unread
    let inbox_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_inbox_unread_metadata(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            true,
            None,
            limit,
        )
        .await,
    )?;

    let messages: Vec<ViewMessageEntry> = inbox_rows
        .into_iter()
        .map(|row| {
            let msg = &row.message;
            ViewMessageEntry {
                id: msg.id.unwrap_or(0),
                project_id: msg.project_id,
                sender_id: msg.sender_id,
                thread_id: msg.thread_id.clone(),
                topic: msg.topic.clone(),
                subject: msg.subject.clone(),
                importance: msg.importance.clone(),
                ack_required: msg.ack_required != 0,
                created_ts: Some(micros_to_iso(msg.created_ts)),
                attachments: parse_attachment_metadata(&msg.attachments),
                from: Some(row.sender_name.clone()),
                kind: row.kind.clone(),
            }
        })
        .collect();

    let count = messages.len();
    let response = ViewResponse {
        project: project.human_key,
        agent: agent_name,
        count,
        messages,
        ttl_seconds: None,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get messages requiring acknowledgement for an agent.
#[resource(
    uri = "resource://views/ack-required/{agent}",
    description = "Convenience view listing messages requiring acknowledgement for an agent where ack is pending.\n\nParameters\n----------\nagent : str\n    Agent name.\nproject : str\n    Project slug or human key (required).\nlimit : int\n    Max number of messages."
)]
pub async fn views_ack_required(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    let limit = parse_resource_limit(&query);

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent_id = resolve_resource_agent(ctx, &pool, project_id, &agent_name)
        .await?
        .id
        .unwrap_or(0);

    let inbox_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_inbox_ack_required_metadata(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            limit,
        )
        .await,
    )?;

    let messages: Vec<ViewMessageEntry> = inbox_rows
        .into_iter()
        .map(|row| {
            let msg = &row.message;
            ViewMessageEntry {
                id: msg.id.unwrap_or(0),
                project_id: msg.project_id,
                sender_id: msg.sender_id,
                thread_id: msg.thread_id.clone(),
                topic: msg.topic.clone(),
                subject: msg.subject.clone(),
                importance: msg.importance.clone(),
                ack_required: true,
                created_ts: Some(micros_to_iso(msg.created_ts)),
                attachments: parse_attachment_metadata(&msg.attachments),
                from: None, // ack-required view doesn't include from
                kind: row.kind.clone(),
            }
        })
        .collect();

    let count = messages.len();
    let response = ViewResponse {
        project: project.human_key,
        agent: agent_name,
        count,
        messages,
        ttl_seconds: None,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Message entry for stale acks view (includes `read_at` and `age_seconds`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaleAckMessageEntry {
    pub id: i64,
    pub project_id: i64,
    pub sender_id: i64,
    pub thread_id: Option<String>,
    pub topic: Option<String>,
    pub subject: String,
    pub importance: String,
    pub ack_required: bool,
    pub created_ts: Option<String>,
    pub attachments: Vec<serde_json::Value>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
    pub age_seconds: i64,
}

/// Stale acks response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaleAcksResponse {
    pub project: String,
    pub agent: String,
    pub ttl_seconds: u64,
    pub count: usize,
    pub messages: Vec<StaleAckMessageEntry>,
}

/// Get stale acknowledgements for an agent.
///
/// Returns ack-required messages older than `ttl_seconds` that have not been
/// acknowledged, matching the legacy Python `acks_stale_view` resource.
#[resource(
    uri = "resource://views/acks-stale/{agent}",
    description = "List ack-required messages older than a TTL where acknowledgement is still missing.\n\nParameters\n----------\nagent : str\n    Agent name.\nproject : str\n    Project slug or human key (required).\nttl_seconds : Optional[int]\n    Minimum age in seconds to consider a message stale. Defaults to settings.ack_ttl_seconds.\nlimit : int\n    Max number of messages to return."
)]
pub async fn views_acks_stale(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    // Documented default: settings.ack_ttl_seconds (Config default 1800s,
    // env ACK_TTL_SECONDS). The previous hardcoded 3600 silently ignored
    // the operator's configured ack SLA.
    let ttl_seconds: u64 = query
        .get("ttl_seconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| Config::get().ack_ttl_seconds);
    let limit = parse_resource_limit(&query);

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent_id = resolve_resource_agent(ctx, &pool, project_id, &agent_name)
        .await?
        .id
        .unwrap_or(0);

    let now_us = mcp_agent_mail_db::now_micros();
    let ttl_us = i64::try_from(ttl_seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000);
    let cutoff_us = now_us.saturating_sub(ttl_us);

    // Apply age and the requested oldest-first limit in the database without
    // loading bodies that this metadata-only resource never returns.
    let unacked_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_unacked_for_agent_metadata_before(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            cutoff_us,
            limit,
        )
        .await,
    )?;

    let mut messages = Vec::with_capacity(unacked_rows.len());
    for row in unacked_rows {
        let msg = &row.message;
        messages.push(StaleAckMessageEntry {
            id: msg.id.unwrap_or(0),
            project_id: msg.project_id,
            sender_id: msg.sender_id,
            thread_id: msg.thread_id.clone(),
            topic: msg.topic.clone(),
            subject: msg.subject.clone(),
            importance: msg.importance.clone(),
            ack_required: true,
            created_ts: Some(micros_to_iso(msg.created_ts)),
            attachments: parse_attachment_metadata(&msg.attachments),
            kind: row.kind.clone(),
            read_at: row.read_ts.map(mcp_agent_mail_db::micros_to_iso),
            age_seconds: now_us.saturating_sub(msg.created_ts) / 1_000_000,
        });
    }

    let count = messages.len();
    let response = StaleAcksResponse {
        project: project.human_key,
        agent: agent_name,
        ttl_seconds,
        count,
        messages,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

/// Get overdue acknowledgements for an agent.
///
/// Returns ack-required messages older than `ttl_minutes` that have not been
/// acknowledged, matching the legacy Python `ack_overdue_view` resource.
#[resource(
    uri = "resource://views/ack-overdue/{agent}",
    description = "List messages requiring acknowledgement older than ttl_minutes without ack."
)]
pub async fn views_ack_overdue(ctx: &McpContext, agent: String) -> McpResult<String> {
    let (agent_name, query) = split_param_and_query(&agent);
    let project_key = query.get("project").cloned().unwrap_or_default();
    let limit = parse_resource_limit(&query);
    let ttl_minutes: u64 = query
        .get("ttl_minutes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);

    if project_key.is_empty() {
        return Err(McpError::new(
            McpErrorCode::InvalidParams,
            "project query parameter is required",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &project_key).await?;

    let project_id = project.id.unwrap_or(0);

    let agent_id = resolve_resource_agent(ctx, &pool, project_id, &agent_name)
        .await?
        .id
        .unwrap_or(0);

    // Compute cutoff: messages older than ttl_minutes are overdue
    let cutoff_minutes = ttl_minutes.max(1);
    let now_us = mcp_agent_mail_db::now_micros();
    let cutoff_us = now_us.saturating_sub(
        i64::try_from(cutoff_minutes)
            .unwrap_or(i64::MAX)
            .saturating_mul(60)
            .saturating_mul(1_000_000),
    );

    // Apply the cutoff before the shared/direct oldest-first limit. These
    // views need metadata only, so large bodies never enter the result rows.
    let unacked_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::fetch_unacked_for_agent_metadata_before(
            ctx.cx(),
            &pool,
            project_id,
            agent_id,
            cutoff_us,
            limit,
        )
        .await,
    )?;

    let mut messages = Vec::with_capacity(unacked_rows.len());
    for row in unacked_rows {
        let msg = &row.message;
        messages.push(ViewMessageEntry {
            id: msg.id.unwrap_or(0),
            project_id: msg.project_id,
            sender_id: msg.sender_id,
            thread_id: msg.thread_id.clone(),
            topic: msg.topic.clone(),
            subject: msg.subject.clone(),
            importance: msg.importance.clone(),
            ack_required: true,
            created_ts: Some(micros_to_iso(msg.created_ts)),
            attachments: parse_attachment_metadata(&msg.attachments),
            from: None,
            kind: row.kind.clone(),
        });
    }

    let count = messages.len();
    let response = ViewResponse {
        project: project.human_key,
        agent: agent_name,
        count,
        messages,
        ttl_seconds: None,
    };

    serde_json::to_string(&response)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

// ============================================================================
// File Reservation Resources
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReservationPatternActivity {
    pub(crate) matches: bool,
    pub(crate) fs_activity_micros: Option<i64>,
    /// Failed or bounded filesystem inspection cannot prove inactivity.
    pub(crate) fs_activity_incomplete: bool,
    pub(crate) git_activity_micros: Option<i64>,
    /// A bounded read did not establish whether recent Git activity exists.
    /// This is not evidence that the reservation is stale.
    pub(crate) git_activity_incomplete: bool,
}

const RESERVATION_GLOB_MARKERS: &[char] = &['*', '?', '[', '{'];
const RESERVATION_ACTIVITY_SCAN_BUDGET: usize = 1_000;
pub(crate) const RESERVATION_ACTIVITY_TIME_BUDGET: Duration = Duration::from_millis(100);

/// Dropping a running `spawn_blocking` future does not stop its closure.
/// Keep ownership of the stop signal in the read future, not in the worker.
struct ReservationActivityCancelOnDrop(Arc<AtomicBool>);

impl Drop for ReservationActivityCancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Run optional activity enrichment within the caller's lifetime and a shared
/// wall-time budget. Individual filesystem/libgit2 calls are cooperative: they
/// cannot be interrupted, but no further scan work starts after a checkpoint
/// observes cancellation or the deadline. The budget includes queueing time.
pub(crate) async fn reservation_activity_blocking<T: Send + 'static>(
    ctx: &McpContext,
    budget: Duration,
    operation: impl FnOnce(&mut dyn FnMut() -> bool) -> T + Send + 'static,
) -> McpResult<T> {
    ensure_request_live(ctx)?;
    let stop = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = ReservationActivityCancelOnDrop(Arc::clone(&stop));
    let worker_ctx = ctx.clone();
    let started = Instant::now();
    let result = asupersync::runtime::spawn_blocking(move || {
        operation(&mut || {
            !stop.load(Ordering::Acquire)
                && started.elapsed() < budget
                && ensure_request_live(&worker_ctx).is_ok()
        })
    })
    .await;
    ensure_request_live(ctx)?;
    Ok(result)
}

fn reservation_contains_glob(pattern: &str) -> bool {
    RESERVATION_GLOB_MARKERS
        .iter()
        .any(|m| pattern.contains(*m))
}

pub(crate) fn reservation_normalize_pattern(pattern: &str) -> String {
    let mut s = pattern.trim();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_start_matches('/').trim().to_string()
}

pub(crate) fn reservation_project_workspace_path(project_human_key: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(project_human_key);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

pub(crate) fn reservation_open_repo_root(workspace: &Path) -> Option<(PathBuf, PathBuf)> {
    let repo = git2::Repository::discover(workspace).ok()?;
    let root = repo.workdir()?.to_path_buf();
    let root_canon = root.canonicalize().unwrap_or(root);
    let ws_canon = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());

    if !ws_canon.starts_with(&root_canon) {
        return None;
    }

    let rel = ws_canon.strip_prefix(&root_canon).ok()?.to_path_buf();
    Some((root_canon, rel))
}

fn reservation_system_time_to_micros(t: SystemTime) -> Option<i64> {
    let dur = t.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_micros()).ok()
}

fn reservation_path_to_slash_string(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn reservation_git_pathspec(workspace_rel: &Path, normalized_pattern: &str) -> String {
    let rel = reservation_path_to_slash_string(workspace_rel);
    let mut out = String::new();
    if !rel.is_empty() && rel != "." {
        out.push_str(rel.trim_end_matches('/'));
        out.push('/');
    }
    out.push_str(normalized_pattern.trim_start_matches('/'));
    out
}

/// libgit2-backed pathspec walker for C3 (br-8ujfs.3.3). Returns
/// `(path, modified_micros)` tuples for every tracked + untracked file
/// matching `pathspec` that is NOT gitignored. Matches the semantics
/// of `git ls-files -c -o --exclude-standard -- :(glob)<spec>`.
#[cfg(test)]
fn reservation_pathspec_ls_files_libgit2(
    repo_root: &Path,
    pathspec: &str,
) -> Vec<(std::path::PathBuf, Option<i64>)> {
    let mut out: Vec<(std::path::PathBuf, Option<i64>)> = Vec::new();

    let repo = match git2::Repository::open(repo_root) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(
                target: "mcp_agent_mail::tools::reservations::pathspec",
                repo = %repo_root.display(),
                err = %e,
                "pathspec_walk_open_failed"
            );
            return out;
        }
    };

    // First: tracked files that match. Use the index directly.
    if let Ok(index) = repo.index()
        && let Ok(ps) = git2::Pathspec::new(std::iter::once(pathspec))
    {
        for entry in index.iter() {
            let Ok(rel_str) = std::str::from_utf8(&entry.path) else {
                continue;
            };
            if ps.matches_path(
                std::path::Path::new(rel_str),
                git2::PathspecFlags::NO_MATCH_ERROR,
            ) {
                let candidate = repo_root.join(rel_str);
                let modified_us = std::fs::metadata(&candidate)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(reservation_system_time_to_micros);
                out.push((candidate, modified_us));
            }
        }
    }

    // Second: untracked (but not gitignored) files via statuses.
    let mut status_opts = git2::StatusOptions::new();
    status_opts
        .include_untracked(true)
        .include_ignored(false)
        .recurse_untracked_dirs(true)
        .include_unmodified(false);
    status_opts.pathspec(pathspec);

    if let Ok(statuses) = repo.statuses(Some(&mut status_opts)) {
        for se in &statuses {
            let Ok(path_str) = se.path() else { continue };
            let candidate = repo_root.join(path_str);
            let modified_us = std::fs::metadata(&candidate)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(reservation_system_time_to_micros);
            out.push((candidate, modified_us));
            if out.len() >= 5000 {
                break;
            }
        }
    }

    out
}

/// CLI fallback for the pathspec walk, gated by `AM_GIT_LS_FILES_SHELL=1`.
#[cfg(test)]
fn reservation_pathspec_ls_files_cli_fallback(
    repo_root: &Path,
    git_glob: &str,
) -> Vec<(std::path::PathBuf, Option<i64>)> {
    let mut out: Vec<(std::path::PathBuf, Option<i64>)> = Vec::new();
    // shellout-allowed: br-8ujfs.3.3 CLI fallback, gated on AM_GIT_LS_FILES_SHELL=1.
    let Ok(cmd_out) = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["ls-files", "-c", "-o", "--exclude-standard", "--", git_glob])
        .output()
    else {
        return out;
    };
    if !cmd_out.status.success() {
        return out;
    }
    for rel in String::from_utf8_lossy(&cmd_out.stdout).lines().take(5000) {
        let candidate = repo_root.join(rel);
        let modified_us = std::fs::metadata(&candidate)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(reservation_system_time_to_micros);
        out.push((candidate, modified_us));
    }
    out
}

/// Find the most recent commit timestamp (in microseconds) touching any
/// of the given pathspecs.
///
/// Originally shelled out to `git -C <repo> log -1 --format=%ct -- <spec...>`;
/// migrated to libgit2 under bead br-8ujfs.3.2 (C2) to avoid the
/// git 2.51.0 `.git/index` race. The libgit2 path walks commits via
/// `Revwalk` in `Sort::TIME` order and returns the first commit whose
/// diff-against-parent touches any of the pathspecs.
///
/// # Semantics (must match the old CLI path)
///
/// - Returns microseconds-since-epoch of the commit's author time.
///   (CLI `%ct` returns committer seconds; libgit2 uses `commit.time()`
///   which is also committer time. Same field. Verified in parity tests.)
/// - Returns `None` if:
///   - pathspecs is empty
///   - repo cannot be opened (not a git repo, corrupted, etc.)
///   - HEAD is unborn
///   - no commit touches any of the pathspecs
///
/// # Feature-flag escape hatch
///
/// Setting `AM_GIT_RESERVATION_ACTIVITY_SHELL=1` re-enables the legacy
/// CLI shell-out for one release cycle. Emits a WARN log on each call
/// so ops know they're on the legacy path.
#[cfg(test)]
fn reservation_git_latest_activity_micros(repo_root: &Path, pathspecs: &[String]) -> Option<i64> {
    if pathspecs.is_empty() {
        return None;
    }

    // Feature-flag escape hatch: re-enable CLI fallback if explicitly opted in.
    if std::env::var("AM_GIT_RESERVATION_ACTIVITY_SHELL")
        .ok()
        .as_deref()
        == Some("1")
    {
        tracing::warn!(
            target: "mcp_agent_mail::tools::reservations::activity",
            "reservation_activity_cli_fallback_enabled"
        );
        return reservation_git_latest_activity_micros_cli_fallback(repo_root, pathspecs);
    }

    let start = std::time::Instant::now();
    let result = reservation_git_latest_activity_micros_libgit2(repo_root, pathspecs);
    tracing::debug!(
        target: "mcp_agent_mail::tools::reservations::activity",
        repo = %repo_root.display(),
        patterns = pathspecs.len(),
        duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        found = result.is_some(),
        via = "libgit2",
        "reservation_activity_result"
    );
    result
}

/// libgit2-backed implementation.
#[cfg(test)]
fn reservation_git_latest_activity_micros_libgit2(
    repo_root: &Path,
    pathspecs: &[String],
) -> Option<i64> {
    let repo = match git2::Repository::open(repo_root) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(
                target: "mcp_agent_mail::tools::reservations::activity",
                repo = %repo_root.display(),
                err = %e,
                "reservation_activity_open_failed"
            );
            return None;
        }
    };

    // Strip the CLI-git `:(glob)` pathspec prefix — libgit2's
    // `git2::Pathspec` uses wildmatch by default, which already matches
    // the `:(glob)` semantic. Leaving the prefix in would make libgit2
    // interpret it as a literal filename, returning no matches.
    let normalized: Vec<String> = pathspecs
        .iter()
        .map(|s| {
            s.strip_prefix(":(glob)")
                .or_else(|| s.strip_prefix(":(icase)"))
                .unwrap_or(s)
                .to_string()
        })
        .collect();

    let pathspec = match git2::Pathspec::new(normalized.iter()) {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(
                target: "mcp_agent_mail::tools::reservations::activity",
                err = %e,
                "reservation_activity_pathspec_invalid"
            );
            return None;
        }
    };

    let Ok(mut revwalk) = repo.revwalk() else {
        return None;
    };
    if revwalk.push_head().is_err() {
        // Unborn HEAD — nothing to walk.
        return None;
    }
    if revwalk.set_sorting(git2::Sort::TIME).is_err() {
        return None;
    }

    for oid_result in revwalk {
        let Ok(oid) = oid_result else { continue };
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };

        // For the FIRST commit (no parents) match against the tree
        // directly. For merge/regular commits, diff against parent 0
        // (`git log` default) and check if the pathspec matches any
        // delta.
        let touched = if commit.parent_count() == 0 {
            let Ok(tree) = commit.tree() else { continue };
            pathspec
                .match_tree(&tree, git2::PathspecFlags::NO_MATCH_ERROR)
                .is_ok()
        } else {
            let Ok(parent) = commit.parent(0) else {
                continue;
            };
            let Ok(parent_tree) = parent.tree() else {
                continue;
            };
            let Ok(commit_tree) = commit.tree() else {
                continue;
            };
            let mut diff_opts = git2::DiffOptions::new();
            for spec in &normalized {
                diff_opts.pathspec(spec);
            }
            let Ok(diff) = repo.diff_tree_to_tree(
                Some(&parent_tree),
                Some(&commit_tree),
                Some(&mut diff_opts),
            ) else {
                continue;
            };
            diff.deltas().len() > 0
        };

        if touched {
            return Some(commit.time().seconds().saturating_mul(1_000_000));
        }
    }

    None
}

/// Legacy CLI path, kept for the one-release feature-flag escape hatch
/// (`AM_GIT_RESERVATION_ACTIVITY_SHELL=1`). Removed in a follow-up bead.
#[cfg(test)]
fn reservation_git_latest_activity_micros_cli_fallback(
    repo_root: &Path,
    pathspecs: &[String],
) -> Option<i64> {
    let mut best: Option<i64> = None;
    for chunk in pathspecs.chunks(128) {
        // shellout-allowed: br-8ujfs.3.2 CLI fallback, gated on AM_GIT_RESERVATION_ACTIVITY_SHELL=1.
        let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["log", "-1", "--format=%ct", "--"])
            .args(chunk)
            .output()
        else {
            continue;
        };

        if !out.status.success() {
            continue;
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let Ok(secs) = stdout.trim().parse::<i64>() else {
            continue;
        };
        let micros = secs.saturating_mul(1_000_000);
        best = Some(best.map_or(micros, |prev| prev.max(micros)));
    }

    best
}

fn reservation_glob_matcher(normalized_pattern: &str) -> Option<globset::GlobMatcher> {
    globset::GlobBuilder::new(normalized_pattern)
        .literal_separator(true)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
}

fn reservation_glob_walk_latest_micros(
    workspace: &Path,
    start_dir: &Path,
    matcher: &globset::GlobMatcher,
    include_directory_activity: bool,
    keep_going: &mut dyn FnMut() -> bool,
) -> (bool, Option<i64>, bool) {
    let mut stack = vec![start_dir.to_path_buf()];
    let mut matched_any = false;
    let mut fs_latest: Option<i64> = None;
    let mut visited_entries = 0usize;
    let mut incomplete = false;

    while let Some(dir) = stack.pop() {
        if !keep_going() {
            return (matched_any, fs_latest, true);
        }
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            incomplete = true;
            continue;
        };
        if !meta.is_dir() {
            incomplete = true;
            continue;
        }
        // Renaming a child preserves its file mtime and changes only its
        // immediate directory. Literal directory leases cover that activity
        // throughout the subtree, including directories with no files left.
        if include_directory_activity {
            if let Ok(modified) = meta.modified()
                && let Some(micros) = reservation_system_time_to_micros(modified)
            {
                fs_latest = Some(fs_latest.map_or(micros, |previous| previous.max(micros)));
            } else {
                incomplete = true;
            }
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            incomplete = true;
            continue;
        };

        for entry in read_dir {
            if visited_entries >= 20_000 || !keep_going() {
                return (matched_any, fs_latest, true);
            }
            visited_entries += 1;
            let Ok(entry) = entry else {
                incomplete = true;
                continue;
            };

            let Ok(file_type) = entry.file_type() else {
                incomplete = true;
                continue;
            };
            if file_type.is_symlink() {
                incomplete = true;
                continue;
            }

            let path = entry.path();
            if path.to_str().is_none() {
                incomplete = true;
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                incomplete = true;
                continue;
            }

            let Ok(rel) = path.strip_prefix(workspace) else {
                incomplete = true;
                continue;
            };
            let rel = reservation_path_to_slash_string(rel);
            if !matcher.is_match(&rel) {
                continue;
            }

            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                incomplete = true;
                continue;
            };
            if !meta.is_file() {
                incomplete = true;
                continue;
            }
            matched_any = true;
            if let Ok(modified) = meta.modified()
                && let Some(micros) = reservation_system_time_to_micros(modified)
            {
                fs_latest = Some(fs_latest.map_or(micros, |prev| prev.max(micros)));
            } else {
                incomplete = true;
            }
        }
    }

    (matched_any, fs_latest, incomplete)
}

#[cfg(test)]
pub(crate) fn reservation_compute_pattern_activity(
    workspace: Option<&Path>,
    repo_root: Option<&Path>,
    workspace_rel: Option<&Path>,
    pattern_raw: &str,
) -> ReservationPatternActivity {
    let Some(workspace) = workspace else {
        return ReservationPatternActivity::default();
    };

    let normalized = reservation_normalize_pattern(pattern_raw);
    if normalized.is_empty() {
        return ReservationPatternActivity::default();
    }

    let want_git = repo_root.is_some() && workspace_rel.is_some();

    let has_glob = reservation_contains_glob(&normalized);
    let mut matched_paths = false;
    let mut fs_latest: Option<i64> = None;

    if has_glob {
        let spec = reservation_git_pathspec(
            workspace_rel.unwrap_or_else(|| std::path::Path::new("")),
            &normalized,
        );

        // Pathspec expansion — br-8ujfs.3.3 (C3).
        //
        // Previously shelled out `git -C <repo> ls-files -c -o
        // --exclude-standard -- :(glob)<spec>` to enumerate both
        // tracked and untracked files matching the pattern. Migrated
        // to libgit2 via `Repository::statuses(include_untracked +
        // !include_ignored)` + pathspec filter. Escape hatch:
        // `AM_GIT_LS_FILES_SHELL=1` re-enables the CLI path for one
        // release cycle.
        if let Some(repo_root) = repo_root {
            let matched = if std::env::var("AM_GIT_LS_FILES_SHELL").ok().as_deref() == Some("1") {
                tracing::warn!(
                    target: "mcp_agent_mail::tools::reservations::pathspec",
                    "pathspec_walk_cli_fallback_enabled"
                );
                reservation_pathspec_ls_files_cli_fallback(repo_root, &format!(":(glob){spec}"))
            } else {
                reservation_pathspec_ls_files_libgit2(repo_root, &spec)
            };

            for (candidate, micros_opt) in matched {
                let _ = candidate;
                matched_paths = true;
                if let Some(m) = micros_opt {
                    fs_latest = Some(fs_latest.map_or(m, |prev| prev.max(m)));
                }
            }
        }

        if !matched_paths && let Some(matcher) = reservation_glob_matcher(&normalized) {
            let (fallback_matches, fallback_latest, _) = reservation_glob_walk_latest_micros(
                workspace,
                workspace,
                &matcher,
                false,
                &mut || true,
            );
            matched_paths = fallback_matches;
            fs_latest = fallback_latest;
        } else if !matched_paths {
            return ReservationPatternActivity::default();
        }
    } else {
        (matched_paths, fs_latest, _) =
            reservation_literal_fs_activity(workspace, &normalized, &mut || true);
    }

    let git_activity = if matched_paths && want_git {
        let spec = reservation_git_pathspec(
            workspace_rel.unwrap_or_else(|| std::path::Path::new("")),
            &normalized,
        );
        let spec = if has_glob {
            format!(":(glob){spec}")
        } else {
            spec
        };
        reservation_git_latest_activity_micros(
            repo_root.unwrap_or_else(|| std::path::Path::new("")),
            &[spec],
        )
    } else {
        None
    };

    ReservationPatternActivity {
        matches: matched_paths,
        fs_activity_micros: fs_latest,
        fs_activity_incomplete: false,
        git_activity_micros: git_activity,
        git_activity_incomplete: false,
    }
}

/// Resolve only ordinary paths below a readable workspace. A missing child
/// is known absent; a symlink, inaccessible ancestor, or escaped path is not.
fn reservation_path_metadata(
    workspace: &Path,
    relative: &Path,
    keep_going: &mut dyn FnMut() -> bool,
) -> Result<Option<std::fs::Metadata>, ()> {
    if !keep_going() {
        return Err(());
    }
    let mut meta = std::fs::symlink_metadata(workspace).map_err(|_| ())?;
    if !meta.is_dir() {
        return Err(());
    }
    let mut candidate = workspace.to_path_buf();
    for component in relative.components() {
        if !keep_going() {
            return Err(());
        }
        match component {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(name) => candidate.push(name),
            _ => return Err(()),
        }
        meta = match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        if !meta.is_file() && !meta.is_dir() {
            return Err(());
        }
    }
    Ok(Some(meta))
}

/// Filesystem activity for a literal reservation: its own mtime and the
/// newest file or directory mtime below it. Incomplete reads cannot prove quiet.
fn reservation_literal_fs_activity(
    workspace: &Path,
    normalized: &str,
    keep_going: &mut dyn FnMut() -> bool,
) -> (bool, Option<i64>, bool) {
    let meta = match reservation_path_metadata(workspace, Path::new(normalized), keep_going) {
        Ok(Some(meta)) => meta,
        Ok(None) => return (false, None, false),
        Err(()) => return (false, None, true),
    };
    let mut fs_latest = meta
        .modified()
        .ok()
        .and_then(reservation_system_time_to_micros);
    let mut incomplete = fs_latest.is_none();
    if meta.is_dir() {
        let pattern_with_glob = if normalized.ends_with('/') {
            format!("{normalized}**")
        } else {
            format!("{normalized}/**")
        };
        if let Some(matcher) = reservation_glob_matcher(&pattern_with_glob) {
            let (_, latest, partial) = reservation_glob_walk_latest_micros(
                workspace,
                &workspace.join(normalized),
                &matcher,
                true,
                keep_going,
            );
            if let Some(latest) = latest {
                fs_latest = Some(fs_latest.map_or(latest, |previous| previous.max(latest)));
            }
            incomplete |= partial;
        } else {
            incomplete = true;
        }
    }
    (true, fs_latest, incomplete || !keep_going())
}

/// Bound work while discovering untracked paths, including directories and
/// ignored entries. Limiting an already-built Git status list is too late.
const RESERVATION_WORKTREE_ENTRY_BUDGET: usize = 100_000;

/// Repository paths (relative to the repo root) that a glob reservation can
/// match: every index entry plus untracked, non-ignored files.
///
/// GH #337: built once per `file_reservations` read and shared by every glob
/// pattern. GH #385: discover worktree paths lazily, checking the request
/// budget before each entry instead of building an eager `statuses()` list.
/// Status also hashes tracked files with stale stat information; neither
/// contents nor a diff are needed to inspect their modification times.
fn reservation_repo_candidate_paths(
    repo: &git2::Repository,
    keep_going: &mut dyn FnMut() -> bool,
) -> (Vec<String>, bool) {
    let mut paths = Vec::new();
    let mut incomplete = false;
    let mut tracked = HashSet::new();
    if !keep_going() {
        return (paths, true);
    }
    if let Ok(index) = repo.index() {
        for entry in index.iter() {
            if !keep_going() {
                return (paths, true);
            }
            if let Ok(rel) = std::str::from_utf8(&entry.path) {
                paths.push(rel.to_string());
                tracked.insert(rel.to_string());
                // A gitlink represents an opaque worktree. Its root mtime
                // does not reveal edits to files inside the submodule.
                incomplete |= entry.mode == 0o160_000;
            } else {
                incomplete = true;
            }
        }
    } else {
        incomplete = true;
    }
    if !keep_going() {
        return (paths, true);
    }
    incomplete |= reservation_untracked_candidate_paths(
        repo,
        &tracked,
        &mut paths,
        RESERVATION_WORKTREE_ENTRY_BUDGET,
        keep_going,
    );
    (paths, incomplete)
}

/// Discover paths without hashing tracked file contents. The index supplies
/// every tracked path, including ignored tracked files and submodules. Native
/// Git ignore checks preserve repository, per-directory, and global excludes.
/// Any refused or unfinished inspection remains unknown to force-release.
fn reservation_untracked_candidate_paths(
    repo: &git2::Repository,
    tracked: &HashSet<String>,
    paths: &mut Vec<String>,
    entry_budget: usize,
    keep_going: &mut dyn FnMut() -> bool,
) -> bool {
    if !keep_going() {
        return true;
    }
    let Some(root) = repo.workdir() else {
        return true;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return true;
    };
    let mut stack = vec![entries];
    let mut visited = 0usize;
    let mut incomplete = false;
    while let Some(entries) = stack.last_mut() {
        // Check before advancing ReadDir: reaching a cap cannot trigger a
        // subsequent entry read or descend into another directory.
        if visited >= entry_budget || !keep_going() {
            return true;
        }
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        visited += 1;
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else {
            incomplete = true;
            continue;
        };
        let Some(relative) = relative.to_str() else {
            incomplete = true;
            continue;
        };
        #[cfg(windows)]
        let relative = relative.replace('\\', "/");
        #[cfg(not(windows))]
        let relative = relative.to_string();
        if tracked.contains(&relative) {
            continue;
        }
        match repo.status_should_ignore(Path::new(&relative)) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(_) => {
                incomplete = true;
                continue;
            }
        }
        if !keep_going() {
            return true;
        }
        let Ok(kind) = entry.file_type() else {
            incomplete = true;
            continue;
        };
        if kind.is_dir() {
            // Git reports untracked nested repositories as one directory.
            // Do not inspect another repository's metadata or silently use
            // just its directory mtime as proof that its contents are quiet.
            match std::fs::symlink_metadata(path.join(".git")) {
                Ok(_) => {
                    paths.push(format!("{relative}/"));
                    incomplete = true;
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            }
            match std::fs::read_dir(&path) {
                Ok(entries) => stack.push(entries),
                Err(_) => incomplete = true,
            }
        } else if kind.is_file() || kind.is_symlink() {
            // Retain symlink names for the existing no-follow metadata probe,
            // which marks their activity unknown without following the link.
            paths.push(relative);
        } else {
            incomplete = true;
        }
    }
    incomplete
}

#[derive(Debug, Clone, Copy, Default)]
struct ReservationGitActivity {
    micros: Option<i64>,
    incomplete: bool,
}

#[derive(Debug)]
struct ReservationGitActivityScan {
    activities: Vec<ReservationGitActivity>,
    scanned_commits: usize,
}

/// Recent activity hints from one lazy, bounded history walk per read.
///
/// Diffs compare against the first parent (or the empty tree for a root),
/// restricted to pending pathspecs. The traversal retains merged histories,
/// but is not globally timestamp-sorted. A recent touch proves activity;
/// exhausting the budget without one leaves the result explicitly unknown.
fn reservation_git_latest_activity_micros_batch(
    repo: &git2::Repository,
    pathspecs: &[String],
    recent_since_micros: i64,
    scan_budget: usize,
    keep_going: &mut dyn FnMut() -> bool,
) -> ReservationGitActivityScan {
    let mut scan = ReservationGitActivityScan {
        activities: vec![
            ReservationGitActivity {
                micros: None,
                incomplete: true,
            };
            pathspecs.len()
        ],
        scanned_commits: 0,
    };
    if pathspecs.is_empty() || scan_budget == 0 || !keep_going() {
        return scan;
    }
    let mut pending: Vec<(usize, &str, git2::Pathspec)> = pathspecs
        .iter()
        .enumerate()
        .filter_map(|(slot, spec)| {
            let spec = spec
                .strip_prefix(":(glob)")
                .or_else(|| spec.strip_prefix(":(icase)"))
                .unwrap_or(spec);
            git2::Pathspec::new(std::iter::once(spec))
                .ok()
                .map(|pathspec| (slot, spec, pathspec))
        })
        .collect();
    if pending.is_empty() {
        return scan;
    }
    match repo.head() {
        Ok(_) => {}
        Err(error) if error.code() == git2::ErrorCode::UnbornBranch => {
            for (slot, _, _) in &pending {
                scan.activities[*slot].incomplete = false;
            }
            return scan;
        }
        Err(_) => return scan,
    }
    if !keep_going() {
        return scan;
    }
    let Ok(mut revwalk) = repo.revwalk() else {
        return scan;
    };
    // TIME sorting pre-walks the entire history before yielding even once.
    // NONE keeps the first step bounded too (GH #385; also archive GH #361).
    if revwalk.set_sorting(git2::Sort::NONE).is_err() || revwalk.push_head().is_err() {
        return scan;
    }

    while !pending.is_empty() {
        // A for loop would fetch the next Git object before checking the cap.
        if scan.scanned_commits >= scan_budget || !keep_going() {
            break;
        }
        let Some(oid_result) = revwalk.next() else {
            for (slot, _, _) in &pending {
                scan.activities[*slot].incomplete = false;
            }
            break;
        };
        let Ok(oid) = oid_result else { break };
        if !keep_going() {
            break;
        }
        let Ok(commit) = repo.find_commit(oid) else {
            break;
        };
        scan.scanned_commits += 1;
        let micros = commit.time().seconds().saturating_mul(1_000_000);
        if micros < recent_since_micros {
            // Do not stop at an old timestamp: a skewed clock or merged
            // branch can hide a newer ancestor later in the lazy traversal.
            continue;
        }
        if !keep_going() {
            break;
        }
        let Ok(commit_tree) = commit.tree() else {
            break;
        };
        let parent_tree = if commit.parent_count() == 0 {
            None
        } else {
            if !keep_going() {
                break;
            }
            let Ok(parent) = commit.parent(0) else {
                break;
            };
            if !keep_going() {
                break;
            }
            let Ok(tree) = parent.tree() else { break };
            Some(tree)
        };
        if !keep_going() {
            break;
        }
        let mut diff_opts = git2::DiffOptions::new();
        for (_, spec, _) in &pending {
            diff_opts.pathspec(*spec);
        }
        let Ok(diff) = repo.diff_tree_to_tree(
            parent_tree.as_ref(),
            Some(&commit_tree),
            Some(&mut diff_opts),
        ) else {
            break;
        };
        for delta in diff.deltas() {
            if !keep_going() {
                return scan;
            }
            pending.retain(|(slot, _, pathspec)| {
                let touched = [delta.new_file().path(), delta.old_file().path()]
                    .into_iter()
                    .flatten()
                    .any(|path| pathspec.matches_path(path, git2::PathspecFlags::DEFAULT));
                if touched {
                    scan.activities[*slot] = ReservationGitActivity {
                        micros: Some(micros),
                        incomplete: false,
                    };
                }
                !touched
            });
            if pending.is_empty() {
                break;
            }
        }
    }
    scan
}

/// Activity for every distinct pattern of one `file_reservations` read.
///
/// The repository and candidate paths are shared across the page (GH #337).
/// Both optional read enrichment and force-release checks use this bounded
/// probe. A partial scan can prove recent activity, but cannot prove inactivity.
pub(crate) fn reservation_compute_patterns_activity(
    workspace: Option<&Path>,
    repo_root: Option<&Path>,
    workspace_rel: Option<&Path>,
    patterns: &[String],
    recent_since_micros: i64,
    keep_going: &mut dyn FnMut() -> bool,
) -> HashMap<String, ReservationPatternActivity> {
    let mut out: HashMap<String, ReservationPatternActivity> =
        HashMap::with_capacity(patterns.len());
    let Some(workspace) = workspace else {
        for pattern in patterns {
            out.insert(pattern.clone(), ReservationPatternActivity::default());
        }
        return out;
    };
    let repo = repo_root
        .filter(|_| keep_going())
        .and_then(|root| git2::Repository::open(root).ok());
    let rel_base = workspace_rel.unwrap_or_else(|| Path::new(""));
    let want_git = repo_root.is_some() && workspace_rel.is_some();
    let mut candidate_paths: Option<(Vec<String>, bool)> = None;
    // Missing working-tree paths can still have a recent committed deletion.
    let mut git_specs: Vec<(String, String)> = Vec::new();

    for pattern in patterns {
        if out.contains_key(pattern) {
            continue;
        }
        if !keep_going() {
            out.insert(
                pattern.clone(),
                ReservationPatternActivity {
                    fs_activity_incomplete: true,
                    git_activity_incomplete: true,
                    ..ReservationPatternActivity::default()
                },
            );
            continue;
        }
        let normalized = reservation_normalize_pattern(pattern);
        if normalized.is_empty() {
            out.insert(pattern.clone(), ReservationPatternActivity::default());
            continue;
        }
        let has_glob = reservation_contains_glob(&normalized);
        let (matches, fs_latest, fs_incomplete) = if has_glob {
            let mut matched_paths = false;
            let mut fs_latest: Option<i64> = None;
            let mut incomplete = false;
            if let (Some(repo), Some(root)) = (repo.as_ref(), repo_root) {
                let spec = reservation_git_pathspec(rel_base, &normalized);
                if let Ok(pathspec) = git2::Pathspec::new(std::iter::once(spec.as_str())) {
                    let candidates = candidate_paths
                        .get_or_insert_with(|| reservation_repo_candidate_paths(repo, keep_going));
                    incomplete |= candidates.1;
                    for rel in &candidates.0 {
                        if !keep_going() {
                            incomplete = true;
                            break;
                        }
                        if !pathspec
                            .matches_path(Path::new(rel), git2::PathspecFlags::NO_MATCH_ERROR)
                        {
                            continue;
                        }
                        matched_paths = true;
                        match reservation_path_metadata(root, Path::new(rel), keep_going) {
                            Ok(Some(meta)) => {
                                if let Some(micros) = meta
                                    .modified()
                                    .ok()
                                    .and_then(reservation_system_time_to_micros)
                                {
                                    fs_latest =
                                        Some(fs_latest.map_or(micros, |prev| prev.max(micros)));
                                } else {
                                    incomplete = true;
                                }
                            }
                            Ok(None) => {}
                            Err(()) => incomplete = true,
                        }
                    }
                } else {
                    incomplete = true;
                }
            }
            if matched_paths {
                (true, fs_latest, incomplete)
            } else if let Some(matcher) = reservation_glob_matcher(&normalized) {
                let (matches, latest, partial) = reservation_glob_walk_latest_micros(
                    workspace, workspace, &matcher, false, keep_going,
                );
                (matches, latest, incomplete || partial)
            } else {
                (false, None, true)
            }
        } else {
            reservation_literal_fs_activity(workspace, &normalized, keep_going)
        };
        if want_git {
            let spec = reservation_git_pathspec(rel_base, &normalized);
            let spec = if has_glob {
                format!(":(glob){spec}")
            } else {
                spec
            };
            git_specs.push((pattern.clone(), spec));
        }
        out.insert(
            pattern.clone(),
            ReservationPatternActivity {
                matches,
                fs_activity_micros: fs_latest,
                fs_activity_incomplete: fs_incomplete || !keep_going(),
                git_activity_micros: None,
                git_activity_incomplete: want_git || !keep_going(),
            },
        );
    }

    if let Some(repo) = repo.as_ref()
        && !git_specs.is_empty()
    {
        let specs: Vec<String> = git_specs.iter().map(|(_, spec)| spec.clone()).collect();
        let start = std::time::Instant::now();
        let scan = reservation_git_latest_activity_micros_batch(
            repo,
            &specs,
            recent_since_micros,
            RESERVATION_ACTIVITY_SCAN_BUDGET,
            keep_going,
        );
        tracing::debug!(
            target: "mcp_agent_mail::tools::reservations::activity",
            patterns = specs.len(),
            scanned_commits = scan.scanned_commits,
            incomplete_patterns = scan.activities.iter().filter(|a| a.incomplete).count(),
            duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            via = "libgit2_batch",
            "reservation_activity_batch_result"
        );
        for ((pattern, _), git_activity) in git_specs.iter().zip(scan.activities) {
            if let Some(activity) = out.get_mut(pattern) {
                activity.git_activity_micros = git_activity.micros;
                activity.git_activity_incomplete = git_activity.incomplete;
            }
        }
    }
    out
}

#[cfg(test)]
mod reservation_activity_tests {
    use super::*;

    fn run_git(repo_root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .expect("failed to run git in reservation activity test helper");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum ActivityReadEnd {
        AmbientCancellation,
        RequestCancellation,
        RequestDeadline,
        DroppedFuture,
    }

    fn assert_activity_read_stops(ending: ActivityReadEnd) {
        use std::future::Future;
        use std::sync::mpsc;
        use std::task::Poll;

        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .blocking_threads(1, 1)
            .build()
            .expect("activity test runtime");
        runtime.block_on(async {
            let request_cx = asupersync::Cx::for_testing();
            let ctx = McpContext::new(request_cx.clone(), 1);
            let sibling = McpContext::new(request_cx.clone(), 2);
            let caller_thread = std::thread::current().id();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let (finished_tx, finished_rx) = mpsc::channel();
            // A long enrichment budget keeps its normal timeout from masking
            // missing cancellation propagation or a missing drop guard.
            let mut read = Box::pin(reservation_activity_blocking(
                &ctx,
                Duration::from_secs(30),
                move |keep_going| {
                    entered_tx
                        .send((std::thread::current().id(), keep_going()))
                        .expect("signal running activity worker");
                    let resumed = resume_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                    let continued = keep_going();
                    finished_tx
                        .send((resumed, continued))
                        .expect("signal activity worker completion");
                    continued
                },
            ));
            let first_poll =
                std::future::poll_fn(|task_cx| Poll::Ready(read.as_mut().poll(task_cx))).await;
            assert!(
                first_poll.is_pending(),
                "worker must run on the blocking pool"
            );
            let entered = entered_rx.recv_timeout(Duration::from_secs(2));
            match ending {
                ActivityReadEnd::AmbientCancellation => request_cx.set_cancel_requested(true),
                ActivityReadEnd::RequestCancellation => {
                    ctx.request_cancellation().cancel();
                }
                ActivityReadEnd::RequestDeadline => {
                    // Tighten the real clone-shared request ceiling after the
                    // worker has entered, without cancelling its ambient Cx.
                    drop(ctx.clone().with_budget_ceiling(
                        asupersync::Budget::new().with_deadline(asupersync::Time::ZERO),
                    ));
                }
                ActivityReadEnd::DroppedFuture => {}
            }
            let response = if matches!(ending, ActivityReadEnd::DroppedFuture) {
                drop(read);
                let _ = resume_tx.send(());
                None
            } else {
                let _ = resume_tx.send(());
                Some(read.await)
            };
            let finished = finished_rx.recv_timeout(Duration::from_secs(2));
            let (worker_thread, initially_live) = entered.expect("activity worker entered");
            assert_ne!(worker_thread, caller_thread, "must exercise a real worker");
            assert!(initially_live, "request must be live before ending it");
            assert_eq!(
                finished.expect("abandoned activity worker must exit promptly"),
                (true, false),
                "{ending:?} must stop the running worker at its next checkpoint"
            );
            if let Some(response) = response {
                assert_eq!(
                    response
                        .expect_err("ended request cannot publish activity")
                        .code,
                    McpErrorCode::RequestCancelled
                );
            } else {
                assert!(
                    ctx.ensure_live().is_ok(),
                    "dropping a read only stops its worker"
                );
            }
            let ambient_cancelled = matches!(ending, ActivityReadEnd::AmbientCancellation);
            assert_eq!(request_cx.is_cancel_requested(), ambient_cancelled);
            assert_eq!(sibling.ensure_live().is_err(), ambient_cancelled);
            assert_eq!(
                ctx.deadline_expired(),
                matches!(ending, ActivityReadEnd::RequestDeadline)
            );
        });
    }

    #[test]
    fn reservation_activity_worker_observes_dispatch_cancellation() {
        assert_activity_read_stops(ActivityReadEnd::AmbientCancellation);
    }

    #[test]
    fn reservation_activity_worker_observes_request_cancellation() {
        assert_activity_read_stops(ActivityReadEnd::RequestCancellation);
    }

    #[test]
    fn reservation_activity_worker_observes_request_deadline() {
        assert_activity_read_stops(ActivityReadEnd::RequestDeadline);
    }

    #[test]
    fn reservation_activity_worker_stops_when_read_future_is_dropped() {
        assert_activity_read_stops(ActivityReadEnd::DroppedFuture);
    }

    #[test]
    fn reservation_activity_budget_expiry_preserves_request_liveness() {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .blocking_threads(1, 1)
            .build()
            .expect("activity test runtime");
        runtime.block_on(async {
            let ctx = McpContext::new(asupersync::Cx::for_testing(), 1);
            let continued =
                reservation_activity_blocking(&ctx, Duration::ZERO, |keep_going| keep_going())
                    .await
                    .expect("optional enrichment expiry is not a failed resource read");
            assert!(
                !continued,
                "exhausted enrichment cannot start more scan work"
            );
            assert!(ctx.ensure_live().is_ok());
            assert!(!ctx.cx().is_cancel_requested());
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reservation_candidate_inventory_does_not_read_tracked_file_contents() {
        fn thread_read_chars() -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read current thread I/O counters")
                .lines()
                .find_map(|line| line.strip_prefix("rchar: "))
                .expect("rchar counter")
                .parse()
                .expect("numeric rchar counter")
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let repo = reservation_scan_repo(root);
        let file = std::fs::File::create(root.join("large.bin")).expect("create sparse file");
        file.set_len(16 * 1024 * 1024).expect("size sparse file");
        run_git(root, &["add", "large.bin"]);
        // Identical bytes with different stat information force a Git status
        // diff to read/hash the entire file. Reservation activity only needs
        // the path and mtime, even when the file is much larger than its budget.
        file.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .expect("invalidate index stat information");

        let before = thread_read_chars();
        let (paths, incomplete) = reservation_repo_candidate_paths(&repo, &mut || true);
        let read_chars = thread_read_chars().saturating_sub(before);

        assert!(!incomplete);
        assert!(paths.iter().any(|path| path == "large.bin"));
        assert!(
            read_chars < 1024 * 1024,
            "metadata inventory must not read the 16 MiB tracked payload: read {read_chars} bytes"
        );
    }

    #[test]
    fn reservation_candidate_inventory_preserves_git_ignore_and_tracked_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).expect("create workspace");
        let repo = reservation_scan_repo(&root);
        for directory in ["ignored", "src", "untracked/deep"] {
            std::fs::create_dir_all(root.join(directory)).expect("create directory");
        }
        for path in [
            "tracked.rs",
            "ignored/tracked.rs",
            "ignored/untracked.rs",
            "src/kept.rs",
            "src/local.log",
            "from-info.txt",
            "from-global.txt",
            "untracked/deep/new.rs",
        ] {
            std::fs::write(root.join(path), path).expect("write fixture");
        }
        std::fs::write(root.join(".gitignore"), "ignored/\n").expect("repository ignores");
        std::fs::write(root.join("src/.gitignore"), "*.log\n").expect("nested ignores");
        std::fs::write(repo.path().join("info/exclude"), "from-info.txt\n")
            .expect("local excludes");
        let global = tmp.path().join("global-excludes");
        std::fs::write(&global, "from-global.txt\n").expect("global excludes");
        repo.config()
            .expect("repository config")
            .set_str("core.excludesFile", global.to_str().expect("fixture path"))
            .expect("configure global excludes");
        run_git(&root, &["add", "tracked.rs"]);
        run_git(&root, &["add", "-f", "ignored/tracked.rs"]);
        // Tracked paths stay candidates independently of their current Git
        // status or ignore rules. Contents are irrelevant to the inventory.
        std::fs::write(root.join("tracked.rs"), "modified\n").expect("modify tracked file");

        let (paths, incomplete) = reservation_repo_candidate_paths(&repo, &mut || true);
        let actual: std::collections::BTreeSet<_> = paths.into_iter().collect();
        let output = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["ls-files", "-c", "-o", "--exclude-standard"])
            .output()
            .expect("query real Git path inventory");
        assert!(output.status.success());
        let expected: std::collections::BTreeSet<_> = String::from_utf8(output.stdout)
            .expect("UTF-8 fixture paths")
            .lines()
            .map(str::to_string)
            .collect();
        assert!(!incomplete);
        assert_eq!(actual, expected);
        assert!(actual.contains("ignored/tracked.rs"));
        assert!(actual.contains("untracked/deep/new.rs"));
        assert!(!actual.contains("ignored/untracked.rs"));
        assert!(!actual.contains("src/local.log"));
        assert!(!actual.contains("from-info.txt"));
        assert!(!actual.contains("from-global.txt"));
        assert!(actual.iter().all(|path| !path.starts_with(".git/")));
    }

    #[test]
    fn reservation_untracked_inventory_stops_on_entry_budget_and_cancellation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        for index in 0..32 {
            std::fs::write(tmp.path().join(format!("untracked-{index}.rs")), "x\n")
                .expect("write untracked file");
        }
        let tracked = HashSet::new();
        let mut paths = Vec::new();
        assert!(reservation_untracked_candidate_paths(
            &repo,
            &tracked,
            &mut paths,
            4,
            &mut || true,
        ));
        assert!(paths.len() <= 4, "entry budget must bound discovery itself");

        paths.clear();
        let mut checkpoints = 0;
        assert!(reservation_untracked_candidate_paths(
            &repo,
            &tracked,
            &mut paths,
            usize::MAX,
            &mut || {
                checkpoints += 1;
                checkpoints < 5
            },
        ));
        assert_eq!(checkpoints, 5, "no work starts after cancellation");
        assert!(paths.len() < 32);

        paths.clear();
        assert!(!reservation_untracked_candidate_paths(
            &repo,
            &tracked,
            &mut paths,
            64,
            &mut || true,
        ));
        assert_eq!(paths.len(), 32, "a later read can finish the inventory");
    }

    #[test]
    fn reservation_untracked_nested_repository_cannot_prove_inactivity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).expect("create nested workspace");
        let _nested_repo = reservation_scan_repo(&nested);
        std::fs::write(nested.join("active.rs"), "new work\n").expect("nested work");

        let (paths, incomplete) = reservation_repo_candidate_paths(&repo, &mut || true);

        assert_eq!(paths, vec!["nested/".to_string()]);
        assert!(
            incomplete,
            "a nested repository's root mtime cannot prove its contents are quiet"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reservation_glob_activity_preserves_literal_backslashes_in_unix_filenames() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let repo = reservation_scan_repo(root);
        let old = std::fs::File::create(root.join("old.rs")).expect("create stale tracked file");
        old.set_times(
            std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        )
        .expect("old tracked mtime");
        run_git(root, &["add", "old.rs"]);
        let recent = std::fs::File::create(root.join("recent\\edit.rs"))
            .expect("create literal backslash filename");
        recent
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + Duration::from_mins(28_333_335)),
            )
            .expect("more recent untracked mtime");

        let (paths, incomplete) = reservation_repo_candidate_paths(&repo, &mut || true);
        assert!(!incomplete);
        assert!(paths.iter().any(|path| path == "recent\\edit.rs"));
        assert!(!paths.iter().any(|path| path == "recent/edit.rs"));
        let patterns = ["*.rs".to_string()];
        let activity = reservation_compute_patterns_activity(
            Some(root),
            Some(root),
            Some(Path::new("")),
            &patterns,
            i64::MIN,
            &mut || true,
        );
        assert!(activity[&patterns[0]].matches);
        assert!(!activity[&patterns[0]].fs_activity_incomplete);
        assert_eq!(
            activity[&patterns[0]].fs_activity_micros,
            Some(1_700_000_100_000_000),
            "a stale tracked match must not hide a more recent literal-backslash path"
        );
    }

    #[test]
    fn reservation_tracked_submodule_cannot_prove_inactivity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).expect("create submodule workspace");
        let nested_repo = reservation_scan_repo(&nested);
        std::fs::write(nested.join("active.rs"), "nested work\n").expect("nested work");
        let mut nested_index = nested_repo.index().expect("submodule index");
        nested_index
            .add_path(Path::new("active.rs"))
            .expect("stage nested work");
        let tree_id = nested_index.write_tree().expect("nested tree");
        let tree = nested_repo.find_tree(tree_id).expect("nested tree object");
        let signature = git2::Signature::now("Test", "test@example.com").expect("signature");
        nested_repo
            .commit(Some("HEAD"), &signature, &signature, "nested", &tree, &[])
            .expect("commit nested work");
        run_git(tmp.path(), &["add", "nested"]);
        let index = repo.index().expect("outer index");
        assert_eq!(
            index
                .get_path(Path::new("nested"), 0)
                .expect("gitlink")
                .mode,
            0o160_000
        );

        let (paths, incomplete) = reservation_repo_candidate_paths(&repo, &mut || true);

        assert!(paths.iter().any(|path| path == "nested"));
        assert!(incomplete, "opaque tracked submodule activity is unknown");
    }

    #[test]
    fn reservation_compute_pattern_activity_glob_uses_git_pathspec_magic() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        std::fs::create_dir_all(root.join("src")).expect("create src dir");
        std::fs::write(root.join("src/lib.rs"), "fn main() {}\n").expect("write file");

        run_git(root, &["init", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "init"]);

        let (repo_root, workspace_rel) =
            reservation_open_repo_root(root).expect("repo root discoverable");
        let activity = reservation_compute_pattern_activity(
            Some(root),
            Some(repo_root.as_path()),
            Some(workspace_rel.as_path()),
            "src/**",
        );
        assert!(activity.matches);
        assert!(activity.git_activity_micros.is_some());

        let unmatched = reservation_compute_pattern_activity(
            Some(root),
            Some(repo_root.as_path()),
            Some(workspace_rel.as_path()),
            "nope/**",
        );
        assert!(!unmatched.matches);
        assert!(unmatched.git_activity_micros.is_none());
    }

    #[test]
    fn reservation_compute_pattern_activity_glob_tracks_matched_file_mtime() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        std::fs::create_dir_all(root.join("src")).expect("create src dir");
        std::fs::write(root.join("src/lib.rs"), "fn main() {}\n").expect("write file");

        run_git(root, &["init", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "init"]);

        let (repo_root, workspace_rel) =
            reservation_open_repo_root(root).expect("repo root discoverable");
        let before = reservation_compute_pattern_activity(
            Some(root),
            Some(repo_root.as_path()),
            Some(workspace_rel.as_path()),
            "src/*.rs",
        );
        assert!(before.matches);
        let before_fs = before.fs_activity_micros.expect("initial fs activity");

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(root.join("src/lib.rs"), "fn updated() {}\n").expect("rewrite file");

        let after = reservation_compute_pattern_activity(
            Some(root),
            Some(repo_root.as_path()),
            Some(workspace_rel.as_path()),
            "src/*.rs",
        );
        let after_fs = after.fs_activity_micros.expect("updated fs activity");
        assert!(after_fs >= before_fs);
    }

    fn commit_at(repo_root: &Path, message: &str, epoch_seconds: i64) {
        let date = format!("{epoch_seconds} +0000");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["commit", "-q", "-m", message])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("run git commit");
        assert!(
            out.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// GH #337: the batched computation (one repository context, one history
    /// walk) must give exactly the per-pattern result for every pattern.
    #[test]
    fn reservation_compute_patterns_activity_matches_per_pattern_results() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, body).expect("write");
        };

        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        write("src/a.rs", "a1\n");
        write("src/b.rs", "b1\n");
        write("docs/guide.md", "g1\n");
        write("README.md", "r1\n");
        write(".gitignore", "ignored/\n");
        run_git(root, &["add", "."]);
        commit_at(root, "root", 1_700_000_000);
        write("src/a.rs", "a2\n");
        run_git(root, &["add", "."]);
        commit_at(root, "touch a", 1_700_000_100);
        write("docs/guide.md", "g2\n");
        write("docs/deep/notes.md", "n1\n");
        run_git(root, &["add", "."]);
        commit_at(root, "touch docs", 1_700_000_200);
        write("README.md", "r2\n");
        run_git(root, &["add", "."]);
        commit_at(root, "touch readme", 1_700_000_300);
        // Untracked and ignored files are not history; the ignored one must
        // not count as a repository match.
        write("untracked/new.txt", "u\n");
        write("ignored/skip.txt", "i\n");

        let (repo_root, workspace_rel) =
            reservation_open_repo_root(root).expect("repo root discoverable");
        let patterns: Vec<String> = [
            "src/**",
            "src/a.rs",
            "src/b.rs",
            "src/*.rs",
            "docs",
            "docs/",
            "docs/**/*.md",
            "*.md",
            "**/*.md",
            "README.md",
            "untracked/*.txt",
            "ignored/*.txt",
            "nope/**",
            "missing.rs",
            "./src/b.rs",
            "",
            "src/**",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();

        let batched = reservation_compute_patterns_activity(
            Some(root),
            Some(repo_root.as_path()),
            Some(workspace_rel.as_path()),
            &patterns,
            i64::MIN,
            &mut || true,
        );
        for pattern in &patterns {
            let single = reservation_compute_pattern_activity(
                Some(root),
                Some(repo_root.as_path()),
                Some(workspace_rel.as_path()),
                pattern,
            );
            assert_eq!(
                batched.get(pattern),
                Some(&single),
                "pattern {pattern:?} diverged from the per-pattern computation"
            );
        }

        // Spot-check the history values the walk must find.
        let git = |pattern: &str| batched[pattern].git_activity_micros;
        assert_eq!(git("src/b.rs"), Some(1_700_000_000_000_000));
        assert_eq!(git("src/a.rs"), Some(1_700_000_100_000_000));
        assert_eq!(git("src/**"), Some(1_700_000_100_000_000));
        assert_eq!(git("docs"), Some(1_700_000_200_000_000));
        assert_eq!(git("*.md"), Some(1_700_000_300_000_000));
        assert!(batched["untracked/*.txt"].matches);
        assert_eq!(git("untracked/*.txt"), None);
        assert!(!batched["nope/**"].matches);
        assert!(!batched["missing.rs"].matches);
    }

    #[test]
    fn reservation_compute_patterns_activity_without_workspace_or_repo() {
        let patterns = vec!["src/**".to_string(), "a.rs".to_string()];
        let none = reservation_compute_patterns_activity(
            None,
            None,
            None,
            &patterns,
            i64::MIN,
            &mut || true,
        );
        assert_eq!(none.len(), 2);
        assert!(
            none.values()
                .all(|a| *a == ReservationPatternActivity::default())
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("a.rs"), "x\n").expect("write");
        let plain = reservation_compute_patterns_activity(
            Some(tmp.path()),
            None,
            None,
            &patterns,
            i64::MIN,
            &mut || true,
        );
        for pattern in &patterns {
            let single =
                reservation_compute_pattern_activity(Some(tmp.path()), None, None, pattern);
            assert_eq!(plain.get(pattern), Some(&single), "{pattern}");
        }
        assert!(plain["a.rs"].matches);
        assert_eq!(plain["a.rs"].git_activity_micros, None);
    }

    fn reservation_scan_repo(root: &Path) -> git2::Repository {
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("main");
        git2::Repository::init_opts(root, &options).expect("initialize scan fixture")
    }

    fn reservation_scan_add_file(
        repo: &git2::Repository,
        index: &mut git2::Index,
        path: &str,
        content: &str,
        mode: u32,
    ) {
        let id = repo.blob(content.as_bytes()).expect("write fixture blob");
        index
            .add(&git2::IndexEntry {
                ctime: git2::IndexTime::new(0, 0),
                mtime: git2::IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode,
                uid: 0,
                gid: 0,
                file_size: u32::try_from(content.len()).expect("fixture file size"),
                id,
                flags: 0,
                flags_extended: 0,
                path: path.as_bytes().to_vec(),
            })
            .expect("add fixture index entry");
    }

    fn reservation_scan_commit(
        repo: &git2::Repository,
        index: &mut git2::Index,
        parents: &[git2::Oid],
        seconds: i64,
    ) -> git2::Oid {
        let tree_id = index.write_tree_to(repo).expect("write fixture tree");
        let tree = repo.find_tree(tree_id).expect("load fixture tree");
        let parents: Vec<_> = parents
            .iter()
            .map(|id| repo.find_commit(*id).expect("load fixture parent"))
            .collect();
        let parent_refs: Vec<_> = parents.iter().collect();
        let signature = git2::Signature::new(
            "Reservation Scan Test",
            "scan@example.com",
            &git2::Time::new(seconds, 0),
        )
        .expect("fixture signature");
        repo.commit(
            None,
            &signature,
            &signature,
            "reservation scan fixture",
            &tree,
            &parent_refs,
        )
        .expect("write fixture commit")
    }

    fn reservation_scan_set_head(repo: &git2::Repository, head: git2::Oid) {
        repo.reference("refs/heads/main", head, true, "scan fixture")
            .expect("set fixture branch");
    }

    #[test]
    fn reservation_activity_keeps_filesystem_failure_after_complete_git_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(&repo, &mut index, "target.rs", "tracked\n", 0o100_644);
        let head = reservation_scan_commit(&repo, &mut index, &[], epoch);
        reservation_scan_set_head(&repo, head);
        std::fs::write(tmp.path().join("target.rs"), "tracked\n").expect("working file");
        // Git history remains readable while path enumeration cannot establish
        // which tracked or untracked files the glob covers.
        std::fs::write(repo.path().join("index"), b"invalid index").expect("corrupt fixture index");

        let activities = reservation_compute_patterns_activity(
            Some(tmp.path()),
            Some(tmp.path()),
            Some(Path::new("")),
            &["*.rs".to_string()],
            epoch * 1_000_000,
            &mut || true,
        );
        let activity = &activities["*.rs"];
        assert!(activity.matches);
        assert!(activity.fs_activity_incomplete);
        assert_eq!(activity.git_activity_micros, Some(epoch * 1_000_000));
        assert!(!activity.git_activity_incomplete);
    }

    #[test]
    fn reservation_activity_checks_recent_committed_deletions_of_missing_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(&repo, &mut index, "removed.rs", "old\n", 0o100_644);
        let first = reservation_scan_commit(&repo, &mut index, &[], epoch);
        index
            .remove_path(Path::new("removed.rs"))
            .expect("remove only in-memory fixture entry");
        let head = reservation_scan_commit(&repo, &mut index, &[first], epoch + 10);
        reservation_scan_set_head(&repo, head);

        let patterns = ["removed.rs".to_string(), "removed.*".to_string()];
        let activities = reservation_compute_patterns_activity(
            Some(tmp.path()),
            Some(tmp.path()),
            Some(Path::new("")),
            &patterns,
            (epoch + 1) * 1_000_000,
            &mut || true,
        );
        for pattern in patterns {
            let activity = &activities[&pattern];
            assert!(!activity.matches, "{pattern}");
            assert!(!activity.fs_activity_incomplete, "{pattern}");
            assert_eq!(
                activity.git_activity_micros,
                Some((epoch + 10) * 1_000_000),
                "{pattern}"
            );
            assert!(!activity.git_activity_incomplete, "{pattern}");
        }
    }

    #[test]
    fn reservation_activity_distinguishes_missing_child_from_unavailable_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            reservation_literal_fs_activity(tmp.path(), "missing.rs", &mut || true),
            (false, None, false)
        );
        assert_eq!(
            reservation_literal_fs_activity(
                &tmp.path().join("missing-workspace"),
                "missing.rs",
                &mut || true,
            ),
            (false, None, true)
        );
        assert_eq!(
            reservation_literal_fs_activity(tmp.path(), "missing.rs", &mut || false),
            (false, None, true)
        );
        assert_eq!(
            reservation_literal_fs_activity(tmp.path(), "../outside.rs", &mut || true),
            (false, None, true)
        );
        let matcher = reservation_glob_matcher("**/*.rs").expect("fixture glob");
        let (_, _, incomplete) = reservation_glob_walk_latest_micros(
            tmp.path(),
            &tmp.path().join("unavailable"),
            &matcher,
            false,
            &mut || true,
        );
        assert!(incomplete, "failed directory reads cannot prove inactivity");
    }

    #[cfg(unix)]
    #[test]
    fn reservation_activity_does_not_follow_symlinks_or_lossy_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let external = tempfile::tempdir().expect("external directory");
        symlink(external.path(), tmp.path().join("linked")).expect("fixture symlink");
        assert_eq!(
            reservation_literal_fs_activity(tmp.path(), "linked/missing.rs", &mut || true),
            (false, None, true)
        );
        let matcher = reservation_glob_matcher("**/*.rs").expect("fixture glob");
        let (_, _, incomplete) = reservation_glob_walk_latest_micros(
            tmp.path(),
            tmp.path(),
            &matcher,
            false,
            &mut || true,
        );
        assert!(
            incomplete,
            "skipping a linked subtree leaves its activity unknown"
        );

        let names = tempfile::tempdir().expect("non-UTF8 fixture");
        std::fs::write(
            names.path().join(OsString::from_vec(vec![0xff])),
            "activity",
        )
        .expect("non-UTF8 fixture file");
        let (_, _, incomplete) = reservation_glob_walk_latest_micros(
            names.path(),
            names.path(),
            &matcher,
            false,
            &mut || true,
        );
        assert!(
            incomplete,
            "lossy path conversion cannot establish a complete scan"
        );
    }

    #[test]
    fn reservation_git_scan_bounds_deep_and_uncommitted_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(&repo, &mut index, "src/target.rs", "root only\n", 0o100_644);
        // Unrelated wide trees used to be diffed on every commit while the
        // read searched for the root-only reservation or an uncommitted file.
        for number in 0..256 {
            reservation_scan_add_file(
                &repo,
                &mut index,
                &format!("docs/plans/plan-{number}.md"),
                "initial\n",
                0o100_644,
            );
        }
        let mut head = reservation_scan_commit(&repo, &mut index, &[], epoch);
        for number in 1..=64 {
            reservation_scan_add_file(
                &repo,
                &mut index,
                &format!("docs/plans/plan-{number}.md"),
                "updated\n",
                0o100_644,
            );
            head = reservation_scan_commit(&repo, &mut index, &[head], epoch + number);
        }
        reservation_scan_set_head(&repo, head);
        std::fs::write(tmp.path().join("untracked.rs"), "not committed\n")
            .expect("write untracked fixture");

        let specs = [
            "src/target.rs",
            "untracked.rs",
            "docs/plans/plan-64.md",
            "missing.rs",
        ]
        .map(str::to_string);
        let scan = reservation_git_latest_activity_micros_batch(
            &repo,
            &specs,
            epoch * 1_000_000,
            8,
            &mut || true,
        );

        assert_eq!(scan.scanned_commits, 8);
        assert_eq!(scan.activities.len(), specs.len());
        assert_eq!(scan.activities[2].micros, Some((epoch + 64) * 1_000_000));
        assert!(!scan.activities[2].incomplete);
        for slot in [0, 1, 3] {
            assert_eq!(scan.activities[slot].micros, None, "{}", specs[slot]);
            assert!(scan.activities[slot].incomplete, "{}", specs[slot]);
        }
    }

    #[test]
    fn reservation_git_scan_tracks_root_globs_directories_modes_and_deletions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        for path in [
            "src/root_only.rs",
            "src/deleted.rs",
            "scripts/run.sh",
            "docs/deep/guide.md",
            "docs-other/guide.md",
        ] {
            reservation_scan_add_file(&repo, &mut index, path, "original\n", 0o100_644);
        }
        let mut head = reservation_scan_commit(&repo, &mut index, &[], epoch);
        // Same blob, different executable bit: an OID-only comparison misses it.
        reservation_scan_add_file(&repo, &mut index, "scripts/run.sh", "original\n", 0o100_755);
        head = reservation_scan_commit(&repo, &mut index, &[head], epoch + 10);
        reservation_scan_add_file(
            &repo,
            &mut index,
            "docs/deep/guide.md",
            "changed\n",
            0o100_644,
        );
        head = reservation_scan_commit(&repo, &mut index, &[head], epoch + 20);
        // Remove only the in-memory index entry to model a committed deletion.
        index
            .remove_path(Path::new("src/deleted.rs"))
            .expect("remove fixture index entry");
        head = reservation_scan_commit(&repo, &mut index, &[head], epoch + 30);
        reservation_scan_add_file(
            &repo,
            &mut index,
            "docs-other/guide.md",
            "later\n",
            0o100_644,
        );
        head = reservation_scan_commit(&repo, &mut index, &[head], epoch + 40);
        reservation_scan_set_head(&repo, head);

        let specs = [
            "src/root_only.rs",
            ":(glob)src/root_*.rs",
            "scripts/run.sh",
            "docs",
            "docs/",
            ":(glob)docs/**/*.md",
            "src/deleted.rs",
            ":(glob)src/deleted.*",
            "docs-other/guide.md",
            "missing.rs",
        ]
        .map(str::to_string);
        let expected_seconds = [
            Some(epoch),
            Some(epoch),
            Some(epoch + 10),
            Some(epoch + 20),
            Some(epoch + 20),
            Some(epoch + 20),
            Some(epoch + 30),
            Some(epoch + 30),
            Some(epoch + 40),
            None,
        ];
        let scan = reservation_git_latest_activity_micros_batch(
            &repo,
            &specs,
            epoch * 1_000_000,
            16,
            &mut || true,
        );

        assert_eq!(scan.scanned_commits, 5);
        assert_eq!(scan.activities.len(), specs.len());
        for ((activity, expected), spec) in scan.activities.iter().zip(expected_seconds).zip(specs)
        {
            assert_eq!(activity.micros, expected.map(|ts| ts * 1_000_000), "{spec}");
            assert!(!activity.incomplete, "{spec}");
        }
    }

    #[test]
    fn reservation_git_scan_keeps_recent_ancestors_behind_older_children() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(
            &repo,
            &mut index,
            "target.rs",
            "recent ancestor\n",
            0o100_644,
        );
        let ancestor = reservation_scan_commit(&repo, &mut index, &[], epoch + 100);
        reservation_scan_add_file(&repo, &mut index, "other.rs", "older child\n", 0o100_644);
        let head = reservation_scan_commit(&repo, &mut index, &[ancestor], epoch - 100);
        reservation_scan_set_head(&repo, head);

        let scan = reservation_git_latest_activity_micros_batch(
            &repo,
            &["target.rs".to_string(), "other.rs".to_string()],
            epoch * 1_000_000,
            8,
            &mut || true,
        );

        assert_eq!(scan.scanned_commits, 2);
        assert_eq!(scan.activities[0].micros, Some((epoch + 100) * 1_000_000));
        assert!(!scan.activities[0].incomplete);
        assert_eq!(scan.activities[1].micros, None);
        assert!(!scan.activities[1].incomplete);
    }

    #[test]
    fn reservation_git_scan_visits_merged_side_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(&repo, &mut index, "root.rs", "root\n", 0o100_644);
        let root = reservation_scan_commit(&repo, &mut index, &[], epoch - 300);
        let root_tree = repo
            .find_commit(root)
            .expect("root commit")
            .tree()
            .expect("root tree");
        reservation_scan_add_file(&repo, &mut index, "main.rs", "main\n", 0o100_644);
        let main = reservation_scan_commit(&repo, &mut index, &[root], epoch - 200);
        let mut side_index = git2::Index::new().expect("side index");
        side_index.read_tree(&root_tree).expect("copy root tree");
        reservation_scan_add_file(&repo, &mut side_index, "side.rs", "side\n", 0o100_644);
        let side = reservation_scan_commit(&repo, &mut side_index, &[root], epoch + 100);
        // Keep the first parent's tree, so only a visit to the merged side
        // commit can find side.rs. The merge's own clock is older as well.
        let merge = reservation_scan_commit(&repo, &mut index, &[main, side], epoch - 100);
        reservation_scan_set_head(&repo, merge);

        let scan = reservation_git_latest_activity_micros_batch(
            &repo,
            &["side.rs".to_string(), "missing.rs".to_string()],
            epoch * 1_000_000,
            8,
            &mut || true,
        );

        assert_eq!(scan.scanned_commits, 4);
        assert_eq!(scan.activities[0].micros, Some((epoch + 100) * 1_000_000));
        assert!(!scan.activities[0].incomplete);
        assert_eq!(scan.activities[1].micros, None);
        assert!(!scan.activities[1].incomplete);
    }

    #[test]
    fn reservation_git_scan_cutoff_is_inclusive_and_zero_budget_is_unknown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let mut index = git2::Index::new().expect("fixture index");
        let epoch = 1_700_000_000;
        reservation_scan_add_file(&repo, &mut index, "target.rs", "at cutoff\n", 0o100_644);
        let head = reservation_scan_commit(&repo, &mut index, &[], epoch);
        reservation_scan_set_head(&repo, head);
        let specs = ["target.rs".to_string()];
        for (cutoff, expected) in [
            (epoch * 1_000_000, Some(epoch * 1_000_000)),
            (epoch * 1_000_000 + 1, None),
        ] {
            let scan =
                reservation_git_latest_activity_micros_batch(&repo, &specs, cutoff, 8, &mut || {
                    true
                });
            assert_eq!(scan.scanned_commits, 1);
            assert_eq!(scan.activities[0].micros, expected);
            assert!(!scan.activities[0].incomplete);
        }

        let scan = reservation_git_latest_activity_micros_batch(
            &repo,
            &specs,
            epoch * 1_000_000,
            0,
            &mut || true,
        );
        assert_eq!(scan.scanned_commits, 0);
        assert_eq!(scan.activities[0].micros, None);
        assert!(scan.activities[0].incomplete);
    }

    #[test]
    fn reservation_git_scan_empty_patterns_and_unborn_head_are_complete() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let empty = reservation_git_latest_activity_micros_batch(&repo, &[], 0, 8, &mut || true);
        assert!(empty.activities.is_empty());
        assert_eq!(empty.scanned_commits, 0);

        let unborn = reservation_git_latest_activity_micros_batch(
            &repo,
            &["target.rs".to_string()],
            0,
            8,
            &mut || true,
        );
        assert_eq!(unborn.scanned_commits, 0);
        assert_eq!(unborn.activities.len(), 1);
        assert_eq!(unborn.activities[0].micros, None);
        assert!(!unborn.activities[0].incomplete);
    }

    // Preserve the additional real-Git regressions from the concurrent GH#385
    // fix while exercising the lazy scanner's recent-cutoff/keep-going API.
    fn bounded_activity_history() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        std::fs::write(root.join("cold.rs"), "old\n").expect("write cold");
        std::fs::write(root.join("hot.rs"), "0\n").expect("write hot");
        run_git(root, &["add", "."]);
        commit_at(root, "root", 1_700_000_000);
        for revision in 1..=3 {
            std::fs::write(root.join("hot.rs"), format!("{revision}\n")).expect("update hot");
            run_git(root, &["add", "hot.rs"]);
            commit_at(root, "hot", 1_700_000_000 + revision * 100);
        }
        tmp
    }

    #[test]
    fn reservation_git_activity_budget_preserves_partial_results() {
        let tmp = bounded_activity_history();
        let repo = git2::Repository::open(tmp.path()).expect("open");
        let specs = vec![
            "hot.rs".to_string(),
            "cold.rs".to_string(),
            "never.rs".to_string(),
        ];
        let bounded =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 1, &mut || true);
        assert_eq!(bounded.scanned_commits, 1);
        assert_eq!(bounded.activities[0].micros, Some(1_700_000_300_000_000));
        assert!(!bounded.activities[0].incomplete);
        for activity in &bounded.activities[1..] {
            assert_eq!(activity.micros, None);
            assert!(activity.incomplete);
        }

        // Real history exhaustion, not a cutoff, proves no matching commit.
        let complete =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || true);
        assert_eq!(complete.scanned_commits, 4);
        assert!(
            complete
                .activities
                .iter()
                .all(|activity| !activity.incomplete)
        );
        assert_eq!(complete.activities[0].micros, bounded.activities[0].micros);
        assert_eq!(complete.activities[1].micros, Some(1_700_000_000_000_000));
        assert_eq!(complete.activities[2].micros, None);
    }

    #[test]
    fn reservation_git_activity_cancellation_keeps_already_resolved_patterns() {
        let tmp = bounded_activity_history();
        let repo = git2::Repository::open(tmp.path()).expect("open");
        let specs = vec!["hot.rs".to_string(), "cold.rs".to_string()];
        // Establish the checkpoints needed for one completed commit, rather
        // than coupling cancellation to a hardcoded number of object loads.
        let mut first_commit_checkpoints = 0;
        let first_commit =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 1, &mut || {
                first_commit_checkpoints += 1;
                true
            });
        assert_eq!(first_commit.scanned_commits, 1);
        assert_eq!(
            first_commit.activities[0].micros,
            Some(1_700_000_300_000_000)
        );
        assert!(!first_commit.activities[0].incomplete);
        assert!(first_commit.activities[1].incomplete);

        let mut checkpoints = 0;
        let interrupted =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || {
                checkpoints += 1;
                checkpoints <= first_commit_checkpoints
            });
        assert!(checkpoints > first_commit_checkpoints);
        assert_eq!(interrupted.scanned_commits, 1);
        assert_eq!(
            interrupted.activities[0].micros,
            Some(1_700_000_300_000_000)
        );
        assert!(!interrupted.activities[0].incomplete);
        assert_eq!(interrupted.activities[1].micros, None);
        assert!(interrupted.activities[1].incomplete);
    }

    #[test]
    fn reservation_git_activity_deadline_and_dropped_request_leave_history_unknown() {
        let tmp = bounded_activity_history();
        let repo = git2::Repository::open(tmp.path()).expect("open");
        let specs = vec!["cold.rs".to_string()];
        let deadline = Instant::now();
        let expired =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || {
                Instant::now() < deadline
            });
        assert_eq!(expired.scanned_commits, 0);
        assert_eq!(expired.activities[0].micros, None);
        assert!(expired.activities[0].incomplete);

        let cancelled = Arc::new(AtomicBool::new(false));
        let awaiting_request = ReservationActivityCancelOnDrop(Arc::clone(&cancelled));
        drop(awaiting_request);
        let dropped =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || {
                !cancelled.load(Ordering::Acquire)
            });
        assert_eq!(dropped.scanned_commits, 0);
        assert_eq!(dropped.activities[0].micros, None);
        assert!(dropped.activities[0].incomplete);
    }

    #[test]
    fn reservation_git_activity_distinguishes_unborn_history_from_missing_objects() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = reservation_scan_repo(tmp.path());
        let specs = vec!["cold.rs".to_string()];
        let unborn =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || true);
        assert_eq!(unborn.scanned_commits, 0);
        assert_eq!(unborn.activities[0].micros, None);
        assert!(!unborn.activities[0].incomplete);

        // A real commit with an unavailable tree is not an empty history.
        // Keep the object intact as evidence; no fixture object is removed.
        let commit = repo
            .odb()
            .expect("odb")
            .write(
                git2::ObjectType::Commit,
                b"tree 1111111111111111111111111111111111111111\nauthor Test <test@example.com> 1700000000 +0000\ncommitter Test <test@example.com> 1700000000 +0000\n\nbroken tree\n",
            )
            .expect("write commit");
        repo.reference("refs/heads/main", commit, true, "missing tree fixture")
            .expect("reference");
        repo.set_head("refs/heads/main").expect("head");
        let broken =
            reservation_git_latest_activity_micros_batch(&repo, &specs, i64::MIN, 8, &mut || true);
        assert_eq!(broken.scanned_commits, 1);
        assert_eq!(broken.activities[0].micros, None);
        assert!(broken.activities[0].incomplete);
    }
}

/// File reservation entry (matches Python output format)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileReservationResourceEntry {
    pub id: i64,
    pub agent: String,
    pub path_pattern: String,
    pub exclusive: bool,
    pub reason: String,
    pub created_ts: Option<String>,
    pub expires_ts: Option<String>,
    pub released_ts: Option<String>,
    pub stale: bool,
    pub stale_reasons: Vec<String>,
    pub last_agent_activity_ts: Option<String>,
    pub last_mail_activity_ts: Option<String>,
    /// Recent activity observed within a bounded Git scan; null can mean the
    /// scan was incomplete, as reported by `git_activity_unknown` in
    /// `stale_reasons`. It is not an exhaustive last-touch history lookup.
    pub last_git_activity_ts: Option<String>,
    pub last_filesystem_activity_ts: Option<String>,
}

fn retain_active_file_reservations(
    rows: &mut Vec<mcp_agent_mail_db::FileReservationRow>,
    now_micros: i64,
) {
    rows.retain(|row| reservation_row_is_active_at(row, now_micros));
}

fn reservation_row_is_logically_unreleased(row: &mcp_agent_mail_db::FileReservationRow) -> bool {
    row.released_ts.is_none_or(|ts| ts <= 0)
}

fn reservation_row_is_active_at(
    row: &mcp_agent_mail_db::FileReservationRow,
    now_micros: i64,
) -> bool {
    reservation_row_is_logically_unreleased(row) && row.expires_ts > now_micros
}

/// Get file reservations for a project.
///
/// Historical listings are paged with `limit` (default 20, max 250) and a
/// zero-based `offset`; independent ordinary pages are not a snapshot.
/// `snapshot_pages=true` instead materializes one bounded database snapshot,
/// then serves immutable pages through authenticated requests for five minutes.
/// Both snapshot modes include only the holders of returned reservations,
/// including retired holders, rather than the project's unrelated identities.
/// Ordinary activity hints share a 1,000-commit / 100 ms cooperative budget.
/// Unresolved Git activity is null and cannot establish staleness.
#[allow(clippy::too_many_lines)]
#[resource(
    uri = "resource://file_reservations/{slug}",
    description = "List file_reservations for a project, optionally filtering to active-only.\n\nWhy this exists\n---------------\n- File reservations communicate edit intent and reduce collisions across agents.\n- Surfacing them helps humans review ongoing work and resolve contention.\n\nParameters\n----------\nslug : str\n    Project slug or human key.\nactive_only : bool\n    If true (default), returns only unreleased, unexpired reservations.\nsnapshot : bool\n    If true, returns the complete bounded reservation set and project/holder identities from one database read snapshot. In both snapshot modes, agents contains only distinct holders of returned reservations, including retired holders; it is not a project roster. Does not accept limit or offset. Refuses more than 10000 reservations or holder identities, or more than 4 MiB JSON.\nsnapshot_pages : bool\n    If true, captures one immutable database snapshot of at most 100000 reservations or holder identities and 64 MiB, including repeated page metadata. Pages contain at most 250 rows and 4 MiB JSON. All pages are prepared before the first is returned. Does not accept snapshot or limit. One oversized row or holder roster is rejected.\nsnapshot_token, offset : str, int\n    Continue snapshot_pages=true with its opaque token and exact next_offset. Keep active_only and project unchanged. Every request is authenticated. Tokens expire five minutes after publication without renewal; server restart or mailbox replacement invalidates them. Unknown/expired tokens and invalid page boundaries are errors; restart from page zero rather than combining reads.\nsnapshot_release : bool\n    If true, releases cached pages after a completed or abandoned read; reservation rows are unchanged. Requires snapshot_pages=true and snapshot_token, and forbids offset, limit and snapshot. Only literal true or false is accepted. Every release is authenticated and an existing token must match the mailbox, project and active_only scope. Unknown, expired or already released tokens acknowledge released=false.\nlimit, offset : int\n    Pagination for ordinary reads; each page is capped at 250 rows. Independent pages are not a consistent snapshot.\n\nReturns\n-------\nWithout either snapshot mode: list[dict], each with { id, agent, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts } and activity hints. Activity enrichment shares a 100 ms cooperative budget and scans at most 1000 Git commits per page. last_git_activity_ts is a recent touch found within the configured activity grace period, not an exhaustive last-touch lookup. It is null when no recent touch was established. If filesystem or Git evidence is incomplete, stale_reasons includes filesystem_activity_unknown or git_activity_unknown and stale remains false. Cancelled or abandoned reads stop enrichment at its next checkpoint.\nWith snapshot=true: { schema_version: 1, complete: true, project, agents, active_only, captured_ts, count, reservations }. Each reservation also includes project_id and agent_id. Activity hints are omitted.\nWith snapshot_pages=true: { schema_version: 1, consistency: materialized_snapshot, supports_release: true, snapshot_token, project, agents, active_only, captured_ts, total_count, offset, count, next_offset, reservations }. Ordering is ascending (created_ts, id). next_offset is null only on the final page, including an empty history. A partial page can have a continuation. Individual pages never claim complete=true; verify all pages and total_count before treating their union as the complete captured database snapshot. captured_ts marks capture start; it is not an exact historical query timestamp. Concurrent grants, releases, renewals and deletions do not change a captured snapshot.\nWith snapshot_release=true: { schema_version: 1, snapshot_token, released }. Pages remain repeatable until explicit release or expiry. Only request release when the first validated page advertises supports_release=true; older servers may omit that capability.\n\nExample\n-------\n```json\n{\"jsonrpc\":\"2.0\",\"id\":\"r4\",\"method\":\"resources/read\",\"params\":{\"uri\":\"resource://file_reservations/backend-abc123?snapshot=true&active_only=true&format=json\"}}\n```\n\nFor large histories, start with snapshot_pages=true&active_only=false&format=json, then repeat that request with snapshot_token and the returned next_offset. After completion, release the token with snapshot_pages=true&active_only=false&snapshot_token=<token>&snapshot_release=true. Ordinary historical pages remain available with active_only=false&limit=250&offset=0, without snapshot guarantees."
)]
pub async fn file_reservations(ctx: &McpContext, slug: String) -> McpResult<String> {
    let (slug_str, query) = split_param_and_query(&slug);
    let active_only = query.get("active_only").is_none_or(|v| parse_bool_param(v));
    let snapshot_pages = query
        .get("snapshot_pages")
        .is_some_and(|value| parse_bool_param(value));
    if (query.contains_key("snapshot_token") || query.contains_key("snapshot_release"))
        && !snapshot_pages
    {
        return Err(paged_reservation_error(
            "PAGED_SNAPSHOT_INVALID_REQUEST",
            "snapshot_token and snapshot_release require snapshot_pages=true",
        ));
    }

    let pool = get_resource_db_pool(ctx.cx()).await?;

    let project = resolve_existing_resource_project(ctx, &pool, &slug_str).await?;

    let project_id = project.id.unwrap_or(0);

    if snapshot_pages {
        return paged_file_reservations(ctx, &pool, &project, active_only, &query).await;
    }

    if query
        .get("snapshot")
        .is_some_and(|value| parse_bool_param(value))
    {
        if query.contains_key("limit") || query.contains_key("offset") {
            return Err(McpError::new(
                McpErrorCode::InvalidParams,
                "complete reservation snapshots do not accept limit or offset",
            ));
        }
        let snapshot = reservation_snapshot_result(
            mcp_agent_mail_db::queries::file_reservation_snapshot(
                ctx.cx(),
                &pool,
                &project,
                active_only,
            )
            .await,
            false,
        )?;
        return reservation_snapshot_json(snapshot);
    }

    let config = &Config::get();
    let now_micros = mcp_agent_mail_db::now_micros();
    let inactivity_seconds =
        i64::try_from(config.file_reservation_inactivity_seconds).unwrap_or(i64::MAX);
    let grace_seconds =
        i64::try_from(config.file_reservation_activity_grace_seconds).unwrap_or(i64::MAX);
    let inactivity_micros = inactivity_seconds.saturating_mul(1_000_000);
    let grace_micros = grace_seconds.saturating_mul(1_000_000);

    // Optional workspace and repo roots for filesystem/git activity signals.
    let workspace = reservation_project_workspace_path(&project.human_key);
    let repo_info = workspace.as_deref().and_then(reservation_open_repo_root);
    let repo_root = repo_info.as_ref().map(|(root, _)| root.as_path());
    let workspace_rel = repo_info.as_ref().map(|(_, rel)| rel.as_path());
    let workspace_available = workspace.is_some();

    // Resource reads remain strictly read-only: a listing must not acquire a
    // write/coalescer lease for TTL or stale-reservation cleanup.  Lifecycle
    // cleanup belongs to explicit reservation write paths.  Apply the page in
    // SQLite before the per-row mail/filesystem/git enrichment below.
    let limit = parse_resource_limit(&query).min(FILE_RESERVATION_RESOURCE_LIMIT_MAX);
    let offset = parse_resource_offset(&query);

    // List only the requested reservation page for the resource output.
    let mut rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::list_file_reservations_page(
            ctx.cx(),
            &pool,
            project_id,
            active_only,
            limit,
            offset,
        )
        .await,
    )?;
    if active_only {
        // Defense in depth: enforce active-only semantics here too, so older DB
        // backends/query drift cannot leak released or expired reservations.
        retain_active_file_reservations(&mut rows, now_micros);
    }

    let agent_ids: Vec<i64> = rows.iter().map(|row| row.agent_id).collect();
    let agent_rows = db_outcome_to_mcp_result(
        mcp_agent_mail_db::queries::get_agents_by_ids(ctx.cx(), &pool, &agent_ids).await,
    )?;
    let agent_by_id: HashMap<i64, mcp_agent_mail_db::AgentRow> = agent_rows
        .into_iter()
        .filter_map(|row| row.id.map(|id| (id, row)))
        .collect();
    let mut mail_activity_cache: HashMap<i64, Option<i64>> =
        HashMap::with_capacity(agent_by_id.len());
    // One repository context and one history walk for every distinct
    // pattern on the page (GH #337).
    let mut distinct_patterns: Vec<String> = Vec::with_capacity(rows.len());
    for row in &rows {
        if !distinct_patterns.contains(&row.path_pattern) {
            distinct_patterns.push(row.path_pattern.clone());
        }
    }
    let pattern_activity: HashMap<String, ReservationPatternActivity> = if distinct_patterns
        .is_empty()
    {
        HashMap::new()
    } else {
        let workspace_clone = workspace.clone();
        let repo_root_clone = repo_root.map(std::path::PathBuf::from);
        let workspace_rel_clone = workspace_rel.map(std::path::PathBuf::from);
        reservation_activity_blocking(ctx, RESERVATION_ACTIVITY_TIME_BUDGET, move |keep_going| {
            reservation_compute_patterns_activity(
                workspace_clone.as_deref(),
                repo_root_clone.as_deref(),
                workspace_rel_clone.as_deref(),
                &distinct_patterns,
                now_micros.saturating_sub(grace_micros),
                keep_going,
            )
        })
        .await?
    };

    let mut reservations: Vec<FileReservationResourceEntry> = Vec::with_capacity(rows.len());
    for row in rows {
        let agent_name = agent_by_id.get(&row.agent_id).map_or_else(
            || format!("[unknown-agent-{}]", row.agent_id),
            |a| a.name.clone(),
        );
        let agent_last_active = agent_by_id.get(&row.agent_id).map(|a| a.last_active_ts);
        let last_agent_activity_ts = agent_last_active.map(micros_to_iso);

        let mail_activity = if let Some(val) = mail_activity_cache.get(&row.agent_id) {
            *val
        } else {
            let out = db_outcome_to_mcp_result(
                mcp_agent_mail_db::queries::get_agent_last_mail_activity(
                    ctx.cx(),
                    &pool,
                    row.agent_id,
                    project_id,
                )
                .await,
            )?;
            mail_activity_cache.insert(row.agent_id, out);
            out
        };

        let pat_activity = pattern_activity
            .get(&row.path_pattern)
            .cloned()
            .unwrap_or_default();

        let agent_inactive =
            agent_last_active.is_some_and(|ts| now_micros.saturating_sub(ts) > inactivity_micros);
        let agent_missing = agent_last_active.is_none();
        let recent_mail =
            mail_activity.is_some_and(|ts| now_micros.saturating_sub(ts) <= grace_micros);
        let recent_fs = pat_activity
            .fs_activity_micros
            .is_some_and(|ts| now_micros.saturating_sub(ts) <= grace_micros);
        let recent_git = pat_activity
            .git_activity_micros
            .is_some_and(|ts| now_micros.saturating_sub(ts) <= grace_micros);

        let stale = reservation_row_is_logically_unreleased(&row)
            && workspace_available
            && !pat_activity.fs_activity_incomplete
            && !pat_activity.git_activity_incomplete
            && (agent_missing || agent_inactive)
            && !(recent_mail || recent_fs || recent_git);

        let mut stale_reasons = Vec::with_capacity(4);
        if agent_missing {
            stale_reasons.push("agent_missing".to_string());
        } else if agent_inactive {
            stale_reasons.push(format!("agent_inactive>{inactivity_seconds}s"));
        } else {
            stale_reasons.push("agent_recently_active".to_string());
        }
        if recent_mail {
            stale_reasons.push("mail_activity_recent".to_string());
        } else {
            stale_reasons.push(format!("no_recent_mail_activity>{grace_seconds}s"));
        }
        if workspace_available {
            if pat_activity.fs_activity_incomplete {
                stale_reasons.push("filesystem_activity_unknown".to_string());
            } else if recent_fs {
                stale_reasons.push("filesystem_activity_recent".to_string());
            } else if pat_activity.matches {
                stale_reasons.push(format!("no_recent_filesystem_activity>{grace_seconds}s"));
            } else {
                stale_reasons.push("path_pattern_unmatched".to_string());
            }
            if pat_activity.git_activity_incomplete {
                stale_reasons.push("git_activity_unknown".to_string());
            } else if recent_git {
                stale_reasons.push("git_activity_recent".to_string());
            } else {
                stale_reasons.push(format!("no_recent_git_activity>{grace_seconds}s"));
            }
        } else {
            stale_reasons.push("workspace_unavailable".to_string());
        }

        reservations.push(FileReservationResourceEntry {
            id: row.id.unwrap_or(0),
            agent: agent_name,
            path_pattern: row.path_pattern,
            exclusive: row.exclusive != 0,
            reason: row.reason,
            created_ts: Some(micros_to_iso(row.created_ts)),
            expires_ts: Some(micros_to_iso(row.expires_ts)),
            released_ts: row.released_ts.map(micros_to_iso),
            stale,
            stale_reasons,
            last_agent_activity_ts,
            last_mail_activity_ts: mail_activity.map(micros_to_iso),
            last_git_activity_ts: pat_activity.git_activity_micros.map(micros_to_iso),
            last_filesystem_activity_ts: pat_activity.fs_activity_micros.map(micros_to_iso),
        });
    }

    tracing::debug!(
        "Getting file reservations for project {} (active_only: {}, limit: {}, offset: {})",
        slug_str,
        active_only,
        limit,
        offset
    );

    serde_json::to_string(&reservations)
        .map_err(|e| McpError::new(McpErrorCode::InternalError, format!("JSON error: {e}")))
}

const RESERVATION_SNAPSHOT_CACHE_MAX_SLOTS: usize = 4;
const RESERVATION_SNAPSHOT_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const RESERVATION_SNAPSHOT_CACHE_TTL: Duration = Duration::from_secs(300);

/// A token is scoped to the admitted engine generation, not just the database
/// path. Live read wrappers have different read-cache generations, so using
/// `sqlite_identity_key` here would invalidate a token on the next request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReservationSnapshotScope {
    engine_identity: String,
    storage_root: PathBuf,
    project_id: i64,
    project_slug: String,
    project_human_key: String,
    project_created_at: i64,
    active_only: bool,
}

impl ReservationSnapshotScope {
    fn new(
        pool: &mcp_agent_mail_db::DbPool,
        project: &mcp_agent_mail_db::ProjectRow,
        active_only: bool,
    ) -> McpResult<Self> {
        Ok(Self {
            engine_identity: pool.engine_identity_key(),
            storage_root: pool.storage_root().to_path_buf(),
            project_id: project.id.ok_or_else(|| {
                McpError::internal_error("reservation snapshot has no stored project identity")
            })?,
            project_slug: project.slug.clone(),
            project_human_key: project.human_key.clone(),
            project_created_at: project.created_at,
            active_only,
        })
    }
}

#[derive(Debug)]
struct ReservationSnapshotPage {
    offset: usize,
    json: String,
}

struct CachedReservationSnapshot {
    scope: ReservationSnapshotScope,
    created_at: Instant,
    pages: Vec<ReservationSnapshotPage>,
    bytes: usize,
}

#[derive(Default)]
struct ReservationSnapshotCache {
    entries: HashMap<String, CachedReservationSnapshot>,
    builders: usize,
    bytes: usize,
}

static RESERVATION_SNAPSHOT_CACHE: LazyLock<Mutex<ReservationSnapshotCache>> =
    LazyLock::new(|| Mutex::new(ReservationSnapshotCache::default()));

impl ReservationSnapshotCache {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            now.saturating_duration_since(entry.created_at) < RESERVATION_SNAPSHOT_CACHE_TTL
        });
        self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
    }

    fn reserve(&mut self, now: Instant) -> McpResult<()> {
        self.prune(now);
        // Reserve the maximum serialized snapshot budget before doing any DB
        // work. Concurrent builders count against both limits; abandoned or
        // cancelled builders release their reservation through the RAII permit.
        let reserved = (self.builders + 1)
            .saturating_mul(mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_BYTES);
        if self.entries.len() + self.builders >= RESERVATION_SNAPSHOT_CACHE_MAX_SLOTS
            || self.bytes.saturating_add(reserved) > RESERVATION_SNAPSHOT_CACHE_MAX_BYTES
        {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_BUSY",
                "reservation snapshot cache is at capacity; release unused snapshots or retry after an existing snapshot expires",
            ));
        }
        self.builders += 1;
        Ok(())
    }

    fn read(
        &mut self,
        token: &str,
        scope: &ReservationSnapshotScope,
        offset: usize,
        now: Instant,
    ) -> McpResult<String> {
        self.prune(now);
        let snapshot = self.entries.get(token).ok_or_else(|| {
            paged_reservation_error(
                "PAGED_SNAPSHOT_EXPIRED",
                "reservation snapshot token is unknown or expired; restart the read from its first page",
            )
        })?;
        if &snapshot.scope != scope {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_SCOPE_MISMATCH",
                "reservation snapshot mailbox, project identity or active_only scope changed; restart the read",
            ));
        }
        let page = snapshot
            .pages
            .binary_search_by_key(&offset, |page| page.offset)
            .ok()
            .and_then(|index| snapshot.pages.get(index))
            .ok_or_else(|| {
                paged_reservation_error(
                    "PAGED_SNAPSHOT_INVALID_OFFSET",
                    "reservation snapshot offset is not a returned page boundary",
                )
            })?;
        // Reading a page does not refresh the TTL or consume the token. A
        // retry observes exactly the same bytes, including the terminal page.
        Ok(page.json.clone())
    }

    fn release(
        &mut self,
        token: &str,
        scope: &ReservationSnapshotScope,
        now: Instant,
    ) -> McpResult<bool> {
        self.prune(now);
        let Some(snapshot) = self.entries.get(token) else {
            // A lost acknowledgement can be retried safely. Releasing an
            // unknown or expired token must not allocate a cache entry.
            return Ok(false);
        };
        if &snapshot.scope != scope {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_SCOPE_MISMATCH",
                "reservation snapshot mailbox, project identity or active_only scope does not match; snapshot was not released",
            ));
        }
        if let Some(snapshot) = self.entries.remove(token) {
            self.bytes = self.bytes.saturating_sub(snapshot.bytes);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

struct ReservationSnapshotBuild<'a> {
    cache: &'a Mutex<ReservationSnapshotCache>,
    reserved: bool,
}

impl<'a> ReservationSnapshotBuild<'a> {
    fn reserve(cache: &'a Mutex<ReservationSnapshotCache>, now: Instant) -> McpResult<Self> {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reserve(now)?;
        Ok(Self {
            cache,
            reserved: true,
        })
    }

    fn publish(
        mut self,
        token: String,
        scope: ReservationSnapshotScope,
        pages: Vec<ReservationSnapshotPage>,
        now: Instant,
    ) -> McpResult<String> {
        let bytes = pages.iter().map(|page| page.json.len()).sum::<usize>();
        if pages.is_empty() || bytes > mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_BYTES
        {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_TOO_LARGE",
                "reservation history exceeds the 64 MiB serialized snapshot limit",
            ));
        }
        let first = pages[0].json.clone();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.prune(now);
        if cache.entries.contains_key(&token) {
            return Err(McpError::internal_error(
                "reservation snapshot token collision; retry the read",
            ));
        }
        cache.bytes += bytes;
        cache.entries.insert(
            token,
            CachedReservationSnapshot {
                scope,
                created_at: now,
                pages,
                bytes,
            },
        );
        cache.builders = cache.builders.saturating_sub(1);
        self.reserved = false;
        drop(cache);
        Ok(first)
    }
}

impl Drop for ReservationSnapshotBuild<'_> {
    fn drop(&mut self) {
        if self.reserved {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.builders = cache.builders.saturating_sub(1);
        }
    }
}

fn paged_reservation_error(error_type: &str, message: &str) -> McpError {
    crate::tool_util::legacy_mcp_error(
        McpErrorCode::InvalidParams,
        error_type,
        message,
        matches!(error_type, "PAGED_SNAPSHOT_BUSY" | "PAGED_SNAPSHOT_EXPIRED"),
        Value::Null,
    )
}

fn reservation_snapshot_limit_error(message: String) -> McpError {
    crate::tool_util::legacy_mcp_error(
        McpErrorCode::InvalidParams,
        "FILE_RESERVATION_SNAPSHOT_TOO_LARGE",
        message,
        true,
        serde_json::json!({ "snapshot_pages": true }),
    )
}

fn reservation_snapshot_result(
    outcome: Outcome<mcp_agent_mail_db::queries::FileReservationSnapshot, DbError>,
    paged: bool,
) -> McpResult<mcp_agent_mail_db::queries::FileReservationSnapshot> {
    match outcome {
        Outcome::Err(DbError::InvalidArgument {
            field: "snapshot_limit",
            message,
        }) => Err(if paged {
            paged_reservation_error("PAGED_SNAPSHOT_TOO_LARGE", &message)
        } else {
            reservation_snapshot_limit_error(message)
        }),
        other => db_outcome_to_mcp_result(other),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReservationSnapshotRequest<'a> {
    Start,
    Page { token: &'a str, offset: usize },
    Release { token: &'a str },
}

fn parse_reservation_snapshot_request(
    query: &HashMap<String, String>,
) -> McpResult<ReservationSnapshotRequest<'_>> {
    if query.contains_key("snapshot") || query.contains_key("limit") {
        return Err(paged_reservation_error(
            "PAGED_SNAPSHOT_INVALID_REQUEST",
            "snapshot_pages does not accept snapshot or limit; follow the returned next_offset",
        ));
    }
    let release = match query.get("snapshot_release").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_INVALID_REQUEST",
                "snapshot_release must be true or false",
            ));
        }
    };
    if release && query.contains_key("offset") {
        return Err(paged_reservation_error(
            "PAGED_SNAPSHOT_INVALID_REQUEST",
            "reservation snapshot release does not accept offset",
        ));
    }
    if let Some(token) = query.get("snapshot_token") {
        if token.len() != 64
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_INVALID_REQUEST",
                "reservation snapshot_token must contain 64 lowercase hexadecimal characters",
            ));
        }
        if release {
            return Ok(ReservationSnapshotRequest::Release { token });
        }
        let offset = query
            .get("offset")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|offset| *offset <= mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_ROWS)
            .ok_or_else(|| {
                paged_reservation_error(
                    "PAGED_SNAPSHOT_INVALID_OFFSET",
                    "reservation snapshot continuation requires a valid returned offset",
                )
            })?;
        return Ok(ReservationSnapshotRequest::Page { token, offset });
    }
    if release || query.contains_key("offset") {
        return Err(paged_reservation_error(
            "PAGED_SNAPSHOT_INVALID_REQUEST",
            "reservation snapshot offset or release requires a snapshot_token",
        ));
    }
    Ok(ReservationSnapshotRequest::Start)
}

async fn paged_file_reservations(
    ctx: &McpContext,
    pool: &mcp_agent_mail_db::DbPool,
    project: &mcp_agent_mail_db::ProjectRow,
    active_only: bool,
    query: &HashMap<String, String>,
) -> McpResult<String> {
    let request = parse_reservation_snapshot_request(query)?;
    let scope = ReservationSnapshotScope::new(pool, project, active_only)?;
    match request {
        ReservationSnapshotRequest::Page { token, offset } => {
            return RESERVATION_SNAPSHOT_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .read(token, &scope, offset, Instant::now());
        }
        ReservationSnapshotRequest::Release { token } => {
            let released = RESERVATION_SNAPSHOT_CACHE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release(token, &scope, Instant::now())?;
            return serde_json::to_string(&serde_json::json!({
                "schema_version": 1,
                "snapshot_token": token,
                "released": released,
            }))
            .map_err(|error| McpError::internal_error(format!("JSON error: {error}")));
        }
        ReservationSnapshotRequest::Start => {}
    }

    let build = ReservationSnapshotBuild::reserve(&RESERVATION_SNAPSHOT_CACHE, Instant::now())?;
    let token = mcp_agent_mail_core::setup::generate_token().map_err(|_| {
        McpError::internal_error("could not generate a secure reservation snapshot token")
    })?;
    let snapshot = reservation_snapshot_result(
        mcp_agent_mail_db::queries::file_reservation_paged_snapshot(
            ctx.cx(),
            pool,
            project,
            active_only,
        )
        .await,
        true,
    )?;
    let pages = reservation_snapshot_pages(snapshot, &token)?;
    if ctx.cx().is_cancel_requested() {
        return Err(McpError::request_cancelled());
    }
    build.publish(token, scope, pages, Instant::now())
}

#[derive(Serialize)]
struct ReservationSnapshotWireRow<'a> {
    id: Option<i64>,
    project_id: i64,
    agent_id: i64,
    agent: &'a str,
    path_pattern: &'a str,
    exclusive: bool,
    reason: &'a str,
    created_ts: String,
    expires_ts: String,
    released_ts: Option<String>,
}

/// Bound JSON escaping while it is serialized. A raw string that fits the DB
/// budget can expand sixfold on the wire; rejecting only after `to_string`
/// would allocate that expansion before enforcing the response budget.
struct ResourceJsonBuffer {
    bytes: Vec<u8>,
    overflow: bool,
    limit: usize,
}

impl std::io::Write for ResourceJsonBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > self.limit {
            self.overflow = true;
            return Err(std::io::Error::other(
                "resource JSON response limit exceeded",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bounded_reservation_json(value: &impl Serialize) -> McpResult<String> {
    let mut buffer = ResourceJsonBuffer {
        bytes: Vec::new(),
        overflow: false,
        limit: mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES,
    };
    if let Err(error) = serde_json::to_writer(&mut buffer, value) {
        return Err(if buffer.overflow {
            paged_reservation_error(
                "PAGED_SNAPSHOT_ITEM_TOO_LARGE",
                "one reservation or the holder identities exceed the 4 MiB page limit",
            )
        } else {
            McpError::internal_error(format!("reservation snapshot JSON error: {error}"))
        });
    }
    String::from_utf8(buffer.bytes)
        .map_err(|_| McpError::internal_error("reservation snapshot JSON is not UTF-8"))
}

struct ReservationPageBuilder {
    metadata: String,
    total_count: usize,
    offset: usize,
    count: usize,
    rows: String,
    pages: Vec<ReservationSnapshotPage>,
    bytes: usize,
}

impl ReservationPageBuilder {
    fn frame(&self, count: usize) -> String {
        let next = self.offset + count;
        let next_offset = if next < self.total_count {
            next.to_string()
        } else {
            "null".to_string()
        };
        format!(
            ",\"offset\":{},\"count\":{count},\"next_offset\":{next_offset},\"reservations\":[",
            self.offset,
        )
    }

    fn page_bytes(&self, count: usize, rows_bytes: usize) -> usize {
        self.metadata.len() + self.frame(count).len() + rows_bytes + 2
    }

    fn finish_page(&mut self) -> McpResult<()> {
        let bytes = self.page_bytes(self.count, self.rows.len());
        if bytes > mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_ITEM_TOO_LARGE",
                "one reservation or the holder identities exceed the 4 MiB page limit",
            ));
        }
        if self.bytes.saturating_add(bytes)
            > mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_BYTES
        {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_TOO_LARGE",
                "reservation history and repeated holder identities exceed the 64 MiB serialized snapshot limit",
            ));
        }
        let mut json = String::with_capacity(bytes);
        json.push_str(&self.metadata);
        json.push_str(&self.frame(self.count));
        json.push_str(&self.rows);
        json.push_str("]}");
        self.pages.push(ReservationSnapshotPage {
            offset: self.offset,
            json,
        });
        self.bytes += bytes;
        self.offset += self.count;
        self.count = 0;
        self.rows.clear();
        Ok(())
    }

    fn push(&mut self, row: &str) -> McpResult<()> {
        if self.count == FILE_RESERVATION_RESOURCE_LIMIT_MAX {
            self.finish_page()?;
        }
        let candidate_bytes = self.rows.len() + usize::from(self.count > 0) + row.len();
        if self.count > 0
            && self.page_bytes(self.count + 1, candidate_bytes)
                > mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES
        {
            self.finish_page()?;
        }
        if self.page_bytes(self.count + 1, self.rows.len() + row.len())
            > mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES
        {
            return Err(paged_reservation_error(
                "PAGED_SNAPSHOT_ITEM_TOO_LARGE",
                "one reservation with its holder identities exceeds the 4 MiB page limit",
            ));
        }
        if self.count > 0 {
            self.rows.push(',');
        }
        self.rows.push_str(row);
        self.count += 1;
        Ok(())
    }

    fn finish(mut self) -> McpResult<Vec<ReservationSnapshotPage>> {
        if self.count > 0 || self.total_count == 0 {
            self.finish_page()?;
        }
        Ok(self.pages)
    }
}

/// Capture once, then publish only after every fixed page has been rendered
/// within both the per-response and aggregate budgets. Pages omit activity
/// enrichment and all carry the same immutable project and holder authority.
fn reservation_snapshot_pages(
    snapshot: mcp_agent_mail_db::queries::FileReservationSnapshot,
    token: &str,
) -> McpResult<Vec<ReservationSnapshotPage>> {
    if snapshot.reservations.len() > mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_ROWS
        || snapshot.agents.len() > mcp_agent_mail_db::queries::FILE_RESERVATION_PAGED_MAX_ROWS
    {
        return Err(paged_reservation_error(
            "PAGED_SNAPSHOT_TOO_LARGE",
            "reservation history exceeds the 100000-row or holder identity limit",
        ));
    }
    let holders: HashMap<_, _> = snapshot
        .agents
        .iter()
        .map(|agent| (agent.id, agent.name.as_str()))
        .collect();
    let metadata = serde_json::json!({
        "schema_version": 1,
        "consistency": "materialized_snapshot",
        "supports_release": true,
        "snapshot_token": token,
        "project": {
            "id": snapshot.project.id, "slug": snapshot.project.slug,
            "human_key": snapshot.project.human_key, "created_at": micros_to_iso(snapshot.project.created_at),
        },
        "agents": snapshot.agents.iter().map(|agent| serde_json::json!({
            "id": agent.id, "project_id": agent.project_id, "name": agent.name,
        })).collect::<Vec<_>>(),
        "active_only": snapshot.active_only,
        "captured_ts": micros_to_iso(snapshot.captured_ts),
        "total_count": snapshot.reservations.len(),
    });
    let mut metadata = bounded_reservation_json(&metadata)?;
    // The object has already been encoded by serde; only fixed field names,
    // integer counters and separately encoded rows are appended below.
    metadata.pop();
    let mut builder = ReservationPageBuilder {
        metadata,
        total_count: snapshot.reservations.len(),
        offset: 0,
        count: 0,
        rows: String::new(),
        pages: Vec::new(),
        bytes: 0,
    };
    for row in snapshot.reservations {
        let name = holders.get(&row.agent_id).ok_or_else(|| {
            McpError::internal_error("reservation snapshot has no authoritative holder")
        })?;
        let encoded = bounded_reservation_json(&ReservationSnapshotWireRow {
            id: row.id,
            project_id: row.project_id,
            agent_id: row.agent_id,
            agent: name,
            path_pattern: &row.path_pattern,
            exclusive: row.exclusive != 0,
            reason: &row.reason,
            created_ts: micros_to_iso(row.created_ts),
            expires_ts: micros_to_iso(row.expires_ts),
            released_ts: row.released_ts.map(micros_to_iso),
        })?;
        builder.push(&encoded)?;
    }
    builder.finish()
}

/// Snapshot mode intentionally omits filesystem/git activity enrichment: its
/// authority is the database read scope, and its bounded wire contract is
/// consumed by CLI clients that need the complete reservation set.
fn reservation_snapshot_json(
    snapshot: mcp_agent_mail_db::queries::FileReservationSnapshot,
) -> McpResult<String> {
    let agents: HashMap<_, _> = snapshot
        .agents
        .iter()
        .map(|agent| (agent.id, agent.name.as_str()))
        .collect();
    let reservations: Vec<_> = snapshot.reservations.iter().map(|row| {
        let name = agents.get(&row.agent_id).ok_or_else(|| McpError::new(
            McpErrorCode::InternalError, "reservation snapshot has no authoritative holder"))?;
        Ok(serde_json::json!({
            "id": row.id, "project_id": row.project_id, "agent_id": row.agent_id,
            "agent": name, "path_pattern": row.path_pattern, "exclusive": row.exclusive != 0,
            "reason": row.reason, "created_ts": micros_to_iso(row.created_ts),
            "expires_ts": micros_to_iso(row.expires_ts), "released_ts": row.released_ts.map(micros_to_iso),
        }))
    }).collect::<McpResult<Vec<_>>>()?;
    let value = serde_json::json!({
        "schema_version": 1,
        "complete": true,
        "project": {
            "id": snapshot.project.id, "slug": snapshot.project.slug,
            "human_key": snapshot.project.human_key, "created_at": micros_to_iso(snapshot.project.created_at),
        },
        "agents": snapshot.agents.iter().map(|agent| serde_json::json!({
            "id": agent.id, "project_id": agent.project_id, "name": agent.name,
        })).collect::<Vec<_>>(),
        "active_only": snapshot.active_only,
        "captured_ts": micros_to_iso(snapshot.captured_ts),
        "count": reservations.len(),
        "reservations": reservations,
    });
    let json = serde_json::to_string(&value).map_err(|error| {
        McpError::new(McpErrorCode::InternalError, format!("JSON error: {error}"))
    })?;
    if json.len() > mcp_agent_mail_db::queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES {
        return Err(reservation_snapshot_limit_error(
            "complete reservation snapshot exceeds the 4 MiB JSON limit; use snapshot_pages=true or narrow to active_only=true".to_string(),
        ));
    }
    Ok(json)
}

#[cfg(test)]
mod resource_shape_tests {
    use super::*;
    use asupersync::runtime::RuntimeBuilder;
    use asupersync::{Cx, Outcome};
    use mcp_agent_mail_db::{DbPool, MessageRow, ProjectRow, queries};
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static RESOURCE_TEST_LOCK: Mutex<()> = Mutex::new(());
    static RESOURCE_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn reservation_snapshot_fixture(count: usize) -> queries::FileReservationSnapshot {
        queries::FileReservationSnapshot {
            project: ProjectRow {
                id: Some(7),
                slug: "snapshot-project".to_string(),
                human_key: "/tmp/snapshot-project".to_string(),
                created_at: 1_000_000,
            },
            agents: vec![
                queries::FileReservationSnapshotAgent {
                    id: 11,
                    project_id: 7,
                    name: "CurrentAgent".to_string(),
                },
                // Historical holders remain authoritative even when they
                // are no longer advertised by the active agent directory.
                queries::FileReservationSnapshotAgent {
                    id: 12,
                    project_id: 7,
                    name: "RetiredHolder".to_string(),
                },
            ],
            reservations: (0..count)
                .map(|index| mcp_agent_mail_db::FileReservationRow {
                    id: Some(i64::try_from(index + 1).unwrap()),
                    project_id: 7,
                    agent_id: 12,
                    path_pattern: format!("src/file-{index}.rs"),
                    exclusive: 1,
                    reason: "historical ownership".to_string(),
                    created_ts: 2_000_000,
                    expires_ts: 4_000_000,
                    released_ts: Some(3_000_000),
                    revision: 0,
                })
                .collect(),
            captured_ts: 5_000_000,
            active_only: false,
        }
    }

    #[test]
    fn complete_reservation_snapshot_encodes_all_rows_and_historical_holders() {
        let json = reservation_snapshot_json(reservation_snapshot_fixture(257)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["complete"], true);
        assert_eq!(value["active_only"], false);
        assert_eq!(value["count"], 257);
        assert_eq!(value["project"]["id"], 7);
        assert_eq!(value["project"]["created_at"], micros_to_iso(1_000_000));
        assert_eq!(value["captured_ts"], micros_to_iso(5_000_000));
        assert_eq!(value["agents"].as_array().unwrap().len(), 2);
        let rows = value["reservations"].as_array().unwrap();
        assert_eq!(rows.len(), 257);
        assert_eq!(rows[256]["id"], 257);
        assert!(rows.iter().all(|row| {
            row["agent_id"] == 12
                && row["agent"] == "RetiredHolder"
                && row["project_id"] == 7
                && row["released_ts"] == micros_to_iso(3_000_000)
        }));
    }

    #[test]
    fn complete_reservation_snapshot_refuses_missing_holder_authority() {
        let mut snapshot = reservation_snapshot_fixture(1);
        snapshot.agents.retain(|agent| agent.id != 12);
        let error = reservation_snapshot_json(snapshot)
            .expect_err("a complete snapshot cannot silently omit or invent a holder");
        assert!(error.to_string().contains("no authoritative holder"));
    }

    #[test]
    fn complete_reservation_snapshot_limits_serialized_escape_expansion() {
        let mut snapshot = reservation_snapshot_fixture(1);
        // Each control byte becomes a six-byte JSON escape. The raw database
        // strings fit under 4 MiB, while their complete wire encoding does not.
        snapshot.reservations[0].reason =
            "\0".repeat(queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES / 6 + 1);
        assert!(
            snapshot.reservations[0].reason.len() < queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES
        );
        let error = reservation_snapshot_json(snapshot)
            .expect_err("JSON escaping must not bypass the response byte budget");
        assert!(error.to_string().contains("4 MiB JSON limit"));
        assert_eq!(
            crate::tool_util::tool_error_code(&error),
            Some("FILE_RESERVATION_SNAPSHOT_TOO_LARGE")
        );
    }

    fn paged_snapshot_scope() -> ReservationSnapshotScope {
        ReservationSnapshotScope {
            engine_identity: "fixture-mailbox@1".to_string(),
            storage_root: PathBuf::from("/fixture-archive"),
            project_id: 7,
            project_slug: "snapshot-project".to_string(),
            project_human_key: "/tmp/snapshot-project".to_string(),
            project_created_at: 1_000_000,
            active_only: false,
        }
    }

    #[test]
    fn paged_reservation_snapshot_preserves_order_and_complete_history_at_boundaries() {
        let token = "a".repeat(64);
        for count in [0, 1, 249, 250, 251, 500, 10_000, 10_001] {
            let pages = reservation_snapshot_pages(reservation_snapshot_fixture(count), &token)
                .expect("bounded history must be page-able");
            assert_eq!(pages.len(), count.div_ceil(250).max(1));
            let mut observed = 0;
            for page in pages {
                assert!(page.json.len() <= queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES);
                let value: Value = serde_json::from_str(&page.json).unwrap();
                assert_eq!(value["schema_version"], 1);
                assert_eq!(value["consistency"], "materialized_snapshot");
                assert_eq!(value["supports_release"], true);
                assert!(value.get("complete").is_none());
                assert_eq!(value["snapshot_token"], token);
                assert_eq!(value["active_only"], false);
                assert_eq!(value["captured_ts"], micros_to_iso(5_000_000));
                assert_eq!(value["project"]["id"], 7);
                assert_eq!(value["agents"][1]["name"], "RetiredHolder");
                assert_eq!(value["total_count"], count);
                assert_eq!(value["offset"], observed);
                assert_eq!(page.offset, observed);
                let rows = value["reservations"].as_array().unwrap();
                assert!(rows.len() <= 250);
                assert_eq!(value["count"], rows.len());
                for row in rows {
                    observed += 1;
                    assert_eq!(row["id"], observed);
                    assert_eq!(row["agent"], "RetiredHolder");
                    assert_eq!(row["released_ts"], micros_to_iso(3_000_000));
                }
                if observed < count {
                    assert_eq!(value["next_offset"], observed);
                } else {
                    assert!(value["next_offset"].is_null());
                }
            }
            assert_eq!(observed, count);
        }
    }

    #[test]
    fn paged_reservation_snapshot_splits_by_encoded_bytes_and_rejects_oversized_items() {
        let token = "b".repeat(64);
        let mut snapshot = reservation_snapshot_fixture(2);
        for row in &mut snapshot.reservations {
            // Two individually valid rows exceed a response budget after
            // escaping, even though their raw database strings fit easily.
            row.reason = "\0".repeat(queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES / 12);
        }
        let pages = reservation_snapshot_pages(snapshot, &token).unwrap();
        assert_eq!(pages.len(), 2);
        assert!(
            pages
                .iter()
                .all(|page| { page.json.len() <= queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES })
        );
        let first: Value = serde_json::from_str(&pages[0].json).unwrap();
        let second: Value = serde_json::from_str(&pages[1].json).unwrap();
        assert_eq!(first["count"], 1);
        assert_eq!(first["next_offset"], 1);
        assert_eq!(second["offset"], 1);
        assert!(second["next_offset"].is_null());
        assert!(
            pages.iter().map(|page| page.json.len()).sum::<usize>()
                > queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES
        );

        for oversized_roster in [false, true] {
            let mut snapshot = reservation_snapshot_fixture(1);
            let text = "\0".repeat(queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES / 6 + 1);
            if oversized_roster {
                snapshot.agents[0].name = text;
            } else {
                snapshot.reservations[0].reason = text;
            }
            let error = reservation_snapshot_pages(snapshot, &token).unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&error),
                Some("PAGED_SNAPSHOT_ITEM_TOO_LARGE")
            );
        }
    }

    #[test]
    fn paged_reservation_snapshot_bounds_repeated_metadata_before_publication() {
        let mut snapshot = reservation_snapshot_fixture(8_250);
        // The unused current-agent name appears once in the DB snapshot but
        // in every wire page. The aggregate limit must count that repetition.
        snapshot.agents[0].name = "\0".repeat(queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES / 12);
        let error = reservation_snapshot_pages(snapshot, &"c".repeat(64)).unwrap_err();
        assert_eq!(
            crate::tool_util::tool_error_code(&error),
            Some("PAGED_SNAPSHOT_TOO_LARGE")
        );
    }

    #[test]
    fn paged_reservation_cache_pins_scope_boundaries_bytes_and_expiration() {
        let now = Instant::now();
        let token = "d".repeat(64);
        let scope = paged_snapshot_scope();
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let pages = reservation_snapshot_pages(reservation_snapshot_fixture(251), &token).unwrap();
        let bytes = pages.iter().map(|page| page.json.len()).sum::<usize>();
        let first = ReservationSnapshotBuild::reserve(&cache, now)
            .unwrap()
            .publish(token.clone(), scope.clone(), pages, now)
            .unwrap();
        let mut cache = cache.lock().unwrap();
        assert_eq!(cache.builders, 0);
        assert_eq!(cache.bytes, bytes);
        assert_eq!(cache.read(&token, &scope, 0, now).unwrap(), first);
        let last = cache.read(&token, &scope, 250, now).unwrap();
        assert_eq!(cache.read(&token, &scope, 250, now).unwrap(), last);
        for offset in [1, 249, 251, usize::MAX] {
            let error = cache.read(&token, &scope, offset, now).unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&error),
                Some("PAGED_SNAPSHOT_INVALID_OFFSET")
            );
        }
        let mut other_scopes = vec![scope.clone(); 5];
        other_scopes[0].engine_identity.push_str("-replaced");
        other_scopes[1].storage_root = PathBuf::from("/different-archive");
        other_scopes[2].project_created_at += 1;
        other_scopes[3].active_only = true;
        other_scopes[4].project_id += 1;
        for other in other_scopes {
            let error = cache.read(&token, &other, 0, now).unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&error),
                Some("PAGED_SNAPSHOT_SCOPE_MISMATCH")
            );
        }
        assert!(cache.read(&"e".repeat(64), &scope, 0, now).is_err());
        let before_expiry = (now + RESERVATION_SNAPSHOT_CACHE_TTL)
            .checked_sub(Duration::from_nanos(1))
            .expect("snapshot TTL exceeds one nanosecond");
        assert_eq!(cache.read(&token, &scope, 0, before_expiry).unwrap(), first);
        let expired = cache
            .read(&token, &scope, 250, now + RESERVATION_SNAPSHOT_CACHE_TTL)
            .unwrap_err();
        assert_eq!(
            crate::tool_util::tool_error_code(&expired),
            Some("PAGED_SNAPSHOT_EXPIRED")
        );
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn paged_reservation_cache_bounds_concurrent_builders_and_releases_abandoned_work() {
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let now = Instant::now();
        let barrier = std::sync::Barrier::new(4);
        let accepted = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let permit = ReservationSnapshotBuild::reserve(&cache, now);
                        barrier.wait();
                        permit.is_ok()
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .filter(|accepted| *accepted)
                .count()
        });
        assert_eq!(
            accepted, 2,
            "two 64 MiB builders exhaust the 128 MiB budget"
        );
        assert_eq!(cache.lock().unwrap().builders, 0);

        let first = ReservationSnapshotBuild::reserve(&cache, now).unwrap();
        let second = ReservationSnapshotBuild::reserve(&cache, now).unwrap();
        let token = "f".repeat(64);
        first
            .publish(
                token.clone(),
                paged_snapshot_scope(),
                reservation_snapshot_pages(reservation_snapshot_fixture(1), &token).unwrap(),
                now,
            )
            .unwrap();
        assert!(ReservationSnapshotBuild::reserve(&cache, now).is_err());
        drop(second);
        let replacement = ReservationSnapshotBuild::reserve(&cache, now).unwrap();
        drop(replacement);
        assert_eq!(cache.lock().unwrap().builders, 0);
    }

    #[test]
    fn paged_reservation_cache_refuses_new_work_without_evicting_live_tokens() {
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let now = Instant::now();
        let scope = paged_snapshot_scope();
        for index in 0..RESERVATION_SNAPSHOT_CACHE_MAX_SLOTS {
            let token = format!("{index:064x}");
            ReservationSnapshotBuild::reserve(&cache, now)
                .unwrap()
                .publish(
                    token.clone(),
                    scope.clone(),
                    reservation_snapshot_pages(reservation_snapshot_fixture(0), &token).unwrap(),
                    now,
                )
                .unwrap();
        }
        assert!(ReservationSnapshotBuild::reserve(&cache, now).is_err());
        assert!(
            cache
                .lock()
                .unwrap()
                .read(&"0".repeat(64), &scope, 0, now)
                .is_ok()
        );
        let available =
            ReservationSnapshotBuild::reserve(&cache, now + RESERVATION_SNAPSHOT_CACHE_TTL)
                .expect("expired slots and bytes are reclaimed before admission");
        drop(available);
        assert!(cache.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn paged_reservation_release_request_is_explicit_and_strict() {
        let token = "a".repeat(64);
        let release = HashMap::from([
            ("snapshot_token".to_string(), token.clone()),
            ("snapshot_release".to_string(), "true".to_string()),
        ]);
        assert_eq!(
            parse_reservation_snapshot_request(&release).unwrap(),
            ReservationSnapshotRequest::Release { token: &token }
        );
        assert_eq!(
            parse_reservation_snapshot_request(&HashMap::new()).unwrap(),
            ReservationSnapshotRequest::Start
        );
        let mut read = release.clone();
        read.insert("snapshot_release".to_string(), "false".to_string());
        read.insert("offset".to_string(), "250".to_string());
        assert_eq!(
            parse_reservation_snapshot_request(&read).unwrap(),
            ReservationSnapshotRequest::Page {
                token: &token,
                offset: 250,
            }
        );
        for key in ["offset", "limit", "snapshot"] {
            let mut invalid = release.clone();
            invalid.insert(key.to_string(), "0".to_string());
            assert!(
                parse_reservation_snapshot_request(&invalid).is_err(),
                "{key}"
            );
        }
        for value in ["", "1", "0", "yes", "True", "FALSE", " true ", "invalid"] {
            let mut invalid = release.clone();
            invalid.insert("snapshot_release".to_string(), value.to_string());
            let error = parse_reservation_snapshot_request(&invalid).unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&error),
                Some("PAGED_SNAPSHOT_INVALID_REQUEST"),
                "{value}"
            );
        }
        for token in [
            String::new(),
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            let mut invalid = release.clone();
            invalid.insert("snapshot_token".to_string(), token);
            assert!(parse_reservation_snapshot_request(&invalid).is_err());
        }
        let mut missing_token = release;
        missing_token.remove("snapshot_token");
        assert!(parse_reservation_snapshot_request(&missing_token).is_err());
    }

    #[test]
    fn paged_reservation_release_reuses_capacity_for_repeated_completed_reads() {
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let now = Instant::now();
        let scope = paged_snapshot_scope();
        let active_token = "b".repeat(64);
        let active_first = ReservationSnapshotBuild::reserve(&cache, now)
            .unwrap()
            .publish(
                active_token.clone(),
                scope.clone(),
                reservation_snapshot_pages(reservation_snapshot_fixture(251), &active_token)
                    .unwrap(),
                now,
            )
            .unwrap();
        let active_bytes = cache.lock().unwrap().bytes;
        for index in 0..RESERVATION_SNAPSHOT_CACHE_MAX_SLOTS * 3 {
            let token = format!("{index:064x}");
            let first = ReservationSnapshotBuild::reserve(&cache, now)
                .expect("completed readers must not exhaust the four snapshot slots")
                .publish(
                    token.clone(),
                    scope.clone(),
                    reservation_snapshot_pages(reservation_snapshot_fixture(501), &token).unwrap(),
                    now,
                )
                .unwrap();
            let mut cache = cache.lock().unwrap();
            assert_eq!(cache.read(&token, &scope, 0, now).unwrap(), first);
            let last = cache.read(&token, &scope, 500, now).unwrap();
            assert_eq!(cache.read(&token, &scope, 500, now).unwrap(), last);
            assert!(cache.release(&token, &scope, now).unwrap());
            assert_eq!(cache.entries.len(), 1);
            assert_eq!(cache.bytes, active_bytes);
            assert_eq!(cache.builders, 0);
            assert_eq!(
                cache.read(&active_token, &scope, 0, now).unwrap(),
                active_first
            );
        }
        assert!(
            cache
                .lock()
                .unwrap()
                .release(&active_token, &scope, now)
                .unwrap()
        );
        assert_eq!(cache.lock().unwrap().bytes, 0);
        assert!(cache.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn paged_reservation_release_preserves_scope_and_is_idempotent_after_expiry() {
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let now = Instant::now();
        let scope = paged_snapshot_scope();
        let token = "c".repeat(64);
        let first = ReservationSnapshotBuild::reserve(&cache, now)
            .unwrap()
            .publish(
                token.clone(),
                scope.clone(),
                reservation_snapshot_pages(reservation_snapshot_fixture(251), &token).unwrap(),
                now,
            )
            .unwrap();
        let mut cache = cache.lock().unwrap();
        let bytes = cache.bytes;
        let mut other_scopes = vec![scope.clone(); 5];
        other_scopes[0].engine_identity.push_str("-replaced");
        other_scopes[1].storage_root = PathBuf::from("/different-archive");
        other_scopes[2].project_created_at += 1;
        other_scopes[3].active_only = true;
        other_scopes[4].project_id += 1;
        for other in other_scopes {
            let error = cache.release(&token, &other, now).unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&error),
                Some("PAGED_SNAPSHOT_SCOPE_MISMATCH")
            );
            assert_eq!(cache.bytes, bytes);
            assert_eq!(cache.read(&token, &scope, 0, now).unwrap(), first);
        }
        assert!(!cache.release(&"d".repeat(64), &scope, now).unwrap());
        assert_eq!(cache.bytes, bytes);
        // Unknown-token cleanup does not refresh any live token's deadline.
        let expired_at = now + RESERVATION_SNAPSHOT_CACHE_TTL;
        assert!(!cache.release(&token, &scope, expired_at).unwrap());
        assert!(!cache.release(&token, &scope, expired_at).unwrap());
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn paged_reservation_release_recovers_byte_admission_without_losing_builders() {
        let cache = Mutex::new(ReservationSnapshotCache::default());
        let now = Instant::now();
        let scope = paged_snapshot_scope();
        let token = "e".repeat(64);
        let first = ReservationSnapshotBuild::reserve(&cache, now).unwrap();
        let second = ReservationSnapshotBuild::reserve(&cache, now).unwrap();
        first
            .publish(
                token.clone(),
                scope.clone(),
                reservation_snapshot_pages(reservation_snapshot_fixture(1), &token).unwrap(),
                now,
            )
            .unwrap();
        assert!(ReservationSnapshotBuild::reserve(&cache, now).is_err());
        assert!(cache.lock().unwrap().release(&token, &scope, now).unwrap());
        assert!(!cache.lock().unwrap().release(&token, &scope, now).unwrap());
        let replacement = ReservationSnapshotBuild::reserve(&cache, now)
            .expect("release recovers the byte budget before TTL expiry");
        assert_eq!(cache.lock().unwrap().builders, 2);
        assert_eq!(cache.lock().unwrap().bytes, 0);
        drop(second);
        drop(replacement);
        assert_eq!(cache.lock().unwrap().builders, 0);
    }

    #[test]
    fn reservation_snapshot_errors_distinguish_capacity_from_other_rejections() {
        for paged in [false, true] {
            let capacity = reservation_snapshot_result(
                Outcome::Err(DbError::invalid(
                    "snapshot_limit",
                    "reservation snapshot too large",
                )),
                paged,
            )
            .unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&capacity),
                Some(if paged {
                    "PAGED_SNAPSHOT_TOO_LARGE"
                } else {
                    "FILE_RESERVATION_SNAPSHOT_TOO_LARGE"
                })
            );
            let identity = reservation_snapshot_result(
                Outcome::Err(DbError::invalid(
                    "snapshot",
                    "reservation holder is missing",
                )),
                paged,
            )
            .unwrap_err();
            assert_eq!(
                crate::tool_util::tool_error_code(&identity),
                Some("INVALID_ARGUMENT")
            );
            assert!(
                identity
                    .to_string()
                    .contains("reservation holder is missing")
            );
        }
    }

    #[test]
    fn priority_inbox_snapshot_limits_serialized_escape_expansion() {
        use mcp_agent_mail_db::sync::{
            InboxPriorityOptions, InboxPrioritySnapshot, MAX_PRIORITY_INBOX_BYTES,
        };

        // The database byte budget counts source text; control bytes expand
        // to six bytes each when the response is encoded as JSON.
        let body_md = "\0".repeat(MAX_PRIORITY_INBOX_BYTES / 6 + 1);
        assert!(body_md.len() < MAX_PRIORITY_INBOX_BYTES);
        let snapshot = InboxPrioritySnapshot {
            project: ProjectRow {
                id: Some(7),
                slug: "priority-snapshot".to_string(),
                human_key: "/priority-snapshot".to_string(),
                created_at: 1_000_000,
            },
            agent: mcp_agent_mail_db::AgentRow {
                id: Some(11),
                project_id: 7,
                name: "BlueLake".to_string(),
                inception_ts: 2_000_000,
                ..Default::default()
            },
            captured_ts: 2_000_000_000,
            ack_overdue_before: 200_000_000,
            rows: vec![queries::InboxRow {
                message: MessageRow {
                    id: Some(13),
                    project_id: 7,
                    sender_id: 12,
                    subject: "Escaped body".to_string(),
                    body_md,
                    importance: "normal".to_string(),
                    created_ts: 3_000_000,
                    ..Default::default()
                },
                kind: "to".to_string(),
                sender_name: "RedPeak".to_string(),
                read_ts: None,
                ack_ts: None,
            }],
        };
        let options = InboxPriorityOptions {
            urgent: false,
            ack_overdue: false,
            unread: false,
            all: false,
            limit: 1,
            include_bodies: true,
        };
        let error = priority_inbox_snapshot_json(snapshot, options)
            .expect_err("JSON escaping must not bypass the response byte budget");
        assert_eq!(error.code, McpErrorCode::InvalidParams);
        assert!(error.to_string().contains("4 MiB JSON limit"));
    }

    fn unique_suffix() -> u64 {
        let micros = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let time_component = u64::try_from(micros).unwrap_or(u64::MAX);
        time_component.wrapping_add(RESOURCE_TEST_COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    fn with_serialized_resources<F, T>(f: F) -> T
    where
        F: FnOnce() -> T,
    {
        with_serialized_resources_env(&[], f)
    }

    fn with_serialized_resources_env<F, T>(extra_overrides: &[(&str, &str)], f: F) -> T
    where
        F: FnOnce() -> T,
    {
        crate::test_support::with_isolated_mailbox(
            &RESOURCE_TEST_LOCK,
            "resource",
            extra_overrides,
            |_| f(),
        )
    }

    fn run_async<F, Fut, T>(f: F) -> T
    where
        F: FnOnce(Cx) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let cx = Cx::current().expect("runtime installs resource test context");
            f(cx).await
        })
    }

    fn write_archive_ahead_files() -> (PathBuf, PathBuf) {
        let config = Config::from_env();
        let storage_root = config.storage_root;
        let db_path = PathBuf::from(
            mcp_agent_mail_db::DbPoolConfig::from_env()
                .sqlite_path()
                .expect("resource fixture sqlite path"),
        );
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        std::fs::create_dir_all(&agent_dir).expect("create resource agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create resource messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .expect("write resource project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"Alice","program":"coder","model":"test","registered_ts":"2026-03-22T00:00:00Z"}"#,
        )
        .expect("write resource agent profile");
        std::fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__first__1.md"),
            "---json\n{\"id\":1,\"from\":\"Alice\",\"to\":[\"Bob\"],\"subject\":\"First copy\",\"importance\":\"normal\",\"ack_required\":false,\"created_ts\":\"2026-03-22T12:00:00Z\",\"attachments\":[]}\n---\n\nfirst body\n",
        )
        .expect("write resource canonical message");

        (storage_root, db_path)
    }

    fn write_archive_ahead_fixture() -> (PathBuf, PathBuf) {
        let (storage_root, db_path) = write_archive_ahead_files();
        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open resource live db");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("init resource live db schema");
        drop(conn);

        (storage_root, db_path)
    }

    fn write_live_db_newer_than_metadata_only_archive_fixture(cx: &Cx) -> (PathBuf, PathBuf) {
        let _ = cx;
        let config = Config::from_env();
        let storage_root = config.storage_root;
        let db_path = PathBuf::from(
            mcp_agent_mail_db::DbPoolConfig::from_env()
                .sqlite_path()
                .expect("resource fixture sqlite path"),
        );
        let project_dir = storage_root.join("projects").join("ahead-project");
        let agent_dir = project_dir.join("agents").join("Alice");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        std::fs::create_dir_all(&agent_dir).expect("create resource agent dir");
        std::fs::create_dir_all(&messages_dir).expect("create resource messages dir");
        std::fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"ahead-project","human_key":"/ahead-project","created_at":0}"#,
        )
        .expect("write resource project metadata");
        std::fs::write(
            agent_dir.join("profile.json"),
            r#"{"agent_name":"Alice","program":"coder","model":"test","registered_ts":"2026-03-22T00:00:00Z"}"#,
        )
        .expect("write resource agent profile");
        std::fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__first__1.md"),
            "---json\n{\"id\":1,\"from\":\"Alice\",\"to\":[\"Bob\"],\"subject\":\"First copy\",\"importance\":\"normal\",\"ack_required\":false,\"created_ts\":\"2026-03-22T12:00:00Z\",\"attachments\":[]}\n---\n\nfirst body\n",
        )
        .expect("write resource canonical message");

        mcp_agent_mail_db::reconstruct_from_archive(&db_path, &storage_root)
            .expect("seed live db from archive");

        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
            .expect("open live db");
        conn.execute_sync(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts, attachments_policy, contact_policy) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                mcp_agent_mail_db::sqlmodel::Value::BigInt(3),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel::Value::Text("BlueLake".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("coder".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("test".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text(String::new()),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel::Value::Text("auto".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("auto".to_string()),
            ],
        )
        .expect("insert live-only recipient agent");
        conn.execute_sync(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments, recipients_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                mcp_agent_mail_db::sqlmodel::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(1),
                mcp_agent_mail_db::sqlmodel::Value::Text("resource-db-ahead".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("Live DB newer than archive".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("live body".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text("normal".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(0),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(2_000_000),
                mcp_agent_mail_db::sqlmodel::Value::Text("[]".to_string()),
                mcp_agent_mail_db::sqlmodel::Value::Text(
                    r#"{"to":["BlueLake"],"cc":[],"bcc":[]}"#.to_string(),
                ),
            ],
        )
        .expect("insert newer live message");
        conn.execute_sync(
            "INSERT INTO message_recipients (message_id, agent_id, kind, ack_ts, read_ts) VALUES (?, ?, ?, NULL, NULL)",
            &[
                mcp_agent_mail_db::sqlmodel::Value::BigInt(2),
                mcp_agent_mail_db::sqlmodel::Value::BigInt(3),
                mcp_agent_mail_db::sqlmodel::Value::Text("to".to_string()),
            ],
        )
        .expect("insert live recipient row");
        drop(conn);

        let archive_only_project = storage_root.join("projects").join("archive-only-project");
        let archive_only_agent = archive_only_project.join("agents").join("ArchiveGhost");
        std::fs::create_dir_all(&archive_only_agent)
            .expect("create archive-only project metadata dir");
        std::fs::write(
            archive_only_project.join("project.json"),
            r#"{"slug":"archive-only-project","human_key":"/archive-only-project","created_at":0}"#,
        )
        .expect("write archive-only project metadata");
        std::fs::write(
            archive_only_agent.join("profile.json"),
            r#"{"agent_name":"ArchiveGhost","program":"coder","model":"test","registered_ts":"2026-03-22T00:00:00Z"}"#,
        )
        .expect("write archive-only agent metadata");

        (storage_root, db_path)
    }

    async fn ensure_project(cx: &Cx, pool: &DbPool, human_key: &str) -> ProjectRow {
        match queries::ensure_project(cx, pool, human_key).await {
            Outcome::Ok(project) => project,
            other => panic!("ensure_project failed: {other:?}"),
        }
    }

    async fn register_agent(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        name: &str,
    ) -> mcp_agent_mail_db::AgentRow {
        match queries::register_agent(
            cx,
            pool,
            project_id,
            name,
            "codex-cli",
            "gpt-5",
            Some("resource-shape test"),
            None,
            None,
        )
        .await
        {
            Outcome::Ok(agent) => agent,
            other => panic!("register_agent({name}) failed: {other:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_message(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        sender_id: i64,
        recipient_id: i64,
        subject: &str,
        body_md: &str,
        thread_id: &str,
        ack_required: bool,
    ) -> MessageRow {
        match queries::create_message_with_recipients(
            cx,
            pool,
            project_id,
            sender_id,
            subject,
            body_md,
            Some(thread_id),
            "high",
            ack_required,
            "[]",
            &[(recipient_id, "to")],
        )
        .await
        {
            Outcome::Ok(message) => message,
            other => panic!("create_message_with_recipients failed: {other:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_message_with_attachments(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        sender_id: i64,
        recipient_id: i64,
        subject: &str,
        body_md: &str,
        thread_id: &str,
        ack_required: bool,
        attachments_json: &str,
    ) -> MessageRow {
        match queries::create_message_with_recipients(
            cx,
            pool,
            project_id,
            sender_id,
            subject,
            body_md,
            Some(thread_id),
            "high",
            ack_required,
            attachments_json,
            &[(recipient_id, "to")],
        )
        .await
        {
            Outcome::Ok(message) => message,
            other => panic!("create_message_with_recipients failed: {other:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_message_with_bcc(
        cx: &Cx,
        pool: &DbPool,
        project_id: i64,
        sender_id: i64,
        to_recipient_id: i64,
        bcc_recipient_id: i64,
        subject: &str,
        body_md: &str,
        thread_id: &str,
        ack_required: bool,
    ) -> MessageRow {
        match queries::create_message_with_recipients(
            cx,
            pool,
            project_id,
            sender_id,
            subject,
            body_md,
            Some(thread_id),
            "high",
            ack_required,
            "[]",
            &[(to_recipient_id, "to"), (bcc_recipient_id, "bcc")],
        )
        .await
        {
            Outcome::Ok(message) => message,
            other => panic!("create_message_with_recipients with bcc failed: {other:?}"),
        }
    }

    fn parse_json(payload: &str) -> Value {
        serde_json::from_str(payload).expect("valid JSON")
    }

    /// Seeding pool for tests: the plain live pool WITHOUT a `WriteGuard`
    /// lease. `get_db_pool()` returns a `WriteDbPool` whose guard brackets
    /// the holder's entire scope; keeping that lease alive across the read
    /// assertions starves the archive-read gate's claim admission for the
    /// full `BUILD_TIMEOUT` — 24 tests each burned the whole 120s deadline
    /// (br-lwwq5). Production takes the lease per write operation and drops
    /// it before reads; tests must do the same. The `.clone()` resolves via
    /// `Deref<Target = DbPool>`, so the `WriteDbPool` temporary (and its
    /// guard) drops at the end of this statement.
    fn seed_pool() -> mcp_agent_mail_db::DbPool {
        get_db_pool().expect("db pool").clone()
    }

    #[test]
    fn live_read_pool_shares_four_lazy_readers_across_tools_and_resources() {
        with_serialized_resources_env(
            &[
                ("DATABASE_POOL_SIZE", "auto"),
                ("DATABASE_MAX_OVERFLOW", ""),
            ],
            || {
                run_async(|cx| async move {
                    let writer = seed_pool();
                    let _project = ensure_project(&cx, &writer, "/live-readers").await;
                    let tool = crate::tool_util::get_live_read_db_pool().unwrap();
                    let resource = open_live_resource_read_pool().unwrap();
                    let expected = mcp_agent_mail_db::get_or_create_live_query_only_pool(
                        &mcp_agent_mail_db::DbPoolConfig {
                            min_connections: 0,
                            max_connections: 4,
                            run_migrations: false,
                            warmup_connections: 0,
                            ..mcp_agent_mail_db::DbPoolConfig::from_env()
                        },
                    )
                    .unwrap();
                    assert_eq!(tool.engine_identity_key(), expected.engine_identity_key());
                    assert_eq!(tool.engine_identity_key(), resource.engine_identity_key());
                    assert_ne!(tool.engine_identity_key(), writer.engine_identity_key());
                    assert_eq!(resource.pool_stats().total_connections, 0);

                    let mut readers = Vec::new();
                    for _ in 0..4 {
                        readers.push(acquire_resource_conn(&cx, &resource).await.unwrap());
                    }
                    assert_eq!(tool.pool_stats().active_connections, 4);
                    drop(readers);
                    let _reused = acquire_resource_conn(&cx, &tool).await.unwrap();
                    assert_eq!(resource.pool_stats().connections_created, 4);
                });
            },
        );
    }

    fn agent_mail_resource_router() -> fastmcp_server::Router {
        let mut router = fastmcp_server::Router::new();
        router.add_resource(InboxResource);
        router.add_resource(MailboxResource);
        router.add_resource(MailboxWithCommitsResource);
        router.add_resource(OutboxResource);
        router.add_resource(ViewsUrgentUnreadResource);
        router.add_resource(ViewsAckRequiredResource);
        router.add_resource(ViewsAcksStaleResource);
        router.add_resource(ViewsAckOverdueResource);
        router
    }

    async fn inbox_read_only_witness(cx: &Cx, pool: &DbPool, agent_id: i64) -> Value {
        let conn = acquire_resource_conn(cx, pool)
            .await
            .expect("witness reader");
        let params = [mcp_agent_mail_db::sqlmodel::Value::BigInt(agent_id)];
        let mut receipts = Vec::new();
        for table in ["message_recipients", "project_mailbox_receipts"] {
            let rows = conn
                .query_sync(
                    &format!(
                        "SELECT message_id, read_ts, ack_ts FROM {table} WHERE agent_id = ? ORDER BY message_id"
                    ),
                    &params,
                )
                .expect("receipt witness");
            receipts.push(
                rows.iter()
                    .map(|row| {
                        (
                            row.get_named::<i64>("message_id").unwrap(),
                            row.get_named::<Option<i64>>("read_ts").unwrap(),
                            row.get_named::<Option<i64>>("ack_ts").unwrap(),
                        )
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let agents = conn
            .query_sync(
                "SELECT last_active_ts, retired_at FROM agents WHERE id = ?",
                &params,
            )
            .expect("agent activity witness");
        assert_eq!(agents.len(), 1);
        serde_json::json!({
            "direct": receipts[0],
            "shared": receipts[1],
            "last_active_ts": agents[0].get_named::<i64>("last_active_ts").unwrap(),
            "retired_at": agents[0].get_named::<Option<i64>>("retired_at").unwrap(),
        })
    }

    async fn read_mailbox_resource(
        router: &fastmcp_server::Router,
        ctx: &McpContext,
        state: fastmcp_core::SessionState,
        uri: String,
    ) -> Value {
        let response = router
            .handle_resources_read(
                ctx,
                &fastmcp_protocol::ReadResourceParams { uri, meta: None },
                state,
                None,
                None,
            )
            .await
            .expect("read actual mailbox resource");
        let response = serde_json::to_value(response).unwrap();
        parse_json(response["contents"][0]["text"].as_str().unwrap())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sent_mail_resources_keep_cross_project_deliveries_and_replies() {
        use mcp_agent_mail_db::sqlmodel::Value as SqlValue;

        with_serialized_resources_env(
            &[
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("CONTACT_ENFORCEMENT_ENABLED", "0"),
                ("MESSAGING_SESSION_IDENTITY", "true"),
                ("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "false"),
            ],
            || {
                run_async(|cx| async move {
                    let pool = seed_pool();
                    let home = ensure_project(&cx, &pool, "/outbox-source").await;
                    let target = ensure_project(&cx, &pool, "/outbox-target").await;
                    let home_id = home.id.unwrap();
                    let target_id = target.id.unwrap();
                    let sender = register_agent(&cx, &pool, home_id, "BlueLake").await;
                    let colleague = register_agent(&cx, &pool, home_id, "GrayPine").await;
                    let recipient = register_agent(&cx, &pool, target_id, "RedPeak").await;
                    let namesake = register_agent(&cx, &pool, target_id, "BlueLake").await;
                    for (from, to) in [(&sender, &recipient), (&recipient, &sender)] {
                        queries::request_contact(
                            &cx,
                            &pool,
                            from.project_id,
                            from.id.unwrap(),
                            to.project_id,
                            to.id.unwrap(),
                            "outbox route",
                            3600,
                        )
                        .await
                        .into_result()
                        .expect("request real cross-project contact");
                        queries::respond_contact(
                            &cx,
                            &pool,
                            from.project_id,
                            from.id.unwrap(),
                            to.project_id,
                            to.id.unwrap(),
                            true,
                            3600,
                        )
                        .await
                        .into_result()
                        .expect("approve real cross-project contact");
                    }
                    let sender_state = fastmcp_core::SessionState::new();
                    let sender_ctx = McpContext::with_state(cx.clone(), 1, sender_state.clone());
                    crate::session_identity::bind(&sender_ctx, &sender);
                    let recipient_state = fastmcp_core::SessionState::new();
                    let recipient_ctx =
                        McpContext::with_state(cx.clone(), 2, recipient_state.clone());
                    crate::session_identity::bind(&recipient_ctx, &recipient);
                    let sent = parse_json(
                        &crate::messaging::send_message(
                            &sender_ctx,
                            home.human_key.clone(),
                            sender.name.clone(),
                            vec![format!("{}@{}", recipient.name, target.slug)],
                            "Cross-project sent mail".to_string(),
                            "remote body".to_string(),
                            None,
                            None,
                            None,
                            Some(false),
                            None,
                            Some(false),
                            None,
                            None,
                            None,
                            Some(false),
                            None,
                            None,
                        )
                        .await
                        .expect("real cross-project send"),
                    );
                    let sent_id = sent["deliveries"][0]["payload"]["id"].as_i64().unwrap();
                    assert_eq!(sent["deliveries"][0]["payload"]["project_id"], target_id);
                    let reply = parse_json(
                        &crate::messaging::reply_message(
                            &recipient_ctx,
                            target.human_key.clone(),
                            sent_id,
                            recipient.name.clone(),
                            "return body".to_string(),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            Some(false),
                            None,
                            None,
                        )
                        .await
                        .expect("real reply routes to the original sender's project"),
                    );
                    let reply_id = reply["id"].as_i64().unwrap();
                    assert_eq!(reply["project_id"], home_id);
                    let shared_address = format!("project:{}", home.slug);
                    let local = parse_json(
                        &crate::messaging::send_message(
                            &sender_ctx,
                            home.human_key.clone(),
                            sender.name.clone(),
                            vec![colleague.name.clone(), shared_address.clone()],
                            "Local shared mail".to_string(),
                            "local body".to_string(),
                            None,
                            None,
                            None,
                            Some(false),
                            None,
                            Some(false),
                            None,
                            None,
                            None,
                            Some(false),
                            None,
                            None,
                        )
                        .await
                        .expect("local direct and shared delivery"),
                    );
                    let local_id = local["deliveries"][0]["payload"]["id"].as_i64().unwrap();

                    // Neither another local sender nor a same-name sender in
                    // another project belongs to this agent's sent history.
                    for agent in [&colleague, &namesake] {
                        create_message(
                            &cx,
                            &pool,
                            agent.project_id,
                            agent.id.unwrap(),
                            agent.id.unwrap(),
                            "Someone else's message",
                            "not this outbox",
                            "outbox-isolation",
                            false,
                        )
                        .await;
                    }
                    let timestamp = mcp_agent_mail_db::now_micros();
                    {
                        let conn = pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("fixture writer");
                        for (id, created_ts) in [
                            (sent_id, timestamp),
                            (local_id, timestamp),
                            (reply_id, timestamp + 1),
                        ] {
                            conn.execute_sync(
                                "UPDATE messages SET created_ts = ? WHERE id = ?",
                                &[SqlValue::BigInt(created_ts), SqlValue::BigInt(id)],
                            )
                            .expect("deterministic outbox and mailbox order");
                        }
                    }
                    let sender_before =
                        inbox_read_only_witness(&cx, &pool, sender.id.unwrap()).await;
                    let recipient_before =
                        inbox_read_only_witness(&cx, &pool, recipient.id.unwrap()).await;
                    let router = agent_mail_resource_router();
                    let since = micros_to_iso(timestamp - 1).replace('+', "%2B");
                    for include_bodies in [false, true] {
                        let outbox = read_mailbox_resource(
                            &router,
                            &sender_ctx,
                            sender_state.clone(),
                            format!(
                                "resource://outbox/{}?project={}&since_ts={since}&include_bodies={include_bodies}",
                                sender.name, home.slug
                            ),
                        )
                        .await;
                        assert_eq!(outbox["project"], home.human_key);
                        assert_eq!(outbox["agent"], sender.name);
                        assert_eq!(outbox["count"], 2);
                        let messages = outbox["messages"].as_array().unwrap();
                        assert_eq!(
                            messages
                                .iter()
                                .map(|message| message["id"].as_i64().unwrap())
                                .collect::<Vec<_>>(),
                            vec![local_id, sent_id]
                        );
                        assert_eq!(messages[0]["project_id"], home_id);
                        assert_eq!(
                            messages[0]["to"],
                            serde_json::json!([colleague.name, shared_address])
                        );
                        assert_eq!(messages[1]["project_id"], target_id);
                        assert_eq!(messages[1]["to"], serde_json::json!([recipient.name]));
                        for (message, body) in messages.iter().zip(["local body", "remote body"]) {
                            assert_eq!(message["sender_id"], sender.id.unwrap());
                            assert_eq!(message["bcc"], serde_json::json!([]));
                            assert_eq!(message["body_md"], if include_bodies { body } else { "" });
                        }
                    }
                    let latest = read_mailbox_resource(
                        &router,
                        &sender_ctx,
                        sender_state.clone(),
                        format!(
                            "resource://outbox/{}?project={}&limit=1",
                            sender.name, home.slug
                        ),
                    )
                    .await;
                    assert_eq!(latest["messages"][0]["id"], local_id);
                    let after_all = micros_to_iso(timestamp).replace('+', "%2B");
                    let empty = read_mailbox_resource(
                        &router,
                        &sender_ctx,
                        sender_state.clone(),
                        format!(
                            "resource://outbox/{}?project={}&since_ts={after_all}",
                            sender.name, home.slug
                        ),
                    )
                    .await;
                    assert_eq!(empty["count"], 0);
                    let reply_outbox = read_mailbox_resource(
                        &router,
                        &recipient_ctx,
                        recipient_state,
                        format!(
                            "resource://outbox/{}?project={}",
                            recipient.name, target.slug
                        ),
                    )
                    .await;
                    assert_eq!(reply_outbox["count"], 1);
                    assert_eq!(reply_outbox["messages"][0]["id"], reply_id);
                    assert_eq!(reply_outbox["messages"][0]["project_id"], home_id);
                    assert_eq!(
                        reply_outbox["messages"][0]["sender_id"],
                        recipient.id.unwrap()
                    );

                    for resource in ["mailbox", "mailbox-with-commits"] {
                        let mailbox = read_mailbox_resource(
                            &router,
                            &sender_ctx,
                            sender_state.clone(),
                            format!(
                                "resource://{resource}/{}?project={}",
                                sender.name, home.slug
                            ),
                        )
                        .await;
                        let messages = mailbox["messages"].as_array().unwrap();
                        assert_eq!(
                            messages
                                .iter()
                                .map(|message| message["id"].as_i64().unwrap())
                                .collect::<Vec<_>>(),
                            vec![reply_id, local_id, sent_id],
                            "{resource} must include the same cross-project sent history"
                        );
                        assert_eq!(messages[2]["project_id"], target_id);
                        assert_eq!(messages[2]["kind"], "outbox");
                    }
                    let mismatch = load_outbox_messages(
                        &sender_ctx,
                        &pool,
                        OutboxLoadOptions {
                            project_id: target_id,
                            agent_id: sender.id.unwrap(),
                            agent_name: &sender.name,
                            limit: 20,
                            include_bodies: true,
                            since_ts: None,
                        },
                    )
                    .await
                    .expect("mismatched home identity is never a wider outbox");
                    assert!(mismatch.is_empty());
                    assert!(
                        outbox(
                            &sender_ctx,
                            format!("{}?project={}", colleague.name, home.slug)
                        )
                        .await
                        .is_err(),
                        "the bound session cannot borrow another local sender's history"
                    );
                    assert_eq!(
                        inbox_read_only_witness(&cx, &pool, sender.id.unwrap()).await,
                        sender_before
                    );
                    assert_eq!(
                        inbox_read_only_witness(&cx, &pool, recipient.id.unwrap()).await,
                        recipient_before
                    );
                });
            },
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn shared_delivery_roster_and_outbox_resources_preserve_receipts_and_bcc() {
        with_serialized_resources_env(
            &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
            || {
                run_async(|cx| async move {
                    let pool = seed_pool();
                    let project = ensure_project(&cx, &pool, "/shared resource parity").await;
                    let project_id = project.id.unwrap();
                    let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let reader = register_agent(&cx, &pool, project_id, "RedPeak").await;
                    register_agent(&cx, &pool, project_id, "GreenCastle").await;
                    let hidden = register_agent(&cx, &pool, project_id, "DarkLake").await;
                    let sender_id = sender.id.unwrap();
                    let reader_id = reader.id.unwrap();
                    let hidden_id = hidden.id.unwrap();
                    let mut ids = Vec::new();
                    for (subject, shared_kind, importance, recipients) in [
                        ("Project to", "to", "normal", vec![]),
                        (
                            "Mixed cc",
                            "cc",
                            "urgent",
                            vec![(reader_id, "to"), (hidden_id, "bcc")],
                        ),
                        ("Recent shared", "to", "normal", vec![]),
                    ] {
                        let message = queries::create_message_with_recipients_topic(
                            &cx,
                            &pool,
                            project_id,
                            sender_id,
                            subject,
                            "body",
                            Some("resource-parity"),
                            None,
                            None,
                            importance,
                            true,
                            "[]",
                            &recipients,
                            Some(shared_kind),
                        )
                        .await
                        .into_result()
                        .expect("shared delivery fixture");
                        ids.push(message.id.unwrap());
                    }
                    for id in &ids[..2] {
                        queries::mark_message_read(&cx, &pool, reader_id, *id)
                            .await
                            .into_result()
                            .expect("reader's own receipt");
                    }
                    let before = inbox_read_only_witness(&cx, &pool, reader_id).await;
                    let state = fastmcp_core::SessionState::new();
                    let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                    crate::session_identity::bind(&ctx, &sender);
                    let mut router = fastmcp_server::Router::new();
                    router.add_resource(AgentsListResource);
                    router.add_resource(OutboxResource);
                    let roster_response = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!("resource://agents/{}", project.slug),
                                meta: None,
                            },
                            state.clone(),
                            None,
                            None,
                        )
                        .await
                        .expect("mounted agent roster with one connection");
                    let roster_response = serde_json::to_value(roster_response).unwrap();
                    let agent_roster =
                        parse_json(roster_response["contents"][0]["text"].as_str().unwrap());
                    for (name, unread) in [
                        ("BlueLake", 0),
                        ("RedPeak", 1),
                        ("GreenCastle", 3),
                        ("DarkLake", 3),
                    ] {
                        let entry = agent_roster["agents"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|entry| entry["name"] == name)
                            .expect("registered agent");
                        assert_eq!(entry["unread_count"], unread, "{name}");
                    }
                    let outbox_response = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!("resource://outbox/BlueLake?project={}", project.slug),
                                meta: None,
                            },
                            state,
                            None,
                            None,
                        )
                        .await
                        .expect("mounted outbox with one connection");
                    let outbox_response = serde_json::to_value(outbox_response).unwrap();
                    let outbox_text = outbox_response["contents"][0]["text"].as_str().unwrap();
                    let outbox = parse_json(outbox_text);
                    let messages = outbox["messages"].as_array().unwrap();
                    assert_eq!(messages.len(), 3);
                    let address = format!("project:{}", project.slug);
                    let to = messages
                        .iter()
                        .find(|message| message["id"] == ids[0])
                        .unwrap();
                    assert_eq!(to["to"], serde_json::json!([address]));
                    assert_eq!(to["cc"], serde_json::json!([]));
                    let cc = messages
                        .iter()
                        .find(|message| message["id"] == ids[1])
                        .unwrap();
                    assert_eq!(cc["to"], serde_json::json!(["RedPeak"]));
                    assert_eq!(cc["cc"], serde_json::json!([address]));
                    assert!(
                        messages
                            .iter()
                            .all(|message| message["bcc"] == serde_json::json!([]))
                    );
                    assert!(!outbox_text.contains("DarkLake"));
                    assert_eq!(inbox_read_only_witness(&cx, &pool, reader_id).await, before);
                    let conn = acquire_resource_conn(&cx, &pool).await.unwrap();
                    let direct = conn
                        .query_sync("SELECT COUNT(*) AS n FROM message_recipients", &[])
                        .unwrap();
                    assert_eq!(
                        direct[0].get_named::<i64>("n").unwrap(),
                        2,
                        "shared mail never fans out"
                    );
                });
            },
        );
    }

    #[test]
    fn agents_resource_unread_opt_out_does_not_read_receipts() {
        with_serialized_resources_env(
            &[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")],
            || {
                run_async(|cx| async move {
                    let pool = seed_pool();
                    let project = ensure_project(&cx, &pool, "/roster-only-resource").await;
                    let project_id = project.id.unwrap();
                    register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let retired = register_agent(&cx, &pool, project_id, "RedPeak").await;
                    queries::set_agent_retired_at(
                        &cx,
                        &pool,
                        retired.id.unwrap(),
                        Some(mcp_agent_mail_db::now_micros()),
                    )
                    .await
                    .into_result()
                    .expect("retire historical identity");
                    let conn = acquire_resource_conn(&cx, &pool).await.unwrap();
                    conn.execute_raw(
                        "ALTER TABLE message_recipients RENAME TO retained_direct_receipts;
                         ALTER TABLE project_mailbox_receipts RENAME TO retained_shared_receipts;",
                    )
                    .expect("make any receipt read fail");
                    drop(conn);

                    let state = fastmcp_core::SessionState::new();
                    let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                    let mut resource_router = fastmcp_server::Router::new();
                    resource_router.add_resource(AgentsListResource);
                    let response = resource_router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!(
                                    "resource://agents/{}?unread=false&format=json",
                                    project.slug
                                ),
                                meta: None,
                            },
                            state,
                            None,
                            None,
                        )
                        .await
                        .expect("roster-only read must not depend on receipt tables");
                    let response = serde_json::to_value(response).unwrap();
                    let roster = parse_json(response["contents"][0]["text"].as_str().unwrap());
                    assert_eq!(roster["agents"].as_array().unwrap().len(), 1);
                    assert_eq!(roster["retired_agents"].as_array().unwrap().len(), 1);
                    for group in ["agents", "retired_agents"] {
                        assert!(
                            roster[group]
                                .as_array()
                                .unwrap()
                                .iter()
                                .all(|entry| entry.get("unread_count").is_none()),
                            "omitted counts must not be represented as zero: {group}"
                        );
                    }
                    assert!(
                        agents_list(&ctx, project.slug.clone()).await.is_err(),
                        "default exact counts must report unreadable receipt authority"
                    );

                    let conn = acquire_resource_conn(&cx, &pool).await.unwrap();
                    conn.execute_raw(
                        "ALTER TABLE retained_direct_receipts RENAME TO message_recipients;
                         ALTER TABLE retained_shared_receipts RENAME TO project_mailbox_receipts;",
                    )
                    .expect("restore receipt authority");
                    drop(conn);
                    let restored = parse_json(
                        &agents_list(&ctx, project.slug)
                            .await
                            .expect("a failed count cannot poison the next read lease"),
                    );
                    for group in ["agents", "retired_agents"] {
                        assert_eq!(restored[group][0]["unread_count"], 0);
                    }
                });
            },
        );
    }

    #[test]
    fn agents_resource_rejects_invalid_unread_before_database_access() {
        run_async(|cx| async move {
            let ctx = McpContext::new(cx, 1);
            for value in ["", "0", "1", "FALSE", "yes"] {
                let error = agents_list(&ctx, format!("missing-project?unread={value}"))
                    .await
                    .expect_err("unread must be an explicit boolean");
                assert_eq!(error.code, McpErrorCode::InvalidParams);
                assert!(error.to_string().contains("unread must be true or false"));
            }
        });
    }

    #[test]
    fn roster_resources_reject_cancelled_and_expired_requests_before_database_access() {
        run_async(|cx| async move {
            for expired in [false, true] {
                let ctx = McpContext::new(cx.clone(), 1);
                let sibling = McpContext::new(cx.clone(), 2);
                if expired {
                    drop(ctx.clone().with_budget_ceiling(
                        asupersync::Budget::new().with_deadline(asupersync::Time::ZERO),
                    ));
                } else {
                    ctx.request_cancellation().cancel();
                }
                for result in [
                    agents_list(&ctx, "missing-project?unread=false".to_string()).await,
                    project_details(&ctx, "missing-project".to_string()).await,
                ] {
                    assert_eq!(
                        result.expect_err("ended roster request").code,
                        McpErrorCode::RequestCancelled
                    );
                }
                assert!(ensure_request_live(&sibling).is_ok());
                assert!(!cx.is_cancel_requested());
            }
        });
    }

    #[test]
    fn roster_json_limits_include_escaping_without_retaining_oversized_output() {
        let limit = mcp_agent_mail_db::queries::AGENT_ROSTER_MAX_BYTES;
        let exact = "x".repeat(limit - 2);
        assert_eq!(bounded_roster_json(&exact).unwrap().len(), limit);
        let escaped = "\0".repeat(limit / 6 + 1);
        let mut buffer = ResourceJsonBuffer {
            bytes: Vec::new(),
            overflow: false,
            limit,
        };
        assert!(serde_json::to_writer(&mut buffer, &escaped).is_err());
        assert!(buffer.overflow);
        assert!(buffer.bytes.len() <= limit);
        assert_eq!(
            bounded_roster_json(&escaped).unwrap_err().code,
            McpErrorCode::InvalidParams
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn priority_inbox_router_preserves_receipts_activity_and_notifications() {
        use mcp_agent_mail_db::sqlmodel::Value as SqlValue;

        let signals = tempfile::tempdir().expect("private notification signals");
        with_serialized_resources_env(
            &[
                ("MESSAGING_SESSION_IDENTITY", "true"),
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("DATABASE_POOL_TIMEOUT", "1"),
                ("NOTIFICATIONS_ENABLED", "true"),
                (
                    "NOTIFICATIONS_SIGNALS_DIR",
                    signals.path().to_str().expect("UTF-8 signals path"),
                ),
            ],
            || {
                run_async(|cx| async move {
                    crate::test_support::prepare_mailbox_before_outage(&cx).await;
                    let pool = seed_pool();
                    let project = ensure_project(&cx, &pool, "/priority inbox resource").await;
                    let project_id = project.id.expect("project id");
                    let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let sender = register_agent(&cx, &pool, project_id, "RedPeak").await;
                    let agent_id = agent.id.expect("agent id");
                    let sender_id = sender.id.expect("sender id");
                    let now = mcp_agent_mail_db::now_micros();
                    let inception_ts = now - 180 * 60 * 1_000_000;
                    let fixtures = [
                        (
                            "Old urgent",
                            "urgent private body",
                            "urgent",
                            true,
                            false,
                            120,
                        ),
                        (
                            "Shared overdue",
                            "shared private body",
                            "normal",
                            true,
                            true,
                            60,
                        ),
                        (
                            "New ordinary",
                            "ordinary private body",
                            "normal",
                            false,
                            false,
                            1,
                        ),
                    ];
                    let mut ids = Vec::new();
                    let mut timestamps = Vec::new();
                    for (subject, body, importance, ack_required, shared, age_minutes) in fixtures {
                        let recipients = if shared {
                            vec![]
                        } else {
                            vec![(agent_id, "to")]
                        };
                        let message = match queries::create_message_with_recipients_topic(
                            &cx,
                            &pool,
                            project_id,
                            sender_id,
                            subject,
                            body,
                            Some("priority-resource"),
                            Some("priority-topic"),
                            None,
                            importance,
                            ack_required,
                            "[]",
                            &recipients,
                            shared.then_some("to"),
                        )
                        .await
                        {
                            Outcome::Ok(message) => message,
                            other => panic!("priority message fixture failed: {other:?}"),
                        };
                        ids.push(message.id.expect("message id"));
                        timestamps.push(now - age_minutes * 60 * 1_000_000);
                    }
                    let writer = acquire_resource_conn(&cx, &pool)
                        .await
                        .expect("fixture writer");
                    for (&id, &created_ts) in ids.iter().zip(&timestamps) {
                        writer.execute_sync(
                            "UPDATE messages SET created_ts = ?, recipients_json = ?, attachments = ? WHERE id = ?",
                            &[
                                SqlValue::BigInt(created_ts),
                                SqlValue::Text(r#"{"bcc":["private-recipient-sentinel"]}"#.to_string()),
                                SqlValue::Text(r#"[{"name":"private-attachment-sentinel"}]"#.to_string()),
                                SqlValue::BigInt(id),
                            ],
                        ).expect("age messages and seed excluded metadata");
                    }
                    let shared_read_ts = now - 59 * 60 * 1_000_000;
                    writer.execute_sync(
                        "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts) VALUES (?, ?, ?, NULL)",
                        &[
                            SqlValue::BigInt(ids[1]),
                            SqlValue::BigInt(agent_id),
                            SqlValue::BigInt(shared_read_ts),
                        ],
                    ).expect("seed existing shared receipt");
                    writer.execute_sync(
                        "UPDATE agents SET inception_ts = ?, last_active_ts = ?, registration_token = ? WHERE id = ?",
                        &[
                            SqlValue::BigInt(inception_ts),
                            SqlValue::BigInt(now - 90 * 60 * 1_000_000),
                            SqlValue::Text("private-registration-token-sentinel".to_string()),
                            SqlValue::BigInt(agent_id),
                        ],
                    ).expect("seed pre-delivery inception, stale activity, and private token");
                    drop(writer);

                    let signal_path = Config::from_env()
                        .notifications_signals_dir
                        .join("projects")
                        .join(&project.slug)
                        .join("agents")
                        .join("BlueLake.signal");
                    std::fs::create_dir_all(signal_path.parent().unwrap())
                        .expect("signal directory");
                    let signal_bytes =
                        b"{\"project\":\"priority\",\"agent\":\"BlueLake\",\"pending\":3}\n";
                    std::fs::write(&signal_path, signal_bytes).expect("notification witness");
                    let before = inbox_read_only_witness(&cx, &pool, agent_id).await;
                    assert_eq!(before["direct"].as_array().unwrap().len(), 2);
                    assert_eq!(before["shared"].as_array().unwrap().len(), 1);
                    let mut encoded_project = String::new();
                    for byte in project.human_key.bytes() {
                        use std::fmt::Write as _;

                        write!(&mut encoded_project, "%{byte:02X}")
                            .expect("write escaped project byte");
                    }
                    let state = fastmcp_core::SessionState::new();
                    let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                    crate::session_identity::bind(&ctx, &agent);
                    let router = agent_mail_resource_router();
                    // Backdating inception above changes the identity proof.
                    // The original registration must fail even with the same
                    // name and numeric ID, then the stored identity must work.
                    let stored = queries::get_agent_by_id_fresh(&cx, &pool, agent_id)
                        .await
                        .into_result()
                        .expect("read the backdated registration");
                    assert_eq!(stored.inception_ts, inception_ts);
                    let refusal =
                        crate::session_identity::authorize_actor(&ctx, &stored, false, "read mail")
                            .expect_err("original registration is no longer current");
                    assert_eq!(
                        crate::tool_error_code(&refusal),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    crate::session_identity::bind(&ctx, &stored);
                    for include_bodies in [false, true] {
                        let response = router.handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!("resource://inbox/bluelake?project={encoded_project}&context=true&urgent=false&ack_overdue=false&unread=true&all=true&limit=3&include_bodies={include_bodies}&format=json"),
                                meta: None,
                            },
                            state.clone(), None, None,
                        ).await.expect("one-slot priority resource");
                        let response = serde_json::to_value(response).unwrap();
                        let text = response["contents"][0]["text"].as_str().unwrap();
                        let value = parse_json(text);
                        assert_eq!(value["schema_version"], 1);
                        assert_eq!(value["complete"], true);
                        assert_eq!(value["project"]["id"], project_id);
                        assert_eq!(value["project"]["slug"], project.slug);
                        assert_eq!(value["project"]["human_key"], project.human_key);
                        assert_eq!(
                            value["project"]["created_at"],
                            micros_to_iso(project.created_at)
                        );
                        assert_eq!(value["agent"]["id"], agent_id);
                        assert_eq!(value["agent"]["project_id"], project_id);
                        assert_eq!(value["agent"]["name"], "BlueLake");
                        assert_eq!(value["agent"]["inception_ts"], micros_to_iso(inception_ts));
                        let captured =
                            iso_to_micros(value["captured_ts"].as_str().unwrap()).unwrap();
                        let cutoff =
                            iso_to_micros(value["ack_overdue_before"].as_str().unwrap()).unwrap();
                        assert!(captured >= now);
                        assert_eq!(captured - cutoff, 30 * 60 * 1_000_000);
                        for flag in ["urgent", "ack_overdue"] {
                            assert_eq!(value[flag], false);
                        }
                        for flag in ["unread", "all"] {
                            assert_eq!(value[flag], true);
                        }
                        assert_eq!(value["limit"], 3);
                        assert_eq!(value["include_bodies"], include_bodies);
                        assert_eq!(value["count"], 3);
                        let rows = value["messages"].as_array().unwrap();
                        assert_eq!(rows.len(), 3);
                        for (index, row) in rows.iter().enumerate() {
                            assert_eq!(row["id"], ids[index], "priority must precede recency");
                            assert_eq!(row["project_id"], project_id);
                            assert_eq!(row["sender_id"], sender_id);
                            assert_eq!(row["from"], "RedPeak");
                            assert_eq!(row["created_ts"], micros_to_iso(timestamps[index]));
                            assert_eq!(row["thread_id"], "priority-resource");
                            assert_eq!(row["topic"], "priority-topic");
                            assert_eq!(row.get("ack_ts"), Some(&Value::Null));
                            if index == 1 {
                                assert_eq!(row["kind"], "project");
                                assert_eq!(row["via"], "project");
                                assert_eq!(row["read_ts"], micros_to_iso(shared_read_ts));
                            } else {
                                assert_eq!(row["kind"], "to");
                                assert_eq!(row.get("via"), Some(&Value::Null));
                                assert_eq!(row.get("read_ts"), Some(&Value::Null));
                            }
                            if include_bodies {
                                assert_eq!(row["body_md"], fixtures[index].1);
                            } else {
                                assert!(row.get("body_md").is_none());
                                assert!(!text.contains(fixtures[index].1));
                            }
                            for field in [
                                "to",
                                "cc",
                                "bcc",
                                "recipients",
                                "recipients_json",
                                "attachments",
                            ] {
                                assert!(row.get(field).is_none(), "excluded field {field}");
                            }
                        }
                        for private in [
                            "registration_token",
                            "private-registration-token-sentinel",
                            "private-recipient-sentinel",
                            "private-attachment-sentinel",
                        ] {
                            assert!(!text.contains(private));
                        }
                        assert_eq!(inbox_read_only_witness(&cx, &pool, agent_id).await, before);
                        assert_eq!(
                            std::fs::read(&signal_path).unwrap(),
                            signal_bytes.as_slice()
                        );
                    }
                    let error = router.handle_resources_read(
                        &ctx,
                        &fastmcp_protocol::ReadResourceParams {
                            uri: format!("resource://inbox/redpeak?project={encoded_project}&context=true&include_bodies=true&format=json"),
                            meta: None,
                        },
                        state, None, None,
                    ).await.expect_err("context mode must not bypass the bound identity");
                    assert_eq!(
                        crate::tool_error_code(&error),
                        Some("SESSION_IDENTITY_MISMATCH")
                    );
                    assert!(!error.to_string().contains("private body"));
                    assert_eq!(inbox_read_only_witness(&cx, &pool, agent_id).await, before);
                    assert_eq!(
                        std::fs::read(&signal_path).unwrap(),
                        signal_bytes.as_slice()
                    );
                });
            },
        );
    }

    #[test]
    fn priority_inbox_router_rejects_invalid_context_queries_before_legacy_dispatch() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let router = agent_mail_resource_router();
                let state = fastmcp_core::SessionState::new();
                let ctx = McpContext::with_state(cx, 1, state.clone());
                for query in [
                    "context=true&limit=0",
                    "context=true&limit=1001",
                    "context=true&limit=invalid",
                    "context=true&urgent=1",
                    "context=true&ack_overdue=yes",
                    "context=true&unread=TRUE",
                    "context=true&all=1",
                    "context=true&include_bodies=invalid",
                    "context=invalid",
                    "context=true&since_ts=2026-10-28T00:00:00Z",
                    "context=true&urgent_only=true",
                    "context=true&format=toon",
                ] {
                    let error = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!(
                                    "resource://inbox/BlueLake?project=unregistered&{query}"
                                ),
                                meta: None,
                            },
                            state.clone(),
                            None,
                            None,
                        )
                        .await
                        .expect_err("invalid context request cannot become a legacy read");
                    assert_eq!(error.code, McpErrorCode::InvalidParams, "{query}: {error}");
                    assert!(
                        !error.to_string().contains("Project not found"),
                        "{query}: options must fail before mailbox resolution"
                    );
                }
            });
        });
    }

    #[test]
    fn project_roster_agent_filter_returns_only_the_named_identity_gh434() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project = ensure_project(&cx, &pool, "/agent-filtered-roster").await;
                let project_id = project.id.unwrap();
                let wanted = register_agent(&cx, &pool, project_id, "BlueLake").await;
                register_agent(&cx, &pool, project_id, "RedPeak").await;
                let retired = register_agent(&cx, &pool, project_id, "GreenCastle").await;
                match queries::set_agent_retired_at(
                    &cx,
                    &pool,
                    retired.id.unwrap(),
                    Some(mcp_agent_mail_db::now_micros()),
                )
                .await
                {
                    Outcome::Ok(_) => {}
                    other => panic!("retirement fixture failed: {other:?}"),
                }
                let ctx = McpContext::new(cx.clone(), 1);
                let read = |query: &str| project_details(&ctx, format!("{}?{query}", project.slug));
                let names = |text: String| -> Vec<String> {
                    parse_json(&text)["agents"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|row| row["name"].as_str().unwrap().to_string())
                        .collect()
                };

                // Case-insensitive, and the row is the full ordinary entry.
                let text = read("format=json&agent=bluelake").await.unwrap();
                let value = parse_json(&text);
                assert_eq!(value["id"], project_id);
                assert_eq!(value["slug"], project.slug.as_str());
                let rows = value["agents"].as_array().unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["name"], "BlueLake");
                assert_eq!(rows[0]["id"], wanted.id.unwrap());
                assert_eq!(rows[0]["project_id"], project_id);
                assert!(rows[0].get("registration_token").is_none());

                // Retired identities still need the explicit opt-in.
                assert_eq!(
                    names(read("format=json&agent=GreenCastle").await.unwrap()),
                    Vec::<String>::new()
                );
                assert_eq!(
                    names(
                        read("format=json&include_retired=true&agent=%20greencastle%20")
                            .await
                            .unwrap()
                    ),
                    ["GreenCastle"]
                );
                // An unknown name is an empty roster, not the full one.
                assert_eq!(
                    names(read("format=json&agent=NoSuchAgent").await.unwrap()),
                    Vec::<String>::new()
                );
                // Without the filter the whole active roster is returned.
                let mut all = names(read("format=json").await.unwrap());
                all.sort();
                assert_eq!(all, ["BlueLake", "RedPeak"]);

                for query in [
                    "format=json&agent=",
                    "format=json&agent=%20",
                    "agent=BlueLake&identity_only=true",
                    "agent=BlueLake&timeline=true&since_ts=0",
                ] {
                    let error = read(query).await.expect_err(query);
                    assert_eq!(error.code, McpErrorCode::InvalidParams, "{query}: {error}");
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn retired_inbox_history_requires_explicit_roster_opt_in_without_reactivation() {
        with_serialized_resources_env(
            &[
                ("MESSAGING_SESSION_IDENTITY", "true"),
                ("DATABASE_POOL_SIZE", "1"),
                ("DATABASE_MAX_OVERFLOW", "0"),
                ("DATABASE_POOL_TIMEOUT", "1"),
            ],
            || {
                run_async(|cx| async move {
                    crate::test_support::prepare_mailbox_before_outage(&cx).await;
                    let pool = seed_pool();
                    let project = ensure_project(&cx, &pool, "/retired-priority-history").await;
                    let project_id = project.id.unwrap();
                    let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                    let sender = register_agent(&cx, &pool, project_id, "RedPeak").await;
                    let agent_id = agent.id.unwrap();
                    let direct = create_message(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        agent_id,
                        "Retired direct history",
                        "Retired private body",
                        "retired-history",
                        false,
                    )
                    .await;
                    let shared = match queries::create_message_with_recipients_topic(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        "Active shared delivery",
                        "Active shared body",
                        Some("retired-history"),
                        None,
                        None,
                        "normal",
                        false,
                        "[]",
                        &[],
                        Some("to"),
                    )
                    .await
                    {
                        Outcome::Ok(message) => message,
                        other => panic!("shared history fixture failed: {other:?}"),
                    };
                    let retired_at = mcp_agent_mail_db::now_micros();
                    match queries::set_agent_retired_at(&cx, &pool, agent_id, Some(retired_at))
                        .await
                    {
                        Outcome::Ok(retired) => assert_eq!(retired.retired_at, Some(retired_at)),
                        other => panic!("retirement fixture failed: {other:?}"),
                    }
                    let before = inbox_read_only_witness(&cx, &pool, agent_id).await;
                    assert_eq!(before["retired_at"], retired_at);
                    let state = fastmcp_core::SessionState::new();
                    let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                    crate::session_identity::bind(&ctx, &agent);
                    let mut router = agent_mail_resource_router();
                    router.add_resource(ProjectDetailsResource);
                    for (query, included) in [
                        ("", false),
                        ("?include_retired=false&format=json", false),
                        ("?include_retired=true&format=json", true),
                    ] {
                        let response = router
                            .handle_resources_read(
                                &ctx,
                                &fastmcp_protocol::ReadResourceParams {
                                    uri: format!("resource://project/{}{query}", project.slug),
                                    meta: None,
                                },
                                state.clone(),
                                None,
                                None,
                            )
                            .await
                            .expect("project descriptor");
                        let response = serde_json::to_value(response).unwrap();
                        let value = parse_json(response["contents"][0]["text"].as_str().unwrap());
                        let rows = value["agents"].as_array().unwrap();
                        let retired = rows.iter().find(|row| row["name"] == "BlueLake");
                        assert_eq!(retired.is_some(), included);
                        if let Some(retired) = retired {
                            assert_eq!(retired["id"], agent_id);
                            assert_eq!(retired["project_id"], project_id);
                            assert_eq!(retired["inception_ts"], micros_to_iso(agent.inception_ts));
                            assert!(retired.get("registration_token").is_none());
                        }
                        assert!(rows.iter().any(|row| row["name"] == "RedPeak"));
                    }
                    let error = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!(
                                    "resource://project/{}?include_retired=1&format=json",
                                    project.slug
                                ),
                                meta: None,
                            },
                            state.clone(),
                            None,
                            None,
                        )
                        .await
                        .expect_err("history opt-in requires an explicit boolean");
                    assert_eq!(error.code, McpErrorCode::InvalidParams);
                    let response = router.handle_resources_read(
                        &ctx,
                        &fastmcp_protocol::ReadResourceParams {
                            uri: format!("resource://inbox/bluelake?project={}&context=true&all=true&include_bodies=true&format=json", project.slug),
                            meta: None,
                        },
                        state, None, None,
                    ).await.expect("retired direct history remains readable");
                    let response = serde_json::to_value(response).unwrap();
                    let value = parse_json(response["contents"][0]["text"].as_str().unwrap());
                    assert_eq!(value["agent"]["name"], "BlueLake");
                    assert_eq!(value["count"], 1);
                    assert_eq!(value["messages"][0]["id"], direct.id.unwrap());
                    assert_ne!(value["messages"][0]["id"], shared.id.unwrap());
                    assert_eq!(value["messages"][0]["body_md"], "Retired private body");
                    assert_eq!(value["messages"][0]["kind"], "to");
                    assert_eq!(inbox_read_only_witness(&cx, &pool, agent_id).await, before);
                });
            },
        );
    }

    const AGENT_MAIL_RESOURCE_PATHS: [&str; 8] = [
        "inbox",
        "mailbox",
        "mailbox-with-commits",
        "outbox",
        "views/urgent-unread",
        "views/ack-required",
        "views/acks-stale",
        "views/ack-overdue",
    ];

    #[test]
    #[allow(clippy::too_many_lines)]
    fn every_agent_mail_resource_enforces_session_identity_on_one_slot_pool() {
        for enabled in [false, true] {
            with_serialized_resources_env(
                &[
                    (
                        "MESSAGING_SESSION_IDENTITY",
                        if enabled { "true" } else { "false" },
                    ),
                    ("DATABASE_POOL_SIZE", "1"),
                    ("DATABASE_MAX_OVERFLOW", "0"),
                    ("DATABASE_POOL_TIMEOUT", "1"),
                ],
                || {
                    run_async(|cx| async move {
                        crate::test_support::prepare_mailbox_before_outage(&cx).await;
                        let pool = seed_pool();
                        let project =
                            ensure_project(&cx, &pool, "/resource-session-identity").await;
                        let project_id = project.id.expect("project id");
                        let own = register_agent(&cx, &pool, project_id, "BlueLake").await;
                        let other = register_agent(&cx, &pool, project_id, "RedPeak").await;
                        for (sender, recipient) in [(&own, &other), (&other, &own)] {
                            create_message(
                                &cx,
                                &pool,
                                project_id,
                                sender.id.expect("sender id"),
                                recipient.id.expect("recipient id"),
                                "Private identity witness",
                                "Private mail body",
                                "identity-views",
                                true,
                            )
                            .await;
                        }
                        let writer = acquire_resource_conn(&cx, &pool).await.expect("writer");
                        writer.execute_sync(
                            "UPDATE messages SET created_ts = created_ts - 120000000 WHERE project_id = ?",
                            &[mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id)],
                        ).expect("age ack-required messages");
                        drop(writer);

                        let state = fastmcp_core::SessionState::new();
                        let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                        crate::session_identity::bind(&ctx, &own);
                        let unbound = fastmcp_core::SessionState::new();
                        let unbound_ctx = McpContext::with_state(cx, 2, unbound.clone());
                        let router = agent_mail_resource_router();
                        for path in AGENT_MAIL_RESOURCE_PATHS {
                            for (agent, restricted) in [("bluelake", false), ("redpeak", enabled)] {
                                let result = router.handle_resources_read(
                                    &ctx,
                                    &fastmcp_protocol::ReadResourceParams {
                                        uri: format!("resource://{path}/{agent}?project={}&ttl_seconds=1&ttl_minutes=1&include_bodies=true", project.slug),
                                        meta: None,
                                    },
                                    state.clone(), None, None,
                                ).await;
                                if restricted {
                                    let error =
                                        result.expect_err("borrowed identity must be refused");
                                    assert_eq!(
                                        crate::tool_error_code(&error),
                                        Some("SESSION_IDENTITY_MISMATCH"),
                                        "{path}: {error}"
                                    );
                                    assert!(!error.to_string().contains("Private mail body"));
                                } else {
                                    let payload = serde_json::to_value(
                                        result.expect("authorized resource read"),
                                    )
                                    .unwrap();
                                    let value = parse_json(
                                        payload["contents"][0]["text"].as_str().unwrap(),
                                    );
                                    assert!(
                                        value["count"].as_u64().is_some_and(|count| count > 0),
                                        "{path}: authorized data must remain available: {value}"
                                    );
                                }
                            }
                            let result = router.handle_resources_read(
                                &unbound_ctx,
                                &fastmcp_protocol::ReadResourceParams {
                                    uri: format!("resource://{path}/RedPeak?project={}&ttl_seconds=1&ttl_minutes=1", project.slug),
                                    meta: None,
                                },
                                unbound.clone(), None, None,
                            ).await.expect("unbound trusted-local behavior stays available");
                            let payload = serde_json::to_value(result).unwrap();
                            let value =
                                parse_json(payload["contents"][0]["text"].as_str().unwrap());
                            assert!(
                                value["count"].as_u64().is_some_and(|count| count > 0),
                                "{path}: {value}"
                            );
                        }
                    });
                },
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn agent_mail_resources_cannot_authorize_a_renamed_row_from_the_read_cache() {
        with_serialized_resources_env(&[("MESSAGING_SESSION_IDENTITY", "true")], || {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project = ensure_project(&cx, &pool, "/resource-renamed-identity").await;
                let project_id = project.id.unwrap();
                let own = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let own_id = own.id.unwrap();
                let read_pool = get_resource_db_pool(&cx).await.unwrap();
                // Stable pools retain agent rows. One-use live resource
                // wrappers bypass the cache (GH#417). Exercise both paths.
                let cached = queries::get_agent_by_id(&cx, &pool, own_id)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(cached.name, "BlueLake");
                let state = fastmcp_core::SessionState::new();
                let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                crate::session_identity::bind(&ctx, &own);
                let writer = acquire_resource_conn(&cx, &pool).await.unwrap();
                writer
                    .execute_sync(
                        "UPDATE agents SET name = ? WHERE id = ?",
                        &[
                            mcp_agent_mail_db::sqlmodel::Value::Text("RedPeak".to_string()),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(own_id),
                        ],
                    )
                    .expect("rename without invalidating the stale cache");
                drop(writer);
                let cached = queries::get_agent_by_id(&cx, &pool, own_id)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(
                    cached.name, "BlueLake",
                    "the negative must exercise a genuinely stale cache entry"
                );
                let error = resolve_resource_agent(&ctx, &pool, project_id, "RedPeak")
                    .await
                    .expect_err("cached BlueLake cannot authorize RedPeak on a stable pool");
                assert_eq!(
                    crate::tool_error_code(&error),
                    Some("SESSION_IDENTITY_MISMATCH")
                );
                let live = queries::get_agent_by_id(&cx, &read_pool, own_id)
                    .await
                    .into_result()
                    .unwrap();
                assert_eq!(live.name, "RedPeak");
                let router = agent_mail_resource_router();
                for path in AGENT_MAIL_RESOURCE_PATHS {
                    let error = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: format!("resource://{path}/RedPeak?project={}", project.slug),
                                meta: None,
                            },
                            state.clone(),
                            None,
                            None,
                        )
                        .await
                        .expect_err("old cached identity cannot authorize the renamed agent");
                    assert_eq!(
                        crate::tool_error_code(&error),
                        Some("SESSION_IDENTITY_MISMATCH"),
                        "{path}: {error}"
                    );
                }
            });
        });
    }

    async fn insert_resource_project(cx: &Cx, pool: &DbPool, id: i64, slug: &str, human_key: &str) {
        use mcp_agent_mail_db::sqlmodel::Value as SqlValue;

        let conn = acquire_resource_conn(cx, pool)
            .await
            .expect("seed connection");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (?, ?, ?, ?)",
            &[
                SqlValue::BigInt(id),
                SqlValue::Text(slug.to_string()),
                SqlValue::Text(human_key.to_string()),
                SqlValue::BigInt(1_700_000_000_000_000),
            ],
        )
        .expect("insert project without resolving identity or writing Git markers");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ancestor_project_resolution_uses_live_nearest_human_keys_without_writes() {
        with_serialized_resources_env(&[("WORKTREES_ENABLED", "true")], || {
            run_async(|cx| async move {
                let pool = seed_pool();
                let dir = tempfile::tempdir().expect("project directory");
                let repo = git2::Repository::init(dir.path()).expect("initialize test repository");
                let git_config = std::fs::read(repo.path().join("config")).expect("Git config");
                let root = mcp_agent_mail_core::resolve_project_path(
                    dir.path().to_str().expect("UTF-8 test path"),
                );
                let nested = root.join("nested-extra");
                let requested = nested.join("src");
                std::fs::create_dir_all(&requested).expect("working directory");
                let root_key = root.to_string_lossy().into_owned();
                let nested_key = nested.to_string_lossy().into_owned();
                let requested_key = requested.to_string_lossy().into_owned();
                insert_resource_project(&cx, &pool, 101, "parent", &root_key).await;
                insert_resource_project(
                    &cx,
                    &pool,
                    102,
                    "prefix-sibling",
                    &root.join("nested").to_string_lossy(),
                )
                .await;
                insert_resource_project(
                    &cx,
                    &pool,
                    103,
                    &requested_key,
                    &root.join("elsewhere").to_string_lossy(),
                )
                .await;
                let ctx = McpContext::new(cx.clone(), 1);
                let query = "resolve=ancestors&format=json".to_string();
                let parent = parse_json(
                    &project_details_query(&ctx, requested_key.clone(), query.clone())
                        .await
                        .expect("parent project"),
                );
                assert_eq!(parent["id"], 101);
                assert_eq!(parent["resolution"]["requested_path"], requested_key);
                assert_eq!(parent["resolution"]["kind"], "nearest_ancestor");
                let identity = parse_json(
                    &project_details_query(
                        &ctx,
                        requested_key.clone(),
                        format!("{query}&identity_only=true"),
                    )
                    .await
                    .expect("project identity without a directory"),
                );
                assert_eq!(identity["identity_only"], true);
                assert!(identity.get("agents").is_none());
                for field in ["id", "slug", "human_key", "created_at", "resolution"] {
                    assert_eq!(identity[field], parent[field], "{field}");
                }
                for invalid in [
                    "identity_only=1",
                    "identity_only=true&include_retired=true",
                    "identity_only=true&timeline=true&since_ts=0",
                ] {
                    let error = project_details_query(&ctx, "parent".into(), invalid.into())
                        .await
                        .expect_err("ambiguous project projection");
                    assert_eq!(error.code, McpErrorCode::InvalidParams);
                }

                insert_resource_project(&cx, &pool, 104, "nested", &nested_key).await;
                let nearest = parse_json(
                    &project_details_query(&ctx, requested_key.clone(), query.clone())
                        .await
                        .expect("new nearest project"),
                );
                assert_eq!(
                    nearest["id"], 104,
                    "a prior result must not hide a new ancestor"
                );

                let writer = acquire_resource_conn(&cx, &pool).await.expect("writer");
                writer
                    .execute_sync(
                        "UPDATE projects SET human_key = ? WHERE id = ?",
                        &[
                            mcp_agent_mail_db::sqlmodel::Value::Text(
                                root.join("moved").to_string_lossy().into_owned(),
                            ),
                            mcp_agent_mail_db::sqlmodel::Value::BigInt(104),
                        ],
                    )
                    .expect("move registered project");
                drop(writer);
                let refreshed = parse_json(
                    &project_details_query(&ctx, requested_key, query)
                        .await
                        .expect("fresh ancestor after move"),
                );
                assert_eq!(refreshed["id"], 101);

                let read_pool = get_resource_db_pool(&cx).await.expect("resource pool");
                let reader = acquire_resource_conn(&cx, &read_pool)
                    .await
                    .expect("resource reader");
                assert!(
                    reader
                        .execute_sync("UPDATE projects SET slug = slug WHERE id = 101", &[])
                        .is_err(),
                    "project resolution must use the query-only lane"
                );
                let rows = reader
                    .query_sync("SELECT COUNT(*) AS n FROM projects", &[])
                    .expect("project count");
                assert_eq!(
                    rows[0].get_named::<i64>("n").expect("count"),
                    4,
                    "implicit resolution must not register the working directory"
                );
                assert!(!root.join(".agent-mail-project-id").exists());
                assert!(!repo.path().join("agent-mail").join("project-id").exists());
                assert_eq!(
                    std::fs::read(repo.path().join("config")).expect("unchanged Git config"),
                    git_config
                );
            });
        });
    }

    #[test]
    fn ancestor_project_resolution_rejects_missing_and_ambiguous_matches() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let dir = tempfile::tempdir().expect("project directory");
                let root = mcp_agent_mail_core::resolve_project_path(
                    dir.path().to_str().expect("UTF-8 path"),
                );
                let root_key = root.to_string_lossy().into_owned();
                let request = root.join("child").to_string_lossy().into_owned();
                let ctx = McpContext::new(cx.clone(), 1);
                let query = "resolve=ancestors".to_string();
                let missing = project_details_query(&ctx, request.clone(), query.clone())
                    .await
                    .expect_err("no match");
                assert_eq!(missing.code, McpErrorCode::InvalidParams);
                assert!(missing.to_string().contains("Project not found"));
                insert_resource_project(&cx, &pool, 201, "first", &root_key).await;
                insert_resource_project(&cx, &pool, 202, "legacy-duplicate", &root_key).await;
                let ambiguous = project_details_query(&ctx, request, query)
                    .await
                    .expect_err("duplicate nearest human key");
                assert_eq!(ambiguous.code, McpErrorCode::InvalidParams);
                assert!(ambiguous.to_string().contains("ambiguous"));
                let exact = parse_json(
                    &project_details(&ctx, "first?format=json".to_string())
                        .await
                        .expect("exact slug remains usable"),
                );
                assert_eq!(exact["id"], 201);
                assert!(
                    exact.get("resolution").is_none(),
                    "exact response shape is unchanged"
                );
            });
        });
    }

    #[test]
    #[cfg(unix)]
    fn project_query_router_preserves_encoded_path_delimiters() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let dir = tempfile::tempdir().expect("project directory");
                let root = dir.path().join("project ? %2F # + café");
                std::fs::create_dir_all(&root).expect("special-character project path");
                let root =
                    mcp_agent_mail_core::resolve_project_path(root.to_str().expect("UTF-8 path"));
                let key = root.to_string_lossy().into_owned();
                insert_resource_project(&cx, &pool, 301, "special-path", &key).await;
                let ctx = McpContext::new(cx.clone(), 1);
                let capability = parse_json(&config_environment(&ctx).expect("config capability"));
                assert_eq!(capability["project_path_resolution"], "nearest_ancestor_v1");
                let router = fastmcp_server::Server::new("project-resource-routing", "test")
                    .resource(ProjectDetailsResource)
                    .try_build()
                    .expect("one project route must pass final template admission")
                    .into_router();
                let mut encoded = String::new();
                for byte in key.bytes() {
                    use std::fmt::Write as _;

                    write!(&mut encoded, "%{byte:02X}").expect("write escaped project byte");
                }
                for mode in ["exact", "ancestors"] {
                    let uri = format!("resource://project/{encoded}?resolve={mode}&format=json");
                    let response = router
                        .handle_resources_read(
                            &ctx,
                            &fastmcp_protocol::ReadResourceParams {
                                uri: uri.clone(),
                                meta: None,
                            },
                            fastmcp_core::SessionState::new(),
                            None,
                            None,
                        )
                        .await
                        .expect("query-aware resource routing");
                    let payload = serde_json::to_value(response).expect("resource response");
                    assert_eq!(payload["contents"][0]["uri"], uri);
                    let project = parse_json(
                        payload["contents"][0]["text"]
                            .as_str()
                            .expect("JSON resource text"),
                    );
                    assert_eq!(project["id"], 301);
                    assert_eq!(project["human_key"], key);
                    if mode == "ancestors" {
                        assert_eq!(project["resolution"]["requested_path"], key);
                    } else {
                        assert!(project.get("resolution").is_none());
                    }
                }
            });
        });
    }

    #[test]
    fn ancestor_project_resolution_rejects_invalid_requests_before_opening_database() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let ctx = McpContext::new(cx, 1);
                let dir = tempfile::tempdir().expect("project directory");
                let absolute = dir.path().to_string_lossy().into_owned();
                let oversized = format!("{absolute}/{}", "a".repeat(32_768));
                let deep = format!("{absolute}/{}", "a/".repeat(257));
                let parent_traversal = format!("{absolute}/missing/../child");
                for (path, query) in [
                    (absolute.clone(), "resolve=unsupported"),
                    ("relative/project".to_string(), "resolve=ancestors"),
                    (oversized, "resolve=ancestors"),
                    (deep, "resolve=ancestors"),
                    (parent_traversal, "resolve=ancestors"),
                    (format!("{absolute}/bad\0path"), "resolve=ancestors"),
                ] {
                    let err = project_details_query(&ctx, path, query.to_string())
                        .await
                        .expect_err("invalid request");
                    assert_eq!(err.code, McpErrorCode::InvalidParams);
                    let message = err.to_string();
                    assert!(
                        message.contains("ancestor project resolution")
                            || message.contains("resolve must"),
                        "must fail path validation before database open: {err}"
                    );
                }
            });
        });
    }

    struct PopulatedMailboxFixture {
        ctx: McpContext,
        project_ref: String,
        sender_name: String,
        recipient_name: String,
        recipient_id: i64,
        thread_id: String,
        message_id: i64,
    }

    async fn setup_populated_mailbox_fixture(cx: &Cx) -> PopulatedMailboxFixture {
        let pool = seed_pool();
        let project_key = format!("/tmp/resources-populated-{}", unique_suffix());
        let project = ensure_project(cx, &pool, &project_key).await;
        let project_id = project.id.unwrap_or(0);
        let sender = register_agent(cx, &pool, project_id, "SilverFox").await;
        let recipient = register_agent(cx, &pool, project_id, "GoldenLynx").await;
        let thread_id = format!("thread-{}", unique_suffix());
        let message = create_message(
            cx,
            &pool,
            project_id,
            sender.id.unwrap_or(0),
            recipient.id.unwrap_or(0),
            "Integration Subject",
            "Hello from integration test.",
            &thread_id,
            true,
        )
        .await;

        PopulatedMailboxFixture {
            ctx: McpContext::new(cx.clone(), 1),
            project_ref: project.human_key,
            sender_name: sender.name,
            recipient_name: recipient.name,
            recipient_id: recipient.id.unwrap_or(0),
            thread_id,
            message_id: message.id.unwrap_or(0),
        }
    }

    async fn assert_recipient_mailbox_views(fixture: &PopulatedMailboxFixture) {
        let inbox_payload = inbox(
            &fixture.ctx,
            format!(
                "{}?project={}&include_bodies=true",
                fixture.recipient_name, fixture.project_ref
            ),
        )
        .await
        .expect("inbox");
        let inbox_value = parse_json(&inbox_payload);
        assert_eq!(inbox_value["count"], 1);
        assert_eq!(inbox_value["messages"][0]["subject"], "Integration Subject");
        assert_eq!(
            inbox_value["messages"][0]["body_md"],
            "Hello from integration test."
        );

        let mailbox_payload = mailbox(
            &fixture.ctx,
            format!("{}?project={}", fixture.recipient_name, fixture.project_ref),
        )
        .await
        .expect("mailbox");
        let mailbox_value = parse_json(&mailbox_payload);
        assert_eq!(mailbox_value["count"], 1);
        assert!(
            mailbox_value["messages"][0]["commit"]["summary"]
                .as_str()
                .unwrap_or_default()
                .contains("Commit metadata unavailable")
        );

        let ack_required_payload = views_ack_required(
            &fixture.ctx,
            format!("{}?project={}", fixture.recipient_name, fixture.project_ref),
        )
        .await
        .expect("ack-required view");
        let ack_required_value = parse_json(&ack_required_payload);
        assert_eq!(ack_required_value["count"], 1);
    }

    async fn assert_sender_mailbox_views(fixture: &PopulatedMailboxFixture) {
        let sender_mailbox_payload = mailbox(
            &fixture.ctx,
            format!("{}?project={}", fixture.sender_name, fixture.project_ref),
        )
        .await
        .expect("sender mailbox");
        let sender_mailbox_value = parse_json(&sender_mailbox_payload);
        assert_eq!(sender_mailbox_value["count"], 1);
        assert_eq!(sender_mailbox_value["messages"][0]["kind"], "outbox");

        let sender_mailbox_commits_payload = mailbox_with_commits(
            &fixture.ctx,
            format!("{}?project={}", fixture.sender_name, fixture.project_ref),
        )
        .await
        .expect("sender mailbox with commits");
        let sender_mailbox_commits_value = parse_json(&sender_mailbox_commits_payload);
        assert_eq!(sender_mailbox_commits_value["count"], 1);

        let outbox_payload = outbox(
            &fixture.ctx,
            format!("{}?project={}", fixture.sender_name, fixture.project_ref),
        )
        .await
        .expect("outbox");
        let outbox_value = parse_json(&outbox_payload);
        assert_eq!(outbox_value["count"], 1);
        assert_eq!(
            outbox_value["messages"][0]["subject"],
            "Integration Subject"
        );
        assert!(
            outbox_value["messages"][0]["commit"]["summary"]
                .as_str()
                .unwrap_or_default()
                .contains("Commit metadata unavailable")
        );
    }

    async fn assert_message_and_thread_views(fixture: &PopulatedMailboxFixture) {
        let message_details_payload = message_details(
            &fixture.ctx,
            format!("{}?project={}", fixture.message_id, fixture.project_ref),
        )
        .await
        .expect("message details");
        let message_details_value = parse_json(&message_details_payload);
        assert_eq!(message_details_value["subject"], "Integration Subject");
        assert_eq!(message_details_value["from"], fixture.sender_name);

        let thread_payload = thread_details(
            &fixture.ctx,
            format!(
                "{}?project={}&include_bodies=true",
                fixture.thread_id, fixture.project_ref
            ),
        )
        .await
        .expect("thread details");
        let thread_value = parse_json(&thread_payload);
        assert_eq!(thread_value["messages"].as_array().map_or(0, Vec::len), 1);
        assert_eq!(
            thread_value["messages"][0]["body_md"],
            "Hello from integration test."
        );
    }

    async fn seed_complete_overview(cx: &Cx, pool: &DbPool) {
        let conn = acquire_resource_conn(cx, pool)
            .await
            .expect("overview fixture writer");
        conn.execute_sync("PRAGMA foreign_keys = OFF", &[]).unwrap();
        conn.execute_sync("BEGIN IMMEDIATE", &[]).unwrap();
        for id in 1..=501 {
            conn.execute_sync(
                &format!(
                    "INSERT INTO projects(id,slug,human_key,created_at) \
                          VALUES({id},'overview-{id}','/overview-{id}',0)"
                ),
                &[],
            )
            .unwrap();
        }
        for sql in [
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) VALUES \
             (1,1,'BlueLake','test','test',0,0),(2,1,'RedPeak','test','test',0,0), \
             (3,1,'GreenStone','test','test',0,0),(4,702,'OrphanAgent','test','test',0,0)",
            "INSERT INTO messages(id,project_id,sender_id,subject,body_md,importance,ack_required,created_ts) VALUES \
             (1,1,1,'Mixed delivery','','urgent',1,1),(2,703,1,'Orphan message','','normal',0,1)",
            "INSERT INTO message_recipients(message_id,agent_id,kind) VALUES(1,2,'to')",
            "INSERT INTO project_mailbox_deliveries(message_id,project_id,delivered_ts) VALUES(1,1,1)",
            "INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts) VALUES(1,3,1)",
            "INSERT INTO file_reservations(id,project_id,agent_id,path_pattern,created_ts,expires_ts) VALUES \
             (1,704,1,'active',0,9223372036854775807),(2,705,1,'released',0,9223372036854775807), \
             (3,706,1,'expired',0,1)",
            "INSERT INTO file_reservation_releases(reservation_id,released_ts) VALUES(2,0)",
        ] {
            conn.execute_sync(sql, &[]).expect(sql);
        }
        conn.execute_sync("COMMIT", &[]).unwrap();
        conn.execute_sync("PRAGMA foreign_keys = ON", &[]).unwrap();
    }

    #[test]
    fn overview_counts_resource_is_complete_fresh_and_read_only() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                seed_complete_overview(&cx, &pool).await;
                let before = inbox_read_only_witness(&cx, &pool, 3).await;
                let state = fastmcp_core::SessionState::new();
                let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                let mut router = fastmcp_server::Router::new();
                router.add_resource(ProjectsListResource);
                router.add_resource(ProjectsListQueryResource);
                let snapshot = read_mailbox_resource(
                    &router,
                    &ctx,
                    state.clone(),
                    "resource://projects?overview=counts".into(),
                )
                .await;
                assert_eq!(snapshot["schema_version"], 1);
                assert_eq!(snapshot["complete"], true);
                assert!(snapshot["captured_ts"].as_i64().unwrap() > 0);
                assert_eq!(
                    snapshot["counts"],
                    serde_json::json!({
                        "project_count":504,"unread":1,"urgent":1,"ack_overdue":2
                    })
                );
                assert_eq!(inbox_read_only_witness(&cx, &pool, 3).await, before);
                let ordinary = read_mailbox_resource(
                    &router,
                    &ctx,
                    state.clone(),
                    "resource://projects".into(),
                )
                .await;
                assert_eq!(ordinary.as_array().unwrap().len(), 500);
                let environment = parse_json(&config_environment(&ctx).unwrap());
                assert_eq!(
                    environment["overview_counts"],
                    mcp_agent_mail_db::overview::OVERVIEW_COUNTS_CAPABILITY
                );

                let conn = acquire_resource_conn(&cx, &pool).await.unwrap();
                conn.execute_sync("UPDATE message_recipients SET read_ts=1,ack_ts=1", &[])
                    .unwrap();
                drop(conn);
                let fresh = read_mailbox_resource(
                    &router,
                    &ctx,
                    state,
                    "resource://projects?overview=counts&format=json".into(),
                )
                .await;
                assert_eq!(
                    fresh["counts"],
                    serde_json::json!({
                        "project_count":504,"unread":0,"urgent":0,"ack_overdue":1
                    })
                );
                assert_eq!(inbox_read_only_witness(&cx, &pool, 3).await, before);
            });
        });
    }

    #[test]
    fn full_overview_resource_preserves_every_project_and_full_reservation_counts() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                seed_complete_overview(&cx, &pool).await;
                let before = inbox_read_only_witness(&cx, &pool, 3).await;
                let state = fastmcp_core::SessionState::new();
                let ctx = McpContext::with_state(cx.clone(), 1, state.clone());
                let mut router = fastmcp_server::Router::new();
                router.add_resource(ProjectsListQueryResource);
                let payload = read_mailbox_resource(
                    &router,
                    &ctx,
                    state,
                    "resource://projects?overview=full&format=json".into(),
                )
                .await;
                let snapshot: mcp_agent_mail_db::overview::OverviewSnapshot =
                    serde_json::from_value(payload).unwrap();
                snapshot.validate().unwrap();
                assert_eq!(snapshot.project_count, 504);
                let by_id: HashMap<_, _> = snapshot
                    .projects
                    .iter()
                    .map(|row| (row.project_id, &row.summary))
                    .collect();
                assert_eq!(
                    (by_id[&1].unread, by_id[&1].urgent, by_id[&1].ack_overdue),
                    (1, 1, 2)
                );
                assert_eq!(by_id[&704].reservations, 1);
                assert!(by_id.contains_key(&501));
                assert!(by_id.contains_key(&702));
                assert!(by_id.contains_key(&703));
                assert!(!by_id.contains_key(&705));
                assert!(!by_id.contains_key(&706));
                let conn = acquire_resource_conn(&cx, &pool).await.unwrap();
                let cold = mcp_agent_mail_db::overview::build(&*conn).unwrap();
                drop(conn);
                assert_eq!(
                    snapshot
                        .projects
                        .into_iter()
                        .map(|row| row.summary)
                        .collect::<Vec<_>>(),
                    cold
                );
                assert_eq!(inbox_read_only_witness(&cx, &pool, 3).await, before);
                let environment = parse_json(&config_environment(&ctx).unwrap());
                assert_eq!(
                    environment["overview_snapshot"],
                    mcp_agent_mail_db::overview::OVERVIEW_SNAPSHOT_CAPABILITY
                );
            });
        });
    }

    #[test]
    fn overview_rejects_partial_scope_and_cancelled_requests() {
        run_async(|cx| async move {
            let ctx = McpContext::new(cx.clone(), 1);
            for query in [
                "overview=partial",
                "overview=counts&limit=1",
                "overview=counts&contains=alpha",
                "overview=counts&project=alpha",
                "overview=counts&format=xml",
                "overview=full&limit=1",
                "overview=full&contains=alpha",
                "overview=full&project=alpha",
                "overview=full&format=xml",
            ] {
                let error = projects_list_query(&ctx, query.into()).await.unwrap_err();
                assert_eq!(error.code, McpErrorCode::InvalidParams, "{query}");
            }
            cx.set_cancel_requested(true);
            for query in ["overview=counts", "overview=full"] {
                let error = projects_list_query(&ctx, query.into()).await.unwrap_err();
                assert_eq!(error.code, McpError::request_cancelled().code);
            }
        });
    }

    #[test]
    fn project_timeline_resource_uses_complete_filtered_snapshot() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-timeline-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap();
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    recipient.id.unwrap(),
                    "Timeline subject",
                    "Message bodies do not belong in the timeline.",
                    "timeline-thread",
                    false,
                )
                .await;
                let ctx = McpContext::new(cx, 1);
                let snapshot = parse_json(
                    &project_details_query(
                        &ctx,
                        project.slug.clone(),
                        "timeline=true&since_ts=0&kind=message&source=bluelake".into(),
                    )
                    .await
                    .expect("complete timeline resource"),
                );
                assert_eq!(snapshot["schema_version"], 1);
                assert_eq!(snapshot["complete"], true);
                assert_eq!(snapshot["project"]["id"], project_id);
                assert_eq!(snapshot["event_count"], 1);
                assert_eq!(snapshot["kind"], "message");
                assert_eq!(snapshot["source"], "bluelake");
                assert_eq!(snapshot["events"][0]["id"], message.id.unwrap());
                assert_eq!(snapshot["events"][0]["timestamp"], message.created_ts);
                assert_eq!(snapshot["events"][0]["source"], "BlueLake");
                assert_eq!(
                    snapshot["events"][0]["detail"]["subject"],
                    "Timeline subject"
                );
                assert!(
                    !snapshot
                        .to_string()
                        .contains("Message bodies do not belong")
                );

                let ordinary = parse_json(
                    &project_details(&ctx, project.slug.clone())
                        .await
                        .expect("ordinary project descriptor"),
                );
                assert_eq!(ordinary["id"], project_id);
                assert_eq!(ordinary["agents"].as_array().unwrap().len(), 2);
                assert!(ordinary.get("complete").is_none());
                let environment = parse_json(&config_environment(&ctx).unwrap());
                assert_eq!(
                    environment["timeline_snapshot"],
                    mcp_agent_mail_db::sync::PROJECT_TIMELINE_CAPABILITY
                );
                for query in [
                    "timeline=maybe",
                    "timeline=true",
                    "timeline=true&since_ts=bad",
                    "timeline=true&since_ts=0&kind=mail",
                ] {
                    let error = project_details_query(&ctx, project.slug.clone(), query.into())
                        .await
                        .expect_err("malformed timeline options must fail before a read");
                    assert_eq!(error.code, McpErrorCode::InvalidParams);
                }
            });
        });
    }

    #[test]
    fn message_and_thread_resources_redact_bcc_recipients() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-bcc-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let hidden = register_agent(&cx, &pool, project_id, "RedFox").await;
                let thread_id = format!("thread-bcc-{}", unique_suffix());
                let message = create_message_with_bcc(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    hidden.id.unwrap_or(0),
                    "Hidden Subject",
                    "Hidden body.",
                    &thread_id,
                    true,
                )
                .await;

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();

                let message_value = parse_json(
                    &message_details(
                        &ctx,
                        format!("{}?project={project_ref}", message.id.unwrap_or(0)),
                    )
                    .await
                    .expect("message details"),
                );
                assert_eq!(message_value["to"][0], recipient.name);
                assert!(
                    message_value["bcc"]
                        .as_array()
                        .is_some_and(std::vec::Vec::is_empty),
                    "message resource should never expose hidden recipients"
                );
                assert!(
                    !message_value.to_string().contains(&hidden.name),
                    "message resource leaked hidden recipient name"
                );

                let thread_value = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("thread details"),
                );
                let thread_messages = thread_value["messages"]
                    .as_array()
                    .expect("thread messages array");
                assert_eq!(thread_messages.len(), 1);
                assert!(
                    thread_messages[0]["bcc"]
                        .as_array()
                        .is_some_and(std::vec::Vec::is_empty),
                    "thread resource should never expose hidden recipients"
                );
                assert!(
                    !thread_value.to_string().contains(&hidden.name),
                    "thread resource leaked hidden recipient name"
                );

                let message_context = parse_json(
                    &message_details(
                        &ctx,
                        format!(
                            "{}?project={project_ref}&context=true",
                            message.id.unwrap_or(0)
                        ),
                    )
                    .await
                    .expect("complete message context"),
                );
                assert_eq!(message_context["schema_version"], 1);
                assert_eq!(message_context["complete"], true);
                assert_eq!(message_context["project"]["id"], project_id);
                assert_eq!(message_context["position"], 1);
                assert_eq!(message_context["total_in_thread"], 1);
                assert_eq!(message_context["message"]["recipient_count"], 2);
                assert_eq!(message_context["message"]["acked_count"], 0);
                assert_eq!(message_context["message"]["body_md"], "Hidden body.");
                assert!(!message_context.to_string().contains(&hidden.name));

                let thread_context = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&context=true&limit=1&include_bodies=true"),
                    ).await.expect("complete thread context"),
                );
                assert_eq!(thread_context["schema_version"], 1);
                assert_eq!(thread_context["complete"], true);
                assert_eq!(thread_context["message_count"], 1);
                assert_eq!(thread_context["omitted_older"], 0);
                assert_eq!(thread_context["messages"][0]["recipient_count"], 2);
                assert_eq!(thread_context["messages"][0]["body_md"], "Hidden body.");
                assert!(!thread_context.to_string().contains(&hidden.name));
            });
        });
    }

    async fn assert_mailbox_uses_canonical_agent_names(cx: &Cx) {
        let fixture = setup_populated_mailbox_fixture(cx).await;

        let inbox_payload = inbox(
            &fixture.ctx,
            format!(
                "{}?project={}",
                fixture.recipient_name.to_ascii_lowercase(),
                fixture.project_ref
            ),
        )
        .await
        .expect("inbox");
        let inbox_value = parse_json(&inbox_payload);
        assert_eq!(inbox_value["agent"], fixture.recipient_name);

        let mailbox_payload = mailbox(
            &fixture.ctx,
            format!(
                "{}?project={}",
                fixture.sender_name.to_ascii_lowercase(),
                fixture.project_ref
            ),
        )
        .await
        .expect("mailbox");
        let mailbox_value = parse_json(&mailbox_payload);
        assert_eq!(mailbox_value["agent"], fixture.sender_name);

        let outbox_payload = outbox(
            &fixture.ctx,
            format!(
                "{}?project={}",
                fixture.sender_name.to_ascii_lowercase(),
                fixture.project_ref
            ),
        )
        .await
        .expect("outbox");
        let outbox_value = parse_json(&outbox_payload);
        assert_eq!(outbox_value["agent"], fixture.sender_name);
    }

    /// br-4myjj: `resource://tooling/metrics` carries per-tool latency so a
    /// CLI reading the daemon's counters can report avg/p95/p99 without a
    /// second round-trip. Tools without samples omit the key (legacy shape).
    #[test]
    fn tooling_metrics_entries_carry_latency_when_recorded() {
        let _metrics_guard = crate::metrics::tests::METRICS_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::metrics::reset_tool_metrics();
        crate::metrics::record_call("health_check");
        crate::metrics::record_latency("health_check", 1_500);

        let ctx = McpContext::new(Cx::for_testing(), 1);
        let value = parse_json(&tooling_metrics(&ctx).expect("tooling metrics"));
        let tools = value["tools"].as_array().expect("tools array");

        let sampled = tools
            .iter()
            .find(|entry| entry["name"] == "health_check")
            .expect("health_check entry present in the full catalogue");
        assert_eq!(sampled["calls"], 1);
        let avg_ms = sampled["latency"]["avg_ms"]
            .as_f64()
            .expect("latency.avg_ms present for a sampled tool");
        assert!(
            (avg_ms - 1.5).abs() < 1e-9,
            "1500us sample must surface as 1.5ms avg, got {avg_ms}"
        );
        assert!(
            sampled["latency"]["p95_ms"]
                .as_f64()
                .is_some_and(|p95| p95 > 0.0),
            "p95 must be populated: {sampled}"
        );
        assert!(
            sampled["latency"]["p99_ms"].is_number() && sampled["latency"]["p50_ms"].is_number(),
            "p50/p99 must be populated: {sampled}"
        );

        let unsampled = tools
            .iter()
            .find(|entry| entry["name"] == "whois")
            .expect("whois entry present in the full catalogue");
        assert_eq!(unsampled["calls"], 0);
        assert!(
            unsampled.get("latency").is_none(),
            "tools without samples must omit `latency` (legacy wire shape): {unsampled}"
        );

        // Payloads produced before the field existed still deserialize.
        let legacy: ToolMetricsEntry = serde_json::from_value(serde_json::json!({
            "name": "whois",
            "calls": 3,
            "errors": 0,
            "rejections": 0,
            "cluster": "identity",
            "capabilities": ["identity"],
            "complexity": "low",
        }))
        .expect("legacy entry without latency deserializes");
        assert!(legacy.latency.is_none());

        crate::metrics::reset_tool_metrics();
    }

    #[test]
    fn tooling_locks_excludes_recovery_mutexes_but_retains_project_locks() {
        with_serialized_resources(|| {
            let config = Config::get();
            let root = &config.storage_root;
            mcp_agent_mail_storage::ensure_archive(&config, "backend").expect("archive");

            // GH#406: create both persistent mutexes through their real
            // publishers, using the canonical schema rather than lock stubs.
            let conn = mcp_agent_mail_db::CanonicalDbConn::open_memory().expect("database");
            conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .expect("schema");
            mcp_agent_mail_db::recovery_state::ensure_checkpoint(&conn, root)
                .expect("recovery checkpoint");
            mcp_agent_mail_db::reconstruct_state::record_issued_cursor(root, 42)
                .expect("delivery cursor");

            let raw = mcp_agent_mail_storage::collect_lock_status(&config).expect("raw locks");
            let raw_locks = raw["locks"].as_array().expect("raw lock array");
            for relative in [
                "recovery-state/.state.lock",
                "recovery-state/delivery-cursor.lock",
            ] {
                let path = root.join(relative);
                let lock = raw_locks
                    .iter()
                    .find(|lock| lock["path"].as_str().is_some_and(|p| Path::new(p) == path))
                    .expect("publisher retains its coordination inode after unlocking");
                assert!(lock.get("owner").is_none(), "{relative}: {lock}");
            }

            let ctx = McpContext::new(Cx::for_testing(), 1);
            let initial: LocksResponse =
                serde_json::from_str(&tooling_locks(&ctx).expect("idle lock inventory"))
                    .expect("idle response");
            assert!(initial.locks.is_empty());
            assert_eq!(initial.summary.total, 0);
            assert_eq!(initial.summary.metadata_missing, 0);

            // Identical basenames under projects are ordinary archive locks.
            // Keep their actual flock handles and owner sidecars live while
            // querying, including a project literally named recovery-state.
            let mut held = Vec::new();
            for relative in [
                "projects/state-project/.state.lock",
                "projects/recovery-state/delivery-cursor.lock",
            ] {
                let mut lock = mcp_agent_mail_storage::FileLock::new(root.join(relative));
                lock.acquire().expect("acquire ordinary project lock");
                held.push(lock);
            }
            let missing_owner = [
                "projects/no-owner/.state.lock",
                "recovery-state/operator.lock",
                "recovery-state/nested/delivery-cursor.lock",
                ".state.lock",
            ];
            for relative in missing_owner {
                let path = root.join(relative);
                std::fs::create_dir_all(path.parent().expect("lock parent")).expect("parent");
                std::fs::write(path, b"unrecognized lock").expect("lock without metadata");
            }

            let response: LocksResponse =
                serde_json::from_str(&tooling_locks(&ctx).expect("mixed lock inventory"))
                    .expect("mixed response");
            assert_eq!(response.summary.total, 2);
            assert_eq!(response.summary.active, 2);
            assert_eq!(response.summary.stale, 0);
            assert_eq!(
                response.summary.metadata_missing,
                missing_owner.len() as u64
            );
            assert_eq!(
                response
                    .locks
                    .iter()
                    .map(|lock| lock.project_slug.as_str())
                    .collect::<Vec<_>>(),
                ["recovery-state", "state-project"]
            );
            let holder = format!("pid:{}", std::process::id());
            assert!(
                response
                    .locks
                    .iter()
                    .all(|lock| { lock.holder == holder && !lock.acquired_ts.is_empty() })
            );
            drop(held);
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn empty_dataset_resources_return_expected_shapes() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-empty-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "BlueOtter").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();
                let agent_name = agent.name.clone();

                let config_value = parse_json(&config_environment(&ctx).expect("config env"));
                assert!(config_value.is_object());
                assert_eq!(config_value["inbox_priority_snapshot"], "priority_v1");
                let config_query_value = parse_json(
                    &config_environment_query(&ctx, "format=json".to_string())
                        .expect("config env query"),
                );
                assert!(config_query_value.is_object());
                assert_eq!(config_query_value["inbox_priority_snapshot"], "priority_v1");

                let identity_value =
                    parse_json(&identity_project(&ctx, project_ref.clone()).expect("identity"));
                assert_eq!(identity_value["slug"], project.slug);
                assert_eq!(identity_value["human_key"], project_ref);

                let directory = parse_json(&tooling_directory(&ctx).expect("directory"));
                let directory_query = parse_json(
                    &tooling_directory_query(&ctx, "format=json".to_string())
                        .expect("directory query"),
                );
                assert!(directory.is_object());
                assert_eq!(directory, directory_query);

                let schemas = parse_json(&tooling_schemas(&ctx).expect("schemas"));
                let schemas_query = parse_json(
                    &tooling_schemas_query(&ctx, "cluster=messaging".to_string())
                        .expect("schemas query"),
                );
                assert!(schemas.is_object());
                assert!(schemas_query.is_object());

                assert!(parse_json(&tooling_metrics(&ctx).expect("tooling metrics")).is_object());
                assert!(
                    parse_json(
                        &tooling_metrics_query(&ctx, "window=60".to_string())
                            .expect("tooling metrics query")
                    )
                    .is_object()
                );
                let core_metrics =
                    parse_json(&tooling_metrics_core(&ctx).expect("tooling core metrics"));
                assert!(core_metrics.is_object());
                assert!(
                    core_metrics["read_cache"]["metrics"]["inbox_stats_hits"].is_number(),
                    "core metrics should expose inbox stats cache hits"
                );
                assert!(
                    core_metrics["read_cache"]["entry_counts"]["inbox_stats"].is_number(),
                    "core metrics should expose inbox stats cache entry count"
                );
                assert!(
                    parse_json(
                        &tooling_metrics_core_query(&ctx, "window=60".to_string())
                            .expect("tooling core metrics query")
                    )
                    .is_object()
                );
                assert!(
                    parse_json(&tooling_diagnostics(&ctx).expect("tooling diagnostics"))
                        .is_object()
                );
                assert!(
                    parse_json(
                        &tooling_diagnostics_query(&ctx, "format=json".to_string())
                            .expect("tooling diagnostics query")
                    )
                    .is_object()
                );
                assert!(parse_json(&tooling_locks(&ctx).expect("tooling locks")).is_object());
                assert!(
                    parse_json(
                        &tooling_locks_query(&ctx, "format=json".to_string())
                            .expect("tooling locks query")
                    )
                    .is_object()
                );
                assert!(
                    parse_json(
                        &tooling_capabilities(&ctx, agent_name.clone())
                            .expect("tooling capabilities")
                    )
                    .is_object()
                );
                assert!(
                    parse_json(&tooling_recent(&ctx, "3600".to_string()).expect("tooling recent"))
                        .is_object()
                );

                let projects = parse_json(&projects_list(&ctx).await.expect("projects list"));
                let projects_array = projects.as_array().expect("projects array");
                assert!(
                    projects_array
                        .iter()
                        .any(|entry| entry["slug"] == project.slug),
                    "projects list should include seeded project"
                );
                let projects_query = parse_json(
                    &projects_list_query(&ctx, "format=json".to_string())
                        .await
                        .expect("projects list query"),
                );
                assert_eq!(projects, projects_query);
                assert!(
                    parse_json(
                        &project_details(&ctx, project.slug.clone())
                            .await
                            .expect("project details")
                    )
                    .is_object()
                );

                let agents = parse_json(
                    &agents_list(&ctx, project.human_key.clone())
                        .await
                        .expect("agents list"),
                );
                assert_eq!(agents["project"]["slug"], project.slug);
                assert_eq!(agents["agents"].as_array().map_or(0, Vec::len), 1);

                let inbox_payload = inbox(&ctx, format!("{agent_name}?project={project_ref}"))
                    .await
                    .expect("inbox");
                let inbox_value = parse_json(&inbox_payload);
                assert_eq!(inbox_value["count"], 0);
                assert_eq!(inbox_value["messages"].as_array().map_or(0, Vec::len), 0);

                let mailbox_payload = mailbox(&ctx, format!("{agent_name}?project={project_ref}"))
                    .await
                    .expect("mailbox");
                let mailbox_value = parse_json(&mailbox_payload);
                assert_eq!(mailbox_value["count"], 0);

                let mailbox_commits_payload =
                    mailbox_with_commits(&ctx, format!("{agent_name}?project={project_ref}"))
                        .await
                        .expect("mailbox with commits");
                let mailbox_commits_value = parse_json(&mailbox_commits_payload);
                assert_eq!(mailbox_commits_value["count"], 0);

                let outbox_payload = outbox(&ctx, format!("{agent_name}?project={project_ref}"))
                    .await
                    .expect("outbox");
                let outbox_value = parse_json(&outbox_payload);
                assert_eq!(outbox_value["count"], 0);

                let urgent_payload =
                    views_urgent_unread(&ctx, format!("{agent_name}?project={project_ref}"))
                        .await
                        .expect("urgent view");
                let urgent_value = parse_json(&urgent_payload);
                assert_eq!(urgent_value["count"], 0);

                let ack_required_payload =
                    views_ack_required(&ctx, format!("{agent_name}?project={project_ref}"))
                        .await
                        .expect("ack required view");
                let ack_required_value = parse_json(&ack_required_payload);
                assert_eq!(ack_required_value["count"], 0);

                let stale_payload =
                    views_acks_stale(&ctx, format!("{agent_name}?project={project_ref}"))
                        .await
                        .expect("acks stale view");
                let stale_value = parse_json(&stale_payload);
                assert_eq!(stale_value["count"], 0);

                let overdue_payload =
                    views_ack_overdue(&ctx, format!("{agent_name}?project={project_ref}"))
                        .await
                        .expect("ack overdue view");
                let overdue_value = parse_json(&overdue_payload);
                assert_eq!(overdue_value["count"], 0);

                let reservations = parse_json(
                    &file_reservations(&ctx, project.slug.clone())
                        .await
                        .expect("file reservations"),
                );
                assert_eq!(reservations.as_array().map_or(0, Vec::len), 0);
            });
        });
    }

    #[test]
    fn populated_dataset_message_mailbox_and_views_are_non_empty() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let fixture = setup_populated_mailbox_fixture(&cx).await;
                assert_recipient_mailbox_views(&fixture).await;
                assert_sender_mailbox_views(&fixture).await;
                assert_message_and_thread_views(&fixture).await;
            });
        });
    }

    #[test]
    fn mailbox_and_outbox_responses_use_canonical_agent_names() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                assert_mailbox_uses_canonical_agent_names(&cx).await;
            });
        });
    }

    #[test]
    fn mailbox_and_outbox_keep_orphaned_recipient_names_visible() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let fixture = setup_populated_mailbox_fixture(&cx).await;
                let pool = seed_pool();
                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "DELETE FROM agents WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(
                        fixture.recipient_id,
                    )],
                )
                .expect("delete recipient row");
                drop(conn);

                let mailbox_value = parse_json(
                    &mailbox(
                        &fixture.ctx,
                        format!("{}?project={}", fixture.sender_name, fixture.project_ref),
                    )
                    .await
                    .expect("mailbox"),
                );
                assert_eq!(mailbox_value["count"], 1);
                assert_eq!(mailbox_value["messages"][0]["kind"], "outbox");

                let outbox_value = parse_json(
                    &outbox(
                        &fixture.ctx,
                        format!("{}?project={}", fixture.sender_name, fixture.project_ref),
                    )
                    .await
                    .expect("outbox"),
                );
                assert_eq!(
                    outbox_value["messages"][0]["to"][0],
                    format!("[unknown-agent-{}]", fixture.recipient_id)
                );
            });
        });
    }

    #[test]
    fn resource_reads_do_not_create_projects_for_missing_absolute_paths() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let before = db_outcome_to_mcp_result(queries::list_projects(&cx, &pool).await)
                    .expect("projects before")
                    .len();
                let missing_project =
                    format!("/tmp/resources-missing-readonly-{}", unique_suffix());
                let ctx = McpContext::new(cx.clone(), 1);

                let err = agents_list(&ctx, missing_project.clone())
                    .await
                    .expect_err("missing project should not be auto-created");
                assert_eq!(err.code, McpErrorCode::InvalidParams);

                let after = db_outcome_to_mcp_result(queries::list_projects(&cx, &pool).await)
                    .expect("projects after")
                    .len();
                assert_eq!(after, before, "read-only resource created a project");
            });
        });
    }

    #[test]
    fn inbox_and_outbox_reject_invalid_since_ts() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-invalid-since-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();

                let inbox_err = inbox(
                    &ctx,
                    format!(
                        "{}?project={project_ref}&since_ts=not-a-timestamp",
                        agent.name
                    ),
                )
                .await
                .expect_err("invalid inbox since_ts should fail");
                assert_eq!(inbox_err.code, McpErrorCode::InvalidParams);

                let outbox_err = outbox(
                    &ctx,
                    format!(
                        "{}?project={project_ref}&since_ts=still-not-a-timestamp",
                        agent.name
                    ),
                )
                .await
                .expect_err("invalid outbox since_ts should fail");
                assert_eq!(outbox_err.code, McpErrorCode::InvalidParams);
            });
        });
    }

    #[test]
    fn urgent_unread_view_excludes_read_messages() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-urgent-read-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "SilverFox").await;
                let recipient = register_agent(&cx, &pool, project_id, "GoldenLynx").await;
                let thread_id = format!("thread-read-{}", unique_suffix());
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Urgent Read Subject",
                    "Hello from integration test.",
                    &thread_id,
                    true,
                )
                .await;
                let message_id = message.id.unwrap_or(0);
                let recipient_id = recipient.id.unwrap_or(0);

                // Mark read through the product API, not raw SQL: the write
                // path owns read-cache invalidation, and a bare UPDATE leaves
                // a stale recipient row that the read pools then serve
                // (surfaced when br-lwwq5's gate starvation was fixed and
                // these reads started completing).
                match queries::mark_message_read(&cx, &pool, recipient_id, message_id).await {
                    Outcome::Ok(_) => {}
                    other => panic!("mark message read failed: {other:?}"),
                }

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();

                let inbox_value = parse_json(
                    &inbox(&ctx, format!("{}?project={project_ref}", recipient.name))
                        .await
                        .expect("inbox"),
                );
                assert_eq!(inbox_value["count"], 1);

                let urgent_value = parse_json(
                    &views_urgent_unread(&ctx, format!("{}?project={project_ref}", recipient.name))
                        .await
                        .expect("urgent view"),
                );
                assert_eq!(urgent_value["count"], 0);
                assert_eq!(urgent_value["messages"].as_array().map_or(0, Vec::len), 0);
            });
        });
    }

    #[test]
    fn tool_identity_success_is_immediately_visible_via_agents_resource() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!("/tmp/resources-tool-identity-{}", unique_suffix());

                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure_project");

                let registered = parse_json(
                    &crate::register_agent(
                        &ctx,
                        project_key.clone(),
                        "codex-cli".to_string(),
                        "gpt-5".to_string(),
                        Some("BlueLake".to_string()),
                        Some("resource visibility regression".to_string()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("register_agent"),
                );
                let registered_id = registered["id"].as_i64().expect("registered id");

                let created = parse_json(
                    &crate::create_agent_identity(
                        &ctx,
                        project_key.clone(),
                        "codex-cli".to_string(),
                        "gpt-5".to_string(),
                        Some("GreenCastle".to_string()),
                        Some("resource visibility regression".to_string()),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("create_agent_identity"),
                );
                let created_id = created["id"].as_i64().expect("created id");

                let agents = parse_json(
                    &agents_list(&ctx, project_key.clone())
                        .await
                        .expect("agents list"),
                );
                let agent_rows = agents["agents"].as_array().expect("agents array");

                let registered_row = agent_rows
                    .iter()
                    .find(|row| row["name"] == "BlueLake")
                    .expect("registered agent should be visible");
                assert_eq!(registered_row["id"], registered_id);

                let created_row = agent_rows
                    .iter()
                    .find(|row| row["name"] == "GreenCastle")
                    .expect("created identity should be visible");
                assert_eq!(created_row["id"], created_id);

                let whois_created = parse_json(
                    &crate::whois(
                        &ctx,
                        project_key,
                        "GreenCastle".to_string(),
                        Some(false),
                        Some(0),
                    )
                    .await
                    .expect("whois"),
                );
                assert_eq!(whois_created["id"], created_id);
                assert_eq!(whois_created["name"], "GreenCastle");
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tool_send_and_reply_success_are_immediately_visible_via_inbox_reads() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!("/tmp/resources-tool-messaging-{}", unique_suffix());

                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure_project");
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("BlueLake".to_string()),
                    Some("resource visibility regression".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register sender");
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("RedPeak".to_string()),
                    Some("resource visibility regression".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register recipient");

                let thread_id = format!("br-{}", unique_suffix());
                let sent = parse_json(
                    &crate::send_message(
                        &ctx,
                        project_key.clone(),
                        "BlueLake".to_string(),
                        vec!["RedPeak".to_string()],
                        "Durability Subject".to_string(),
                        "Durability body".to_string(),
                        None,
                        None,
                        None,
                        None,
                        Some("high".to_string()),
                        Some(true),
                        Some(thread_id),
                        None,
                        None,
                        None, // auto_contact_if_blocked
                        None, // sender_token
                        None, // idempotency_key
                    )
                    .await
                    .expect("send_message"),
                );
                let sent_id = sent["deliveries"][0]["payload"]["id"]
                    .as_i64()
                    .expect("sent message id");

                let recipient_inbox_tool = parse_json(
                    &crate::fetch_inbox(
                        &ctx,
                        project_key.clone(),
                        "RedPeak".to_string(),
                        None,
                        None,
                        Some(10),
                        Some(true),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("fetch recipient inbox"),
                );
                let recipient_messages = recipient_inbox_tool
                    .as_array()
                    .expect("recipient inbox should be an array");
                let sent_message = recipient_messages
                    .iter()
                    .find(|msg| msg["id"] == sent_id)
                    .expect("sent message should be visible in recipient inbox");
                assert_eq!(sent_message["subject"], "Durability Subject");
                assert_eq!(sent_message["body_md"], "Durability body");

                let recipient_inbox_resource = parse_json(
                    &inbox(
                        &ctx,
                        format!("RedPeak?project={project_key}&include_bodies=true"),
                    )
                    .await
                    .expect("recipient inbox resource"),
                );
                let recipient_resource_messages = recipient_inbox_resource["messages"]
                    .as_array()
                    .expect("recipient resource messages");
                let recipient_resource_message = recipient_resource_messages
                    .iter()
                    .find(|msg| msg["id"] == sent_id)
                    .expect("sent message should be visible via inbox resource");
                assert_eq!(recipient_resource_message["subject"], "Durability Subject");
                assert_eq!(recipient_resource_message["body_md"], "Durability body");

                let reply = parse_json(
                    &crate::reply_message(
                        &ctx,
                        project_key.clone(),
                        sent_id,
                        "RedPeak".to_string(),
                        "Reply body".to_string(),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None, // sender_token
                        None, // idempotency_key
                    )
                    .await
                    .expect("reply_message"),
                );
                let reply_id = reply["deliveries"][0]["payload"]["id"]
                    .as_i64()
                    .expect("reply message id");

                let sender_inbox_tool = parse_json(
                    &crate::fetch_inbox(
                        &ctx,
                        project_key.clone(),
                        "BlueLake".to_string(),
                        None,
                        None,
                        Some(10),
                        Some(true),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
                    .expect("fetch sender inbox"),
                );
                let sender_messages = sender_inbox_tool
                    .as_array()
                    .expect("sender inbox should be an array");
                let reply_message = sender_messages
                    .iter()
                    .find(|msg| msg["id"] == reply_id)
                    .expect("reply should be visible in sender inbox");
                assert_eq!(reply_message["subject"], "Re: Durability Subject");
                assert_eq!(reply_message["body_md"], "Reply body");

                let sender_inbox_resource = parse_json(
                    &inbox(
                        &ctx,
                        format!("BlueLake?project={project_key}&include_bodies=true"),
                    )
                    .await
                    .expect("sender inbox resource"),
                );
                let sender_resource_messages = sender_inbox_resource["messages"]
                    .as_array()
                    .expect("sender resource messages");
                let sender_resource_message = sender_resource_messages
                    .iter()
                    .find(|msg| msg["id"] == reply_id)
                    .expect("reply should be visible via inbox resource");
                assert_eq!(sender_resource_message["subject"], "Re: Durability Subject");
                assert_eq!(sender_resource_message["body_md"], "Reply body");
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn resources_preserve_attachment_metadata_objects() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-attachments-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let thread_id = format!("thread-attachments-{}", unique_suffix());
                let attachments_json = r#"[{"name":"artifact.txt","path":"attachments/artifact.txt","content_type":"text/plain","size":12}]"#;
                let message = create_message_with_attachments(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Attachment Subject",
                    "Attachment body",
                    &thread_id,
                    true,
                    attachments_json,
                )
                .await;
                let message_id = message.id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "UPDATE messages SET created_ts = created_ts - ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(120_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                    ],
                )
                .expect("age message for overdue/stale views");

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();

                let assert_attachment = |value: &Value| {
                    assert_eq!(value["attachments"][0]["name"], "artifact.txt");
                    assert_eq!(value["attachments"][0]["path"], "attachments/artifact.txt");
                    assert_eq!(value["attachments"][0]["content_type"], "text/plain");
                    assert_eq!(value["attachments"][0]["size"], 12);
                };

                let message_details_value = parse_json(
                    &message_details(&ctx, format!("{message_id}?project={project_ref}"))
                        .await
                        .expect("message details"),
                );
                assert_attachment(&message_details_value);

                let thread_value = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("thread details"),
                );
                assert_eq!(thread_value["messages"][0]["from"], "BlueLake");
                assert_attachment(&thread_value["messages"][0]);

                let inbox_value = parse_json(
                    &inbox(
                        &ctx,
                        format!("RedPeak?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("inbox"),
                );
                assert_attachment(&inbox_value["messages"][0]);

                let mailbox_value = parse_json(
                    &mailbox(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("mailbox"),
                );
                assert_attachment(&mailbox_value["messages"][0]);

                let mailbox_commits_value = parse_json(
                    &mailbox_with_commits(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("mailbox-with-commits"),
                );
                assert_attachment(&mailbox_commits_value["messages"][0]);

                let outbox_value = parse_json(
                    &outbox(
                        &ctx,
                        format!("BlueLake?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("outbox"),
                );
                assert_attachment(&outbox_value["messages"][0]);

                let urgent_value = parse_json(
                    &views_urgent_unread(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("urgent-unread"),
                );
                assert_attachment(&urgent_value["messages"][0]);

                let ack_required_value = parse_json(
                    &views_ack_required(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("ack-required"),
                );
                assert_attachment(&ack_required_value["messages"][0]);

                let stale_value = parse_json(
                    &views_acks_stale(&ctx, format!("RedPeak?project={project_ref}&ttl_seconds=0"))
                        .await
                        .expect("acks-stale"),
                );
                assert_attachment(&stale_value["messages"][0]);

                let overdue_value = parse_json(
                    &views_ack_overdue(
                        &ctx,
                        format!("RedPeak?project={project_ref}&ttl_minutes=1"),
                    )
                    .await
                    .expect("ack-overdue"),
                );
                assert_attachment(&overdue_value["messages"][0]);
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn acknowledgement_views_include_shared_mail_and_keep_receipts_per_viewer() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-shared-acks-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap();
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let viewer = register_agent(&cx, &pool, project_id, "RedPeak").await;
                register_agent(&cx, &pool, project_id, "GreenStone").await;
                let message = queries::create_message_with_recipients_topic(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    "Shared acknowledgement",
                    "All eligible project readers need their own acknowledgement.",
                    None,
                    None,
                    None,
                    "high",
                    true,
                    "[]",
                    &[],
                    Some("to"),
                )
                .await
                .into_result()
                .expect("create shared message through the normal send query");
                let message_id = message.id.unwrap();
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                conn.execute_sync(
                    "UPDATE agents SET inception_ts = 0 WHERE project_id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id)],
                )
                .unwrap();
                conn.execute_sync(
                    "UPDATE messages SET created_ts = created_ts - ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(120_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                    ],
                )
                .unwrap();
                drop(conn);
                let ctx = McpContext::new(cx.clone(), 1);

                for agent in ["RedPeak", "GreenStone"] {
                    let stale = parse_json(
                        &views_acks_stale(
                            &ctx,
                            format!("{agent}?project={project_key}&ttl_seconds=60"),
                        )
                        .await
                        .unwrap(),
                    );
                    assert_eq!(stale["count"], 1);
                    assert_eq!(stale["messages"][0]["id"], message_id);
                    assert_eq!(stale["messages"][0]["kind"], "project");
                    assert!(stale["messages"][0].get("read_at").is_none());
                    let overdue = parse_json(
                        &views_ack_overdue(
                            &ctx,
                            format!("{agent}?project={project_key}&ttl_minutes=1"),
                        )
                        .await
                        .unwrap(),
                    );
                    assert_eq!(overdue["count"], 1);
                    assert_eq!(overdue["messages"][0]["id"], message_id);
                    assert_eq!(overdue["messages"][0]["kind"], "project");
                }

                queries::acknowledge_message(&cx, &pool, viewer.id.unwrap(), message_id)
                    .await
                    .into_result()
                    .unwrap();
                for (agent, expected_count) in [("RedPeak", 0), ("GreenStone", 1)] {
                    let stale = parse_json(
                        &views_acks_stale(
                            &ctx,
                            format!("{agent}?project={project_key}&ttl_seconds=60"),
                        )
                        .await
                        .unwrap(),
                    );
                    assert_eq!(stale["count"], expected_count);
                    let overdue = parse_json(
                        &views_ack_overdue(
                            &ctx,
                            format!("{agent}?project={project_key}&ttl_minutes=1"),
                        )
                        .await
                        .unwrap(),
                    );
                    assert_eq!(overdue["count"], expected_count);
                }
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn acknowledgement_views_project_metadata_without_decoding_bodies() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-ack-metadata-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap();
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let viewer = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let large_body = "x".repeat(192 * 1024);
                let direct = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    viewer.id.unwrap(),
                    "Direct acknowledgement",
                    &large_body,
                    "ack-metadata",
                    true,
                )
                .await;
                let shared = queries::create_message_with_recipients_topic(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    "Shared acknowledgement",
                    &large_body,
                    None,
                    None,
                    None,
                    "high",
                    true,
                    "[]",
                    &[],
                    Some("to"),
                )
                .await
                .into_result()
                .unwrap();
                let fresh = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap(),
                    viewer.id.unwrap(),
                    "Recent acknowledgement",
                    &large_body,
                    "ack-metadata",
                    true,
                )
                .await;
                let direct_id = direct.id.unwrap();
                let shared_id = shared.id.unwrap();
                let now_us = mcp_agent_mail_db::now_micros();
                let read_us = now_us - 60_000_000;
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                conn.execute_sync(
                    "UPDATE agents SET inception_ts = 0 WHERE project_id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id)],
                )
                .unwrap();
                conn.execute_sync(
                    "UPDATE messages SET created_ts = ? WHERE id IN (?, ?)",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(now_us - 120_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(direct_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(shared_id),
                    ],
                )
                .unwrap();
                // Keep the not-yet-due control independent of slow test hosts.
                conn.execute_sync(
                    "UPDATE messages SET created_ts = ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(now_us + 3_600_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(fresh.id.unwrap()),
                    ],
                )
                .unwrap();
                conn.execute_sync(
                    "UPDATE message_recipients SET read_ts = ? WHERE message_id = ? AND agent_id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(read_us),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(direct_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(viewer.id.unwrap()),
                    ],
                )
                .unwrap();
                drop(conn);

                let full = queries::fetch_unacked_for_agent(
                    &cx,
                    &pool,
                    project_id,
                    viewer.id.unwrap(),
                    10,
                )
                .await
                .into_result()
                .unwrap();
                assert_eq!(full.len(), 3);
                assert!(full.iter().all(|row| row.message.body_md == large_body));

                // A body that cannot be decoded as text makes accidental full
                // projection observable. Both metadata views must still read
                // direct and shared headers; selecting then clearing bodies
                // after decoding is not sufficient.
                let conn = pool.acquire(&cx).await.into_result().unwrap();
                conn.execute_sync(
                    "UPDATE messages SET body_md = X'fffe' WHERE id IN (?, ?)",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(direct_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(shared_id),
                    ],
                )
                .unwrap();
                drop(conn);
                assert!(matches!(
                    queries::fetch_unacked_for_agent(
                        &cx,
                        &pool,
                        project_id,
                        viewer.id.unwrap(),
                        10,
                    )
                    .await,
                    Outcome::Err(_)
                ));

                let ctx = McpContext::new(cx.clone(), 1);
                for limit in [1, 2, 10] {
                    let stale = parse_json(
                        &views_acks_stale(
                            &ctx,
                            format!("RedPeak?project={project_key}&ttl_seconds=60&limit={limit}"),
                        )
                        .await
                        .unwrap(),
                    );
                    let overdue = parse_json(
                        &views_ack_overdue(
                            &ctx,
                            format!("RedPeak?project={project_key}&ttl_minutes=1&limit={limit}"),
                        )
                        .await
                        .unwrap(),
                    );
                    let expected: Vec<_> = [direct_id, shared_id].into_iter().take(limit).collect();
                    for value in [&stale, &overdue] {
                        let messages = value["messages"].as_array().unwrap();
                        assert_eq!(
                            messages
                                .iter()
                                .map(|message| message["id"].as_i64().unwrap())
                                .collect::<Vec<_>>(),
                            expected
                        );
                        assert!(
                            messages
                                .iter()
                                .all(|message| message.get("body_md").is_none())
                        );
                        assert!(
                            messages
                                .iter()
                                .all(|message| message["id"] != fresh.id.unwrap())
                        );
                        assert_eq!(messages[0]["kind"], "to");
                        if messages.len() == 2 {
                            assert_eq!(messages[1]["kind"], "project");
                        }
                    }
                    assert_eq!(stale["messages"][0]["read_at"], micros_to_iso(read_us));
                    assert!(stale["messages"][0]["age_seconds"].as_i64().unwrap() >= 120);
                }
            });
        });
    }

    #[test]
    fn resources_surface_malformed_message_metadata() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-malformed-metadata-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let thread_id = format!("thread-malformed-{}", unique_suffix());
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Malformed Subject",
                    "Malformed body",
                    &thread_id,
                    true,
                )
                .await;
                let message_id = message.id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "UPDATE messages SET recipients_json = ?, attachments = ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::Text(r#"{"to":"RedPeak"}"#.to_string()),
                        mcp_agent_mail_db::sqlmodel::Value::Text("{not-json".to_string()),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                    ],
                )
                .expect("poison message metadata");

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();

                let message_details_value = parse_json(
                    &message_details(&ctx, format!("{message_id}?project={project_ref}"))
                        .await
                        .expect("message details"),
                );
                assert_eq!(
                    message_details_value["to"][0],
                    "[malformed-recipients-json]"
                );
                assert_eq!(
                    message_details_value["attachments"][0]["name"],
                    "[malformed-attachments-json]"
                );

                let thread_value = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("thread details"),
                );
                assert_eq!(
                    thread_value["messages"][0]["to"][0],
                    "[malformed-recipients-json]"
                );
                assert_eq!(
                    thread_value["messages"][0]["attachments"][0]["name"],
                    "[malformed-attachments-json]"
                );
            });
        });
    }

    #[test]
    fn message_details_preserves_placeholder_when_sender_row_is_missing() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-orphaned-sender-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Orphaned sender subject",
                    "Orphaned sender body",
                    &format!("thread-orphaned-sender-{}", unique_suffix()),
                    false,
                )
                .await;
                let message_id = message.id.unwrap_or(0);

                match queries::get_agent_by_id(&cx, &pool, sender.id.unwrap_or(0)).await {
                    Outcome::Ok(agent) => assert_eq!(agent.name, "BlueLake"),
                    other => panic!("prime sender cache failed: {other:?}"),
                }

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "DELETE FROM agents WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(
                        sender.id.unwrap_or(0),
                    )],
                )
                .expect("delete sender row");

                let ctx = McpContext::new(cx.clone(), 1);
                let message_details_value = parse_json(
                    &message_details(&ctx, format!("{message_id}?project={}", project.human_key))
                        .await
                        .expect("message details"),
                );
                assert_eq!(
                    message_details_value["from"],
                    format!("[unknown-agent-{}]", sender.id.unwrap_or(0))
                );
                assert_eq!(message_details_value["subject"], "Orphaned sender subject");
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn agent_named_resources_use_case_insensitive_lookup() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-case-insensitive-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Case Subject",
                    "Case body",
                    &format!("thread-case-{}", unique_suffix()),
                    true,
                )
                .await;
                let message_id = message.id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "UPDATE messages SET created_ts = created_ts - ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(120_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                    ],
                )
                .expect("age message for overdue/stale views");

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key.clone();
                let sender_lookup = sender.name.to_ascii_lowercase();
                let recipient_lookup = recipient.name.to_ascii_lowercase();

                let inbox_value = parse_json(
                    &inbox(
                        &ctx,
                        format!("{recipient_lookup}?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("case-insensitive inbox"),
                );
                assert_eq!(inbox_value["count"], 1);
                assert_eq!(inbox_value["messages"][0]["subject"], "Case Subject");
                assert_eq!(inbox_value["messages"][0]["body_md"], "Case body");

                let mailbox_value = parse_json(
                    &mailbox(&ctx, format!("{recipient_lookup}?project={project_ref}"))
                        .await
                        .expect("case-insensitive mailbox"),
                );
                assert_eq!(mailbox_value["count"], 1);

                let mailbox_commits_value = parse_json(
                    &mailbox_with_commits(
                        &ctx,
                        format!("{recipient_lookup}?project={project_ref}"),
                    )
                    .await
                    .expect("case-insensitive mailbox-with-commits"),
                );
                assert_eq!(mailbox_commits_value["count"], 1);

                let outbox_value = parse_json(
                    &outbox(&ctx, format!("{sender_lookup}?project={project_ref}"))
                        .await
                        .expect("case-insensitive outbox"),
                );
                assert_eq!(outbox_value["count"], 1);
                assert_eq!(outbox_value["messages"][0]["subject"], "Case Subject");

                let urgent_value = parse_json(
                    &views_urgent_unread(&ctx, format!("{recipient_lookup}?project={project_ref}"))
                        .await
                        .expect("case-insensitive urgent-unread"),
                );
                assert_eq!(urgent_value["count"], 1);

                let ack_required_value = parse_json(
                    &views_ack_required(&ctx, format!("{recipient_lookup}?project={project_ref}"))
                        .await
                        .expect("case-insensitive ack-required"),
                );
                assert_eq!(ack_required_value["count"], 1);

                let stale_value = parse_json(
                    &views_acks_stale(
                        &ctx,
                        format!("{recipient_lookup}?project={project_ref}&ttl_seconds=0"),
                    )
                    .await
                    .expect("case-insensitive acks-stale"),
                );
                assert_eq!(stale_value["count"], 1);

                let overdue_value = parse_json(
                    &views_ack_overdue(
                        &ctx,
                        format!("{recipient_lookup}?project={project_ref}&ttl_minutes=1"),
                    )
                    .await
                    .expect("case-insensitive ack-overdue"),
                );
                assert_eq!(overdue_value["count"], 1);
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn project_scoped_resources_use_case_insensitive_project_slug_lookup() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-project-slug-case-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let recipient = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let thread_id = format!("thread-project-case-{}", unique_suffix());
                let message = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Project Case Subject",
                    "Project case body",
                    &thread_id,
                    true,
                )
                .await;
                let message_id = message.id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "UPDATE messages SET created_ts = created_ts - ? WHERE id = ?",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(120_000_000),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(message_id),
                    ],
                )
                .expect("age message for overdue/stale views");

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.slug.to_ascii_uppercase();

                let project_details_value = parse_json(
                    &project_details(&ctx, project_ref.clone())
                        .await
                        .expect("case-insensitive project details"),
                );
                assert_eq!(project_details_value["id"], project_id);
                assert_eq!(project_details_value["slug"], project.slug);

                let thread_value = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&include_bodies=true"),
                    )
                    .await
                    .expect("case-insensitive thread details"),
                );
                assert_eq!(thread_value["messages"].as_array().map_or(0, Vec::len), 1);
                assert_eq!(
                    thread_value["messages"][0]["subject"],
                    "Project Case Subject"
                );

                let urgent_value = parse_json(
                    &views_urgent_unread(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("case-insensitive urgent-unread"),
                );
                assert_eq!(urgent_value["count"], 1);

                let ack_required_value = parse_json(
                    &views_ack_required(&ctx, format!("RedPeak?project={project_ref}"))
                        .await
                        .expect("case-insensitive ack-required"),
                );
                assert_eq!(ack_required_value["count"], 1);

                let stale_value = parse_json(
                    &views_acks_stale(&ctx, format!("RedPeak?project={project_ref}&ttl_seconds=0"))
                        .await
                        .expect("case-insensitive stale-acks"),
                );
                assert_eq!(stale_value["count"], 1);

                let overdue_value = parse_json(
                    &views_ack_overdue(
                        &ctx,
                        format!("RedPeak?project={project_ref}&ttl_minutes=1"),
                    )
                    .await
                    .expect("case-insensitive overdue-acks"),
                );
                assert_eq!(overdue_value["count"], 1);
            });
        });
    }

    #[test]
    fn resolve_resource_agent_rejects_ambiguous_case_duplicates() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let dir = tempfile::tempdir().expect("tempdir");
                let db_path = dir.path().join("resources-ambiguous-agent.sqlite3");
                let init_conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                    .expect("open sqlite db");
                init_conn
                    .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
                    .expect("apply init pragmas");
                init_conn
                    .execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                    .expect("initialize base schema");
                drop(init_conn);

                let cfg = mcp_agent_mail_db::pool::DbPoolConfig {
                    database_url: format!("sqlite:///{}", db_path.display()),
                    min_connections: 1,
                    max_connections: 1,
                    run_migrations: false,
                    warmup_connections: 0,
                    ..Default::default()
                };
                let pool = mcp_agent_mail_db::create_pool(&cfg).expect("create pool");
                let project = ensure_project(
                    &cx,
                    &pool,
                    &format!("/tmp/resources-ambiguous-{}", unique_suffix()),
                )
                .await;
                let project_id = project.id.unwrap_or(0);
                let primary = register_agent(&cx, &pool, project_id, "BlueLake").await;

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                let now = mcp_agent_mail_db::now_micros();
                conn.execute_sync(
                    "INSERT INTO agents (
                        project_id, name, program, model, task_description,
                        inception_ts, last_active_ts, attachments_policy, contact_policy
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id),
                        mcp_agent_mail_db::sqlmodel::Value::Text("bluelake".to_string()),
                        mcp_agent_mail_db::sqlmodel::Value::Text(primary.program.clone()),
                        mcp_agent_mail_db::sqlmodel::Value::Text(primary.model.clone()),
                        mcp_agent_mail_db::sqlmodel::Value::Text(String::new()),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(now),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(now),
                        mcp_agent_mail_db::sqlmodel::Value::Text("auto".to_string()),
                        mcp_agent_mail_db::sqlmodel::Value::Text("auto".to_string()),
                    ],
                )
                .expect("insert legacy duplicate agent row");
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                let err = resolve_resource_agent(&ctx, &pool, project_id, "BlueLake")
                    .await
                    .expect_err("ambiguous agent lookup should fail");
                let message = err.to_string();
                assert!(
                    message.contains("Ambiguous agent name"),
                    "unexpected error: {message}"
                );
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn thread_resource_keeps_newest_named_and_numeric_windows() {
        use mcp_agent_mail_db::sqlmodel::Value as SqlValue;

        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project = ensure_project(&cx, &pool, "/resource-thread-window").await;
                let other = ensure_project(&cx, &pool, "/resource-thread-window-other").await;
                let project_id = project.id.unwrap();
                let other_id = other.id.unwrap();
                let sender = register_agent(&cx, &pool, project_id, "BlueLake").await;
                let reader = register_agent(&cx, &pool, project_id, "RedPeak").await;
                let other_sender = register_agent(&cx, &pool, other_id, "BlueLake").await;
                let other_reader = register_agent(&cx, &pool, other_id, "RedPeak").await;
                let ctx = McpContext::new(cx.clone(), 1);

                for named in [true, false] {
                    let named_key = named.then_some("resource-window-thread");
                    let root = queries::create_message_with_recipients(
                        &cx,
                        &pool,
                        project_id,
                        sender.id.unwrap(),
                        "Thread root",
                        "root body",
                        named_key,
                        "normal",
                        false,
                        "[]",
                        &[(reader.id.unwrap(), "to")],
                    )
                    .await
                    .into_result()
                    .expect("real thread root");
                    let root_id = root.id.unwrap();
                    let thread_key = named_key.map_or_else(|| root_id.to_string(), str::to_string);
                    let mut ids = vec![root_id];
                    for body in ["first reply", "latest reply"] {
                        ids.push(
                            create_message(
                                &cx,
                                &pool,
                                project_id,
                                sender.id.unwrap(),
                                reader.id.unwrap(),
                                body,
                                body,
                                &thread_key,
                                false,
                            )
                            .await
                            .id
                            .unwrap(),
                        );
                    }
                    let foreign = create_message(
                        &cx,
                        &pool,
                        other_id,
                        other_sender.id.unwrap(),
                        other_reader.id.unwrap(),
                        "Foreign thread",
                        "foreign body",
                        &thread_key,
                        false,
                    )
                    .await;
                    {
                        let conn = pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("fixture writer");
                        for (id, timestamp) in [
                            (ids[0], 1_000_000),
                            (ids[1], 2_000_000),
                            (ids[2], 2_000_000),
                            (foreign.id.unwrap(), 3_000_000),
                        ] {
                            conn.execute_sync(
                                "UPDATE messages SET created_ts = ? WHERE id = ?",
                                &[SqlValue::BigInt(timestamp), SqlValue::BigInt(id)],
                            )
                            .expect("deterministic thread order, including a timestamp tie");
                        }
                    }
                    let mut keys = vec![thread_key];
                    if named {
                        // A numeric seed inside a named thread expands to that
                        // same conversation, with the same newest window.
                        keys.push(root_id.to_string());
                    }
                    let expectations = [
                        (1, vec![ids[2]], true),
                        (2, vec![ids[1], ids[2]], true),
                        (3, ids.clone(), false),
                        (4, ids.clone(), false),
                    ];
                    for key in keys {
                        for include_bodies in [false, true] {
                            for (limit, expected_ids, truncated) in &expectations {
                                let response = parse_json(
                                    &thread_details(
                                        &ctx,
                                        format!(
                                            "{key}?project={}&limit={limit}&include_bodies={include_bodies}",
                                            project.slug
                                        ),
                                    )
                                    .await
                                    .expect("bounded thread resource"),
                                );
                                assert_eq!(response["project"], project.human_key);
                                assert_eq!(response["truncated"], *truncated);
                                let messages = response["messages"].as_array().unwrap();
                                let actual_ids = messages
                                    .iter()
                                    .map(|message| message["id"].as_i64().unwrap())
                                    .collect::<Vec<_>>();
                                assert_eq!(
                                    &actual_ids, expected_ids,
                                    "thread {key}, limit {limit}, bodies {include_bodies}"
                                );
                                for message in messages {
                                    assert_eq!(message["project_id"], project_id);
                                    if include_bodies {
                                        let index =
                                            ids.iter().position(|id| message["id"] == *id).unwrap();
                                        assert_eq!(
                                            message["body_md"],
                                            ["root body", "first reply", "latest reply"][index]
                                        );
                                    } else {
                                        assert!(message.get("body_md").is_none());
                                    }
                                }
                            }
                        }
                    }
                }
            });
        });
    }

    #[test]
    fn thread_details_respects_include_bodies_toggle() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-thread-toggle-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let sender = register_agent(&cx, &pool, project_id, "GrayPine").await;
                let recipient = register_agent(&cx, &pool, project_id, "MistyPeak").await;
                let thread_id = format!("thread-toggle-{}", unique_suffix());
                let _ = create_message(
                    &cx,
                    &pool,
                    project_id,
                    sender.id.unwrap_or(0),
                    recipient.id.unwrap_or(0),
                    "Thread Toggle Subject",
                    "Thread toggle body text",
                    &thread_id,
                    false,
                )
                .await;

                let ctx = McpContext::new(cx.clone(), 1);
                let project_ref = project.human_key;

                let without_bodies =
                    thread_details(&ctx, format!("{thread_id}?project={project_ref}"))
                        .await
                        .expect("thread without bodies");
                let without_bodies_value = parse_json(&without_bodies);
                assert!(without_bodies_value["messages"][0]["body_md"].is_null());

                let with_bodies = thread_details(
                    &ctx,
                    format!("{thread_id}?project={project_ref}&include_bodies=true"),
                )
                .await
                .expect("thread with bodies");
                let with_bodies_value = parse_json(&with_bodies);
                assert_eq!(
                    with_bodies_value["messages"][0]["body_md"],
                    "Thread toggle body text"
                );

                let context = parse_json(
                    &thread_details(
                        &ctx,
                        format!("{thread_id}?project={project_ref}&context=true&limit=0"),
                    )
                    .await
                    .expect("count-only complete context"),
                );
                assert_eq!(context["message_count"], 1);
                assert_eq!(context["omitted_older"], 1);
                assert_eq!(context["messages"], serde_json::json!([]));
                assert_eq!(context["participants"].as_array().map(Vec::len), Some(2));
                for invalid_limit in ["1001", "-1", "not-a-number"] {
                    assert!(thread_details(&ctx, format!(
                        "{thread_id}?project={project_ref}&context=true&limit={invalid_limit}"
                    )).await.is_err());
                }
            });
        });
    }

    #[test]
    fn context_snapshot_rejects_json_escape_expansion() {
        let payload = serde_json::json!({"body": "\u{0001}".repeat(
            mcp_agent_mail_db::message_context::MAX_CONTEXT_BYTES / 2
        )});
        assert!(context_snapshot_json(&payload).is_err());
        assert!(context_snapshot_json(&serde_json::json!({"complete":true})).is_ok());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn file_reservation_snapshots_ignore_unrelated_project_identities() {
        use mcp_agent_mail_db::sqlmodel::Value as SqlValue;

        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project =
                    ensure_project(&cx, &pool, "/resources-reservation-holder-snapshot").await;
                let project_id = project.id.unwrap();
                let names = [
                    "BlueLake",
                    "RedPeak",
                    "GreenStone",
                    "GoldRiver",
                    "GrayPine",
                    "SilverLake",
                ];
                let mut agent_ids = Vec::with_capacity(names.len());
                for name in names {
                    agent_ids.push(
                        register_agent(&cx, &pool, project_id, name)
                            .await
                            .id
                            .unwrap(),
                    );
                }
                let conn = pool
                    .acquire(&cx)
                    .await
                    .into_result()
                    .expect("seed connection");
                let project_params = [SqlValue::BigInt(project_id)];
                conn.execute_raw("BEGIN").expect("begin fixture");
                // A retired identity still owns an active hold. Other holders
                // own an expired, a legacy-released, and a sidecar-released hold.
                conn.execute_sync(
                    "UPDATE agents SET retired_at = 2 WHERE id = ?",
                    &[SqlValue::BigInt(agent_ids[1])],
                )
                .expect("retire holder without altering its hold");
                let active_until = mcp_agent_mail_db::now_micros() + 3_600_000_000;
                for (index, agent_id) in agent_ids[..5].iter().enumerate() {
                    let id = i64::try_from(index + 1).unwrap();
                    conn.execute_sync(
                        "INSERT INTO file_reservations \
                         (id, project_id, agent_id, path_pattern, \"exclusive\", reason, created_ts, expires_ts) \
                         VALUES (?, ?, ?, ?, 1, 'GH#423', 1000000, ?)",
                        &[
                            SqlValue::BigInt(id),
                            SqlValue::BigInt(project_id),
                            SqlValue::BigInt(*agent_id),
                            SqlValue::Text(format!("src/{id}.rs")),
                            SqlValue::BigInt(if index == 2 { 2_000_000 } else { active_until }),
                        ],
                    )
                    .expect("seed hold");
                }
                conn.execute_raw(
                    "UPDATE file_reservations SET released_ts = 3000000 WHERE id = 4; \
                     INSERT INTO file_reservation_releases (reservation_id, released_ts) VALUES (5, 3000000)",
                )
                .expect("seed both release representations");
                conn.execute_sync(
                    "INSERT INTO agents \
                     (project_id, name, program, model, inception_ts, last_active_ts, retired_at) \
                     VALUES (?, 'UnusedIdentity', 'test', 'test', 1, 1, 2)",
                    &project_params,
                )
                .expect("seed unrelated retired identity");
                for generation in 0..13 {
                    conn.execute_sync(
                        &format!(
                            "INSERT INTO agents \
                             (project_id, name, program, model, inception_ts, last_active_ts, retired_at) \
                             SELECT project_id, name || '-{generation}', 'test', 'test', 1, 1, 2 \
                             FROM agents WHERE project_id = ? AND name LIKE 'UnusedIdentity%'"
                        ),
                        &project_params,
                    )
                    .expect("grow unrelated retired roster");
                }
                conn.execute_sync(
                    "INSERT INTO agents \
                     (project_id, name, program, model, inception_ts, last_active_ts, retired_at) \
                     SELECT project_id, name || '-tail', 'test', 'test', 1, 1, 2 \
                     FROM agents WHERE project_id = ? AND name LIKE 'UnusedIdentity%' \
                     ORDER BY id LIMIT 1809",
                    &project_params,
                )
                .expect("reach 10001 unrelated identities");
                conn.execute_raw("COMMIT").expect("commit fixture");
                let count = conn
                    .query_sync(
                        "SELECT COUNT(*) AS count FROM agents WHERE project_id = ?",
                        &project_params,
                    )
                    .expect("fixture roster count")[0]
                    .get_named::<i64>("count")
                    .unwrap();
                assert_eq!(count, 10_007);
                drop(conn);

                let holders: Vec<_> = names[..5]
                    .iter()
                    .zip(&agent_ids)
                    .map(|(name, id)| {
                        serde_json::json!({"id": id, "project_id": project_id, "name": name})
                    })
                    .collect();
                let ctx = McpContext::new(cx.clone(), 1);
                for released in [false, true] {
                    if released {
                        let conn = pool
                            .acquire(&cx)
                            .await
                            .into_result()
                            .expect("release connection");
                        conn.execute_raw(
                            "INSERT INTO file_reservation_releases (reservation_id, released_ts) \
                             VALUES (1, 3000000), (2, 3000000)",
                        )
                        .expect("release remaining active holds");
                    }
                    for active_only in [true, false] {
                        let expected_count = if active_only {
                            if released { 0 } else { 2 }
                        } else {
                            5
                        };
                        for mode in ["snapshot", "snapshot_pages"] {
                            let response = file_reservations(
                                &ctx,
                                format!(
                                    "{}?{mode}=true&active_only={active_only}&format=json",
                                    project.slug
                                ),
                            )
                            .await
                            .expect("a large unrelated roster cannot reject reservation reads");
                            assert!(response.len() <= queries::FILE_RESERVATION_SNAPSHOT_MAX_BYTES);
                            let snapshot = parse_json(&response);
                            if mode == "snapshot_pages" {
                                let token = snapshot["snapshot_token"].as_str().unwrap();
                                let release = file_reservations(
                                    &ctx,
                                    format!(
                                        "{}?snapshot_pages=true&active_only={active_only}&snapshot_token={token}&snapshot_release=true",
                                        project.slug
                                    ),
                                )
                                .await
                                .expect("release captured pages");
                                assert_eq!(parse_json(&release)["released"], true);
                                assert_eq!(snapshot["total_count"], expected_count);
                                assert_eq!(snapshot["consistency"], "materialized_snapshot");
                                assert!(snapshot["next_offset"].is_null());
                            } else {
                                assert_eq!(snapshot["complete"], true);
                            }
                            assert_eq!(snapshot["active_only"], active_only);
                            assert_eq!(snapshot["count"], expected_count);
                            assert_eq!(
                                snapshot["agents"],
                                serde_json::json!(&holders[..expected_count])
                            );
                            let rows = snapshot["reservations"].as_array().unwrap();
                            assert_eq!(rows.len(), expected_count);
                            for (index, row) in rows.iter().enumerate() {
                                assert_eq!(row["id"], index + 1);
                                assert_eq!(row["project_id"], project_id);
                                assert_eq!(row["agent_id"], agent_ids[index]);
                                assert_eq!(row["agent"], names[index]);
                                if index >= 3 || (released && index < 2) {
                                    assert_eq!(row["released_ts"], micros_to_iso(3_000_000));
                                } else {
                                    assert!(row["released_ts"].is_null());
                                }
                            }
                        }
                    }
                }
            });
        });
    }

    #[test]
    fn file_reservations_active_only_filters_released_rows() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-reservations-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let agent_id = agent.id.unwrap_or(0);

                let active_rows = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**", "docs/**"],
                    3600,
                    true,
                    "resource-shape test",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create active reservations failed: {other:?}"),
                };

                let released_path = active_rows
                    .iter()
                    .find(|row| row.path_pattern == "docs/**")
                    .map(|row| row.path_pattern.as_str())
                    .expect("docs reservation path");
                match queries::release_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    Some(&[released_path]),
                    None,
                )
                .await
                {
                    Outcome::Ok(affected) => assert_eq!(affected.len(), 1),
                    other => panic!("release_reservations failed: {other:?}"),
                }

                let ctx = McpContext::new(cx.clone(), 1);

                let active_only_payload = file_reservations(&ctx, project.slug.clone())
                    .await
                    .expect("file reservations active_only");
                let active_only = parse_json(&active_only_payload);
                let active_paths = active_only
                    .as_array()
                    .expect("active reservations array")
                    .iter()
                    .map(|row| row["path_pattern"].as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>();
                assert!(
                    active_paths.iter().all(|path| path == "src/**"),
                    "active-only view should only contain src/** entries"
                );
                assert!(
                    active_paths.iter().any(|path| path == "src/**"),
                    "active-only view should contain src/**"
                );

                let include_all_payload =
                    file_reservations(&ctx, format!("{}?active_only=false", project.slug))
                        .await
                        .expect("file reservations include all");
                let include_all = parse_json(&include_all_payload);
                let all_paths = include_all
                    .as_array()
                    .expect("all reservations array")
                    .iter()
                    .map(|row| row["path_pattern"].as_str().unwrap_or_default().to_string())
                    .collect::<Vec<_>>();
                assert!(
                    all_paths.iter().any(|path| path == "src/**"),
                    "active reservation should be present"
                );
                assert!(
                    all_paths.iter().any(|path| path == "docs/**"),
                    "released reservation should be present when active_only=false"
                );
            });
        });
    }

    #[test]
    fn file_reservations_historical_reads_apply_limit_and_offset_in_sql() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-page-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let agent_id = agent.id.unwrap_or(0);
                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["first/**", "second/**", "third/**"],
                    3600,
                    true,
                    "pagination test",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create reservations failed: {other:?}"),
                };

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = file_reservations(
                    &ctx,
                    format!("{}?active_only=false&limit=1&offset=1", project.slug),
                )
                .await
                .expect("file reservations page");
                let entries = parse_json(&payload);
                let entries = entries.as_array().expect("reservations array");
                assert_eq!(
                    entries.len(),
                    1,
                    "resource output must honor its page limit"
                );
                assert_eq!(
                    entries[0]["id"].as_i64(),
                    created.get(1).and_then(|row| row.id),
                    "resource offset must be applied before row enrichment"
                );
            });
        });
    }

    #[test]
    fn file_reservations_missing_workspace_does_not_release_stale_rows() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-missing-workspace-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let agent_id = agent.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**"],
                    3600,
                    true,
                    "workspace-missing test",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "UPDATE agents SET last_active_ts = 0 WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(agent_id)],
                )
                .expect("backdate agent activity");

                let ctx = McpContext::new(cx.clone(), 1);
                let payload = file_reservations(&ctx, project.slug.clone())
                    .await
                    .expect("file reservations");
                let reservations = parse_json(&payload);
                let entries = reservations.as_array().expect("reservations array");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0]["id"].as_i64(), Some(reservation_id));
                assert_eq!(entries[0]["stale"], false);
                assert!(
                    entries[0]["stale_reasons"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|value| value.as_str())
                        .any(|reason| reason == "workspace_unavailable"),
                    "stale reasons should explain why stale cleanup was skipped"
                );

                let rows =
                    match queries::list_file_reservations(&cx, &pool, project_id, false).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("list reservations failed: {other:?}"),
                    };
                let row = rows
                    .iter()
                    .find(|row| row.id == Some(reservation_id))
                    .expect("reservation row");
                assert!(
                    row.released_ts.is_none(),
                    "missing workspace must not auto-release reservations"
                );
            });
        });
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn file_reservations_deep_git_history_is_bounded_without_false_staleness() {
        with_serialized_resources_env(
            &[
                // This fixture registers a real tempdir in its private mailbox.
                ("AM_ALLOW_EPHEMERAL_PROJECT_ROOTS", "1"),
                ("FILE_RESERVATION_INACTIVITY_SECONDS", "1800"),
                ("FILE_RESERVATION_ACTIVITY_GRACE_SECONDS", "900"),
            ],
            || {
                run_async(|cx| async move {
                    let workspace = tempfile::tempdir().expect("workspace");
                    let root = workspace.path();
                    let paths = ["src/target.rs", "src/untracked.rs", "src/recent.rs"];
                    let old_seconds = 1_700_000_000_i64;
                    let recent_seconds = mcp_agent_mail_db::now_micros() / 1_000_000;
                    std::fs::create_dir_all(root.join("src")).expect("source directory");
                    std::fs::write(root.join(paths[0]), "root-only target\n").expect("target");
                    std::fs::write(root.join(paths[2]), "old control\n").expect("control");
                    let mut options = git2::RepositoryInitOptions::new();
                    options.initial_head("main");
                    let repo = git2::Repository::init_opts(root, &options).expect("repository");
                    let mut index = repo.index().expect("index");
                    index.add_path(Path::new(paths[0])).expect("index target");
                    index.add_path(Path::new(paths[2])).expect("index control");
                    let tree = repo
                        .find_tree(index.write_tree().expect("root tree"))
                        .expect("load root tree");
                    let old_signature = git2::Signature::new(
                        "Reservation Resource Test",
                        "resource@example.com",
                        &git2::Time::new(old_seconds, 0),
                    )
                    .expect("old signature");
                    let mut head = repo
                        .commit(None, &old_signature, &old_signature, "root", &tree, &[])
                        .expect("root commit");
                    // Reuse the same tree: only history depth matters here.
                    // The root target lies beyond the production commit cap.
                    for _ in 0..=RESERVATION_ACTIVITY_SCAN_BUDGET {
                        let parent = repo.find_commit(head).expect("parent");
                        head = repo
                            .commit(
                                None,
                                &old_signature,
                                &old_signature,
                                "unrelated history",
                                &tree,
                                &[&parent],
                            )
                            .expect("history commit");
                    }
                    std::fs::write(root.join(paths[2]), "recent control\n").expect("edit control");
                    index
                        .add_path(Path::new(paths[2]))
                        .expect("index recent control");
                    index.write().expect("persist index");
                    let recent_tree = repo
                        .find_tree(index.write_tree().expect("recent tree"))
                        .expect("load recent tree");
                    let recent_signature = git2::Signature::new(
                        "Reservation Resource Test",
                        "resource@example.com",
                        &git2::Time::new(recent_seconds, 0),
                    )
                    .expect("recent signature");
                    let parent = repo.find_commit(head).expect("last old commit");
                    head = repo
                        .commit(
                            None,
                            &recent_signature,
                            &recent_signature,
                            "recent control",
                            &recent_tree,
                            &[&parent],
                        )
                        .expect("control commit");
                    repo.reference("refs/heads/main", head, true, "resource fixture")
                        .expect("publish fixture history");
                    std::fs::write(root.join(paths[1]), "never committed\n").expect("untracked");
                    let old_mtime = UNIX_EPOCH
                        + Duration::from_secs(u64::try_from(old_seconds).expect("positive epoch"));
                    for path in paths {
                        std::fs::File::options()
                            .write(true)
                            .open(root.join(path))
                            .expect("open working file")
                            .set_times(std::fs::FileTimes::new().set_modified(old_mtime))
                            .expect("backdate working file without changing contents");
                    }

                    let pool = seed_pool();
                    let project = ensure_project(&cx, &pool, &root.to_string_lossy()).await;
                    let project_id = project.id.expect("project id");
                    let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                    let agent_id = agent.id.expect("agent id");
                    let created = match queries::create_file_reservations(
                        &cx,
                        &pool,
                        project_id,
                        agent_id,
                        &paths,
                        3600,
                        true,
                        "deep-history resource regression",
                    )
                    .await
                    {
                        Outcome::Ok(rows) => rows,
                        other => panic!("create reservations failed: {other:?}"),
                    };
                    let conn = match pool.acquire(&cx).await {
                        Outcome::Ok(conn) => conn,
                        Outcome::Err(error) => panic!("acquire failed: {error}"),
                        Outcome::Cancelled(_) => panic!("acquire cancelled"),
                        Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                    };
                    conn.execute_sync(
                        "UPDATE agents SET last_active_ts = 0 WHERE id = ?",
                        &[mcp_agent_mail_db::sqlmodel::Value::BigInt(agent_id)],
                    )
                    .expect("backdate agent activity");
                    drop(conn);
                    // The fixture's direct SQL bypasses the normal write-path
                    // invalidation; the read must observe the aged holder.
                    mcp_agent_mail_db::read_cache().invalidate_agent_scoped(
                        &pool.sqlite_identity_key(),
                        project_id,
                        &agent.name,
                        agent.id,
                    );

                    let ctx = McpContext::new(cx.clone(), 1);
                    let payload = file_reservations(&ctx, project.slug)
                        .await
                        .expect("ordinary read of deep Git history");
                    let reservations = parse_json(&payload);
                    let entries = reservations.as_array().expect("reservation array");
                    assert_eq!(entries.len(), paths.len());
                    for path in paths {
                        let entry = entries
                            .iter()
                            .find(|entry| entry["path_pattern"] == path)
                            .expect("reserved path remains visible");
                        assert_eq!(entry["last_agent_activity_ts"], micros_to_iso(0));
                        assert_eq!(
                            entry["last_filesystem_activity_ts"],
                            micros_to_iso(old_seconds * 1_000_000)
                        );
                        assert!(entry["last_mail_activity_ts"].is_null());
                        assert_eq!(entry["stale"], false, "{path}");
                        assert!(entry["released_ts"].is_null(), "{path}");
                        let reasons = entry["stale_reasons"].as_array().expect("stale reasons");
                        assert!(reasons.contains(&serde_json::json!("agent_inactive>1800s")));
                        if path == paths[2] {
                            assert_eq!(
                                entry["last_git_activity_ts"],
                                micros_to_iso(recent_seconds * 1_000_000)
                            );
                            assert!(reasons.contains(&serde_json::json!("git_activity_recent")));
                        } else {
                            assert!(entry["last_git_activity_ts"].is_null(), "{path}");
                            assert!(
                                reasons.contains(&serde_json::json!("git_activity_unknown")),
                                "{path}: {reasons:?}"
                            );
                        }
                    }
                    let rows = match queries::list_file_reservations(&cx, &pool, project_id, false)
                        .await
                    {
                        Outcome::Ok(rows) => rows,
                        other => panic!("list reservations failed: {other:?}"),
                    };
                    assert_eq!(rows.len(), created.len());
                    for before in &created {
                        let after = rows
                            .iter()
                            .find(|row| row.id == before.id)
                            .expect("reservation retained");
                        assert_eq!(
                            serde_json::to_value(after).unwrap(),
                            serde_json::to_value(before).unwrap(),
                            "activity enrichment must not mutate reservation rows"
                        );
                    }
                });
            },
        );
    }

    #[test]
    fn file_reservations_read_does_not_release_orphaned_holder_rows() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-orphaned-holder-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let holder = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let holder_id = holder.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    holder_id,
                    &["src/**"],
                    3600,
                    true,
                    "orphaned holder cleanup test",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create reservations failed: {other:?}"),
                };
                let reservation_id = created[0].id.unwrap_or(0);

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                conn.execute_sync(
                    "DELETE FROM agents WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(holder_id)],
                )
                .expect("delete holder row");
                conn.execute_sync(
                    "INSERT OR REPLACE INTO file_reservations \
                     (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts) \
                     VALUES (?, ?, ?, 'src/**', 1, 'orphaned holder cleanup test', ?, ?, NULL)",
                    &[
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(reservation_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(project_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(holder_id),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_sub(2_000_000),
                        ),
                        mcp_agent_mail_db::sqlmodel::Value::BigInt(
                            mcp_agent_mail_db::now_micros().saturating_add(3_600_000_000),
                        ),
                    ],
                )
                .expect("restore orphaned reservation fixture");
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                let payload =
                    file_reservations(&ctx, format!("{}?active_only=false", project.slug))
                        .await
                        .expect("file reservations");
                let reservations = parse_json(&payload);
                let entries = reservations.as_array().expect("reservations array");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0]["id"].as_i64(), Some(reservation_id));
                let expected_holder = format!("[unknown-agent-{holder_id}]");
                assert_eq!(entries[0]["agent"].as_str(), Some(expected_holder.as_str()));
                assert!(entries[0]["released_ts"].is_null());
                assert!(
                    entries[0]["stale_reasons"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|value| value.as_str())
                        .any(|reason| reason == "agent_missing"),
                    "stale reasons should surface missing holder metadata"
                );

                let rows =
                    match queries::list_file_reservations(&cx, &pool, project_id, false).await {
                        Outcome::Ok(rows) => rows,
                        other => panic!("list reservations failed: {other:?}"),
                    };
                let row = rows
                    .iter()
                    .find(|row| row.id == Some(reservation_id))
                    .expect("reservation row");
                assert!(
                    row.released_ts.is_none(),
                    "a resource read must not auto-release an orphaned row"
                );
            });
        });
    }

    #[test]
    fn product_details_accepts_orphaned_product_placeholder() {
        with_serialized_resources_env(&[("WORKTREES_ENABLED", "true")], || {
            run_async(|cx| async move {
                let pool = seed_pool();
                let project_key = format!("/tmp/resources-orphaned-product-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);

                let product = match queries::ensure_product(
                    &cx,
                    &pool,
                    Some("prod-orphaned-resource"),
                    Some("Orphaned Resource Product"),
                )
                .await
                {
                    Outcome::Ok(product) => product,
                    other => panic!("ensure product failed: {other:?}"),
                };
                let product_id = product.id.unwrap_or(0);

                match queries::link_product_to_projects(&cx, &pool, product_id, &[project_id]).await
                {
                    Outcome::Ok(_) => {}
                    other => panic!("link product failed: {other:?}"),
                }

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => {
                        panic!("acquire panicked: {}", panic.message())
                    }
                };
                conn.execute_sync(
                    "DELETE FROM products WHERE id = ?",
                    &[mcp_agent_mail_db::sqlmodel::Value::BigInt(product_id)],
                )
                .expect("delete product row");
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                let placeholder = format!("[unknown-product-{product_id}]");
                let payload = product_details(&ctx, placeholder.clone())
                    .await
                    .expect("product details");
                let value = parse_json(&payload);
                assert_eq!(value["product_uid"].as_str(), Some(placeholder.as_str()));
                assert_eq!(value["name"].as_str(), Some(placeholder.as_str()));
                assert_eq!(value["projects"].as_array().map_or(0, Vec::len), 1);
                assert_eq!(value["projects"][0]["id"].as_i64(), Some(project_id));
            });
        });
    }

    #[test]
    fn file_reservations_read_does_not_release_expired_rows() {
        with_serialized_resources(|| {
            run_async(|cx| async move {
                mcp_agent_mail_storage::wbq_start();

                let pool = seed_pool();
                let project_key = format!("/tmp/resources-release-artifacts-{}", unique_suffix());
                let project = ensure_project(&cx, &pool, &project_key).await;
                let project_id = project.id.unwrap_or(0);
                let agent = register_agent(&cx, &pool, project_id, "AmberRiver").await;
                let agent_id = agent.id.unwrap_or(0);

                let created = match queries::create_file_reservations(
                    &cx,
                    &pool,
                    project_id,
                    agent_id,
                    &["src/**", "docs/**"],
                    3600,
                    true,
                    "resource-artifact timestamp test",
                )
                .await
                {
                    Outcome::Ok(rows) => rows,
                    other => panic!("create reservations failed: {other:?}"),
                };
                let released_ids: Vec<i64> =
                    created.iter().map(|row| row.id.unwrap_or(0)).collect();

                let conn = match pool.acquire(&cx).await {
                    Outcome::Ok(c) => c,
                    Outcome::Err(err) => panic!("acquire failed: {err}"),
                    Outcome::Cancelled(_) => panic!("acquire cancelled"),
                    Outcome::Panicked(panic) => panic!("acquire panicked: {}", panic.message()),
                };
                for id in &released_ids {
                    conn.execute_sync(
                        "UPDATE file_reservations SET expires_ts = 0 WHERE id = ?",
                        &[mcp_agent_mail_db::sqlmodel::Value::BigInt(*id)],
                    )
                    .expect("expire reservation");
                }
                drop(conn);

                let ctx = McpContext::new(cx.clone(), 1);
                file_reservations(&ctx, format!("{}?active_only=false", project.slug))
                    .await
                    .expect("file reservations cleanup");

                mcp_agent_mail_storage::wbq_flush();
                mcp_agent_mail_storage::flush_async_commits();

                let rows = match queries::get_reservations_by_ids(&cx, &pool, &released_ids).await {
                    Outcome::Ok(rows) => rows,
                    other => panic!("get_reservations_by_ids failed: {other:?}"),
                };

                assert!(
                    rows.iter().all(|row| row.released_ts.is_none()),
                    "a resource read must not release expired reservations"
                );
            });
        });
    }

    #[test]
    fn tooling_query_variants_preserve_response_shape() {
        with_serialized_resources(|| {
            let ctx = McpContext::new(Cx::for_testing(), 1);
            let directory = parse_json(&tooling_directory(&ctx).expect("directory"));
            let directory_query = parse_json(
                &tooling_directory_query(&ctx, "format=json".to_string()).expect("directory query"),
            );
            assert_eq!(directory, directory_query);

            let schemas = parse_json(&tooling_schemas(&ctx).expect("schemas"));
            let schemas_query = parse_json(
                &tooling_schemas_query(&ctx, "cluster=search".to_string()).expect("schemas query"),
            );
            assert!(schemas.is_object());
            assert!(schemas_query.is_object());
            assert_eq!(
                schemas["schemas"].is_array(),
                schemas_query["schemas"].is_array()
            );
        });
    }

    #[test]
    fn tooling_directory_marks_read_receipt_tools_as_write_capability() {
        let mut config = Config::default();
        config.tool_filter.enabled = false;
        let directory = build_tool_directory(&config).expect("complete tool directory");
        let find_tool = |name: &str| {
            directory
                .clusters
                .iter()
                .flat_map(|cluster| cluster.tools.iter())
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("tool directory should include {name}"))
        };

        for tool in [find_tool("fetch_inbox"), find_tool("mark_message_read")] {
            assert!(
                tool.required_capabilities
                    .iter()
                    .any(|capability| capability == "write"),
                "{} should advertise write capability because it records read state",
                tool.name
            );
            assert!(
                tool.capabilities
                    .iter()
                    .any(|capability| capability == "write"),
                "{} should expose write capability because it records read state",
                tool.name
            );
        }
    }

    #[test]
    fn minimal_directory_retains_only_complete_workflows_and_available_links() {
        let config = Config {
            tool_filter: mcp_agent_mail_core::config::ToolFilterSettings {
                enabled: true,
                profile: "minimal".to_string(),
                ..Default::default()
            },
            ..Config::default()
        };
        let directory = build_tool_directory(&config).expect("filtered directory");
        assert_eq!(directory.playbooks.len(), 1);
        assert_eq!(
            directory.playbooks[0].sequence,
            [
                "health_check",
                "ensure_project",
                "register_agent",
                "fetch_inbox"
            ]
        );
        let ensure = directory
            .clusters
            .iter()
            .flat_map(|cluster| &cluster.tools)
            .find(|tool| tool.name == "ensure_project")
            .expect("ensure_project in minimal profile");
        assert_eq!(ensure.related, ["register_agent"]);
        assert!(!tool_filter_allows(&config, "unregistered_tool"));
    }

    #[test]
    fn tooling_directory_uses_canonical_sections_and_rejects_incomplete_guidance() {
        let config = Config::default();
        let directory = build_tool_directory(&config).expect("complete tool directory");
        let identity = directory
            .clusters
            .iter()
            .find(|cluster| cluster.name == "Identity & Directory")
            .expect("identity section");
        let contacts = directory
            .clusters
            .iter()
            .find(|cluster| cluster.name == "Contact Governance")
            .expect("contact section");
        assert_eq!(identity.tools.len(), 11);
        assert_eq!(contacts.tools.len(), 4);
        assert!(
            contacts
                .tools
                .iter()
                .any(|tool| tool.name == "set_contact_policy")
        );
        for cluster in &directory.clusters {
            for tool in &cluster.tools {
                assert_eq!(
                    crate::tool_spec(&tool.name).unwrap().directory_section,
                    cluster.name,
                    "{}",
                    tool.name
                );
            }
        }

        let mut missing = directory.clusters.clone();
        for cluster in &mut missing {
            cluster
                .tools
                .retain(|tool| tool.name != "rotate_agent_token");
        }
        let error = place_directory_tools(&mut missing).expect_err("missing guidance must fail");
        assert!(error.message.contains("rotate_agent_token"));

        let mut duplicated = directory.clusters;
        let duplicate = duplicated[0].tools[0].clone();
        duplicated[0].tools.push(duplicate);
        let error =
            place_directory_tools(&mut duplicated).expect_err("duplicate guidance must fail");
        assert!(error.message.contains("repeats tool"));
    }

    #[test]
    fn resources_read_the_live_query_only_lane_when_archive_is_ahead() {
        with_serialized_resources(|| {
            run_async(|cx: Cx| async move {
                let ctx = McpContext::new(cx.clone(), 1);
                let (_storage_root, db_path) = write_archive_ahead_fixture();

                let projects = parse_json(&projects_list(&ctx).await.expect("projects list"));
                let projects_array = projects.as_array().expect("projects array");
                assert!(
                    projects_array.is_empty(),
                    "archive state must not replace the live read lane"
                );
                assert!(
                    agents_list(&ctx, "/ahead-project".to_string())
                        .await
                        .is_err(),
                    "an archive-only project must not be reconstructed on a resource read"
                );

                let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                    .expect("reopen resource live db");
                // Issue counts as separate queries — frankensqlite's scalar
                // subquery projection can surface NULL for nested
                // `(SELECT COUNT(*) ...) AS alias` clauses, so we keep the
                // shape simple and portable.
                let project_rows = conn
                    .query_sync("SELECT COUNT(*) AS project_count FROM projects", &[])
                    .expect("query resource live db project count");
                let project_count = project_rows
                    .first()
                    .expect("resource live db project count row")
                    .get_named::<i64>("project_count")
                    .expect("resource project count");
                assert_eq!(project_count, 0);
                let agent_rows = conn
                    .query_sync("SELECT COUNT(*) AS agent_count FROM agents", &[])
                    .expect("query resource live db agent count");
                let agent_count = agent_rows
                    .first()
                    .expect("resource live db agent count row")
                    .get_named::<i64>("agent_count")
                    .expect("resource agent count");
                assert_eq!(agent_count, 0);
            });
        });
    }

    #[test]
    fn resources_refuse_incomplete_empty_archive_instead_of_serving_empty_mailbox() {
        with_serialized_resources(|| {
            run_async(|cx: Cx| async move {
                let config = Config::from_env();
                let db_path = PathBuf::from(
                    mcp_agent_mail_db::DbPoolConfig::from_env()
                        .sqlite_path()
                        .expect("resource fixture sqlite path"),
                );
                assert!(!db_path.exists());
                assert!(resource_live_database_missing_without_archive_state());

                std::fs::create_dir_all(&config.storage_root).expect("create archive root");
                let obstruction = config.storage_root.join("projects");
                std::fs::write(&obstruction, b"retained directory obstruction")
                    .expect("obstruct projects directory");
                let inventory = crate::tool_util::read_archive_inventory(&config.storage_root);
                assert_eq!(inventory.projects, 0);
                assert_eq!(inventory.unique_message_ids, 0);
                assert_eq!(inventory.parse_errors, 1);
                assert!(!resource_live_database_missing_without_archive_state());

                let ctx = McpContext::new(cx.clone(), 1);
                let error = projects_list(&ctx)
                    .await
                    .expect_err("an incomplete authoritative archive must not appear empty");
                let data = error.data.as_ref().expect("structured database error");
                assert_eq!(data["error"]["type"], "DATABASE_ERROR");
                assert!(
                    data["error"]["data"]["error_detail"]
                        .as_str()
                        .is_some_and(|detail| detail.contains("read-only sqlite source not found")),
                    "{data}"
                );
                assert!(
                    !db_path.exists(),
                    "resource read must not create the live DB"
                );
                assert_eq!(
                    std::fs::read(&obstruction).expect("retained archive obstruction"),
                    b"retained directory obstruction"
                );
            });
        });
    }

    #[test]
    fn resources_ignore_incomplete_unrelated_default_archive_for_missing_custom_db() {
        let _guard = RESOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("custom.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());

        mcp_agent_mail_core::config::with_isolated_default_storage_root_and_env_overrides_for_test(
            &[("DATABASE_URL", database_url.as_str())],
            |_isolated_default_root| {
                Config::reset_cached();
                let storage_root = Config::from_env().storage_root;
                std::fs::create_dir_all(&storage_root).expect("create unrelated archive root");
                let obstruction = storage_root.join("projects");
                std::fs::write(&obstruction, b"unrelated directory obstruction")
                    .expect("obstruct unrelated projects directory");
                let inventory = crate::tool_util::read_archive_inventory(&storage_root);
                assert_eq!(inventory.parse_errors, 1);

                assert!(resource_live_database_missing_without_archive_state());
                let pool = open_live_resource_read_pool()
                    .expect("unrelated archive must not block the empty resource lane");
                drop(pool);
                assert!(
                    !db_path.exists(),
                    "resource read must not create the custom DB"
                );
                assert_eq!(
                    std::fs::read(&obstruction).expect("retained unrelated obstruction"),
                    b"unrelated directory obstruction"
                );
            },
        );
    }

    #[test]
    fn resources_refuse_missing_live_db_without_creating_it() {
        with_serialized_resources(|| {
            run_async(|cx: Cx| async move {
                let ctx = McpContext::new(cx.clone(), 1);
                let (_storage_root, db_path) = write_archive_ahead_files();
                assert!(
                    !db_path.exists(),
                    "fixture must leave the live sqlite path absent before the resource read"
                );

                assert!(
                    projects_list(&ctx).await.is_err(),
                    "resource reads must not reconstruct a missing live database from archive state"
                );

                assert!(
                    !db_path.exists(),
                    "read-only resource probe created the missing live sqlite database"
                );
            });
        });
    }

    #[test]
    fn resources_keep_live_db_when_db_has_newer_messages_than_metadata_only_archive_drift() {
        with_serialized_resources(|| {
            run_async(|cx: Cx| async move {
                let (_storage_root, db_path) =
                    write_live_db_newer_than_metadata_only_archive_fixture(&cx);

                let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                    .expect("open live db");
                assert!(
                    !resource_archive_is_ahead(&Config::from_env().storage_root, &db_path, &conn)
                        .expect("resource archive ahead probe"),
                    "newer live message evidence should suppress metadata-only archive fallback"
                );
                drop(conn);

                let verdict = mcp_agent_mail_db::compute_mailbox_verdict(
                    &Config::from_env().database_url,
                    &Config::from_env().storage_root,
                    &mcp_agent_mail_db::VerdictOptions::fast(),
                );
                let health_conn =
                    mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                        .expect("open db for integrity detail probe");
                let quick_check =
                    mcp_agent_mail_db::quick_check(&health_conn).expect("quick_check result");
                let incremental_check = mcp_agent_mail_db::incremental_check(&health_conn)
                    .expect("integrity_check result");
                let failing_probes = verdict
                    .probes
                    .iter()
                    .filter(|probe| !probe.passed)
                    .map(|probe| format!("{}:{:?}:{}", probe.name, probe.severity, probe.detail))
                    .collect::<Vec<_>>();

                // The core contract this test is verifying is simple: when the
                // live DB has newer messages than the archive, primary resource
                // reads must stay on the live DB and must not fall over to an
                // archive snapshot — *regardless* of whether the compatibility
                // reopen probe (which historically happened to fail for this
                // fixture) currently passes or fails. Assert the invariant
                // directly instead of peeking at the probe's wording.
                assert!(
                    !mcp_agent_mail_db::verdict_prefers_archive_snapshot_reads_for_primary_read_surface(
                        &verdict,
                        &db_path,
                    ),
                    "primary read surfaces should not prefer archive snapshots when the live DB is newer than the archive; state={} drift={:?} failing_probes={:?} quick_check={:?} incremental_check={:?}",
                    verdict.state,
                    verdict.archive_drift.state,
                    failing_probes,
                    quick_check.details,
                    incremental_check.details
                );

                let pool = open_resource_read_pool(&cx).expect("open resource read pool");
                assert!(
                    pool.is_none(),
                    "resource reads should stay on the live DB when only archive metadata is ahead"
                );
            });
        });
    }

    #[test]
    fn resources_ignore_unrelated_default_archive_overlap() {
        let _guard = RESOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("custom.sqlite3");
        let database_url = format!("sqlite:///{}", db_path.display());

        // br-99aih: redirect the *default* storage root into a private tempdir
        // (HOME + XDG_DATA_HOME); an XDG-only override still resolved to the
        // operator's live archive on any host that had run the daemon.
        mcp_agent_mail_core::config::with_isolated_default_storage_root_and_env_overrides_for_test(
            &[("DATABASE_URL", database_url.as_str())],
            |_isolated_default_root| {
                Config::reset_cached();
                let storage_root = Config::from_env().storage_root;
                let project_dir = storage_root.join("projects").join("ahead-project");
                let agent_dir = project_dir.join("agents").join("Alice");
                let message_dir = project_dir.join("messages").join("2026").join("04");
                std::fs::create_dir_all(&agent_dir).expect("create agent dir");
                std::fs::create_dir_all(&message_dir).expect("create message dir");
                std::fs::write(
                    project_dir.join("project.json"),
                    r#"{"slug":"ahead-project","human_key":"/ahead-project"}"#,
                )
                .expect("write project metadata");
                std::fs::write(agent_dir.join("profile.json"), "{}").expect("write agent profile");
                std::fs::write(
                    message_dir.join("2026-04-01T12-00-00Z__archive-only__7.md"),
                    "---json\n{\"id\":7,\"from\":\"Alice\",\"to\":[],\"subject\":\"Archive only\"}\n---\nbody\n",
                )
                .expect("write canonical message");

                let conn = mcp_agent_mail_db::DbConn::open_file(db_path.to_string_lossy().as_ref())
                    .expect("open db");
                conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                    .expect("init schema");
                conn.query_sync(
                    "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'ahead-project', '/ahead-project', 0)",
                    &[],
                )
                .expect("insert overlapping project");
                drop(conn);

                run_async(|cx: Cx| async move {
                    let pool = open_resource_read_pool(&cx).expect("open resource read pool");
                    assert!(
                        pool.is_none(),
                        "default global archive should not force resource snapshots for an external custom DB"
                    );
                });
            },
        );
    }

    #[test]
    fn tool_list_agents_returns_registered_agents() {
        with_serialized_resources(|| {
            run_async(|cx: Cx| async move {
                let ctx = McpContext::new(cx.clone(), 1);
                let project_key = format!("/tmp/resources-tool-list-agents-{}", unique_suffix());

                crate::ensure_project(&ctx, project_key.clone(), None)
                    .await
                    .expect("ensure_project");

                // Register two agents (names must be adjective+noun format)
                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "codex-cli".to_string(),
                    "gpt-5".to_string(),
                    Some("GreenLake".to_string()),
                    Some("backend development".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register_agent GreenLake");

                crate::register_agent(
                    &ctx,
                    project_key.clone(),
                    "claude-code".to_string(),
                    "sonnet-4.5".to_string(),
                    Some("BlueDog".to_string()),
                    Some("frontend work".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect("register_agent BlueDog");

                // Call list_agents tool
                let result = crate::list_agents(&ctx, project_key.clone(), None, None)
                    .await
                    .expect("list_agents tool");

                let agents: Vec<Value> = serde_json::from_str(&result).expect("parse list_agents");
                assert!(
                    agents.len() >= 2,
                    "expected at least 2 agents, got {}",
                    agents.len()
                );

                let green = agents
                    .iter()
                    .find(|a| a["name"] == "GreenLake")
                    .expect("GreenLake should be in list");
                assert_eq!(green["program"], "codex-cli");
                assert_eq!(green["model"], "gpt-5");
                assert_eq!(green["task_description"], "backend development");
                assert!(green["inception_ts"].as_str().is_some());
                assert!(green["last_active_ts"].as_str().is_some());

                let blue = agents
                    .iter()
                    .find(|a| a["name"] == "BlueDog")
                    .expect("BlueDog should be in list");
                assert_eq!(blue["program"], "claude-code");
                assert_eq!(blue["model"], "sonnet-4.5");
                assert_eq!(blue["task_description"], "frontend work");
            });
        });
    }
}

#[cfg(test)]
mod query_param_tests {
    use super::*;
    use std::fs;

    // -----------------------------------------------------------------------
    // split_param_and_query
    // -----------------------------------------------------------------------

    #[test]
    fn split_no_query() {
        let (base, params) = split_param_and_query("GreenCastle");
        assert_eq!(base, "GreenCastle");
        assert!(params.is_empty());
    }

    #[test]
    fn split_with_query() {
        let (base, params) = split_param_and_query("GreenCastle?project=/data/proj&limit=10");
        assert_eq!(base, "GreenCastle");
        assert_eq!(params.get("project").unwrap(), "/data/proj");
        assert_eq!(params.get("limit").unwrap(), "10");
    }

    #[test]
    fn split_empty_query() {
        let (base, params) = split_param_and_query("value?");
        assert_eq!(base, "value");
        assert!(params.is_empty());
    }

    #[test]
    fn split_query_only() {
        let (base, params) = split_param_and_query("?key=val");
        assert_eq!(base, "");
        assert_eq!(params.get("key").unwrap(), "val");
    }

    #[test]
    fn split_base_percent_decoded() {
        let (base, params) = split_param_and_query("Green%20Castle?project=/data/proj");
        assert_eq!(base, "Green Castle");
        assert_eq!(params.get("project").unwrap(), "/data/proj");
    }

    #[test]
    fn split_base_preserves_literal_plus() {
        let (base, params) = split_param_and_query("%2Ftmp%2Fproj+plus?project=/data/proj");
        assert_eq!(base, "/tmp/proj+plus");
        assert_eq!(params.get("project").unwrap(), "/data/proj");
    }

    // -----------------------------------------------------------------------
    // parse_query
    // -----------------------------------------------------------------------

    fn recent_call(
        tool: &str,
        agent: &str,
        project: &str,
        age_secs: i64,
    ) -> crate::metrics::RecentToolCall {
        crate::metrics::RecentToolCall {
            finished_at_micros: mcp_agent_mail_core::now_micros() - age_secs * 1_000_000,
            tool: tool.to_string(),
            project: Some(project.to_string()),
            agent: Some(agent.to_string()),
            latency_us: 1_500,
            outcome: crate::metrics::RecentToolCallOutcome::Ok,
        }
    }

    fn tooling_recent_snapshot(param: &str) -> ToolingRecentSnapshot {
        let ctx = McpContext::new(Cx::for_testing(), 1);
        let raw = tooling_recent(&ctx, param.to_string()).expect("tooling/recent read");
        serde_json::from_str(&raw).expect("tooling/recent json")
    }

    /// br-ciwph: the resource reads the dispatch ring and honors its filters.
    /// Other tests share the process-wide ring, so every assertion is scoped
    /// to agent/project names unique to this test.
    #[test]
    fn tooling_recent_reads_ring_and_filters_by_agent_project_and_window() {
        crate::metrics::record_recent_call(recent_call(
            "send_message",
            "RecentAlpha",
            "recent-proj-a",
            5,
        ));
        crate::metrics::record_recent_call(recent_call(
            "fetch_inbox",
            "RecentAlpha",
            "recent-proj-a",
            2,
        ));
        crate::metrics::record_recent_call(recent_call("whois", "RecentBeta", "recent-proj-a", 1));
        crate::metrics::record_recent_call(recent_call(
            "send_message",
            "RecentAlpha",
            "recent-proj-b",
            1,
        ));
        crate::metrics::record_recent_call(recent_call(
            "health_check",
            "RecentAlpha",
            "recent-proj-a",
            3_600,
        ));

        let snap = tooling_recent_snapshot("60?agent=RecentAlpha&project=recent-proj-a");
        assert_eq!(snap.window_seconds, 60);
        assert_eq!(snap.count, 2, "{snap:?}");
        assert!(snap.generated_at.is_some());
        let tools: Vec<&str> = snap.entries.iter().map(|e| e.tool.as_str()).collect();
        assert_eq!(tools, ["fetch_inbox", "send_message"], "newest first");
        assert!(
            snap.entries
                .iter()
                .all(|e| e.agent == "RecentAlpha" && e.project == "recent-proj-a")
        );
        assert_eq!(snap.entries[0].cluster, "messaging");
        assert_eq!(snap.entries[0].latency_ms, 1);
        assert!(
            snap.entries[0]
                .timestamp
                .as_deref()
                .is_some_and(|t| t.starts_with("20"))
        );

        let by_project = tooling_recent_snapshot("60?project=recent-proj-a");
        let agents: Vec<&str> = by_project
            .entries
            .iter()
            .map(|e| e.agent.as_str())
            .collect();
        assert!(
            agents.contains(&"RecentBeta") && agents.contains(&"RecentAlpha"),
            "{agents:?}"
        );
        assert!(
            by_project
                .entries
                .iter()
                .all(|e| e.project == "recent-proj-a")
        );
        assert!(
            by_project.entries.iter().all(|e| e.tool != "health_check"),
            "outside the window"
        );

        let wide = tooling_recent_snapshot("7200?agent=RecentAlpha&project=recent-proj-a&limit=1");
        assert_eq!(wide.count, 1, "limit caps the entries");

        let wide_all = tooling_recent_snapshot("7200?agent=RecentAlpha&project=recent-proj-a");
        assert!(
            wide_all.entries.iter().any(|e| e.tool == "health_check"),
            "wider window includes the hour-old call"
        );

        let unknown = tooling_recent_snapshot("60?agent=RecentNobody&project=recent-proj-a");
        assert_eq!(unknown.count, 0);
        assert!(unknown.entries.is_empty());
    }

    #[test]
    fn tooling_recent_refuses_bad_window_and_unknown_parameters() {
        let ctx = McpContext::new(Cx::for_testing(), 1);
        for bad in ["0", "abc", "", "-5", "9999999999"] {
            let err = tooling_recent(&ctx, bad.to_string()).expect_err(bad);
            assert_eq!(err.code, McpErrorCode::InvalidParams, "{bad}: {err:?}");
        }
        let err = tooling_recent(&ctx, "60?since=yesterday".to_string()).expect_err("unknown key");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(err.message.contains("since"), "{err:?}");
        let err = tooling_recent(&ctx, "60?limit=0".to_string()).expect_err("zero limit");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        let err = tooling_recent(&ctx, "60?format=yaml".to_string()).expect_err("yaml");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        tooling_recent(&ctx, "60?format=json".to_string())
            .expect("json format is the documented no-op");
    }

    /// `tooling/schemas?cluster=` is the one documented filter among the
    /// query aliases; it narrows the hand-maintained schema map to one
    /// cluster and refuses names that are not clusters.
    #[test]
    fn tooling_schemas_query_filters_by_cluster_and_refuses_unknown_clusters() {
        let ctx = McpContext::new(Cx::for_testing(), 1);
        let all: ToolSchemasResponse =
            serde_json::from_str(&tooling_schemas(&ctx).expect("schemas")).expect("json");
        let messaging: ToolSchemasResponse = serde_json::from_str(
            &tooling_schemas_query(&ctx, "cluster=messaging".to_string()).expect("filtered"),
        )
        .expect("json");
        assert!(
            !messaging.tools.is_empty(),
            "messaging tools must have schema entries"
        );
        assert!(
            messaging.tools.len() < all.tools.len(),
            "the filter must drop other clusters"
        );
        assert!(
            messaging
                .tools
                .keys()
                .all(|name| crate::tool_cluster(name) == Some("messaging")),
            "{:?}",
            messaging.tools.keys().collect::<Vec<_>>()
        );
        assert_eq!(messaging.global_optional, all.global_optional);

        let unchanged: ToolSchemasResponse = serde_json::from_str(
            &tooling_schemas_query(&ctx, "format=json".to_string()).expect("format only"),
        )
        .expect("json");
        assert_eq!(unchanged.tools.len(), all.tools.len());

        let err = tooling_schemas_query(&ctx, "cluster=nope".to_string()).expect_err("unknown");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(err.message.contains("known clusters"), "{err:?}");
        let err = tooling_schemas_query(&ctx, "project=x".to_string()).expect_err("unknown key");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
    }

    #[test]
    fn metrics_query_window_is_reported_back_not_applied() {
        let ctx = McpContext::new(Cx::for_testing(), 1);
        let plain: serde_json::Value =
            serde_json::from_str(&tooling_metrics_query(&ctx, "format=json".to_string()).unwrap())
                .unwrap();
        assert!(plain.get("window_seconds").is_none());
        let windowed: serde_json::Value =
            serde_json::from_str(&tooling_metrics_query(&ctx, "window=60".to_string()).unwrap())
                .unwrap();
        assert_eq!(windowed["window_seconds"], 60);
        assert_eq!(windowed["window_applied"], false);
        assert!(
            windowed["window_note"]
                .as_str()
                .unwrap()
                .contains("tooling/recent")
        );
        let core: serde_json::Value = serde_json::from_str(
            &tooling_metrics_core_query(&ctx, "window=60".to_string()).unwrap(),
        )
        .unwrap();
        assert_eq!(core["window_applied"], false);
        let err = tooling_metrics_query(&ctx, "window=abc".to_string()).expect_err("bad window");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        let err = tooling_metrics_query(&ctx, "project=x".to_string()).expect_err("unknown key");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
    }

    #[test]
    fn build_slot_coordination_lock_requires_exact_archive_location() {
        let root = std::path::Path::new("archive");
        assert!(is_build_slot_coordination_lock(
            &root.join("projects/backend/build_slots/build/.slot.lock"),
            root,
        ));
        for relative in [
            ".slot.lock",
            "projects/backend/.slot.lock",
            "projects/backend/build_slots/.slot.lock",
            "projects/backend/build_slots/build/.archive.lock",
            "projects/backend/build_slots/build/nested/.slot.lock",
            "projects/backend/other/build/.slot.lock",
            "../projects/backend/build_slots/build/.slot.lock",
        ] {
            assert!(
                !is_build_slot_coordination_lock(&root.join(relative), root),
                "must retain unknown lock: {relative}"
            );
        }
        assert!(!is_build_slot_coordination_lock(
            std::path::Path::new("other/projects/backend/build_slots/build/.slot.lock"),
            root,
        ));
    }

    #[test]
    fn query_aliases_accept_only_format_json() {
        reject_unsupported_query("resource://tooling/metrics", "").unwrap();
        reject_unsupported_query("resource://tooling/metrics", "format=json").unwrap();
        reject_unsupported_query("resource://tooling/metrics", "format=JSON").unwrap();
        let err =
            reject_unsupported_query("resource://tooling/metrics", "format=yaml").unwrap_err();
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(err.message.contains("yaml"));
        let err = reject_unsupported_query("resource://tooling/locks", "project=abc&format=json")
            .unwrap_err();
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(
            err.message.contains("resource://tooling/locks") && err.message.contains("project"),
            "{err:?}"
        );
    }

    #[test]
    fn parse_query_basic() {
        let params = parse_query("a=1&b=2");
        assert_eq!(params.get("a").unwrap(), "1");
        assert_eq!(params.get("b").unwrap(), "2");
    }

    #[test]
    fn parse_query_empty_value() {
        let params = parse_query("key=&other=val");
        assert_eq!(params.get("key").unwrap(), "");
        assert_eq!(params.get("other").unwrap(), "val");
    }

    #[test]
    fn parse_query_no_value() {
        let params = parse_query("flag");
        assert_eq!(params.get("flag").unwrap(), "");
    }

    #[test]
    fn parse_query_url_encoded() {
        let params = parse_query("path=%2Fdata%2Fprojects%2Fbackend");
        assert_eq!(params.get("path").unwrap(), "/data/projects/backend");
    }

    #[test]
    fn parse_query_plus_as_space() {
        let params = parse_query("q=hello+world");
        assert_eq!(params.get("q").unwrap(), "hello world");
    }

    #[test]
    fn parse_query_empty_string() {
        let params = parse_query("");
        assert!(params.is_empty());
    }

    #[test]
    fn parse_query_trailing_ampersand() {
        let params = parse_query("a=1&b=2&");
        assert_eq!(params.len(), 2);
    }

    // -----------------------------------------------------------------------
    // projects_list query options
    // -----------------------------------------------------------------------

    #[test]
    fn projects_query_options_accepts_json_format() {
        let params = parse_query("format=json");
        let opts = parse_projects_list_query_options(&params).expect("json format should be valid");
        assert_eq!(opts.limit, None);
        assert_eq!(opts.contains, None);
    }

    #[test]
    fn projects_query_options_rejects_unknown_format() {
        let params = parse_query("format=xml");
        let err = parse_projects_list_query_options(&params).expect_err("xml format must fail");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(err.message.contains("Unsupported projects format"));
    }

    #[test]
    fn projects_query_options_parses_limit_and_contains() {
        let params = parse_query("limit=2&contains=Mail");
        let opts = parse_projects_list_query_options(&params).expect("query params should parse");
        assert_eq!(opts.limit, Some(2));
        assert_eq!(opts.contains.as_deref(), Some("mail"));
    }

    #[test]
    fn projects_query_options_rejects_invalid_limit() {
        let params = parse_query("limit=abc");
        let err =
            parse_projects_list_query_options(&params).expect_err("non-numeric limit must fail");
        assert_eq!(err.code, McpErrorCode::InvalidParams);
        assert!(err.message.contains("Invalid limit"));
    }

    #[test]
    fn apply_projects_query_options_filters_and_limits() {
        let projects = vec![
            ProjectListEntry {
                id: 1,
                slug: "alpha-service".to_string(),
                human_key: "/data/projects/alpha-service".to_string(),
                created_at: None,
            },
            ProjectListEntry {
                id: 2,
                slug: "beta-mail".to_string(),
                human_key: "/data/projects/beta-mail".to_string(),
                created_at: None,
            },
            ProjectListEntry {
                id: 3,
                slug: "gamma-mailer".to_string(),
                human_key: "/data/projects/gamma-mailer".to_string(),
                created_at: None,
            },
        ];

        let opts = ProjectsListQueryOptions {
            limit: Some(1),
            contains: Some("mail".to_string()),
        };
        let filtered = apply_projects_list_query_options(projects, &opts);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].slug, "beta-mail");
    }

    // -----------------------------------------------------------------------
    // parse_bool_param (Python parity)
    // -----------------------------------------------------------------------

    #[test]
    fn bool_param_truthy_values() {
        assert!(parse_bool_param("1"));
        assert!(parse_bool_param("true"));
        assert!(parse_bool_param("True"));
        assert!(parse_bool_param("TRUE"));
        assert!(parse_bool_param("t"));
        assert!(parse_bool_param("T"));
        assert!(parse_bool_param("yes"));
        assert!(parse_bool_param("Yes"));
        assert!(parse_bool_param("y"));
        assert!(parse_bool_param("Y"));
    }

    #[test]
    fn bool_param_falsy_values() {
        assert!(!parse_bool_param("0"));
        assert!(!parse_bool_param("false"));
        assert!(!parse_bool_param("False"));
        assert!(!parse_bool_param("no"));
        assert!(!parse_bool_param("No"));
        assert!(!parse_bool_param("n"));
        assert!(!parse_bool_param(""));
        assert!(!parse_bool_param("anything_else"));
    }

    #[test]
    fn bool_param_whitespace_trimmed() {
        assert!(parse_bool_param("  true  "));
        assert!(parse_bool_param(" 1 "));
        assert!(!parse_bool_param("  false  "));
    }

    // -----------------------------------------------------------------------
    // percent_decode_component
    // -----------------------------------------------------------------------

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode_path_component("hello"), "hello");
        assert_eq!(percent_decode_query_component("hello"), "hello");
    }

    #[test]
    fn percent_decode_encoded_slash() {
        assert_eq!(
            percent_decode_path_component("%2Fdata%2Fpath"),
            "/data/path"
        );
        assert_eq!(
            percent_decode_query_component("%2Fdata%2Fpath"),
            "/data/path"
        );
    }

    #[test]
    fn percent_decode_space_encoding_path_and_query() {
        assert_eq!(
            percent_decode_path_component("hello%20world"),
            "hello world"
        );
        assert_eq!(
            percent_decode_query_component("hello%20world"),
            "hello world"
        );
        assert_eq!(percent_decode_path_component("hello+world"), "hello+world");
        assert_eq!(percent_decode_query_component("hello+world"), "hello world");
    }

    #[test]
    fn percent_decode_special_chars() {
        assert_eq!(percent_decode_path_component("%40user"), "@user");
        assert_eq!(percent_decode_query_component("key%3Dvalue"), "key=value");
    }

    #[test]
    fn percent_decode_invalid_hex() {
        // Invalid hex should pass through unchanged.
        assert_eq!(percent_decode_path_component("%ZZ"), "%ZZ");
        assert_eq!(percent_decode_query_component("%ZZ"), "%ZZ");
    }

    #[test]
    fn percent_decode_truncated() {
        // Truncated % at end should pass through.
        assert_eq!(percent_decode_path_component("abc%2"), "abc%2");
        assert_eq!(percent_decode_query_component("abc%2"), "abc%2");
    }

    // -----------------------------------------------------------------------
    // Integration: resource URI query patterns
    // -----------------------------------------------------------------------

    #[test]
    fn inbox_query_params_parsed() {
        let input = "GreenCastle?project=/data/proj&include_bodies=true&urgent_only=1&limit=5";
        let (agent, query) = split_param_and_query(input);
        assert_eq!(agent, "GreenCastle");
        assert_eq!(query.get("project").unwrap(), "/data/proj");
        assert!(parse_bool_param(query.get("include_bodies").unwrap()));
        assert!(parse_bool_param(query.get("urgent_only").unwrap()));
        assert_eq!(query.get("limit").unwrap().parse::<usize>().unwrap(), 5);
    }

    #[test]
    fn thread_query_params_parsed() {
        let input = "br-123?project=/data/backend&include_bodies=true";
        let (thread_id, query) = split_param_and_query(input);
        assert_eq!(thread_id, "br-123");
        assert_eq!(query.get("project").unwrap(), "/data/backend");
        assert!(
            query
                .get("include_bodies")
                .is_some_and(|v| parse_bool_param(v))
        );
    }

    #[test]
    fn acks_stale_query_params_parsed() {
        let input = "BlueBear?project=/data/proj&ttl_seconds=7200&limit=50";
        let (agent, query) = split_param_and_query(input);
        assert_eq!(agent, "BlueBear");
        assert_eq!(
            query.get("ttl_seconds").unwrap().parse::<u64>().unwrap(),
            7200
        );
        assert_eq!(query.get("limit").unwrap().parse::<usize>().unwrap(), 50);
    }

    #[test]
    fn file_reservations_active_only_default() {
        // When active_only is absent, default should be true (matches Python).
        let input = "my-project-slug";
        let (_slug, query) = split_param_and_query(input);
        let active_only = query.get("active_only").is_none_or(|v| parse_bool_param(v));
        assert!(active_only, "active_only should default to true");
    }

    #[test]
    fn file_reservations_active_only_false() {
        let input = "my-project-slug?active_only=false";
        let (_slug, query) = split_param_and_query(input);
        let active_only = query.get("active_only").is_none_or(|v| parse_bool_param(v));
        assert!(!active_only, "active_only=false should be honored");
    }

    fn reservation_row(
        id: i64,
        released_ts: Option<i64>,
        expires_ts: i64,
    ) -> mcp_agent_mail_db::FileReservationRow {
        mcp_agent_mail_db::FileReservationRow {
            id: Some(id),
            project_id: 1,
            agent_id: 1,
            path_pattern: "src/**".to_string(),
            exclusive: 1,
            reason: String::new(),
            created_ts: 1,
            expires_ts,
            released_ts,
            revision: 0,
        }
    }

    #[test]
    fn retain_active_file_reservations_excludes_released_and_expired_rows() {
        let now_micros = 1000;
        let mut rows = vec![
            reservation_row(1, None, 2_000),
            reservation_row(2, Some(500), 2_000),
            reservation_row(3, None, 999),
        ];

        retain_active_file_reservations(&mut rows, now_micros);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, Some(1));
    }

    #[test]
    fn outbox_since_ts_parsed() {
        let input = "RedFox?project=/data/proj&since_ts=2026-01-01T00:00:00Z&include_bodies=1";
        let (agent, query) = split_param_and_query(input);
        assert_eq!(agent, "RedFox");
        assert_eq!(query.get("since_ts").unwrap(), "2026-01-01T00:00:00Z");
        assert!(parse_bool_param(query.get("include_bodies").unwrap()));
    }

    #[test]
    fn encoded_project_path() {
        // Project paths with slashes must be URL-encoded in query params.
        let input = "Agent?project=%2Fdata%2Fprojects%2Fmy-app";
        let (_agent, query) = split_param_and_query(input);
        assert_eq!(query.get("project").unwrap(), "/data/projects/my-app");
    }

    // -----------------------------------------------------------------------
    // Edge cases: multiple question marks, Unicode, deeply nested params
    // -----------------------------------------------------------------------

    #[test]
    fn split_multiple_question_marks() {
        // Only the first `?` should split; the rest belong to the query value.
        let (base, params) = split_param_and_query("agent?key=val?ue&other=ok");
        assert_eq!(base, "agent");
        assert_eq!(params.get("key").unwrap(), "val?ue");
        assert_eq!(params.get("other").unwrap(), "ok");
    }

    #[test]
    fn split_unicode_agent_name() {
        let (base, params) = split_param_and_query("Blue%C3%9Cber?project=/data/proj");
        // %C3%9C is the UTF-8 encoding for Ü
        assert_eq!(base, "BlueÜber");
        assert_eq!(params.get("project").unwrap(), "/data/proj");
    }

    #[test]
    fn parse_query_duplicate_keys_last_wins() {
        // HashMap semantics: last insert wins for duplicate keys.
        let params = parse_query("key=first&key=second");
        assert_eq!(params.get("key").unwrap(), "second");
    }

    #[test]
    fn parse_query_equals_in_value() {
        // Values can contain `=` signs (e.g. base64).
        let params = parse_query("payload=abc=def==");
        assert_eq!(params.get("payload").unwrap(), "abc=def==");
    }

    #[test]
    fn split_empty_string() {
        let (base, params) = split_param_and_query("");
        assert_eq!(base, "");
        assert!(params.is_empty());
    }

    #[test]
    fn parse_resource_limit_defaults_to_20() {
        let query = HashMap::new();
        assert_eq!(parse_resource_limit(&query), 20);
    }

    #[test]
    fn parse_resource_limit_valid_value() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "50".to_string());
        assert_eq!(parse_resource_limit(&query), 50);
    }

    #[test]
    fn parse_resource_limit_zero_returns_default() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "0".to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_DEFAULT);
    }

    #[test]
    fn parse_resource_limit_negative_returns_default() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "-5".to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_DEFAULT);
    }

    #[test]
    fn parse_resource_limit_clamped_to_max() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "999999".to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_MAX);
    }

    #[test]
    fn parse_resource_limit_unparseable_returns_default() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "abc".to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_DEFAULT);
    }

    #[test]
    fn parse_resource_limit_one_is_valid() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "1".to_string());
        assert_eq!(parse_resource_limit(&query), 1);
    }

    #[test]
    fn parse_resource_limit_at_max_boundary() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "10000".to_string());
        assert_eq!(parse_resource_limit(&query), 10_000);
    }

    #[test]
    fn parse_resource_offset_defaults_and_clamps() {
        assert_eq!(parse_resource_offset(&HashMap::new()), 0);

        let mut query = HashMap::new();
        query.insert("offset".to_string(), "37".to_string());
        assert_eq!(parse_resource_offset(&query), 37);

        query.insert("offset".to_string(), "-1".to_string());
        assert_eq!(parse_resource_offset(&query), 0);

        query.insert("offset".to_string(), i64::MAX.to_string());
        assert_eq!(parse_resource_offset(&query), RESOURCE_OFFSET_MAX);
    }

    #[test]
    fn parse_resource_limit_just_above_max() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), "10001".to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_MAX);
    }

    #[test]
    fn parse_resource_limit_extreme_positive_clamped_to_max() {
        let mut query = HashMap::new();
        query.insert("limit".to_string(), i64::MAX.to_string());
        assert_eq!(parse_resource_limit(&query), RESOURCE_LIMIT_MAX);
    }

    #[test]
    fn resource_sync_lock_error_maps_to_resource_busy() {
        let err = resource_sync_db_error_to_mcp_error("database is locked".to_string());
        let data = err.data.expect("expected data payload");
        assert_eq!(data["error"]["type"], "RESOURCE_BUSY");
        assert_eq!(data["error"]["recoverable"], true);
    }

    #[test]
    fn resource_sync_generic_sqlite_error_stays_database_error() {
        let err = resource_sync_db_error_to_mcp_error("constraint violation".to_string());
        let data = err.data.expect("expected data payload");
        assert_eq!(data["error"]["type"], "DATABASE_ERROR");
        assert_eq!(data["error"]["recoverable"], true);
    }

    #[test]
    fn workspace_root_prefers_workspace_manifest() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("repo");
        let nested = root.join("crates").join("pkg");
        fs::create_dir_all(&nested).expect("mkdirs");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/*\"]\n",
        )
        .expect("write root manifest");
        fs::write(
            nested.join("Cargo.toml"),
            "[package]\nname=\"pkg\"\nversion=\"0.1.0\"\n",
        )
        .expect("write pkg manifest");

        let found = workspace_root_from(&nested).expect("workspace root");
        assert_eq!(found, root);
    }

    #[test]
    fn workspace_root_none_without_workspace_manifest() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // The tempdir may itself sit inside a real cargo workspace (rch build
        // workers redirect TMPDIR into the repo checkout), so "no workspace
        // manifest above" cannot be assumed. Capture whatever the ambient
        // resolution is *before* adding the package-only manifest.
        let ambient = workspace_root_from(tmp.path());
        let nested = tmp.path().join("a").join("b");
        fs::create_dir_all(&nested).expect("mkdirs");
        fs::write(
            nested.join("Cargo.toml"),
            "[package]\nname=\"only_pkg\"\nversion=\"0.1.0\"\n",
        )
        .expect("write pkg manifest");

        // A `[package]`-only manifest must never be treated as a workspace
        // root: the nested lookup resolves to exactly the ambient answer
        // (None in a clean TMPDIR; the enclosing checkout under rch), and in
        // particular never to `nested` itself.
        let found = workspace_root_from(&nested);
        assert_eq!(found, ambient);
        assert_ne!(found.as_deref(), Some(nested.as_path()));
    }
}

#[cfg(test)]
mod redact_and_timestamp_tests {
    use super::*;

    // -----------------------------------------------------------------------
    // redact_database_url
    // -----------------------------------------------------------------------

    #[test]
    fn redact_with_credentials() {
        assert_eq!(
            redact_database_url("postgresql://admin:secret@db.example.com:5432/mydb"),
            "postgresql://****@db.example.com:5432/mydb"
        );
    }

    #[test]
    fn redact_user_only_no_password() {
        assert_eq!(
            redact_database_url("postgresql://admin@db.example.com/mydb"),
            "postgresql://****@db.example.com/mydb"
        );
    }

    #[test]
    fn redact_no_credentials() {
        // No @ sign means no credentials to redact.
        assert_eq!(
            redact_database_url("sqlite:///data/mail.db"),
            "sqlite:///data/mail.db"
        );
    }

    #[test]
    fn redact_no_scheme() {
        // No :// at all -> return as-is.
        assert_eq!(redact_database_url("/data/mail.db"), "/data/mail.db");
    }

    #[test]
    fn redact_empty_string() {
        assert_eq!(redact_database_url(""), "");
    }

    #[test]
    fn redact_complex_password() {
        assert_eq!(
            redact_database_url("mysql://root:p%40ss%3Dword@localhost/db"),
            "mysql://****@localhost/db"
        );
    }

    // -----------------------------------------------------------------------
    // ts_f64_to_rfc3339
    // -----------------------------------------------------------------------

    #[test]
    fn ts_f64_epoch_zero() {
        let result = ts_f64_to_rfc3339(0.0).unwrap();
        assert!(result.starts_with("1970-01-01"));
    }

    #[test]
    fn ts_f64_known_timestamp() {
        // 2025-01-01T00:00:00Z = 1735689600.0
        let result = ts_f64_to_rfc3339(1_735_689_600.0).unwrap();
        assert!(result.starts_with("2025-01-01"));
    }

    #[test]
    fn ts_f64_fractional_seconds() {
        let result = ts_f64_to_rfc3339(1_735_689_600.5);
        assert!(result.is_some());
    }

    #[test]
    fn ts_f64_negative_fractional_seconds() {
        let result = ts_f64_to_rfc3339(-0.5).unwrap();
        assert!(result.starts_with("1969-12-31T23:59:59"));
        assert!(result.contains(".5"));
    }

    #[test]
    fn ts_f64_nan_returns_none() {
        assert!(ts_f64_to_rfc3339(f64::NAN).is_none());
    }

    #[test]
    fn ts_f64_infinity_returns_none() {
        assert!(ts_f64_to_rfc3339(f64::INFINITY).is_none());
    }

    #[test]
    fn ts_f64_neg_infinity_returns_none() {
        assert!(ts_f64_to_rfc3339(f64::NEG_INFINITY).is_none());
    }

    #[test]
    fn ts_f64_negative_timestamp() {
        // Before epoch is valid (1969)
        let result = ts_f64_to_rfc3339(-86400.0);
        assert!(result.is_some());
        assert!(result.unwrap().starts_with("1969-12-31"));
    }
}
