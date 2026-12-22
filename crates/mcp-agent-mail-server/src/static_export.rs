//! Deterministic static HTML export engine.
//!
//! Generates pre-rendered HTML pages for all web UI routes, producing
//! a self-contained static directory deployable on GitHub Pages or
//! Cloudflare Pages without any runtime server.
//!
//! The site is meant to be published, so it is rendered only from a private
//! snapshot that the share pipeline has already scoped and scrubbed. Nothing
//! here opens the operator's mailbox or its Git archive.
//!
//! The pipeline:
//! 1. Enumerate the snapshot's projects, agents, threads and messages
//! 2. For each entity, render the corresponding web template to HTML
//! 3. Write to a directory structure that mirrors URL paths
//! 4. Generate a client-side search index (JSON)
//! 5. Emit navigation manifest and hosting files
//! 6. Compute deterministic manifest with SHA-256 content hashes

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use asupersync::Cx;
use fastmcp_core::block_on;
use mcp_agent_mail_db::pool::DbPool;
use mcp_agent_mail_db::{DbPoolConfig, queries};
use mcp_agent_mail_share::scan_for_secrets;
use serde::Serialize;
use sha2::{Digest, Sha256};

const EXPORT_INBOX_SCAN_LIMIT: usize = 10_000;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Configuration for a static export run.
pub struct ExportConfig {
    /// The scoped and scrubbed mailbox copy to publish, as written by
    /// [`mcp_agent_mail_share::create_snapshot_context`]. Every project in it
    /// is exported. The caller must own the file: opening it adds the runtime
    /// indexes the pages query.
    pub snapshot: PathBuf,
    /// Output directory for generated files.
    pub output_dir: PathBuf,
    /// Include archive visualization routes.
    pub include_archive: bool,
    /// Generate client-side search index artifact.
    pub include_search_index: bool,
}

/// Manifest entry for a generated file.
#[derive(Debug, Clone, Serialize)]
pub struct ManifestEntry {
    /// The URL route this file corresponds to.
    pub route: String,
    /// File size in bytes.
    pub size: u64,
    /// SHA-256 hex digest.
    pub sha256: String,
}

/// Result manifest for the export run.
#[derive(Debug, Serialize)]
pub struct ExportManifest {
    pub schema_version: String,
    pub generated_at: String,
    pub file_count: usize,
    pub total_bytes: u64,
    /// SHA-256 of all file hashes concatenated (deterministic).
    pub content_hash: String,
    /// Map from relative file path to manifest entry.
    pub files: BTreeMap<String, ManifestEntry>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Check what an export needs besides its snapshot, so that a caller can fail
/// before it spends time building one.
pub fn preflight(config: &ExportConfig) -> Result<(), String> {
    ensure_export_features_supported(config)?;
    ensure_output_dir_empty(&config.output_dir)
}

/// Run the full static export pipeline.
///
/// Returns the export manifest on success.
pub fn export_static_site(config: &ExportConfig) -> Result<ExportManifest, String> {
    preflight(config)?;
    ensure_real_directory(&config.output_dir)
        .map_err(|e| format!("create output dir {}: {e}", config.output_dir.display()))?;
    let staged_output = create_export_stage(&config.output_dir)
        .map_err(|e| format!("create staged output {}: {e}", config.output_dir.display()))?;
    let staged_output_dir = staged_output.path();

    let (_empty_archive, pool) = open_snapshot_pool(&config.snapshot)?;
    // Use infinite budget — static export is a batch CLI operation, not a
    // request-scoped handler. Individual DB queries have their own timeouts
    // via pool acquire. A runtime-minted context (not for_testing) gives proper
    // production Cx lineage for tracing/observability.
    let cx = crate::runtime_request_cx(asupersync::Budget::INFINITE);
    let mut files = BTreeMap::new();

    // ── 1. Enumerate projects ───────────────────────────────────────
    let project_slugs: Vec<String> = bo(&cx, queries::list_projects(&cx, &pool))
        .map_err(|error| {
            format!(
                "static export snapshot {} unreadable: {error}",
                config.snapshot.display()
            )
        })?
        .into_iter()
        .map(|project| project.slug)
        .collect();

    // ── 2. Top-level routes ─────────────────────────────────────────
    emit_html_route(
        "/mail",
        "__static_export=1",
        &pool,
        staged_output_dir,
        &mut files,
    )?;
    emit_html_route("/mail/projects", "", &pool, staged_output_dir, &mut files)?;

    // ── 3. Per-project routes ───────────────────────────────────────
    for slug in &project_slugs {
        emit_project_routes(slug, &cx, &pool, staged_output_dir, &mut files)?;
    }

    // ── 4. Search index ─────────────────────────────────────────────
    if config.include_search_index {
        emit_search_index(&project_slugs, &cx, &pool, staged_output_dir, &mut files)?;
    }

    // ── 5. Navigation manifest ──────────────────────────────────────
    emit_navigation(&project_slugs, &cx, &pool, staged_output_dir, &mut files)?;

    // ── 6. Hosting files ────────────────────────────────────────────
    emit_hosting_files(staged_output_dir, &mut files)?;

    // ── 7. Compute manifest ─────────────────────────────────────────
    let total_bytes = files.values().map(|e| e.size).sum();
    let content_hash = compute_content_hash(&files);

    let manifest = ExportManifest {
        schema_version: "1.0.0".to_string(),
        generated_at: chrono::Utc::now().to_rfc3339(),
        file_count: files.len(),
        total_bytes,
        content_hash,
        files,
    };

    let manifest_json =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    write_to_file(
        &staged_output_dir.join("manifest.json"),
        manifest_json.as_bytes(),
    )?;
    if let Err(error) = publish_staged_export_output(staged_output_dir, &config.output_dir) {
        let stage_path = staged_output.persist();
        return Err(format!(
            "publish staged static export into {} failed with staged output preserved at {}: {error}",
            config.output_dir.display(),
            stage_path.display()
        ));
    }

    Ok(manifest)
}

fn ensure_export_features_supported(config: &ExportConfig) -> Result<(), String> {
    if config.include_archive {
        return Err(
            "static export archive routes are not offline-safe yet; rerun without --include-archive"
                .to_string(),
        );
    }
    if !config.include_search_index {
        return Err(
            "static export requires the search index because offline /mail/{project}/search pages are backed by search-index.json"
                .to_string(),
        );
    }
    Ok(())
}

fn ensure_output_dir_empty(output_dir: &Path) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(output_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!("stat output dir {}: {error}", output_dir.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "static export output path must not be a symlink: {}",
            output_dir.display()
        ));
    }
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "static export output path is not a directory: {}",
            output_dir.display()
        ));
    }

    let mut entries = fs::read_dir(output_dir)
        .map_err(|e| format!("read output dir {}: {e}", output_dir.display()))?;
    if let Some(entry) = entries.next() {
        let entry = entry.map_err(|e| format!("read output dir entry: {e}"))?;
        let rel = entry.path().strip_prefix(output_dir).map_or_else(
            |_| entry.path().display().to_string(),
            |path| path.display().to_string(),
        );
        return Err(format!(
            "static export output directory must be empty because the exporter does not prune stale files: {} contains {rel}",
            output_dir.display()
        ));
    }

    Ok(())
}

#[derive(Debug)]
struct StaticExportStage {
    path: PathBuf,
    cleanup_on_drop: bool,
}

impl StaticExportStage {
    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self) -> PathBuf {
        self.cleanup_on_drop = false;
        self.path.clone()
    }
}

impl Drop for StaticExportStage {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn create_export_stage(output_dir: &Path) -> std::io::Result<StaticExportStage> {
    let parent = output_dir.parent().unwrap_or_else(|| Path::new("."));
    ensure_real_directory(parent)?;
    let stem = output_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("static-export");
    for attempt in 0..1024 {
        let candidate = parent.join(format!(".{stem}.stage.{}.{}", std::process::id(), attempt));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                return Ok(StaticExportStage {
                    path: candidate,
                    cleanup_on_drop: true,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "could not create unique staged static export directory next to {}",
            output_dir.display()
        ),
    ))
}

fn publish_staged_export_output(
    staged_output_dir: &Path,
    output_dir: &Path,
) -> std::io::Result<()> {
    ensure_real_directory(output_dir)?;
    let mut entry_names = Vec::new();
    for entry in fs::read_dir(staged_output_dir)? {
        let entry = entry?;
        entry_names.push(entry.file_name());
    }
    entry_names.sort();

    let mut published = Vec::new();
    for entry_name in &entry_names {
        match move_staged_export_entry(staged_output_dir, output_dir, entry_name) {
            Ok(()) => published.push(entry_name.clone()),
            Err(error) => {
                rollback_published_export_entries(output_dir, staged_output_dir, &published)
                    .map_err(|rollback_error| {
                        std::io::Error::other(format!(
                            "failed to publish staged export output {}: {error}; rollback failed: {rollback_error}",
                            Path::new(entry_name).display()
                        ))
                    })?;
                return Err(std::io::Error::other(format!(
                    "failed to publish staged export output {}: {error}",
                    Path::new(entry_name).display()
                )));
            }
        }
    }
    Ok(())
}

fn move_staged_export_entry(
    staged_output_dir: &Path,
    output_dir: &Path,
    entry_name: &OsString,
) -> std::io::Result<()> {
    let source = staged_output_dir.join(entry_name);
    let destination = output_dir.join(entry_name);
    let source_metadata = fs::symlink_metadata(&source)?;
    if source_metadata.file_type().is_symlink() {
        return Err(std::io::Error::other(format!(
            "refusing to publish symlinked staged export path {}",
            source.display()
        )));
    }
    if fs::symlink_metadata(&destination).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(std::io::Error::other(format!(
            "refusing to publish through symlinked export path {}",
            destination.display()
        )));
    }
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(std::io::Error::other(format!(
            "expected empty export destination but found existing path {}",
            destination.display()
        )));
    }
    fs::rename(source, destination)
}

fn rollback_published_export_entries(
    output_dir: &Path,
    staged_output_dir: &Path,
    published: &[OsString],
) -> std::io::Result<()> {
    for entry_name in published.iter().rev() {
        let source = output_dir.join(entry_name);
        let destination = staged_output_dir.join(entry_name);
        if fs::symlink_metadata(&source).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(std::io::Error::other(format!(
                "refusing to rollback symlinked published export path {}",
                source.display()
            )));
        }
        if fs::symlink_metadata(&destination).is_ok() {
            return Err(std::io::Error::other(format!(
                "cannot rollback published export output because staged path already exists {}",
                destination.display()
            )));
        }
        if fs::symlink_metadata(&source)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        fs::rename(source, destination)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DB helpers
// ---------------------------------------------------------------------------

/// Open the snapshot, returning the empty archive it is bound to and the pool.
///
/// Opening a pool restores messages the database lacks from its Git archive.
/// Bound to the operator's archive, that would put back exactly the mail the
/// snapshot left out, so the pool gets an empty one beside the snapshot.
fn open_snapshot_pool(snapshot: &Path) -> Result<(StaticExportStage, DbPool), String> {
    let unavailable = |error: &dyn std::fmt::Display| {
        format!(
            "static export snapshot {} unavailable: {error}",
            snapshot.display()
        )
    };
    let metadata = fs::symlink_metadata(snapshot).map_err(|error| unavailable(&error))?;
    if !metadata.file_type().is_file() {
        return Err(unavailable(&"not a regular file"));
    }
    let empty_archive = create_export_stage(snapshot).map_err(|error| unavailable(&error))?;
    let pool = DbPool::new(&DbPoolConfig {
        database_url: format!("sqlite:///{}", snapshot.display()),
        storage_root: Some(empty_archive.path().to_path_buf()),
        ..DbPoolConfig::default()
    })
    .map_err(|error| unavailable(&error))?;
    Ok((empty_archive, pool))
}

/// Block on an async outcome, converting errors to String.
fn bo<T, E: std::fmt::Display>(
    _cx: &Cx,
    f: impl std::future::Future<Output = asupersync::Outcome<T, E>>,
) -> Result<T, String> {
    match block_on(f) {
        asupersync::Outcome::Ok(v) => Ok(v),
        asupersync::Outcome::Err(e) => Err(format!("DB error: {e}")),
        asupersync::Outcome::Cancelled(_) => Err("Cancelled".to_string()),
        asupersync::Outcome::Panicked(p) => Err(format!("Panicked: {}", p.message())),
    }
}

// ---------------------------------------------------------------------------
// Route emission
// ---------------------------------------------------------------------------

/// Convert a route like `/mail/demo/search` into a pretty static path.
fn route_html_output_path(route: &str) -> String {
    let trimmed = route.trim_matches('/');
    if trimmed.is_empty() {
        "index.html".to_string()
    } else {
        format!("{trimmed}/index.html")
    }
}

fn export_thread_ref(message_id: i64, thread_id: Option<&str>) -> Option<String> {
    if message_id <= 0 && thread_id.is_none_or(|thread| thread.trim_matches(' ').is_empty()) {
        None
    } else {
        Some(queries::canonical_thread_id(message_id, thread_id))
    }
}

pub(crate) fn export_thread_route(project_slug: &str, thread_id: &str) -> String {
    // A static host decodes URL paths before looking up files. Hex paths keep
    // encoded slashes, whitespace and dot segments from changing the filename
    // or colliding with another conversation. The separate route prefix also
    // cannot collide with a literal named thread such as "2e" or "thread-key".
    if matches!(thread_id, "." | "..")
        || !thread_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'))
    {
        format!(
            "/mail/{project_slug}/thread-key/{}",
            hex_encode(thread_id.as_bytes())
        )
    } else {
        crate::mail_ui::mail_thread_href(project_slug, thread_id)
    }
}

fn emit_thread_route(
    project_slug: &str,
    thread_id: &str,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let live_url = crate::mail_ui::mail_thread_href(project_slug, thread_id);
    let (path, thread_query) = live_url.split_once('?').unwrap_or((&live_url, ""));
    let query = if thread_query.is_empty() {
        "__static_export=1".to_string()
    } else {
        format!("{thread_query}&__static_export=1")
    };
    let static_url = export_thread_route(project_slug, thread_id);
    let file_path = route_html_output_path(&static_url);
    emit_route(path, &query, &file_path, pool, output_dir, files)?;
    if let Some(entry) = files.get_mut(&file_path) {
        entry.route = static_url;
    }
    Ok(())
}

const fn export_inbox_scan_is_truncated(row_count: usize) -> bool {
    row_count > EXPORT_INBOX_SCAN_LIMIT
}

fn fetch_export_inbox_rows(
    slug: &str,
    agent_name: &str,
    cx: &Cx,
    pool: &DbPool,
    project_id: i64,
    agent_id: i64,
) -> Result<Vec<queries::InboxRow>, String> {
    let rows = bo(
        cx,
        queries::fetch_inbox(
            cx,
            pool,
            project_id,
            agent_id,
            false,
            None,
            EXPORT_INBOX_SCAN_LIMIT.saturating_add(1),
        ),
    )?;

    if export_inbox_scan_is_truncated(rows.len()) {
        return Err(format!(
            "static export aborted because project {slug} agent {agent_name} has at least {EXPORT_INBOX_SCAN_LIMIT} inbox rows and export would be truncated"
        ));
    }

    Ok(rows)
}

/// Render a single HTML route via the web UI dispatcher and write to its
/// static path mirror.
fn emit_html_route(
    path: &str,
    query: &str,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let file_path = route_html_output_path(path);
    emit_route(path, query, &file_path, pool, output_dir, files)
}

/// Render a single route via the web UI dispatcher and write to a file.
fn emit_route(
    path: &str,
    query: &str,
    file_path: &str,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    match crate::mail_ui::render_export_page(path, query, pool) {
        Ok(Some(html)) => {
            let dest = output_dir.join(file_path);
            write_html(&dest, &html).map_err(|err| {
                format!("failed to write exported route {path} -> {file_path}: {err}")
            })?;
            let sha = sha256_hex(html.as_bytes());
            files.insert(
                file_path.to_string(),
                ManifestEntry {
                    route: if query.is_empty() {
                        path.to_string()
                    } else {
                        format!("{path}?{query}")
                    },
                    size: html.len() as u64,
                    sha256: sha,
                },
            );
            Ok(())
        }
        Ok(None) => Err(format!(
            "exported route was not handled by mail UI dispatcher: {path} -> {file_path}"
        )),
        Err((status, msg)) => Err(format!(
            "route failed during static export: {path}{} (status {status}): {msg}",
            if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            }
        )),
    }
}

/// Emit all routes for a single project.
fn emit_project_routes(
    slug: &str,
    cx: &Cx,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let prefix = format!("/mail/{slug}");

    // Project overview
    emit_html_route(&prefix, "__static_export=1", pool, output_dir, files)?;

    // Search (empty query → shows interface)
    emit_html_route(
        &format!("{prefix}/search"),
        "__static_export=1",
        pool,
        output_dir,
        files,
    )?;

    // File reservations
    emit_html_route(
        &format!("{prefix}/file_reservations"),
        "",
        pool,
        output_dir,
        files,
    )?;

    // Attachments
    emit_html_route(
        &format!("{prefix}/attachments"),
        "",
        pool,
        output_dir,
        files,
    )?;

    // Get project ID for agent/message queries.
    let project = bo(cx, queries::get_project_by_slug(cx, pool, slug))?;
    let pid = project.id.unwrap_or(0);

    // ── Agents → inbox pages ────────────────────────────────────────
    let agents = bo(cx, queries::list_agents(cx, pool, pid))?;
    for agent in &agents {
        let name = &agent.name;
        emit_html_route(
            &format!("{prefix}/inbox/{name}"),
            "__static_export=1",
            pool,
            output_dir,
            files,
        )?;
    }

    // ── Threads and messages ────────────────────────────────────────
    // Collect all messages for this project by iterating agent inboxes.
    let mut seen_threads = std::collections::BTreeSet::new();
    let mut seen_messages = std::collections::BTreeSet::new();

    for agent in &agents {
        let aid = agent.id.unwrap_or(0);
        let inbox = fetch_export_inbox_rows(slug, &agent.name, cx, pool, pid, aid)?;
        for row in &inbox {
            let msg = &row.message;
            let mid = msg.id.unwrap_or(0);
            if mid > 0 {
                seen_messages.insert(mid);
            }
            if let Some(thread_ref) = export_thread_ref(mid, msg.thread_id.as_deref()) {
                seen_threads.insert(thread_ref);
            }
        }
    }

    // Thread pages contain the complete canonical conversation, including
    // messages without a surviving recipient. Enumerate metadata once so all
    // linked message details and standalone roots have an exported page. The
    // inbox scan above retains its existing truncation check for inbox pages.
    {
        let conn = bo(cx, pool.acquire(cx))?;
        let rows = conn
            .query_sync(
                "SELECT id, thread_id FROM messages \
                 INDEXED BY idx_messages_project_thread_activity WHERE project_id = ?",
                &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(pid)],
            )
            .map_err(|error| format!("enumerate project conversation pages: {error}"))?;
        for row in rows {
            let id = row
                .get_as::<i64>(0)
                .map_err(|error| format!("decode exported message id: {error}"))?;
            let thread_id = row
                .get_as::<Option<String>>(1)
                .map_err(|error| format!("decode exported conversation key: {error}"))?;
            if id > 0 {
                seen_messages.insert(id);
            }
            if let Some(thread_id) = export_thread_ref(id, thread_id.as_deref()) {
                seen_threads.insert(thread_id);
            }
        }
    }

    // Render thread pages.
    for tid in &seen_threads {
        emit_thread_route(slug, tid, pool, output_dir, files)?;
    }

    // Render message detail pages.
    for mid in &seen_messages {
        emit_html_route(
            &format!("{prefix}/message/{mid}"),
            "__static_export=1",
            pool,
            output_dir,
            files,
        )?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Search index generation
// ---------------------------------------------------------------------------

/// Message metadata for the client-side search index.
#[derive(Serialize)]
struct SearchIndexEntry {
    id: i64,
    project: String,
    subject: String,
    body_excerpt: String,
    body_text: String,
    from_agent: String,
    thread_id: String,
    thread_url: String,
    importance: String,
    created_ts: String,
}

/// Generate a JSON search index artifact for client-side search.
fn emit_search_index(
    project_slugs: &[String],
    cx: &Cx,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let mut entries: Vec<SearchIndexEntry> = Vec::new();

    for slug in project_slugs {
        let project = bo(cx, queries::get_project_by_slug(cx, pool, slug))?;
        let pid = project.id.unwrap_or(0);

        // Every message has an exported page, so index them all, not only
        // those in an inbox: the strict preset removes every recipient.
        let conn = bo(cx, pool.acquire(cx))?;
        let rows = conn
            .query_sync(
                "SELECT m.id, m.subject, m.body_md, m.thread_id, m.importance, m.created_ts, \
                 s.name FROM messages m LEFT JOIN agents s ON s.id = m.sender_id \
                 WHERE m.project_id = ? ORDER BY m.id",
                &[mcp_agent_mail_db::sqlmodel_core::Value::BigInt(pid)],
            )
            .map_err(|error| format!("enumerate searchable messages: {error}"))?;
        for row in rows {
            let text = |column: usize| {
                row.get_as::<Option<String>>(column)
                    .map_err(|error| format!("decode searchable message: {error}"))
            };
            let number = |column: usize| {
                row.get_as::<i64>(column)
                    .map_err(|error| format!("decode searchable message: {error}"))
            };
            let id = number(0)?;
            let subject = text(1)?.unwrap_or_default();
            let body = text(2)?.unwrap_or_default();
            // Defense-in-depth: scan subject and body text for leaked secrets
            let (safe_subject, _) = scan_for_secrets(&subject);
            let (safe_body_text, _) = scan_for_secrets(&body);
            let (safe_excerpt, _) = scan_for_secrets(&truncate(&body, 300));
            let thread_id = export_thread_ref(id, text(3)?.as_deref()).unwrap_or_default();
            entries.push(SearchIndexEntry {
                id,
                project: slug.clone(),
                subject: safe_subject,
                body_excerpt: safe_excerpt,
                body_text: safe_body_text,
                from_agent: text(6)?.unwrap_or_else(|| queries::UNKNOWN_SENDER_DISPLAY.to_string()),
                thread_url: export_thread_route(slug, &thread_id),
                thread_id,
                importance: text(4)?.unwrap_or_default(),
                created_ts: mcp_agent_mail_db::timestamps::micros_to_iso(number(5)?),
            });
        }
    }

    // Sort deterministically by (project, id).
    entries.sort_by(|a, b| a.project.cmp(&b.project).then(a.id.cmp(&b.id)));

    let json = serde_json::to_string_pretty(&entries)
        .map_err(|e| format!("serialize search index: {e}"))?;

    let path = "search-index.json";
    let dest = output_dir.join(path);
    write_to_file(&dest, json.as_bytes())?;

    let sha = sha256_hex(json.as_bytes());
    files.insert(
        path.to_string(),
        ManifestEntry {
            route: "/search-index.json".to_string(),
            size: json.len() as u64,
            sha256: sha,
        },
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Navigation manifest
// ---------------------------------------------------------------------------

/// Navigation entry for the sitemap/nav structure.
#[derive(Serialize)]
struct NavEntry {
    title: String,
    path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<Self>,
}

/// Generate a navigation manifest (sitemap-like JSON).
fn emit_navigation(
    project_slugs: &[String],
    cx: &Cx,
    pool: &DbPool,
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let mut nav = vec![
        NavEntry {
            title: "Unified Inbox".to_string(),
            path: "/mail/".to_string(),
            children: Vec::new(),
        },
        NavEntry {
            title: "Projects".to_string(),
            path: "/mail/projects".to_string(),
            children: Vec::new(),
        },
    ];

    for slug in project_slugs {
        let project = bo(cx, queries::get_project_by_slug(cx, pool, slug))?;
        let pid = project.id.unwrap_or(0);
        let agents = bo(cx, queries::list_agents(cx, pool, pid))?;

        let agent_children: Vec<NavEntry> = agents
            .iter()
            .map(|a| NavEntry {
                title: format!("{} inbox", a.name),
                path: format!("/mail/{slug}/inbox/{}", a.name),
                children: Vec::new(),
            })
            .collect();

        let mut project_children = vec![
            NavEntry {
                title: "Search".to_string(),
                path: format!("/mail/{slug}/search"),
                children: Vec::new(),
            },
            NavEntry {
                title: "File Reservations".to_string(),
                path: format!("/mail/{slug}/file_reservations"),
                children: Vec::new(),
            },
        ];
        project_children.extend(agent_children);

        nav.push(NavEntry {
            title: project.human_key.clone(),
            path: format!("/mail/{slug}"),
            children: project_children,
        });
    }

    let json =
        serde_json::to_string_pretty(&nav).map_err(|e| format!("serialize navigation: {e}"))?;

    let path = "navigation.json";
    let dest = output_dir.join(path);
    write_to_file(&dest, json.as_bytes())?;

    let sha = sha256_hex(json.as_bytes());
    files.insert(
        path.to_string(),
        ManifestEntry {
            route: "/navigation.json".to_string(),
            size: json.len() as u64,
            sha256: sha,
        },
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Hosting files
// ---------------------------------------------------------------------------

/// Emit platform-specific hosting files for GitHub Pages / Cloudflare Pages.
fn emit_hosting_files(
    output_dir: &Path,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    // .nojekyll (GitHub Pages: bypass Jekyll processing).
    write_and_record(output_dir, ".nojekyll", b"", "/", files)?;

    // _headers (Cloudflare Pages / Netlify: security headers).
    let headers = "\
/*
  X-Content-Type-Options: nosniff
  X-Frame-Options: SAMEORIGIN
  Referrer-Policy: strict-origin-when-cross-origin
";
    write_and_record(
        output_dir,
        "_headers",
        headers.as_bytes(),
        "/_headers",
        files,
    )?;

    // Root index.html redirect to /mail/.
    let redirect = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta http-equiv="refresh" content="0;url=mail/index.html">
  <title>Redirecting…</title>
</head>
<body>
  <p>Redirecting to <a href="mail/index.html">mail inbox</a>…</p>
</body>
</html>
"#;
    write_and_record(output_dir, "index.html", redirect.as_bytes(), "/", files)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// File I/O helpers
// ---------------------------------------------------------------------------

fn write_html(dest: &Path, html: &str) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        ensure_real_directory(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    if fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write through symlinked export path {}",
            dest.display()
        ));
    }
    fs::write(dest, html.as_bytes()).map_err(|e| format!("write {}: {e}", dest.display()))
}

fn write_to_file(dest: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        ensure_real_directory(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    if fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write through symlinked export path {}",
            dest.display()
        ));
    }
    fs::write(dest, data).map_err(|e| format!("write {}: {e}", dest.display()))
}

fn ensure_real_directory(path: &Path) -> std::io::Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        use std::path::Component;

        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(std::io::Error::other(format!(
                    "refusing to create directory with parent traversal: {}",
                    path.display()
                )));
            }
            Component::Normal(segment) => {
                current.push(segment);
                match fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() {
                            return Err(std::io::Error::other(format!(
                                "refusing to traverse symlinked export directory {}",
                                current.display()
                            )));
                        }
                        if !metadata.file_type().is_dir() {
                            return Err(std::io::Error::other(format!(
                                "expected export directory but found non-directory {}",
                                current.display()
                            )));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        fs::create_dir(&current)?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(())
}

fn write_and_record(
    output_dir: &Path,
    file_path: &str,
    data: &[u8],
    route: &str,
    files: &mut BTreeMap<String, ManifestEntry>,
) -> Result<(), String> {
    let dest = output_dir.join(file_path);
    write_to_file(&dest, data)?;
    let sha = sha256_hex(data);
    files.insert(
        file_path.to_string(),
        ManifestEntry {
            route: route.to_string(),
            size: data.len() as u64,
            sha256: sha,
        },
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Hashing
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    hex_encode(&result)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX_CHARS: &[u8] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX_CHARS[(b >> 4) as usize] as char);
        s.push(HEX_CHARS[(b & 0x0f) as usize] as char);
    }
    s
}

/// Compute a deterministic content hash from all file hashes.
///
/// Concatenates all `sha256` values in sorted key order, then hashes the result.
fn compute_content_hash(files: &BTreeMap<String, ManifestEntry>) -> String {
    let mut hasher = Sha256::new();
    // BTreeMap iterates in sorted key order → deterministic.
    for (path, entry) in files {
        hasher.update(path.as_bytes());
        hasher.update(b":");
        hasher.update(entry.sha256.as_bytes());
        hasher.update(b"\n");
    }
    hex_encode(&hasher.finalize())
}

// ---------------------------------------------------------------------------
// String helpers
// ---------------------------------------------------------------------------

/// Sanitize a string for use as a filename (replace unsafe chars).
#[cfg(test)]
fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_ascii_control() => '_',
            _ => c,
        })
        .collect()
}

/// Truncate a string to `max` bytes on a char boundary.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// Text only the configured mailbox holds, so no exported file may show it.
    const CONFIGURED_MAILBOX_MARKER: &str = "CONFIGURED_MAILBOX_MARKER";

    /// Export `projects` of the canonical mailbox file `source` the way
    /// `am share static-export` does, while the environment points at another
    /// mailbox whose archive and saved searches must stay out of the site.
    fn export_scrubbed_site(
        source: &Path,
        projects: &[&str],
        preset: mcp_agent_mail_share::ScrubPreset,
    ) -> (ExportManifest, PathBuf) {
        let work = source
            .parent()
            .expect("fixture directory")
            .join(format!("site-{preset}"));
        let storage_root = work.join("configured-archive");
        let project_dir = storage_root.join("projects").join("export-demo");
        let messages_dir = project_dir.join("messages").join("2026").join("03");
        fs::create_dir_all(&messages_dir).expect("configured archive directory");
        fs::write(
            project_dir.join("project.json"),
            r#"{"slug":"export-demo","human_key":"/export-demo","created_at":0}"#,
        )
        .expect("configured archive project");
        fs::write(
            messages_dir.join("2026-03-22T12-00-00Z__marker__900.md"),
            format!(
                "---json\n{{\"id\":900,\"from\":\"RedFox\",\"to\":[\"BlueLake\"],\
                 \"subject\":\"{CONFIGURED_MAILBOX_MARKER}\",\"importance\":\"normal\",\
                 \"created_ts\":\"2026-03-22T12:00:00Z\"}}\n---\n\n{CONFIGURED_MAILBOX_MARKER}\n"
            ),
        )
        .expect("configured archive message");
        let configured = work.join("configured.sqlite3");
        let conn = mcp_agent_mail_db::DbConn::open_file(configured.display().to_string())
            .expect("configured mailbox");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("configured mailbox schema");
        mcp_agent_mail_db::search_recipes::insert_recipe(
            &conn,
            &mcp_agent_mail_db::search_recipes::SearchRecipe {
                name: CONFIGURED_MAILBOX_MARKER.to_string(),
                query_text: CONFIGURED_MAILBOX_MARKER.to_string(),
                ..Default::default()
            },
        )
        .expect("configured saved search");
        conn.close_sync().expect("close configured mailbox");

        let snapshot = work.join("snapshot.sqlite3");
        let projects: Vec<String> = projects.iter().map(ToString::to_string).collect();
        mcp_agent_mail_share::create_private_canonical_snapshot_context(
            source,
            &snapshot,
            &projects,
            preset,
            mcp_agent_mail_share::SnapshotPurpose::Publish,
        )
        .expect("scrubbed snapshot");
        let output_dir = work.join("export");
        let database_url = format!("sqlite:///{}", configured.display());
        let storage_root = storage_root.display().to_string();
        let manifest = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", database_url.as_str()),
                ("STORAGE_ROOT", storage_root.as_str()),
            ],
            || {
                export_static_site(&ExportConfig {
                    snapshot,
                    output_dir: output_dir.clone(),
                    include_archive: false,
                    include_search_index: true,
                })
                .expect("export the scrubbed snapshot")
            },
        );
        assert_eq!(
            exported_paths_showing(&output_dir, CONFIGURED_MAILBOX_MARKER),
            Vec::<String>::new()
        );
        (manifest, output_dir)
    }

    /// Exported paths whose name or content includes `needle`, also where a
    /// page or URL encodes its slashes.
    fn exported_paths_showing(output_dir: &Path, needle: &str) -> Vec<String> {
        let spellings = ["/", "&#x2f;", "%2F", "\\/"].map(|slash| needle.replace('/', slash));
        let shows = |text: &str| spellings.iter().any(|spelling| text.contains(spelling));
        let mut pending = vec![output_dir.to_path_buf()];
        let mut showing = Vec::new();
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).expect("list exported directory") {
                let path = entry.expect("exported entry").path();
                let relative = path
                    .strip_prefix(output_dir)
                    .expect("exported path")
                    .display()
                    .to_string();
                let in_content = if path.is_dir() {
                    pending.push(path);
                    false
                } else {
                    let content = fs::read(&path).expect("read exported file");
                    shows(&String::from_utf8_lossy(&content))
                };
                if in_content || shows(&relative) {
                    showing.push(relative);
                }
            }
        }
        showing.sort();
        showing
    }

    #[test]
    fn sanitize_filename_replaces_slashes() {
        assert_eq!(sanitize_filename("foo/bar"), "foo_bar");
        assert_eq!(sanitize_filename("a:b*c"), "a_b_c");
    }

    #[test]
    fn truncate_respects_char_boundary() {
        let s = "hello world";
        assert_eq!(truncate(s, 100), "hello world");
        assert_eq!(truncate(s, 5), "hello…");
    }

    #[test]
    fn sha256_hex_produces_64_char_hex() {
        let hash = sha256_hex(b"test");
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn content_hash_is_deterministic() {
        let mut files = BTreeMap::new();
        files.insert(
            "a.html".to_string(),
            ManifestEntry {
                route: "/a".to_string(),
                size: 10,
                sha256: "abc123".to_string(),
            },
        );
        files.insert(
            "b.html".to_string(),
            ManifestEntry {
                route: "/b".to_string(),
                size: 20,
                sha256: "def456".to_string(),
            },
        );
        let h1 = compute_content_hash(&files);
        let h2 = compute_content_hash(&files);
        assert_eq!(h1, h2, "Content hash must be deterministic");
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn manifest_entry_serializes() {
        let entry = ManifestEntry {
            route: "/mail".to_string(),
            size: 1024,
            sha256: "abcdef".to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"route\":\"/mail\""));
        assert!(json.contains("\"size\":1024"));
    }

    #[test]
    fn emit_route_reports_missing_dispatch() {
        let dir = tempfile::tempdir().expect("private export fixture");
        let snapshot = dir.path().join("snapshot.sqlite3");
        seed_export_conversation_fixture(&snapshot);
        let (_empty_archive, pool) = open_snapshot_pool(&snapshot).expect("open snapshot");
        // Archive pages read the operator's Git history, not the snapshot.
        for path in ["/nonexistent/route", "/mail/archive/activity"] {
            let mut files = BTreeMap::new();
            let err = emit_route(path, "", "test.html", &pool, dir.path(), &mut files)
                .expect_err("missing dispatch route should fail export");
            assert!(err.contains("not handled by mail UI dispatcher"), "{err}");
            assert!(files.is_empty());
            assert!(!dir.path().join("test.html").exists());
        }
    }

    #[test]
    fn export_thread_ref_uses_explicit_thread_id_when_present() {
        assert_eq!(
            export_thread_ref(42, Some("thread-123")),
            Some("thread-123".to_string())
        );
    }

    #[test]
    fn export_thread_ref_uses_message_id_for_root_messages() {
        assert_eq!(export_thread_ref(42, None), Some("42".to_string()));
        assert_eq!(export_thread_ref(42, Some("")), Some("42".to_string()));
        assert_eq!(export_thread_ref(42, Some("   ")), Some("42".to_string()));
        for key in [" padded ", "\t", "\u{a0}", "0042", "+42", ".", ".."] {
            assert_eq!(export_thread_ref(42, Some(key)), Some(key.to_string()));
        }
    }

    #[test]
    fn export_thread_route_uses_lossless_static_paths_for_special_ids() {
        let route = export_thread_route("demo", "topic/with space+plus");
        assert_eq!(
            route,
            "/mail/demo/thread-key/746f7069632f776974682073706163652b706c7573"
        );
        assert_eq!(
            route_html_output_path(&route),
            "mail/demo/thread-key/746f7069632f776974682073706163652b706c7573/index.html"
        );
        assert_eq!(export_thread_route("demo", "."), "/mail/demo/thread-key/2e");
        assert_eq!(
            export_thread_route("demo", ".."),
            "/mail/demo/thread-key/2e2e"
        );
        assert_eq!(export_thread_route("demo", "2e"), "/mail/demo/thread/2e");
        assert_eq!(
            export_thread_route("demo", "%2F"),
            "/mail/demo/thread-key/253246"
        );
        assert_eq!(export_thread_route("demo", "/"), "/mail/demo/thread-key/2f");
        assert_eq!(
            export_thread_route("demo", "\t"),
            "/mail/demo/thread-key/09"
        );
        assert_eq!(
            export_thread_route("demo", "\u{a0}"),
            "/mail/demo/thread-key/c2a0"
        );
        assert_eq!(
            export_thread_route("demo", "topic-1"),
            "/mail/demo/thread/topic-1"
        );
    }

    #[test]
    fn export_thread_ref_returns_none_for_invalid_zero_message_without_thread() {
        assert_eq!(export_thread_ref(0, None), None);
    }

    #[test]
    fn export_inbox_scan_is_truncated_only_above_limit() {
        assert!(!export_inbox_scan_is_truncated(EXPORT_INBOX_SCAN_LIMIT - 1));
        assert!(!export_inbox_scan_is_truncated(EXPORT_INBOX_SCAN_LIMIT));
        assert!(export_inbox_scan_is_truncated(
            EXPORT_INBOX_SCAN_LIMIT.saturating_add(1)
        ));
    }

    #[test]
    fn ensure_export_features_supported_rejects_archive_routes() {
        let config = ExportConfig {
            snapshot: PathBuf::from("/tmp/static-export-features.sqlite3"),
            output_dir: PathBuf::from("/tmp/static-export-features"),
            include_archive: true,
            include_search_index: true,
        };
        let err = ensure_export_features_supported(&config)
            .expect_err("archive routes should not be exported yet");
        assert!(err.contains("--include-archive"));
    }

    #[test]
    fn ensure_export_features_supported_requires_search_index() {
        let config = ExportConfig {
            snapshot: PathBuf::from("/tmp/static-export-features.sqlite3"),
            output_dir: PathBuf::from("/tmp/static-export-features"),
            include_archive: false,
            include_search_index: false,
        };
        let err =
            ensure_export_features_supported(&config).expect_err("search index should be required");
        assert!(err.contains("search index"));
    }

    #[test]
    fn ensure_output_dir_empty_rejects_non_empty_directory() {
        let dir = PathBuf::from("/tmp/static_export_test_nonempty");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test dir");
        fs::write(dir.join("stale.txt"), "stale").expect("seed stale file");

        let err = ensure_output_dir_empty(&dir).expect_err("non-empty dir should fail");
        assert!(err.contains("must be empty"));
        assert!(err.contains("stale.txt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_output_dir_empty_rejects_symlink_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_output = dir.path().join("real-output");
        std::fs::create_dir(&real_output).unwrap();
        let symlink_output = dir.path().join("output-link");
        symlink(&real_output, &symlink_output).unwrap();

        let err = ensure_output_dir_empty(&symlink_output)
            .expect_err("symlinked output dir should be rejected");
        assert!(err.contains("must not be a symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn export_static_site_rejects_symlinked_parent_for_missing_output_dir() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let linked_parent = dir.path().join("linked-parent");
        symlink(&outside, &linked_parent).unwrap();

        let config = ExportConfig {
            snapshot: dir.path().join("missing.sqlite3"),
            output_dir: linked_parent.join("export"),
            include_archive: false,
            include_search_index: true,
        };

        let err = export_static_site(&config)
            .expect_err("symlinked parent path should be rejected before any DB work");
        assert!(err.contains("symlinked export directory"));
    }

    #[cfg(unix)]
    #[test]
    fn publish_staged_export_output_rolls_back_partial_publish_on_failure() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::create_dir(&output).unwrap();
        let stage = create_export_stage(&output).unwrap();
        fs::write(stage.path().join("manifest.json"), b"{}").unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "bad").unwrap();
        symlink(&outside, stage.path().join("zz-bad")).unwrap();

        let err = publish_staged_export_output(stage.path(), &output)
            .expect_err("symlinked staged entry should fail publish");
        assert!(err.to_string().contains("symlinked staged export path"));
        assert!(output.read_dir().unwrap().next().is_none());
        assert!(stage.path().join("manifest.json").exists());
        assert!(stage.path().join("zz-bad").exists());
    }

    #[test]
    fn export_static_site_publishes_only_what_the_scrub_preset_allows() {
        use mcp_agent_mail_db::sqlmodel_core::Value;
        use mcp_agent_mail_share::ScrubPreset;

        let token = |label: &str| format!("ghp_{label}{}", "Z".repeat(36));
        let dir = tempfile::tempdir().expect("private export fixture");
        let source = dir.path().join("mailbox.sqlite3");
        {
            let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(source.display().to_string())
                .expect("mailbox file");
            conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .expect("mailbox schema");
            for sql in [
                "INSERT INTO projects(id, slug, human_key, created_at) VALUES \
                 (1, 'alpha', '/srv/private/alpha', 1), (2, 'beta', '/srv/private/beta', 1)",
                "INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES \
                 (1, 1, 'RedFox', 'test', 'test', 1, 1), (2, 1, 'OliveHeron', 'test', 'test', 1, 1), \
                 (3, 1, 'PurpleBear', 'test', 'test', 1, 1), (4, 2, 'GreenLake', 'test', 'test', 1, 1)",
                "INSERT INTO messages(id, project_id, sender_id, thread_id, subject, body_md, created_ts) \
                 VALUES (2, 2, 4, 'beta-thread', 'BETA_SUBJECT', 'BETA_BODY', 2)",
            ] {
                conn.execute_raw(sql).expect("mailbox rows");
            }
            conn.execute_sync(
                "INSERT INTO messages(id, project_id, sender_id, thread_id, subject, body_md, \
                 created_ts, recipients_json) VALUES (1, 1, 1, ?, ?, ?, 1, ?)",
                &[
                    Value::Text(token("THREAD")),
                    Value::Text(format!("ALPHA_SUBJECT {}", token("SUBJECT"))),
                    Value::Text(format!(
                        "ALPHA_BODY {} in /srv/private/alpha/src and /srv/private/beta/src",
                        token("BODY")
                    )),
                    Value::Text(
                        r#"{"to":["OliveHeron"],"cc":[],"bcc":["PurpleBear"]}"#.to_string(),
                    ),
                ],
            )
            .expect("private message");
            conn.execute_raw(
                "INSERT INTO message_recipients(message_id, agent_id, kind) VALUES \
                 (1, 2, 'to'), (1, 3, 'bcc'), (2, 4, 'to')",
            )
            .expect("deliveries");
        }
        let page = |output_dir: &Path, route: &str| {
            fs::read_to_string(output_dir.join(format!("mail/alpha/{route}/index.html")))
                .expect("exported page")
        };
        let index_ids = |output_dir: &Path| {
            let index = fs::read(output_dir.join("search-index.json")).expect("search index");
            serde_json::from_slice::<Vec<serde_json::Value>>(&index)
                .expect("search index JSON")
                .iter()
                .map(|entry| entry["id"].as_i64().expect("message id"))
                .collect::<Vec<_>>()
        };
        let other_project = ["BETA_SUBJECT", "BETA_BODY", "GreenLake", "beta-thread"];

        for preset in [ScrubPreset::Standard, ScrubPreset::Strict] {
            let (_, output_dir) = export_scrubbed_site(&source, &["alpha"], preset);
            for private in ["ghp_", "/srv/private"].iter().chain(&other_project) {
                assert_eq!(
                    exported_paths_showing(&output_dir, private),
                    Vec::<String>::new(),
                    "{preset} published {private}"
                );
            }
            let message = page(&output_dir, "message/1");
            assert!(message.contains("ALPHA_SUBJECT"), "{preset}");
            assert!(!message.contains("PurpleBear"), "{preset} names the BCC");
            assert!(
                !page(&output_dir, "inbox/PurpleBear").contains("ALPHA_SUBJECT"),
                "{preset} shows whose inbox a blind copy reached"
            );
            // Strict drops bodies and recipients, but the message stays findable.
            let keeps_text = preset == ScrubPreset::Standard;
            assert_eq!(message.contains("OliveHeron"), keeps_text, "{preset}");
            assert_eq!(
                exported_paths_showing(&output_dir, "ALPHA_BODY").is_empty(),
                !keeps_text,
                "{preset}"
            );
            assert_eq!(index_ids(&output_dir), [1], "{preset}");
        }

        let (_, output_dir) = export_scrubbed_site(&source, &["alpha"], ScrubPreset::Archive);
        let message = page(&output_dir, "message/1");
        assert!(message.contains("PurpleBear") && message.contains(&token("BODY")));
        for private in other_project {
            assert_eq!(
                exported_paths_showing(&output_dir, private),
                Vec::<String>::new(),
                "archive published {private}"
            );
        }
    }

    fn seed_export_conversation_fixture(database_path: &Path) {
        use mcp_agent_mail_db::sqlmodel_core::Value;

        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(
            database_path.to_str().expect("fixture database path"),
        )
        .expect("seed canonical mailbox file");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("seed mailbox schema");
        for sql in [
            "INSERT INTO projects(id, slug, human_key, created_at) VALUES \
             (1, 'export-demo', '/export-demo', 1), (2, 'export-other', '/export-other', 1)",
            "INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES \
             (1, 1, 'RedFox', 'test', 'test', 1, 1), (2, 1, 'BlueLake', 'test', 'test', 1, 1), \
             (3, 2, 'GreenLake', 'test', 'test', 1, 1)",
            "INSERT INTO messages(id, project_id, sender_id, thread_id, subject, body_md, created_ts) \
             VALUES (99, 2, 3, '2', 'Foreign conversation', 'FOREIGN_EXPORT_BODY', 99)",
        ] {
            conn.execute_raw(sql).expect("seed export identities");
        }
        for (id, key) in [
            (1, None),
            (2, Some("named")),
            (3, Some("2")),
            (4, Some(".")),
            (5, Some("..")),
            (6, Some(" padded ")),
            (7, Some("padded")),
            (8, Some("\t")),
            (9, Some("\u{a0}")),
            (10, Some("topic/a%2Fb")),
            (11, Some("2e")),
            (12, None),
            (13, Some(".")),
        ] {
            conn.execute_sync(
                "INSERT INTO messages(id, project_id, sender_id, thread_id, subject, body_md, created_ts) \
                 VALUES (?, 1, 1, ?, ?, ?, ?)",
                &[
                    Value::BigInt(id),
                    key.map_or(Value::Null, |key| Value::Text(key.into())),
                    Value::Text(format!("Export subject {id}")),
                    Value::Text(format!("EXPORT_BODY_{id}_END")),
                    Value::BigInt(id),
                ],
            )
            .expect("seed export message");
            if id != 13 {
                conn.execute_sync(
                    "INSERT INTO message_recipients(message_id, agent_id) VALUES (?, 2)",
                    &[Value::BigInt(id)],
                )
                .expect("seed export delivery");
            }
        }
    }

    #[test]
    fn export_static_site_preserves_canonical_thread_identity_and_offline_navigation() {
        let dir = tempfile::tempdir().expect("private export fixture");
        let database_path = dir.path().join("mailbox.sqlite3");
        seed_export_conversation_fixture(&database_path);
        let (manifest, output_dir) = export_scrubbed_site(
            &database_path,
            &["export-demo"],
            mcp_agent_mail_share::ScrubPreset::Standard,
        );
        let entries: Vec<serde_json::Value> = serde_json::from_slice(
            &fs::read(output_dir.join("search-index.json")).expect("search index file"),
        )
        .expect("search index JSON");
        // Message 13 reached no inbox, but it has a page and must be findable.
        assert_eq!(entries.len(), 13);
        for entry in &entries {
            let id = entry["id"].as_i64().expect("message id");
            let key = entry["thread_id"].as_str().expect("canonical key");
            let url = entry["thread_url"].as_str().expect("static thread URL");
            let file_path = route_html_output_path(url);
            assert!(
                manifest.files.contains_key(&file_path),
                "missing page for {url}"
            );
            let html = fs::read_to_string(output_dir.join(&file_path)).expect("thread page");
            assert!(
                html.contains(&format!("EXPORT_BODY_{id}_END")),
                "thread {key:?}"
            );
            assert!(!html.contains("FOREIGN_EXPORT_BODY"));
            assert!(!html.contains("href=\"/mail/export-demo/threads\""));
            let message_html = fs::read_to_string(
                output_dir.join(format!("mail/export-demo/message/{id}/index.html")),
            )
            .expect("message page");
            assert!(
                message_html.contains(url) || message_html.contains(&url.replace('/', "&#x2f;")),
                "message {id} must link to its exported canonical conversation"
            );
            assert!(!message_html.contains("href=\"/mail/export-demo/threads\""));
        }
        let numeric = fs::read_to_string(output_dir.join("mail/export-demo/thread/2/index.html"))
            .expect("literal numeric thread page");
        assert!(numeric.contains("EXPORT_BODY_3_END"));
        assert!(!numeric.contains("EXPORT_BODY_2_END"));
        let orphaned_reply =
            fs::read_to_string(output_dir.join("mail/export-demo/message/13/index.html"))
                .expect("the dot thread's undelivered reply also has a detail page");
        assert!(orphaned_reply.contains("EXPORT_BODY_13_END"));
        for (id, key, url) in [
            (1, "1", "/mail/export-demo/thread/1"),
            (4, ".", "/mail/export-demo/thread-key/2e"),
            (5, "..", "/mail/export-demo/thread-key/2e2e"),
            (
                6,
                " padded ",
                "/mail/export-demo/thread-key/2070616464656420",
            ),
            (11, "2e", "/mail/export-demo/thread/2e"),
            (12, "12", "/mail/export-demo/thread/12"),
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry["id"] == id)
                .expect("indexed message");
            assert_eq!(entry["thread_id"], key);
            assert_eq!(entry["thread_url"], url);
        }
    }

    #[test]
    fn export_static_site_publishes_nothing_without_a_usable_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let not_a_database = dir.path().join("not-a-database.sqlite3");
        fs::write(&not_a_database, "not a database".repeat(1000)).expect("invalid snapshot");
        for snapshot in [dir.path().join("missing.sqlite3"), not_a_database] {
            let output_dir = dir.path().join("export");
            let err = export_static_site(&ExportConfig {
                snapshot,
                output_dir: output_dir.clone(),
                include_archive: false,
                include_search_index: true,
            })
            .expect_err("an unusable snapshot must fail the export");
            assert!(err.contains("static export snapshot"), "{err}");
            assert_eq!(
                fs::read_dir(&output_dir).expect("output directory").count(),
                0
            );
        }
    }

    #[test]
    fn write_and_record_creates_file() {
        let dir = PathBuf::from("/tmp/static_export_test_write");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut files = BTreeMap::new();
        write_and_record(&dir, "test.txt", b"hello", "/test", &mut files).unwrap();
        assert!(files.contains_key("test.txt"));
        assert_eq!(files["test.txt"].size, 5);
        assert_eq!(files["test.txt"].route, "/test");
        assert_eq!(fs::read_to_string(dir.join("test.txt")).unwrap(), "hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_and_record_rejects_symlinked_descendant_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("output");
        fs::create_dir_all(&output).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, output.join("nested")).unwrap();

        let mut files = BTreeMap::new();
        let err = write_and_record(&output, "nested/test.txt", b"hello", "/test", &mut files)
            .expect_err("symlinked descendant directory should be rejected");
        assert!(err.contains("symlinked export directory"));
    }

    #[test]
    fn hex_encode_empty() {
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn hex_encode_single_byte() {
        assert_eq!(hex_encode(&[0x00]), "00");
        assert_eq!(hex_encode(&[0x0a]), "0a");
        assert_eq!(hex_encode(&[0xff]), "ff");
    }

    #[test]
    fn hex_encode_multi_byte() {
        assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
        assert_eq!(hex_encode(&[0x01, 0x23, 0x45, 0x67]), "01234567");
    }

    #[test]
    fn hex_encode_always_lowercase_padded() {
        // Ensure leading zeros are preserved
        assert_eq!(hex_encode(&[0x00, 0x01, 0x02]), "000102");
        // Ensure lowercase
        assert_eq!(hex_encode(&[0xAB, 0xCD]), "abcd");
    }

    // ── br-3h13: Additional static_export.rs test coverage ─────────

    #[test]
    fn sanitize_filename_control_chars() {
        let input = "file\x00name\x1f.html";
        let result = sanitize_filename(input);
        assert!(!result.contains('\x00'));
        assert!(!result.contains('\x1f'));
        assert!(result.contains("file_name_.html"));
    }

    #[test]
    fn sanitize_filename_all_special_chars() {
        let input = r#"a/b\c:d*e?f"g<h>i|j"#;
        let result = sanitize_filename(input);
        for ch in ['/', '\\', ':', '*', '?', '"', '<', '>', '|'] {
            assert!(!result.contains(ch), "should replace '{ch}'");
        }
        assert_eq!(result, "a_b_c_d_e_f_g_h_i_j");
    }

    #[test]
    fn sanitize_filename_normal_chars_unchanged() {
        let input = "my-file_v2.0.html";
        assert_eq!(sanitize_filename(input), input);
    }

    #[test]
    fn truncate_empty_string() {
        assert_eq!(truncate("", 100), "");
        // Empty string with max=0 still returns "" because len(0) <= max(0)
        assert_eq!(truncate("", 0), "");
    }

    #[test]
    fn truncate_exact_length() {
        assert_eq!(truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_multibyte_chars() {
        // Each emoji is 4 bytes
        let s = "🎉🎊🎈";
        let result = truncate(s, 5);
        // Should truncate on char boundary (4 bytes for first emoji)
        assert!(result.ends_with('…'));
        assert!(result.len() <= 8); // 4 bytes + 3 bytes for …
    }

    #[test]
    fn sha256_hex_known_vector() {
        // SHA-256 of empty string
        let hash = sha256_hex(b"");
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_hex_hello() {
        let hash = sha256_hex(b"hello");
        assert_eq!(
            hash,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn content_hash_empty_files() {
        let files = BTreeMap::new();
        let hash = compute_content_hash(&files);
        assert_eq!(hash.len(), 64);
        // Empty files should produce the SHA-256 of empty string
        assert_eq!(
            hash,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn content_hash_different_files_differ() {
        let mut files1 = BTreeMap::new();
        files1.insert(
            "a.html".to_string(),
            ManifestEntry {
                route: "/a".to_string(),
                size: 10,
                sha256: "abc".to_string(),
            },
        );

        let mut files2 = BTreeMap::new();
        files2.insert(
            "b.html".to_string(),
            ManifestEntry {
                route: "/b".to_string(),
                size: 10,
                sha256: "def".to_string(),
            },
        );

        assert_ne!(compute_content_hash(&files1), compute_content_hash(&files2));
    }

    #[test]
    fn manifest_entry_debug_and_clone() {
        let entry = ManifestEntry {
            route: "/test".to_string(),
            size: 42,
            sha256: "abc123".to_string(),
        };
        let cloned = entry.clone();
        assert_eq!(cloned.route, "/test");
        assert_eq!(cloned.size, 42);
        let debug = format!("{entry:?}");
        assert!(debug.contains("/test"));
    }

    #[test]
    fn export_manifest_serializes() {
        let manifest = ExportManifest {
            schema_version: "1.0.0".to_string(),
            generated_at: "2026-02-19T00:00:00Z".to_string(),
            file_count: 2,
            total_bytes: 100,
            content_hash: "abc".repeat(22),
            files: BTreeMap::new(),
        };
        let json = serde_json::to_string_pretty(&manifest).unwrap();
        assert!(json.contains("schema_version"));
        assert!(json.contains("1.0.0"));
        assert!(json.contains("total_bytes"));
        assert!(json.contains("content_hash"));
    }

    #[test]
    fn write_html_creates_nested_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a").join("b").join("c").join("page.html");
        write_html(&dest, "<html></html>").unwrap();
        assert!(dest.exists());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "<html></html>");
    }

    #[test]
    fn write_to_file_creates_parent() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("nested").join("data.json");
        write_to_file(&dest, b"{}").unwrap();
        assert!(dest.exists());
    }

    #[test]
    fn route_html_output_path_mirrors_pretty_urls() {
        assert_eq!(route_html_output_path("/"), "index.html");
        assert_eq!(route_html_output_path("/mail"), "mail/index.html");
        assert_eq!(
            route_html_output_path("/mail/demo/search"),
            "mail/demo/search/index.html"
        );
    }

    #[test]
    fn hosting_files_are_emitted() {
        let dir = PathBuf::from("/tmp/static_export_test_hosting");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut files = BTreeMap::new();
        emit_hosting_files(&dir, &mut files).unwrap();
        assert!(files.contains_key(".nojekyll"));
        assert!(files.contains_key("_headers"));
        assert!(files.contains_key("index.html"));
        let _ = fs::remove_dir_all(&dir);
    }
}
