//! Durable coordination state for archive-only reconstruction (GH#404).
//!
//! Receipts and contact edges are replayed by stable identities. Integer inbox
//! cursors cannot describe a new delivery ledger: retain a durable ceiling for
//! every cursor issued to a client, and explicitly expire the old generation
//! when only the archive survives. A readable salvage database still supplies
//! the original ledger through `reconstruct_delivery`.

use crate::CanonicalDbConn;
use crate::error::{DbError, DbResult};
use crate::pool::SyncQuery;
use crate::recovery_state::{
    AgentIdentity, ContactRecord, Manifest, ProductLinkRecord, ProductRecord, ProjectIdentity,
    ReceiptRecord, RecoveryRecord, ThreadAssignmentRecord,
};
use fs2::FileExt as _;
use mcp_agent_mail_core::journal_io::{JournalDirectory, JournalFileMode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlmodel_core::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

const CURSOR_DIRECTORY: &str = "recovery-state";
pub(crate) const CURSOR_FILE: &str = "delivery-cursor.json";
pub(crate) const CURSOR_LOCK: &str = "delivery-cursor.lock";
const MAX_CURSOR_BYTES: u64 = 4096;

/// How far beyond its own cursor a server's poll raises the ceiling. Recovery
/// needs only an upper bound, so the unused rest costs nothing but numbers.
pub const POLLED_CURSOR_HEADROOM: i64 = 1024;

#[derive(Clone, Copy)]
enum CursorLockPolicy {
    Request,
    Checkpoint,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorCeiling {
    schema_version: u32,
    issued_through: i64,
}

fn error(detail: impl std::fmt::Display) -> DbError {
    DbError::Sqlite(format!("archive recovery state: {detail}"))
}

fn read_ceiling(directory: &JournalDirectory) -> DbResult<Option<i64>> {
    let file = match directory.open_file(CURSOR_FILE, JournalFileMode::Read) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(error(cause)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CURSOR_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() as u64 > MAX_CURSOR_BYTES {
        return Err(error("delivery cursor ceiling exceeds its size limit"));
    }
    let ceiling: CursorCeiling = serde_json::from_slice(&bytes).map_err(error)?;
    if ceiling.schema_version != 1 || ceiling.issued_through < 0 {
        return Err(error(
            "invalid delivery cursor ceiling or unsupported version",
        ));
    }
    Ok(Some(ceiling.issued_through))
}

/// Persist the cursor bound before a successful API/CLI response can expose it.
///
/// The global ceiling is monotonic across database generations and concurrent
/// readers. A failed write is an error, never an unprotected successful read.
/// Lock contention returns a retryable error immediately: a polling request
/// must not occupy its synchronous worker while another publisher finishes.
pub fn record_issued_cursor(storage_root: &Path, cursor: i64) -> DbResult<()> {
    if cursor == 0 {
        return Ok(());
    }
    record_cursor_ceiling(storage_root, cursor, 0, CursorLockPolicy::Request)
}

/// [`record_issued_cursor`] for a server whose agents poll all the time.
///
/// Under traffic nearly every poll sees a new event. With an exact ceiling each
/// one needs the exclusive lock and a synced file, and is refused when another
/// poll is there first. Reserving a block ahead leaves them the shared lock.
pub fn record_polled_cursor(storage_root: &Path, cursor: i64) -> DbResult<()> {
    if cursor == 0 {
        return Ok(());
    }
    record_cursor_ceiling(
        storage_root,
        cursor,
        POLLED_CURSOR_HEADROOM,
        CursorLockPolicy::Request,
    )
}

fn record_cursor_ceiling(
    storage_root: &Path,
    cursor: i64,
    headroom: i64,
    lock_policy: CursorLockPolicy,
) -> DbResult<()> {
    if cursor < 0 {
        return Err(error("cannot archive a negative delivery cursor"));
    }
    let directory = JournalDirectory::open(storage_root, CURSOR_DIRECTORY, true).map_err(error)?;
    let lock = directory
        .open_file(CURSOR_LOCK, JournalFileMode::Lock)
        .map_err(error)?;
    let started = Instant::now();
    // Renew a block at half its length, while a busy lock costs no poll its
    // answer: the cursor is still protected.
    let suffices = |ceiling: i64| ceiling >= cursor && ceiling - cursor >= headroom / 2;
    let mut protected = false;
    // Most polls repeat a cursor that an earlier call already made durable.
    // A shared lock admits these readers together, but never exposes a rename
    // while its writer is still syncing the directory. Do not upgrade in place:
    // another publisher may advance the ceiling before exclusive admission.
    match fs2::FileExt::try_lock_shared(&lock) {
        Ok(()) => {
            directory.validate_file(CURSOR_LOCK, &lock).map_err(error)?;
            let ceiling = read_ceiling(&directory)?;
            if ceiling.is_some_and(suffices) {
                return Ok(());
            }
            protected = ceiling.is_some_and(|ceiling| ceiling >= cursor);
            fs2::FileExt::unlock(&lock).map_err(error)?;
        }
        Err(cause) if cursor_lock_contended(&cause) => {
            // Another poll renews the block. Its rename may not be durable yet,
            // but its contents are: once this poll has synced the directory
            // itself, whichever ceiling it read protects the cursor.
            if headroom > 0 && read_ceiling(&directory)?.is_some_and(|ceiling| ceiling >= cursor) {
                directory.sync().map_err(error)?;
                directory.validate_file(CURSOR_LOCK, &lock).map_err(error)?;
                return Ok(());
            }
        }
        Err(cause) => return Err(error(cause)),
    }
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => break,
            Err(cause) if cursor_lock_contended(&cause) && protected => return Ok(()),
            Err(cause)
                if cursor_lock_contended(&cause)
                    && matches!(lock_policy, CursorLockPolicy::Checkpoint)
                    && started.elapsed() < Duration::from_secs(2) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(cause) if cursor_lock_contended(&cause) => {
                return Err(DbError::ResourceBusy(
                    "delivery cursor publication is busy; retry without advancing the cursor"
                        .to_string(),
                ));
            }
            Err(cause) => return Err(error(cause)),
        }
    }
    directory.validate_file(CURSOR_LOCK, &lock).map_err(error)?;
    if read_ceiling(&directory)?.is_some_and(suffices) {
        return Ok(());
    }
    let ceiling = CursorCeiling {
        schema_version: 1,
        issued_through: cursor.saturating_add(headroom),
    };
    directory
        .atomic_write(CURSOR_FILE, |file| {
            serde_json::to_writer(&mut *file, &ceiling).map_err(std::io::Error::other)?;
            file.write_all(b"\n")
        })
        .map_err(error)?;
    directory.validate_file(CURSOR_LOCK, &lock).map_err(error)?;
    crate::recovery_state::note_pending_archive_paths(
        storage_root,
        [format!("{CURSOR_DIRECTORY}/{CURSOR_FILE}")],
    );
    Ok(())
}

fn cursor_lock_contended(cause: &std::io::Error) -> bool {
    cause.kind() == std::io::ErrorKind::WouldBlock
        || cause.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Protect cursors issued by an older version before this version first serves
/// the healthy database.
///
/// Include pruned tails and the AUTOINCREMENT allocator.
/// Persist an explicit zero when no cursor has been issued; recovery must not
/// infer that state from a missing witness.
pub fn checkpoint_cursor(conn: &impl SyncQuery, storage_root: &Path) -> DbResult<()> {
    let rows = conn
        .query_sync(
            "SELECT MAX(value) AS ceiling FROM (\
             SELECT COALESCE(MAX(seq), 0) AS value FROM sqlite_sequence WHERE name = 'inbox_delivery_events' \
             UNION ALL SELECT COALESCE(MAX(tail_seq), 0) FROM inbox_delivery_cursor_state \
             UNION ALL SELECT COALESCE(MAX(seq), 0) FROM inbox_delivery_events)",
            &[],
        )
        .map_err(error)?;
    let ceiling = rows
        .first()
        .ok_or_else(|| error("delivery ceiling query returned no row"))?
        .get_named::<i64>("ceiling")
        .map_err(error)?;
    record_cursor_ceiling(storage_root, ceiling, 0, CursorLockPolicy::Checkpoint)?;
    // An earlier process may have synced the witness and exited before its
    // asynchronous Git publication. Requeue the existing file on startup even
    // when this database has no larger cursor to publish.
    let directory = JournalDirectory::open(storage_root, CURSOR_DIRECTORY, true).map_err(error)?;
    if read_ceiling(&directory)?.is_some() {
        crate::recovery_state::note_pending_archive_paths(
            storage_root,
            [format!("{CURSOR_DIRECTORY}/{CURSOR_FILE}")],
        );
    }
    Ok(())
}

/// Rebase reconstructed events above every issued cursor. The reset floor is
/// deliberately above the old ceiling, including when no events survived, so
/// a client at the old tail receives `CURSOR_EXPIRED` instead of an empty page or
/// `CURSOR_AHEAD`. Returns the new reset floor when an issuance witness exists.
fn reset_archive_cursors(conn: &CanonicalDbConn, storage_root: &Path) -> DbResult<Option<i64>> {
    let directory = match JournalDirectory::open(storage_root, CURSOR_DIRECTORY, false) {
        Ok(directory) => directory,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(cause) => return Err(error(cause)),
    };
    let Some(ceiling) = read_ceiling(&directory)? else {
        return Ok(None);
    };
    let rows = conn
        .query_sync(
            "SELECT COALESCE(MAX(seq), 0) AS seq FROM inbox_delivery_events",
            &[],
        )
        .map_err(error)?;
    let replay_tail: i64 = rows[0].get_named("seq").map_err(error)?;
    let floor = ceiling
        .max(replay_tail)
        .checked_add(1)
        .ok_or_else(|| error("delivery cursor space exhausted; cannot reset safely"))?;
    let new_tail = floor
        .checked_add(replay_tail)
        .ok_or_else(|| error("delivery cursor space exhausted; cannot rebase safely"))?;
    if new_tail == i64::MAX {
        return Err(error(
            "delivery cursor space exhausted; no safe resume position remains",
        ));
    }

    // The offset exceeds every existing seq, so no row can collide with a row
    // that has not yet moved. Updating the primary key avoids fabricating new
    // deliveries through the insertion/deletion triggers.
    conn.execute_sync(
        "UPDATE inbox_delivery_events SET seq = seq + ?",
        &[Value::BigInt(floor)],
    )
    .map_err(error)?;
    conn.execute_raw("DELETE FROM inbox_delivery_cursor_state")
        .map_err(error)?;
    conn.execute_sync(
        "INSERT INTO inbox_delivery_cursor_state(project_id, scope, scope_id, tail_seq, pruned_through_seq) \
         SELECT project_id, CASE WHEN agent_id IS NULL THEN 'project' ELSE 'agent' END, \
                COALESCE(agent_id, project_id), MAX(seq), ? \
         FROM inbox_delivery_events GROUP BY project_id, agent_id",
        &[Value::BigInt(floor)],
    )
    .map_err(error)?;
    // An empty inbox still needs a reset witness. Otherwise a watcher whose
    // entire history disappeared would see a fresh tail of zero.
    conn.execute_sync(
        "INSERT OR IGNORE INTO inbox_delivery_cursor_state(project_id, scope, scope_id, tail_seq, pruned_through_seq) \
         SELECT project_id, 'agent', id, ?, ? FROM agents",
        &[Value::BigInt(floor), Value::BigInt(floor)],
    )
    .map_err(error)?;
    conn.execute_sync(
        "INSERT OR IGNORE INTO inbox_delivery_cursor_state(project_id, scope, scope_id, tail_seq, pruned_through_seq) \
         SELECT id, 'project', id, ?, ? FROM projects",
        &[Value::BigInt(floor), Value::BigInt(floor)],
    )
    .map_err(error)?;
    conn.execute_sync(
        "UPDATE sqlite_sequence SET seq = ? WHERE name = 'inbox_delivery_events'",
        &[Value::BigInt(new_tail)],
    )
    .map_err(error)?;
    conn.execute_sync(
        "INSERT INTO sqlite_sequence(name, seq) SELECT 'inbox_delivery_events', ? \
         WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'inbox_delivery_events')",
        &[Value::BigInt(new_tail)],
    )
    .map_err(error)?;
    Ok(Some(floor))
}

#[derive(Debug, Default)]
pub(crate) struct RestoredState {
    /// Distinct receipt keys (direct or shared, message, agent) replayed.
    pub receipts: usize,
    /// Distinct directed contact pairs replayed.
    pub contacts: usize,
    pub products: usize,
    pub product_links: usize,
    pub product_state_complete: bool,
    pub checkpoint_present: bool,
    pub checkpoint_complete: bool,
    pub cursor_reset_floor: Option<i64>,
}

fn resolve_project(conn: &CanonicalDbConn, project: &ProjectIdentity) -> DbResult<i64> {
    let rows = conn
        .query_sync(
            "SELECT id, human_key FROM projects WHERE slug = ?",
            &[Value::Text(project.slug.clone())],
        )
        .map_err(error)?;
    let row = rows.first().ok_or_else(|| {
        error(format!(
            "record references missing project {}",
            project.slug
        ))
    })?;
    let key: String = row.get_named("human_key").map_err(error)?;
    if rows.len() != 1 || key != project.human_key {
        return Err(error(format!(
            "project identity disagrees for {}",
            project.slug
        )));
    }
    row.get_named("id").map_err(error)
}

fn resolve_agent(conn: &CanonicalDbConn, agent: &AgentIdentity) -> DbResult<i64> {
    let project = resolve_project(conn, &agent.project)?;
    let rows = conn
        .query_sync(
            "SELECT id FROM agents WHERE project_id = ? AND name = ? COLLATE NOCASE",
            &[Value::BigInt(project), Value::Text(agent.name.clone())],
        )
        .map_err(error)?;
    if rows.len() != 1 {
        return Err(error(format!(
            "record references missing or ambiguous agent {}/{}",
            agent.project.slug, agent.name
        )));
    }
    rows[0].get_named("id").map_err(error)
}

/// Preserve stable product identity even when readable salvage remapped IDs.
/// Archive-only replay also retains the original numeric ID. UID/name collisions
/// cannot turn a product bus into a different set of linked projects.
fn restore_product(
    conn: &CanonicalDbConn,
    product: &ProductRecord,
    preserve_id: bool,
) -> DbResult<(i64, bool)> {
    if product.id <= 0 || product.product_uid.trim().is_empty() || product.name.trim().is_empty() {
        return Err(error("product record has an invalid identity"));
    }
    let rows = conn
        .query_sync(
            "SELECT id, product_uid, name, created_at FROM products \
             WHERE product_uid = ? OR name = ? LIMIT 2",
            &[
                Value::Text(product.product_uid.clone()),
                Value::Text(product.name.clone()),
            ],
        )
        .map_err(error)?;
    if let Some(row) = rows.first() {
        let id: i64 = row.get_named("id").map_err(error)?;
        if rows.len() != 1
            || row.get_named::<String>("product_uid").map_err(error)? != product.product_uid
            || row.get_named::<String>("name").map_err(error)? != product.name
            || row.get_named::<i64>("created_at").map_err(error)? != product.created_at
            || (preserve_id && id != product.id)
        {
            return Err(error(format!(
                "product identity disagrees for {}",
                product.product_uid
            )));
        }
        return Ok((id, false));
    }
    if preserve_id {
        let occupied = conn
            .query_sync(
                "SELECT 1 FROM products WHERE id = ?",
                &[Value::BigInt(product.id)],
            )
            .map_err(error)?;
        if !occupied.is_empty() {
            return Err(error(format!(
                "product numeric identity {} is already occupied",
                product.id
            )));
        }
        conn.execute_sync(
            "INSERT INTO products(id, product_uid, name, created_at) VALUES (?, ?, ?, ?)",
            &[
                Value::BigInt(product.id),
                Value::Text(product.product_uid.clone()),
                Value::Text(product.name.clone()),
                Value::BigInt(product.created_at),
            ],
        )
        .map_err(error)?;
        Ok((product.id, true))
    } else {
        conn.execute_sync(
            "INSERT INTO products(product_uid, name, created_at) VALUES (?, ?, ?)",
            &[
                Value::Text(product.product_uid.clone()),
                Value::Text(product.name.clone()),
                Value::BigInt(product.created_at),
            ],
        )
        .map_err(error)?;
        let rows = conn
            .query_sync(
                "SELECT id FROM products WHERE product_uid = ?",
                &[Value::Text(product.product_uid.clone())],
            )
            .map_err(error)?;
        let id = rows
            .first()
            .ok_or_else(|| error("restored product is missing"))?
            .get_named("id")
            .map_err(error)?;
        Ok((id, true))
    }
}

fn restore_product_link(
    conn: &CanonicalDbConn,
    link: &ProductLinkRecord,
    preserve_id: bool,
) -> DbResult<(bool, bool)> {
    let project_id = resolve_project(conn, &link.project)?;
    if preserve_id && project_id != link.project.id {
        return Err(error("product link project numeric identity disagrees"));
    }
    let (product_id, new_product) = restore_product(conn, &link.product, preserve_id)?;
    let previous = conn
        .query_sync(
            "SELECT created_at FROM product_project_links WHERE product_id = ? AND project_id = ?",
            &[Value::BigInt(product_id), Value::BigInt(project_id)],
        )
        .map_err(error)?;
    if let Some(row) = previous.first() {
        if previous.len() != 1
            || row.get_named::<i64>("created_at").map_err(error)? != link.created_at
        {
            return Err(error("product-project link creation identity disagrees"));
        }
        return Ok((new_product, false));
    }
    conn.execute_sync(
        "INSERT INTO product_project_links(product_id, project_id, created_at) VALUES (?, ?, ?)",
        &[
            Value::BigInt(product_id),
            Value::BigInt(project_id),
            Value::BigInt(link.created_at),
        ],
    )
    .map_err(error)?;
    Ok((new_product, true))
}

fn resolve_receipt_message(
    conn: &CanonicalDbConn,
    project: i64,
    agent: i64,
    receipt: &ReceiptRecord,
) -> DbResult<i64> {
    let mut messages = conn
        .query_sync(
            "SELECT id FROM messages WHERE id = ? AND project_id = ? AND created_ts = ? AND subject = ?",
            &[
                Value::BigInt(receipt.message_id),
                Value::BigInt(project),
                Value::BigInt(receipt.message_created_ts),
                Value::Text(receipt.message_subject.clone()),
            ],
        )
        .map_err(error)?;
    if messages.is_empty() {
        // Reconstructed IDs can change, and distinct messages can share the
        // same coarse headers. A remapped message must also have been
        // delivered through the recipient or project mailbox in the receipt.
        let (delivery, endpoint) = if receipt.shared {
            (
                "JOIN project_mailbox_deliveries d ON d.message_id = m.id AND d.project_id = ?",
                project,
            )
        } else {
            (
                "JOIN message_recipients d ON d.message_id = m.id AND d.agent_id = ?",
                agent,
            )
        };
        messages = conn
            .query_sync(
                &format!(
                    "SELECT m.id AS id FROM messages m {delivery} \
                     WHERE m.project_id = ? AND m.created_ts = ? AND m.subject = ? LIMIT 2"
                ),
                &[
                    Value::BigInt(endpoint),
                    Value::BigInt(project),
                    Value::BigInt(receipt.message_created_ts),
                    Value::Text(receipt.message_subject.clone()),
                ],
            )
            .map_err(error)?;
    }
    match messages.as_slice() {
        [message] => message.get_named("id").map_err(error),
        [] => Err(error(format!(
            "receipt message {} is missing or its archived identity changed",
            receipt.message_id
        ))),
        _ => Err(error(format!(
            "receipt message {} matches multiple archived deliveries",
            receipt.message_id
        ))),
    }
}

/// Return whether the receipt supplies a new row or a previously absent field.
fn restore_receipt(conn: &CanonicalDbConn, receipt: &ReceiptRecord) -> DbResult<bool> {
    let project = resolve_project(conn, &receipt.message_project)?;
    let agent = resolve_agent(conn, &receipt.agent)?;
    let message_id = resolve_receipt_message(conn, project, agent, receipt)?;
    let read = receipt.read_ts.map_or(Value::Null, Value::BigInt);
    let ack = receipt.ack_ts.map_or(Value::Null, Value::BigInt);
    let table = if receipt.shared {
        "project_mailbox_receipts"
    } else {
        "message_recipients"
    };
    let previous = conn
        .query_sync(
            &format!(
                "SELECT read_ts, ack_ts FROM {table} WHERE message_id = ? AND agent_id = ? LIMIT 1"
            ),
            &[Value::BigInt(message_id), Value::BigInt(agent)],
        )
        .map_err(error)?;
    let contributes = if let Some(row) = previous.first() {
        let current_read = row.get_named::<Option<i64>>("read_ts").map_err(error)?;
        let current_ack = row.get_named::<Option<i64>>("ack_ts").map_err(error)?;
        (receipt.read_ts.is_some() && current_read.is_none())
            || (receipt.ack_ts.is_some() && current_ack.is_none())
    } else {
        true
    };
    if receipt.shared {
        let deliveries = conn
            .query_sync(
                "SELECT 1 FROM project_mailbox_deliveries WHERE message_id = ? AND project_id = ?",
                &[Value::BigInt(message_id), Value::BigInt(project)],
            )
            .map_err(error)?;
        if deliveries.len() != 1 || resolve_project(conn, &receipt.agent.project)? != project {
            return Err(error("shared receipt has no matching project delivery"));
        }
        conn.execute_sync(
            "INSERT INTO project_mailbox_receipts(message_id, agent_id, read_ts, ack_ts) VALUES (?, ?, ?, ?) \
             ON CONFLICT(message_id, agent_id) DO UPDATE SET \
             read_ts = COALESCE(project_mailbox_receipts.read_ts, excluded.read_ts), \
             ack_ts = COALESCE(project_mailbox_receipts.ack_ts, excluded.ack_ts)",
            &[Value::BigInt(message_id), Value::BigInt(agent), read, ack],
        )
        .map_err(error)?;
    } else {
        if previous.is_empty() {
            return Err(error("receipt has no matching archived recipient"));
        }
        conn.execute_sync(
            "UPDATE message_recipients SET read_ts = COALESCE(read_ts, ?), ack_ts = COALESCE(ack_ts, ?) \
             WHERE message_id = ? AND agent_id = ?",
            &[read, ack, Value::BigInt(message_id), Value::BigInt(agent)],
        )
        .map_err(error)?;
    }
    Ok(contributes)
}

fn restore_contact(
    conn: &CanonicalDbConn,
    contact: ContactRecord,
    preserve_salvage: bool,
    versions: &mut BTreeMap<(i64, i64), i64>,
) -> DbResult<()> {
    let status = contact.status.trim().to_ascii_lowercase();
    if !matches!(status.as_str(), "pending" | "approved" | "blocked") {
        return Err(error("contact record has an invalid status"));
    }
    let from_project = resolve_project(conn, &contact.from.project)?;
    let to_project = resolve_project(conn, &contact.to.project)?;
    let from = resolve_agent(conn, &contact.from)?;
    let to = resolve_agent(conn, &contact.to)?;
    // All records belong to the one selected database generation. Source
    // AUTOINCREMENT IDs order deleted/recreated links independently of clocks
    // and archive directory iteration. Equal IDs still accept later deltas.
    // Validate every identity above even when this older lifetime is skipped.
    let key = (contact.from.id, contact.to.id);
    if versions
        .get(&key)
        .is_some_and(|version| *version > contact.id)
    {
        return Ok(());
    }
    let preserve_salvage = if preserve_salvage {
        " WHERE NOT EXISTS (SELECT 1 FROM temp.am_recovery_salvaged_contacts s \
         WHERE s.a_project_id = excluded.a_project_id AND s.a_agent_id = excluded.a_agent_id \
         AND s.b_project_id = excluded.b_project_id AND s.b_agent_id = excluded.b_agent_id)"
    } else {
        ""
    };
    conn.execute_sync(
        &format!("INSERT INTO agent_links(a_project_id, a_agent_id, b_project_id, b_agent_id, status, reason, created_ts, updated_ts, expires_ts) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(a_project_id, a_agent_id, b_project_id, b_agent_id) DO UPDATE SET \
         status = excluded.status, reason = excluded.reason, created_ts = excluded.created_ts, \
         updated_ts = excluded.updated_ts, expires_ts = excluded.expires_ts{preserve_salvage}"),
        &[
            Value::BigInt(from_project),
            Value::BigInt(from),
            Value::BigInt(to_project),
            Value::BigInt(to),
            Value::Text(status),
            Value::Text(contact.reason),
            Value::BigInt(contact.created_ts),
            Value::BigInt(contact.updated_ts),
            contact.expires_ts.map_or(Value::Null, Value::BigInt),
        ],
    )
    .map_err(error)?;
    versions.insert(key, contact.id);
    Ok(())
}

#[derive(Default)]
pub(crate) struct PendingStateRestored {
    pub direct_receipts: usize,
    pub shared_receipts: usize,
}

/// Merge pending coordination snapshots after ordinary readable-source rows.
/// Existing live contact decisions win; otherwise a queued decision becomes
/// source authority before the later archive replay. Resolve embedded stable
/// identities because retention may have removed the source rows and numeric
/// IDs may have been remapped. All writes belong to the candidate transaction.
pub(crate) fn restore_pending_state(
    source: &impl SyncQuery,
    candidate: &CanonicalDbConn,
    recovery: &crate::recovery_state::PendingStateRecovery,
) -> DbResult<PendingStateRestored> {
    let mut restored = PendingStateRestored::default();
    let mut contact_versions = BTreeMap::new();
    crate::recovery_state::visit_pending_state(source, recovery, |record| {
        match record {
            RecoveryRecord::Receipt(receipt) => {
                if restore_receipt(candidate, &receipt)? {
                    if receipt.shared {
                        restored.shared_receipts += 1;
                    } else {
                        restored.direct_receipts += 1;
                    }
                }
            }
            RecoveryRecord::Contact(contact) => {
                let from_project = resolve_project(candidate, &contact.from.project)?;
                let to_project = resolve_project(candidate, &contact.to.project)?;
                let from = resolve_agent(candidate, &contact.from)?;
                let to = resolve_agent(candidate, &contact.to)?;
                let existing = candidate
                    .query_sync(
                        "SELECT 1 FROM agent_links WHERE a_project_id = ? AND a_agent_id = ? \
                         AND b_project_id = ? AND b_agent_id = ? LIMIT 1",
                        &[
                            Value::BigInt(from_project),
                            Value::BigInt(from),
                            Value::BigInt(to_project),
                            Value::BigInt(to),
                        ],
                    )
                    .map_err(error)?;
                // Source inspection enforces one pending version per pair.
                // Existing candidate rows therefore came from live salvage.
                if existing.is_empty() {
                    restore_contact(candidate, contact, false, &mut contact_versions)?;
                }
            }
            RecoveryRecord::Product(product) => {
                restore_product(candidate, &product, false)?;
            }
            RecoveryRecord::ProductLink(link) => {
                restore_product_link(candidate, &link, false)?;
            }
            RecoveryRecord::Project(_)
            | RecoveryRecord::Agent(_)
            | RecoveryRecord::ThreadAssignment(_) => {
                return Err(error("unexpected record in coordination recovery outbox"));
            }
        }
        Ok(())
    })?;
    Ok(restored)
}

fn assignment_message_body(record: &ThreadAssignmentRecord, body: String) -> Option<String> {
    if hex::encode(Sha256::digest(body.as_bytes())) == record.message_body_sha256 {
        return Some(body);
    }
    let restored = format!("{}{body}", record.message_body_prefix);
    (hex::encode(Sha256::digest(restored.as_bytes())) == record.message_body_sha256)
        .then_some(restored)
}

fn resolve_assignment_message(
    conn: &CanonicalDbConn,
    project: i64,
    sender: i64,
    record: &ThreadAssignmentRecord,
) -> DbResult<(i64, String, Option<String>)> {
    let params = [
        Value::BigInt(project),
        Value::BigInt(sender),
        Value::BigInt(record.message_created_ts),
        Value::Text(record.message_subject.clone()),
        Value::BigInt(record.message_id),
    ];
    let select = "SELECT id, body_md, thread_id FROM messages \
                  WHERE project_id = ? AND sender_id = ? AND created_ts = ? AND subject = ?";
    let exact = conn
        .query_sync(&format!("{select} AND id = ?"), &params)
        .map_err(error)?;
    if let Some(row) = exact.first()
        && let Some(body) =
            assignment_message_body(record, row.get_named("body_md").map_err(error)?)
    {
        return Ok((
            record.message_id,
            body,
            row.get_named("thread_id").map_err(error)?,
        ));
    }
    // A canonical ID can collide with a different archived generation. Accept
    // one complete matching identity; never assign a move by numeric ID alone.
    // Imported messages can share coarse headers. Check every candidate's
    // body, holding only one page of bodies, until uniqueness is decided.
    let scan = format!("{select} AND id >= ? ORDER BY id LIMIT 4");
    let mut params = params;
    let mut next_id = Some(i64::MIN);
    let mut matched = None;
    while let Some(first_id) = next_id {
        params[4] = Value::BigInt(first_id);
        let rows = conn.query_sync(&scan, &params).map_err(error)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let id = row.get_named::<i64>("id").map_err(error)?;
            next_id = id.checked_add(1);
            if id == record.message_id {
                continue; // The exact-ID lookup already ruled out this body.
            }
            if let Some(body) =
                assignment_message_body(record, row.get_named("body_md").map_err(error)?)
            {
                if matched.is_some() {
                    return Err(error("thread assignment message identity is ambiguous"));
                }
                matched = Some((id, body, row.get_named("thread_id").map_err(error)?));
            }
        }
    }
    matched.ok_or_else(|| {
        error(format!(
            "thread assignment message {} is absent or changed",
            record.message_id
        ))
    })
}

/// Replay a versioned logical overlay after the original messages. Used by
/// both archive-only replay and readable-salvage merge in their transactions.
pub(crate) fn restore_thread_assignment(
    conn: &CanonicalDbConn,
    mut record: ThreadAssignmentRecord,
) -> DbResult<()> {
    let project = resolve_project(conn, &record.message_project)?;
    let sender = resolve_agent(conn, &record.sender)?;
    let sender_project = resolve_project(conn, &record.sender.project)?;
    let (message, body, current_thread) =
        resolve_assignment_message(conn, project, sender, &record)?;
    record.message_id = message;
    record.message_project.id = project;
    record.sender.id = sender;
    record.sender.project.id = sender_project;
    let existing = conn
        .query_sync(
            "SELECT assignment_json FROM message_thread_assignments WHERE message_id = ?",
            &[Value::BigInt(message)],
        )
        .map_err(error)?;
    if let Some(existing) = existing.first() {
        let raw: String = existing.get_named("assignment_json").map_err(error)?;
        let previous = crate::recovery_state::decode_thread_assignment(&raw)?;
        let mut identity = previous.clone();
        identity.thread_id.clone_from(&record.thread_id);
        identity.revision = record.revision;
        let original = previous.original_thread_id.as_deref();
        let normalized_original =
            original.and_then(crate::reconstruct::sanitize_reconstructed_thread_id);
        if identity != record
            || (current_thread.as_deref() != Some(previous.thread_id.as_str())
                && current_thread.as_deref() != original
                && current_thread != normalized_original)
        {
            return Err(error(
                "thread assignment conflicts with recovered message identity or current state",
            ));
        }
        if previous.revision == record.revision && previous.thread_id != record.thread_id {
            return Err(error(
                "same thread assignment revision has conflicting targets",
            ));
        }
        if previous.revision > record.revision {
            record = previous;
        }
    } else {
        let original = record.original_thread_id.as_deref();
        let normalized_original =
            original.and_then(crate::reconstruct::sanitize_reconstructed_thread_id);
        let normalized_target =
            crate::reconstruct::sanitize_reconstructed_thread_id(&record.thread_id);
        if current_thread.as_deref() != original
            && current_thread != normalized_original
            && current_thread.as_deref() != Some(record.thread_id.as_str())
            && current_thread != normalized_target
        {
            return Err(error(
                "thread assignment cannot overwrite an unexplained thread change",
            ));
        }
    }
    crate::recovery_state::store_thread_assignment(conn, &record)?;
    conn.execute_sync(
        "UPDATE messages SET thread_id = ?, body_md = ? WHERE id = ?",
        &[
            Value::Text(record.thread_id),
            Value::Text(body),
            Value::BigInt(message),
        ],
    )
    .map_err(error)?;
    Ok(())
}

/// Apply a validated baseline followed by its latest per-key records. Receipt
/// authority additionally requires an unchanged, completed publication witness
/// around the replay. Missing or invalid witnesses still permit inspection.
/// All writes belong to the candidate's existing transaction: a bad
/// record or a different checkpoint from identity discovery makes the whole
/// candidate ineligible for promotion. Compare explicit absence too, before
/// changing delivery cursor state.
pub(crate) fn restore(
    conn: &CanonicalDbConn,
    storage_root: &Path,
    reset_cursors: bool,
    expected_manifest: Option<&Manifest>,
) -> DbResult<RestoredState> {
    let mut restored = RestoredState::default();
    if !reset_cursors {
        // A readable salvage source is authoritative for its existing contact
        // decisions. Remember those exact keys before replay: archive-only
        // keys must still accept their later incremental records even when a
        // clock moved backwards between approval and block.
        conn.execute_raw(
            "CREATE TEMP TABLE am_recovery_salvaged_contacts AS \
             SELECT a_project_id,a_agent_id,b_project_id,b_agent_id FROM agent_links",
        )
        .map_err(error)?;
    }
    let publication_before = crate::recovery_state::read_revision_witness(storage_root)
        .ok()
        .flatten();
    let mut contact_versions = BTreeMap::new();
    // A baseline row and a later per-key delta (or a republished outbox
    // snapshot of the same row) describe ONE receipt or contact. Count keys,
    // not records, so the reported totals match the restored rows.
    let mut receipt_keys = BTreeSet::new();
    let mut contact_keys = BTreeSet::new();
    let records = crate::recovery_state::visit_records_with_inventory(storage_root, |record| {
        match record {
            RecoveryRecord::Project(project) => {
                let recovered_id = resolve_project(conn, &project)?;
                if reset_cursors && recovered_id != project.id {
                    return Err(error(format!(
                        "checkpoint project {} has recovered numeric id {recovered_id}, expected {}",
                        project.slug, project.id
                    )));
                }
            }
            RecoveryRecord::Agent(agent) => {
                // A checkpoint can name an identity with no receipt/contact
                // references. Verify it too: a missing project or profile
                // must not turn a partial archive into a complete recovery.
                let project_id = resolve_project(conn, &agent.project)?;
                let recovered_id = resolve_agent(conn, &agent)?;
                if reset_cursors && (project_id != agent.project.id || recovered_id != agent.id) {
                    return Err(error(format!(
                        "checkpoint agent {}/{} has recovered numeric identity {project_id}/{recovered_id}, expected {}/{}",
                        agent.project.slug, agent.name, agent.project.id, agent.id
                    )));
                }
            }
            RecoveryRecord::Receipt(receipt) => {
                restore_receipt(conn, &receipt)?;
                receipt_keys.insert((receipt.shared, receipt.message_id, receipt.agent.id));
            }
            RecoveryRecord::Contact(contact) => {
                let key = (contact.from.id, contact.to.id);
                restore_contact(conn, contact, !reset_cursors, &mut contact_versions)?;
                contact_keys.insert(key);
            }
            RecoveryRecord::ThreadAssignment(assignment) => {
                restore_thread_assignment(conn, assignment)?;
            }
            RecoveryRecord::Product(product) => {
                let (_, inserted) = restore_product(conn, &product, reset_cursors)?;
                restored.products += usize::from(inserted);
            }
            RecoveryRecord::ProductLink(link) => {
                let (product_inserted, link_inserted) =
                    restore_product_link(conn, &link, reset_cursors)?;
                restored.products += usize::from(product_inserted);
                restored.product_links += usize::from(link_inserted);
            }
        }
        Ok(())
    })?;
    restored.receipts = receipt_keys.len();
    restored.contacts = contact_keys.len();
    let (manifest, inventory) = records.unzip();
    if manifest.as_ref() != expected_manifest {
        return Err(error(
            "active checkpoint changed between identity discovery and state replay",
        ));
    }
    restored.checkpoint_present = manifest.is_some();
    restored.product_state_complete = manifest
        .as_ref()
        .is_some_and(|manifest| manifest.product_state_complete);
    let publication_after = crate::recovery_state::read_revision_witness(storage_root)
        .ok()
        .flatten();
    restored.checkpoint_complete = manifest.as_ref().is_some_and(|manifest| {
        publication_before.as_ref().is_some_and(|before| {
            before.matches_manifest(manifest) && publication_after.as_ref() == Some(before)
        })
    });
    restored.product_state_complete &= restored.checkpoint_complete;
    if restored.checkpoint_complete
        && !publication_before.as_ref().is_some_and(|before| {
            inventory
                .as_ref()
                .is_some_and(|inventory| before.matches_inventory(inventory))
        })
    {
        return Err(error(
            "incremental recovery records differ from the completed publication",
        ));
    }
    if reset_cursors {
        restored.cursor_reset_floor = reset_archive_cursors(conn, storage_root)?;
    } else {
        conn.execute_raw("DROP TABLE temp.am_recovery_salvaged_contacts")
            .map_err(error)?;
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{InboxDeliveryEventError, inbox_delivery_events_from_conn};

    fn empty_mailbox() -> CanonicalDbConn {
        let conn = CanonicalDbConn::open_memory().unwrap();
        conn.execute_raw(crate::schema::PRAGMA_DB_INIT_BASE_SQL)
            .unwrap();
        conn.execute_raw(&crate::schema::init_schema_sql_base())
            .unwrap();
        for migration in crate::schema::schema_migrations_base() {
            if migration.id.starts_with("v25_")
                || migration.id == "v33_project_scoped_inbox_delivery_events"
                || migration.id.starts_with("v34_")
                || migration.id == "v40_inbox_delivery_cursor_seek"
            {
                conn.execute_raw(&migration.up).unwrap();
            }
        }
        conn
    }

    fn mailbox() -> CanonicalDbConn {
        let conn = empty_mailbox();
        conn.execute_raw(
            "INSERT INTO projects(id, slug, human_key, created_at) VALUES (41, 'project', '/project', 1); \
             INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES \
             (120, 41, 'Alice', 'test', 'test', 1, 1), \
             (121, 41, 'Bob', 'test', 'test', 1, 1), \
             (122, 41, 'Empty', 'test', 'test', 1, 1); \
             INSERT INTO messages(id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (4000, 41, 120, 'first', 'body', 10), (4001, 41, 120, 'second', 'body', 11); \
             INSERT INTO message_recipients(message_id, agent_id, kind) VALUES (4000, 121, 'to'), (4001, 121, 'to');",
        ).unwrap();
        conn
    }

    #[test]
    fn pending_state_salvage_resolves_remapped_receipt_and_contact_identities() {
        let source = mailbox();
        for migration in crate::schema::schema_migrations_base() {
            if migration.id.starts_with("v38_trg_recovery_")
                || migration.id == crate::schema::RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION
                || migration.id == crate::schema::RECOVERY_RECEIPT_LOOKUP_MIGRATION
                || migration.id == crate::schema::RECOVERY_RECEIPT_SKIP_MIGRATION
            {
                for sql in crate::schema::migration_sql_statements(&migration) {
                    source.execute_raw(sql).unwrap();
                }
            }
        }
        source
            .execute_raw(
                "UPDATE message_recipients SET read_ts=111,ack_ts=222 WHERE message_id=4000; \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(4001,41,'to',11); \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) \
             VALUES(4001,121,333,444); \
             INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id, \
             status,reason,created_ts,updated_ts) \
             VALUES(93,41,120,41,121,'blocked','queued decision',10,7)",
            )
            .unwrap();
        let recovery = crate::recovery_state::inspect_pending_state_source(&source).unwrap();
        let candidate = empty_mailbox();
        candidate.execute_raw(
            "INSERT INTO projects(id,slug,human_key,created_at) VALUES(7,'project','/project',1); \
             INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(1120,7,'Alice','test','test',1,1),(1121,7,'Bob','test','test',1,1); \
             INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
             VALUES(6000,7,1120,'first','body',10),(6001,7,1120,'second','body',11), \
                   (7000,7,1121,'first','another recipient',10), \
                   (7001,7,1120,'second','direct only',11); \
             INSERT INTO message_recipients(message_id,agent_id,kind) \
             VALUES(6000,1121,'to'),(6001,1121,'to'),(7000,1120,'to'),(7001,1121,'to'); \
             INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
             VALUES(6001,7,'to',11); BEGIN IMMEDIATE"
        ).unwrap();
        let restored = restore_pending_state(&source, &candidate, &recovery).unwrap();
        assert_eq!((restored.direct_receipts, restored.shared_receipts), (1, 1));
        // Two compatible deliveries remain ambiguous. Identity resolution
        // must fail even if only one candidate already has read timestamps.
        for (extra_delivery, source_id) in [
            (
                "INSERT INTO message_recipients(message_id,agent_id,kind) \
                 VALUES(7000,1121,'to')",
                4000,
            ),
            (
                "INSERT INTO project_mailbox_deliveries(message_id,project_id,kind,delivered_ts) \
                 VALUES(7001,7,'to',11)",
                4001,
            ),
        ] {
            candidate.execute_raw("SAVEPOINT ambiguous").unwrap();
            candidate.execute_raw(extra_delivery).unwrap();
            let Err(ambiguity) = restore_pending_state(&source, &candidate, &recovery) else {
                panic!("multiple compatible deliveries must refuse receipt replay");
            };
            assert!(ambiguity.to_string().contains(&format!(
                "receipt message {source_id} matches multiple archived deliveries"
            )));
            candidate
                .execute_raw("ROLLBACK TO ambiguous; RELEASE ambiguous")
                .unwrap();
        }
        let repeated = restore_pending_state(&source, &candidate, &recovery).unwrap();
        assert_eq!((repeated.direct_receipts, repeated.shared_receipts), (0, 0));
        candidate
            .execute_raw("UPDATE message_recipients SET ack_ts=NULL WHERE message_id=6000")
            .unwrap();
        let filled_direct = restore_pending_state(&source, &candidate, &recovery).unwrap();
        assert_eq!(
            (filled_direct.direct_receipts, filled_direct.shared_receipts),
            (1, 0)
        );
        candidate
            .execute_raw("UPDATE project_mailbox_receipts SET read_ts=NULL WHERE message_id=6001")
            .unwrap();
        let filled_shared = restore_pending_state(&source, &candidate, &recovery).unwrap();
        assert_eq!(
            (filled_shared.direct_receipts, filled_shared.shared_receipts),
            (0, 1)
        );
        candidate.execute_raw("COMMIT").unwrap();
        for (table, message, read, ack) in [
            ("message_recipients", 6000, 111, 222),
            ("project_mailbox_receipts", 6001, 333, 444),
        ] {
            let rows = candidate
                .query_sync(
                    &format!(
                        "SELECT agent_id,read_ts,ack_ts FROM {table} WHERE message_id={message}"
                    ),
                    &[],
                )
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_named::<i64>("agent_id").unwrap(), 1121);
            assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), read);
            assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), ack);
        }
        let rows = candidate
            .query_sync(
                "SELECT a_project_id,a_agent_id,b_project_id,b_agent_id,status FROM agent_links",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("a_project_id").unwrap(), 7);
        assert_eq!(rows[0].get_named::<i64>("a_agent_id").unwrap(), 1120);
        assert_eq!(rows[0].get_named::<i64>("b_project_id").unwrap(), 7);
        assert_eq!(rows[0].get_named::<i64>("b_agent_id").unwrap(), 1121);
        assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
        assert!(
            candidate
                .query_sync("PRAGMA foreign_key_check", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recreated_contact_lifetimes_restore_latest_archived_decision() {
        for newer_baseline in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let source = mailbox();
            let (baseline_id, baseline_status, baseline_time) = if newer_baseline {
                (94, "blocked", 7)
            } else {
                (93, "approved", 100)
            };
            source.execute_raw(&format!(
                "INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id,status,reason,created_ts,updated_ts) \
                 VALUES({baseline_id},41,120,41,121,'{baseline_status}','baseline',1,{baseline_time})"
            )).unwrap();
            let manifest =
                crate::recovery_state::ensure_checkpoint(&source, directory.path()).unwrap();
            crate::recovery_state::persist_contact(&source, directory.path(), 120, 121).unwrap();
            let (later_id, later_status, later_time) = if newer_baseline {
                // Model a delayed historical snapshot for the deleted link.
                // Its old ID must not gain authority from traversal order.
                (93, "approved", 100)
            } else {
                (94, "pending", 20)
            };
            source.execute_raw(&format!(
                "DELETE FROM agent_links; \
                 INSERT INTO agent_links(id,a_project_id,a_agent_id,b_project_id,b_agent_id,status,reason,created_ts,updated_ts) \
                 VALUES({later_id},41,120,41,121,'{later_status}','incremental',2,{later_time})"
            )).unwrap();
            crate::recovery_state::persist_contact(&source, directory.path(), 120, 121).unwrap();
            if !newer_baseline {
                // Updates within the winning lifetime remain ordered by the
                // baseline/incremental protocol, even when the clock rolls back.
                source
                    .execute_raw("UPDATE agent_links SET status='blocked',updated_ts=7 WHERE id=94")
                    .unwrap();
                crate::recovery_state::persist_contact(&source, directory.path(), 120, 121)
                    .unwrap();
            }
            let candidate = mailbox();
            let restored = restore(&candidate, directory.path(), true, Some(&manifest)).unwrap();
            assert!(restored.checkpoint_complete);
            let rows = candidate
                .query_sync("SELECT status,updated_ts FROM agent_links", &[])
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
            assert_eq!(rows[0].get_named::<i64>("updated_ts").unwrap(), 7);
        }
    }

    #[test]
    fn contact_lifetimes_ignore_visit_order_but_validate_every_identity() {
        let project = ProjectIdentity {
            id: 41,
            slug: "project".to_string(),
            human_key: "/project".to_string(),
        };
        let blocked = ContactRecord {
            id: 94,
            from: AgentIdentity {
                id: 120,
                name: "Alice".to_string(),
                project: project.clone(),
            },
            to: AgentIdentity {
                id: 121,
                name: "Bob".to_string(),
                project,
            },
            status: "blocked".to_string(),
            reason: "latest".to_string(),
            created_ts: 2,
            updated_ts: 7,
            expires_ts: None,
        };
        let mut older = blocked.clone();
        older.id = 93;
        older.status = "approved".to_string();
        older.updated_ts = 100;
        // Force both consumer orders independently of filesystem iteration.
        // The newer lifetime wins even though its timestamp moved backwards.
        for records in [[older.clone(), blocked.clone()], [blocked.clone(), older]] {
            let candidate = mailbox();
            let mut versions = BTreeMap::new();
            for record in records {
                restore_contact(&candidate, record, false, &mut versions).unwrap();
            }
            let rows = candidate
                .query_sync("SELECT status,updated_ts FROM agent_links", &[])
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
            assert_eq!(rows[0].get_named::<i64>("updated_ts").unwrap(), 7);
        }

        let candidate = mailbox();
        let mut versions = BTreeMap::new();
        restore_contact(&candidate, blocked.clone(), false, &mut versions).unwrap();
        let mut invalid_older = blocked;
        invalid_older.id = 93;
        invalid_older.from.name = "WrongIdentity".to_string();
        assert!(restore_contact(&candidate, invalid_older, false, &mut versions).is_err());
        let rows = candidate
            .query_sync("SELECT status FROM agent_links", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
    }

    #[test]
    fn issued_cursor_ceiling_is_durable_and_never_moves_backwards() {
        let directory = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for cursor in [100, 90_000, 400, 12_000, 1] {
                let root = directory.path();
                scope.spawn(move || {
                    let started = Instant::now();
                    loop {
                        match record_issued_cursor(root, cursor) {
                            Ok(()) => break,
                            Err(DbError::ResourceBusy(_)) => {
                                assert!(
                                    started.elapsed() < Duration::from_secs(5),
                                    "cursor {cursor} did not publish after contention cleared"
                                );
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(error) => panic!("cursor {cursor} publication failed: {error}"),
                        }
                    }
                });
            }
        });
        let state = JournalDirectory::open(directory.path(), CURSOR_DIRECTORY, false).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(90_000));
        record_issued_cursor(directory.path(), 2).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(90_000));
        assert!(record_issued_cursor(directory.path(), -1).is_err());
    }

    #[test]
    fn polls_share_an_existing_cursor_ceiling_but_cannot_advance_it_under_a_reader() {
        let root = tempfile::tempdir().unwrap();
        record_issued_cursor(root.path(), 500).unwrap();
        let state = JournalDirectory::open(root.path(), CURSOR_DIRECTORY, false).unwrap();
        let reader = state.open_file(CURSOR_LOCK, JournalFileMode::Lock).unwrap();
        fs2::FileExt::lock_shared(&reader).unwrap();
        record_issued_cursor(root.path(), 499).unwrap();
        record_issued_cursor(root.path(), 500).unwrap();
        assert!(matches!(
            record_issued_cursor(root.path(), 501),
            Err(DbError::ResourceBusy(_))
        ));
        assert_eq!(read_ceiling(&state).unwrap(), Some(500));
        drop(reader);
        record_issued_cursor(root.path(), 501).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(501));
    }

    #[test]
    fn cursor_poll_publication_refuses_contention_without_waiting() {
        for (exclusive, cursor) in [(false, 501), (true, 500), (true, 501)] {
            let root = tempfile::tempdir().unwrap();
            record_issued_cursor(root.path(), 500).unwrap();
            let state = JournalDirectory::open(root.path(), CURSOR_DIRECTORY, false).unwrap();
            let before =
                std::fs::read(root.path().join(CURSOR_DIRECTORY).join(CURSOR_FILE)).unwrap();
            let owner = state.open_file(CURSOR_LOCK, JournalFileMode::Lock).unwrap();
            if exclusive {
                owner.lock_exclusive().unwrap();
            } else {
                fs2::FileExt::lock_shared(&owner).unwrap();
            }
            let (send, receive) = std::sync::mpsc::channel();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    send.send(record_issued_cursor(root.path(), cursor))
                        .unwrap();
                });
                // The owner remains locked until a request returns. The old
                // two-second retry loop cannot complete within this budget.
                let result = receive.recv_timeout(Duration::from_secs(1));
                drop(owner);
                worker.join().unwrap();
                result.expect("a contended cursor poll must release its worker immediately")
            });
            let error = result.expect_err("no cursor can be issued through the occupied lock");
            assert!(matches!(error, DbError::ResourceBusy(_)));
            assert_eq!(error.error_code(), "RESOURCE_BUSY");
            assert!(error.is_recoverable());
            assert_eq!(
                std::fs::read(root.path().join(CURSOR_DIRECTORY).join(CURSOR_FILE)).unwrap(),
                before,
                "refused publication must leave the durable ceiling unchanged"
            );
            record_issued_cursor(root.path(), cursor).unwrap();
            assert_eq!(read_ceiling(&state).unwrap(), Some(cursor));
        }
    }

    #[test]
    fn polls_reserve_cursors_ahead_and_renew_the_block_without_refusing_anyone() {
        let root = tempfile::tempdir().unwrap();
        record_polled_cursor(root.path(), 500).unwrap();
        let state = JournalDirectory::open(root.path(), CURSOR_DIRECTORY, false).unwrap();
        let end = 500 + POLLED_CURSOR_HEADROOM;
        assert_eq!(read_ceiling(&state).unwrap(), Some(end));

        // Another poll at work, reading or renewing: every cursor of the block
        // is still served.
        for renewing in [false, true] {
            let other = state.open_file(CURSOR_LOCK, JournalFileMode::Lock).unwrap();
            if renewing {
                other.lock_exclusive().unwrap();
            } else {
                fs2::FileExt::lock_shared(&other).unwrap();
            }
            for cursor in [1, 501, 500 + POLLED_CURSOR_HEADROOM / 2 + 1, end] {
                record_polled_cursor(root.path(), cursor)
                    .unwrap_or_else(|error| panic!("{cursor}, renewing={renewing}: {error}"));
                assert_eq!(read_ceiling(&state).unwrap(), Some(end), "{cursor}");
            }
            assert!(matches!(
                record_polled_cursor(root.path(), end + 1),
                Err(DbError::ResourceBusy(_))
            ));
        }

        // Alone again: the first half changes nothing, the second renews.
        let half = 500 + POLLED_CURSOR_HEADROOM / 2;
        record_polled_cursor(root.path(), half).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(end));
        record_polled_cursor(root.path(), half + 1).unwrap();
        let renewed = half + 1 + POLLED_CURSOR_HEADROOM;
        assert_eq!(read_ceiling(&state).unwrap(), Some(renewed));

        // Recovery starts above everything a poll may have been given.
        let floor = reset_archive_cursors(&mailbox(), root.path())
            .unwrap()
            .unwrap();
        assert!(floor > renewed);
    }

    #[test]
    fn startup_cursor_checkpoint_waits_for_publication_admission() {
        let root = tempfile::tempdir().unwrap();
        record_issued_cursor(root.path(), 500).unwrap();
        let state = JournalDirectory::open(root.path(), CURSOR_DIRECTORY, false).unwrap();
        let owner = state.open_file(CURSOR_LOCK, JournalFileMode::Lock).unwrap();
        owner.lock_exclusive().unwrap();
        let (started_send, started_receive) = std::sync::mpsc::channel();
        let (result_send, result_receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let source = empty_mailbox();
                source
                    .execute_raw(
                        "INSERT INTO sqlite_sequence(name,seq) VALUES('inbox_delivery_events',501)",
                    )
                    .unwrap();
                started_send.send(()).unwrap();
                result_send
                    .send(checkpoint_cursor(&source, root.path()))
                    .unwrap();
            });
            let started = started_receive.recv_timeout(Duration::from_secs(5));
            let before_release = result_receive.recv_timeout(Duration::from_millis(50));
            drop(owner);
            worker.join().unwrap();
            started.expect("checkpoint worker started");
            assert!(
                matches!(
                    before_release,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ),
                "startup checkpoint must retain its bounded wait for the publisher"
            );
            result_receive
                .recv_timeout(Duration::from_secs(1))
                .expect("checkpoint finished after admission")
                .expect("checkpoint publication succeeded");
        });
        assert_eq!(read_ceiling(&state).unwrap(), Some(501));
    }

    #[test]
    fn healthy_empty_checkpoint_publishes_explicit_zero_cursor_witness() {
        let directory = tempfile::tempdir().unwrap();
        let source = empty_mailbox();
        record_issued_cursor(directory.path(), 0).unwrap();
        assert!(!directory.path().join(CURSOR_DIRECTORY).exists());

        checkpoint_cursor(&source, directory.path()).unwrap();
        let state = JournalDirectory::open(directory.path(), CURSOR_DIRECTORY, false).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(0));
        let candidate = empty_mailbox();
        assert_eq!(
            reset_archive_cursors(&candidate, directory.path()).unwrap(),
            Some(1),
            "an explicit zero witness permits a safe recovery reset"
        );

        record_issued_cursor(directory.path(), 70_000).unwrap();
        checkpoint_cursor(&source, directory.path()).unwrap();
        assert_eq!(
            read_ceiling(&state).unwrap(),
            Some(70_000),
            "a healthy empty source must not lower a prior issued ceiling"
        );
    }

    #[test]
    fn complete_checkpoint_without_cursor_witness_requires_explicit_recovery_acceptance() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        let project = root.join("projects/project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("project.json"),
            r#"{"id":41,"slug":"project","human_key":"/project","created_at":1}"#,
        )
        .unwrap();
        let source = directory.path().join("healthy.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        let witness = root.join(CURSOR_DIRECTORY).join(CURSOR_FILE);
        assert!(!witness.exists());

        let unprotected = directory.path().join("without-witness.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&unprotected, &root).unwrap();
        assert!(stats.recovery_checkpoint_present);
        assert!(stats.has_receipt_state());
        assert_eq!(stats.delivery_cursor_reset_floor, None);
        let refusal = stats
            .require_recovery_state()
            .expect_err("a receipt checkpoint cannot establish a missing cursor ceiling");
        assert!(refusal.to_string().contains("cursor"), "{refusal}");
        assert!(
            !witness.exists(),
            "recovery must not invent a zero ceiling to authorize its own promotion"
        );

        checkpoint_cursor(&conn, &root).unwrap();
        let cursor_journal = JournalDirectory::open(&root, CURSOR_DIRECTORY, false).unwrap();
        assert_eq!(read_ceiling(&cursor_journal).unwrap(), Some(0));
        let protected = directory.path().join("with-witness.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&protected, &root).unwrap();
        assert!(stats.recovery_checkpoint_present);
        assert!(stats.has_receipt_state());
        assert_eq!(stats.delivery_cursor_reset_floor, Some(1));
        stats
            .require_recovery_state()
            .expect("healthy zero witness makes the checkpoint recovery admissible");
    }

    #[test]
    fn archive_checkpoint_requires_recorded_numeric_identities_without_salvage() {
        let directory = tempfile::tempdir().unwrap();
        let source = mailbox();
        let manifest = crate::recovery_state::ensure_checkpoint(&source, directory.path()).unwrap();

        for remap_project in [false, true] {
            let candidate = empty_mailbox();
            let project_id = if remap_project { 141 } else { 41 };
            candidate
                .execute_sync(
                    "INSERT INTO projects(id,slug,human_key,created_at) VALUES(?,'project','/project',1)",
                    &[Value::BigInt(project_id)],
                )
                .unwrap();
            for (id, name) in [(220, "Alice"), (221, "Bob"), (222, "Empty")] {
                candidate
                    .execute_sync(
                        "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                         VALUES(?,?,?,'test','test',1,1)",
                        &[
                            Value::BigInt(id),
                            Value::BigInt(project_id),
                            Value::Text(name.to_string()),
                        ],
                    )
                    .unwrap();
            }
            let refusal = restore(&candidate, directory.path(), true, Some(&manifest))
                .expect_err("archive recovery cannot renumber checkpoint identities");
            let expected = if remap_project {
                "checkpoint project"
            } else {
                "checkpoint agent"
            };
            assert!(refusal.to_string().contains(expected), "{refusal}");
            assert!(refusal.to_string().contains("numeric"), "{refusal}");

            assert!(
                restore(&candidate, directory.path(), false, Some(&manifest))
                    .expect("readable salvage may retain its verified stable-identity remapping")
                    .checkpoint_present
            );
        }
    }

    #[test]
    fn archive_reset_expires_old_tail_and_empty_inbox_without_reusing_sequences() {
        let directory = tempfile::tempdir().unwrap();
        let conn = mailbox();
        record_issued_cursor(directory.path(), 90_000).unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        let floor = reset_archive_cursors(&conn, directory.path())
            .unwrap()
            .unwrap();
        conn.execute_raw("COMMIT").unwrap();
        assert_eq!(floor, 90_001);

        for agent in [121, 122] {
            for old in [0, 1, 89_999, 90_000] {
                assert!(matches!(
                    inbox_delivery_events_from_conn(&conn, 41, agent, Some(old), 20),
                    Err(InboxDeliveryEventError::CursorExpired {
                        oldest_available: 90_002,
                        ..
                    })
                ));
            }
        }
        let page = inbox_delivery_events_from_conn(&conn, 41, 121, Some(floor), 20).unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| (event.seq, event.message_id))
                .collect::<Vec<_>>(),
            vec![(90_002, 4000), (90_003, 4001)]
        );
        let empty = inbox_delivery_events_from_conn(&conn, 41, 122, Some(floor), 20).unwrap();
        assert_eq!(empty.events, [] as [crate::sync::InboxDeliveryEvent; 0]);
        assert_eq!(empty.tail_cursor, floor);
        conn.execute_raw(
            "INSERT INTO messages(id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES (4002, 41, 120, 'after recovery', 'body', 12); \
             INSERT INTO message_recipients(message_id, agent_id, kind) VALUES (4002, 121, 'to');",
        )
        .unwrap();
        let next =
            inbox_delivery_events_from_conn(&conn, 41, 121, Some(page.next_cursor), 20).unwrap();
        assert_eq!(next.events.len(), 1);
        assert_eq!(
            (next.events[0].seq, next.events[0].message_id),
            (90_004, 4002)
        );

        // A second archive-only recovery must also expire cursors issued from
        // the first recovered generation.
        record_issued_cursor(directory.path(), next.tail_cursor).unwrap();
        let again = mailbox();
        let again_floor = reset_archive_cursors(&again, directory.path())
            .unwrap()
            .unwrap();
        assert!(again_floor > next.tail_cursor);
        assert!(matches!(
            inbox_delivery_events_from_conn(&again, 41, 121, Some(next.tail_cursor), 20),
            Err(InboxDeliveryEventError::CursorExpired { .. })
        ));
    }

    #[test]
    fn checkpoint_includes_allocator_holes_and_completely_pruned_history() {
        let directory = tempfile::tempdir().unwrap();
        let conn = mailbox();
        conn.execute_raw(
            "UPDATE sqlite_sequence SET seq = 70000 WHERE name = 'inbox_delivery_events'; \
             DELETE FROM inbox_delivery_events;",
        )
        .unwrap();
        checkpoint_cursor(&conn, directory.path()).unwrap();
        let state = JournalDirectory::open(directory.path(), CURSOR_DIRECTORY, false).unwrap();
        assert_eq!(read_ceiling(&state).unwrap(), Some(70_000));
    }

    #[test]
    fn corrupt_and_exhausted_cursor_metadata_refuse_reconstruction() {
        let directory = tempfile::tempdir().unwrap();
        record_issued_cursor(directory.path(), i64::MAX).unwrap();
        let conn = mailbox();
        assert!(
            reset_archive_cursors(&conn, directory.path())
                .unwrap_err()
                .to_string()
                .contains("exhausted")
        );
        let page = inbox_delivery_events_from_conn(&conn, 41, 121, None, 20).unwrap();
        assert_eq!(page.tail_cursor, 2);
        std::fs::write(
            directory.path().join(CURSOR_DIRECTORY).join(CURSOR_FILE),
            b"{partial",
        )
        .unwrap();
        assert!(record_issued_cursor(directory.path(), 3).is_err());
        assert!(reset_archive_cursors(&conn, directory.path()).is_err());
        assert_eq!(
            inbox_delivery_events_from_conn(&conn, 41, 121, None, 20)
                .unwrap()
                .tail_cursor,
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn cursor_publication_refuses_symlink_and_preserves_target() {
        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().join("operator-evidence");
        std::fs::write(&outside, b"keep me").unwrap();
        let state = directory.path().join(CURSOR_DIRECTORY);
        std::fs::create_dir(&state).unwrap();
        std::os::unix::fs::symlink(&outside, state.join(CURSOR_FILE)).unwrap();
        assert!(record_issued_cursor(directory.path(), 123).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep me");
    }

    fn archive(root: &Path) {
        let project = root.join("projects/project");
        let messages = project.join("messages/2026/11");
        std::fs::create_dir_all(&messages).unwrap();
        std::fs::write(
            project.join("project.json"),
            r#"{"id":41,"slug":"project","human_key":"/project","created_at":1}"#,
        )
        .unwrap();
        for (id, name) in [(120, "Alice"), (121, "Bob")] {
            let agent = project.join("agents").join(name);
            std::fs::create_dir_all(&agent).unwrap();
            std::fs::write(
                agent.join("profile.json"),
                serde_json::json!({
                    "id":id, "project_id":41, "name":name, "program":"test", "model":"test",
                    "inception_ts":"2026-01-01T00:00:00Z", "last_active_ts":"2026-01-01T00:00:00Z"
                })
                .to_string(),
            )
            .unwrap();
        }
        for (id, to) in [(4000, "Bob"), (4001, "project:project")] {
            let metadata = serde_json::json!({
                "id":id, "from":"Alice", "to":[to], "cc":[], "bcc":[],
                "subject":format!("message {id}"), "importance":"normal", "ack_required":true,
                "created_ts":"2026-11-20T00:00:00Z", "attachments":[]
            });
            std::fs::write(
                messages.join(format!("message-{id}.md")),
                format!("---json\n{metadata}\n---\nbody\n"),
            )
            .unwrap();
        }
    }

    #[test]
    fn archive_recovery_refuses_missing_unreferenced_checkpoint_identity() {
        for missing_project in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("archive");
            archive(&root);
            let source = directory.path().join("original.sqlite3");
            crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
            let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
            if missing_project {
                conn.execute_raw(
                    "INSERT INTO projects(id,slug,human_key,created_at) \
                     VALUES(77,'checkpoint-only','/checkpoint-only',1)",
                )
                .unwrap();
            } else {
                conn.execute_raw(
                    "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
                     VALUES(190,41,'CheckpointOnly','test','test',1,1)",
                )
                .unwrap();
            }
            checkpoint_cursor(&conn, &root).unwrap();
            crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
            drop(conn);
            let source_before = std::fs::read(&source).unwrap();
            let rebuilt = directory.path().join("rebuilt.sqlite3");
            let refusal = crate::reconstruct::reconstruct_from_archive(&rebuilt, &root).expect_err(
                "every checkpoint identity must exist even without receipts or contacts",
            );
            let expected = if missing_project {
                "missing project checkpoint-only"
            } else {
                "missing or ambiguous agent project/CheckpointOnly"
            };
            assert!(refusal.to_string().contains(expected), "{refusal}");
            assert_eq!(std::fs::read(&source).unwrap(), source_before);
        }
    }

    /// One lost profile used to make the whole archive unrecoverable: mail that
    /// named the agent created it under a new number, which the checkpoint then
    /// refused, with or without `--allow-state-loss`.
    #[test]
    fn a_lost_profile_keeps_its_agents_number_and_needs_explicit_acceptance() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        checkpoint_cursor(&conn, &root).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        drop(conn);

        let profile = root.join("projects/project/agents/Bob/profile.json");
        let aside = directory.path().join("lost-profile.json");
        for (case, contents) in [
            ("complete", None),
            ("missing", Some(None)),
            ("damaged", Some(Some("{\"name\":\"Bo"))),
        ] {
            if let Some(replacement) = contents {
                std::fs::copy(&profile, &aside).unwrap();
                std::fs::remove_file(&profile).unwrap();
                if let Some(replacement) = replacement {
                    std::fs::write(&profile, replacement).unwrap();
                }
            }
            let rebuilt = directory.path().join(format!("{case}.sqlite3"));
            let stats = crate::reconstruct::reconstruct_from_archive(&rebuilt, &root)
                .unwrap_or_else(|error| panic!("{case}: the archive must stay readable: {error}"));
            let conn = CanonicalDbConn::open_file(rebuilt.to_str().unwrap()).unwrap();
            let bob = conn
                .query_sync(
                    "SELECT a.id, a.program FROM agents a \
                     JOIN message_recipients r ON r.agent_id = a.id \
                     WHERE a.name = 'Bob' AND r.message_id = 4000",
                    &[],
                )
                .unwrap();
            assert_eq!(bob.len(), 1, "{case}");
            assert_eq!(bob[0].get_named::<i64>("id").unwrap(), 121, "{case}");
            let program = bob[0].get_named::<String>("program").unwrap();
            if contents.is_none() {
                assert_eq!(program, "test");
                assert_eq!(stats.recorded_agents_without_profile, 0);
                stats
                    .require_recovery_state()
                    .expect("a complete archive recovers by itself");
                continue;
            }
            assert_eq!(program, "unknown", "{case}");
            assert_eq!(stats.recorded_agents_without_profile, 1, "{case}");
            let refusal = stats
                .require_recovery_state()
                .expect_err("lost settings need an operator's acceptance")
                .to_string();
            assert!(refusal.contains("archived profile is missing"), "{refusal}");
            assert!(refusal.contains("--allow-state-loss"), "{refusal}");
            std::fs::copy(&aside, &profile).unwrap();
        }
    }

    #[test]
    fn archive_checkpoint_cannot_authorize_skipped_unread_message() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        let manifest = crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        assert_eq!(
            manifest.receipts, 0,
            "the skipped message has no receipt reference"
        );
        record_issued_cursor(&root, 70_000).unwrap();
        drop(conn);
        let source_before = std::fs::read(&source).unwrap();
        let checkpoint_paths = [
            root.join(CURSOR_DIRECTORY).join("active.json"),
            root.join(CURSOR_DIRECTORY)
                .join(format!("g{}", manifest.generation))
                .join("baseline.jsonl"),
            root.join(CURSOR_DIRECTORY).join(CURSOR_FILE),
        ];
        let checkpoint_before = checkpoint_paths
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect::<Vec<_>>();
        let damaged_message = root.join("projects/project/messages/2026/11/message-4000.md");
        std::fs::write(&damaged_message, b"unread message with damaged envelope").unwrap();
        let damaged_before = std::fs::read(&damaged_message).unwrap();

        let rebuilt = directory.path().join("rebuilt.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&rebuilt, &root)
            .expect("raw inspection still materializes the recoverable message");
        assert_eq!(stats.messages, 1);
        assert_eq!(stats.parse_errors, 1);
        assert!(stats.recovery_checkpoint_present);
        assert!(stats.delivery_cursor_reset_floor.is_some());
        assert!(!stats.has_receipt_state());
        let refusal = stats
            .require_recovery_state()
            .expect_err("a checkpoint cannot excuse known archive message loss");
        assert!(refusal.to_string().contains("parse failures"), "{refusal}");
        assert_eq!(std::fs::read(&source).unwrap(), source_before);
        assert_eq!(std::fs::read(&damaged_message).unwrap(), damaged_before);
        assert_eq!(
            checkpoint_paths
                .iter()
                .map(|path| std::fs::read(path).unwrap())
                .collect::<Vec<_>>(),
            checkpoint_before,
            "inspection must not modify the recovery authority"
        );
    }

    fn reconstructed_receipt_state(path: &Path) -> (i64, Option<i64>, Option<i64>) {
        let conn = CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT (SELECT COUNT(*) FROM messages) AS messages, \
                 (SELECT ack_ts FROM message_recipients WHERE message_id=4000 AND agent_id=121) AS direct_ack, \
                 (SELECT ack_ts FROM project_mailbox_receipts WHERE message_id=4001 AND agent_id=121) AS shared_ack",
                &[],
            )
            .unwrap();
        (
            rows[0].get_named("messages").unwrap(),
            rows[0].get_named("direct_ack").unwrap(),
            rows[0].get_named("shared_ack").unwrap(),
        )
    }

    #[test]
    fn interrupted_receipt_publication_keeps_history_without_granting_receipt_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        record_issued_cursor(&root, 70_000).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts=100,ack_ts=200 WHERE message_id=4000 AND agent_id=121; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES(4001,121,300,400);",
        )
        .unwrap();

        // The real direct SELECT and durable write succeed first. Only the
        // following shared SELECT sees this connection-local broken view;
        // both committed receipt rows remain intact in the main database.
        conn.execute_raw(
            "CREATE TEMP VIEW project_mailbox_receipts AS SELECT * FROM gh406_unavailable_receipts",
        )
        .unwrap();
        let failure = crate::recovery_state::persist_receipts(&conn, &root, 121, &[4000, 4001])
            .expect_err("shared receipt publication must fail after the direct write");
        assert!(
            failure.to_string().contains("gh406_unavailable_receipts"),
            "{failure}"
        );
        assert_eq!(
            reconstructed_receipt_state(&source),
            (2, Some(200), Some(400))
        );
        assert!(
            crate::recovery_state::read_revision_witness(&root)
                .unwrap()
                .is_none()
        );
        let revision_path = root.join(CURSOR_DIRECTORY).join("read-revision.json");
        let pending_revision = std::fs::read(&revision_path).unwrap();

        let inspection = directory.path().join("incomplete.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&inspection, &root)
            .expect("an interrupted publication must still permit history inspection");
        assert_eq!(stats.messages, 2);
        assert!(stats.recovery_checkpoint_present);
        assert!(!stats.recovery_checkpoint_complete);
        assert!(!stats.has_receipt_state());
        assert!(stats.requires_lossy_recovery());
        assert!(stats.require_recovery_state().is_err());
        assert_eq!(
            reconstructed_receipt_state(&inspection),
            (2, Some(200), None),
            "the direct ACK was published; the committed shared ACK was not"
        );
        assert_eq!(std::fs::read(&revision_path).unwrap(), pending_revision);

        conn.execute_raw("DROP VIEW temp.project_mailbox_receipts")
            .unwrap();
        crate::recovery_state::persist_receipts(&conn, &root, 121, &[4000, 4001]).unwrap();
        let complete = directory.path().join("complete.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&complete, &root).unwrap();
        assert!(stats.recovery_checkpoint_present);
        assert!(stats.recovery_checkpoint_complete);
        assert!(stats.has_receipt_state());
        stats
            .require_recovery_state()
            .expect("successful retry restores receipt and promotion authority");
        assert_eq!(
            reconstructed_receipt_state(&complete),
            (2, Some(200), Some(400))
        );
    }

    #[test]
    fn missing_or_malformed_publication_witness_preserves_inspection_without_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        record_issued_cursor(&root, 70_000).unwrap();
        let revision = root.join(CURSOR_DIRECTORY).join("read-revision.json");
        let complete_revision = std::fs::read(&revision).unwrap();

        for (label, malformed) in [("missing", false), ("malformed", true)] {
            std::fs::rename(
                &revision,
                directory.path().join(format!("{label}-revision.json")),
            )
            .unwrap();
            if malformed {
                std::fs::write(&revision, b"{partial").unwrap();
            }
            let candidate = directory.path().join(format!("{label}.sqlite3"));
            let stats = crate::reconstruct::reconstruct_from_archive(&candidate, &root)
                .expect("invalid publication evidence must not block valid historical messages");
            assert_eq!(stats.messages, 2);
            assert!(stats.recovery_checkpoint_present);
            assert!(!stats.recovery_checkpoint_complete);
            assert!(!stats.has_receipt_state());
            assert!(stats.require_recovery_state().is_err());
            assert_eq!(reconstructed_receipt_state(&candidate), (2, None, None));
            std::fs::write(&revision, &complete_revision).unwrap();
        }
    }

    #[test]
    fn sealed_archive_rejects_missing_and_stale_receipts_and_contact_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts=100 WHERE message_id=4000 AND agent_id=121; \
             INSERT INTO agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id,status,reason,created_ts,updated_ts) \
             VALUES(41,120,41,121,'approved','initial',10,20);",
        )
        .unwrap();
        let manifest = crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        record_issued_cursor(&root, 70_000).unwrap();
        crate::recovery_state::persist_receipts(&conn, &root, 121, &[4000]).unwrap();
        crate::recovery_state::persist_contact(&conn, &root, 120, 121).unwrap();
        let generation = root
            .join(CURSOR_DIRECTORY)
            .join(format!("g{}", manifest.generation));
        let record_path = |prefix: &str| {
            std::fs::read_dir(&generation)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(prefix)
                })
                .unwrap()
        };
        let direct_path = record_path("receipt-");
        let contact_path = record_path("contact-");
        let stale_direct = std::fs::read(&direct_path).unwrap();
        let stale_contact = std::fs::read(&contact_path).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts=200 WHERE message_id=4000 AND agent_id=121; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES(4001,121,300,400); \
             UPDATE agent_links SET status='blocked',reason='latest block',updated_ts=15;",
        )
        .unwrap();
        crate::recovery_state::persist_receipts(&conn, &root, 121, &[4000, 4001]).unwrap();
        crate::recovery_state::persist_contact(&conn, &root, 120, 121).unwrap();
        let shared_path = std::fs::read_dir(&generation)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path != &direct_path
                    && path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("receipt-")
            })
            .unwrap();
        let revision_path = root.join(CURSOR_DIRECTORY).join("read-revision.json");
        let complete_revision = std::fs::read(&revision_path).unwrap();
        drop(conn);
        std::fs::rename(&source, directory.path().join("quarantined.sqlite3")).unwrap();

        let complete = directory.path().join("complete.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&complete, &root).unwrap();
        stats.require_recovery_state().unwrap();
        assert!(stats.has_receipt_state());
        assert_eq!(
            reconstructed_receipt_state(&complete),
            (2, Some(200), Some(400))
        );
        let probe = CanonicalDbConn::open_file(complete.to_str().unwrap()).unwrap();
        let contacts = probe
            .query_sync(
                "SELECT status FROM agent_links WHERE a_agent_id=120 AND b_agent_id=121",
                &[],
            )
            .unwrap();
        assert_eq!(
            contacts[0].get_named::<String>("status").unwrap(),
            "blocked"
        );
        drop(probe);

        for (label, path, stale) in [
            ("missing-direct", &direct_path, None),
            ("missing-shared", &shared_path, None),
            ("missing-block", &contact_path, None),
            ("stale-direct", &direct_path, Some(stale_direct.as_slice())),
            (
                "stale-approval",
                &contact_path,
                Some(stale_contact.as_slice()),
            ),
        ] {
            let current = std::fs::read(path).unwrap();
            std::fs::rename(
                path,
                directory.path().join(format!("{label}-preserved.json")),
            )
            .unwrap();
            if let Some(bytes) = stale {
                std::fs::write(path, bytes).unwrap();
            }
            let candidate = directory.path().join(format!("{label}.sqlite3"));
            let failure = crate::reconstruct::reconstruct_from_archive(&candidate, &root)
                .expect_err("a surviving completed witness cannot authorize a damaged record set");
            assert!(
                failure
                    .to_string()
                    .contains("record count or contents differ"),
                "{label}: {failure}"
            );
            assert_eq!(
                std::fs::read(&revision_path).unwrap(),
                complete_revision,
                "read-only reconstruction preserves the original completed evidence",
            );
            std::fs::write(path, current).unwrap();
        }

        // Version 1 has no inventory evidence. Its valid history is still
        // inspectable, but it cannot authorize receipt filters or promotion.
        let mut legacy: serde_json::Value = serde_json::from_slice(&complete_revision).unwrap();
        let fields = legacy.as_object_mut().unwrap();
        fields.insert("schema_version".to_string(), serde_json::json!(1));
        fields.remove("inventory");
        fields.remove("pending_record");
        std::fs::write(&revision_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let legacy_candidate = directory.path().join("legacy.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&legacy_candidate, &root).unwrap();
        assert_eq!(
            reconstructed_receipt_state(&legacy_candidate),
            (2, Some(200), Some(400))
        );
        assert!(stats.recovery_checkpoint_present);
        assert!(!stats.recovery_checkpoint_complete);
        assert!(!stats.has_receipt_state());
        assert!(stats.require_recovery_state().is_err());
        std::fs::write(&revision_path, complete_revision).unwrap();
        let restored = directory.path().join("restored.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&restored, &root)
            .unwrap()
            .require_recovery_state()
            .unwrap();
    }

    #[test]
    fn archive_only_rebuild_replays_thread_moves_without_rewriting_original_messages() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let message_file = root.join("projects/project/messages/2026/11/message-4000.md");
        let original = std::fs::read(&message_file).unwrap();
        let source = directory.path().join("source.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        record_issued_cursor(&root, 70_000).unwrap();
        for (old, target) in [(None, "review"), (Some("review"), "review:phase 2")] {
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            crate::recovery_state::record_thread_assignment(&conn, 4000, old, target).unwrap();
            conn.execute_sync(
                "UPDATE messages SET thread_id = ? WHERE id = 4000",
                &[Value::Text(target.into())],
            )
            .unwrap();
            conn.execute_raw("COMMIT").unwrap();
            crate::recovery_state::persist_thread_assignment(&conn, &root, 4000).unwrap();
        }
        drop(conn);
        std::fs::rename(&source, directory.path().join("quarantined.sqlite3")).unwrap();
        let rebuilt = directory.path().join("rebuilt.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive(&rebuilt, &root).unwrap();
        stats.require_recovery_state().unwrap();
        let conn = CanonicalDbConn::open_file(rebuilt.to_str().unwrap()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT m.thread_id, t.assignment_json FROM messages m \
             JOIN message_thread_assignments t ON t.message_id = m.id WHERE m.id = 4000",
                &[],
            )
            .unwrap();
        assert_eq!(
            rows[0].get_named::<String>("thread_id").unwrap(),
            "review:phase 2"
        );
        let assignment = crate::recovery_state::decode_thread_assignment(
            &rows[0].get_named::<String>("assignment_json").unwrap(),
        )
        .unwrap();
        assert_eq!(assignment.original_thread_id, None);
        assert_eq!(assignment.revision, 2);
        assert_eq!(std::fs::read(&message_file).unwrap(), original);
        let next = crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        assert_eq!(next.thread_assignments, 1);
    }

    #[test]
    fn readable_salvage_preserves_a_newer_thread_assignment_than_the_archive() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("source.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        crate::recovery_state::ensure_checkpoint(&conn, &root).unwrap();
        record_issued_cursor(&root, 70_000).unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        crate::recovery_state::record_thread_assignment(&conn, 4000, None, "published").unwrap();
        conn.execute_raw("UPDATE messages SET thread_id = 'published' WHERE id = 4000; COMMIT")
            .unwrap();
        crate::recovery_state::persist_thread_assignment(&conn, &root, 4000).unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        crate::recovery_state::record_thread_assignment(
            &conn,
            4000,
            Some("published"),
            "newer-committed",
        )
        .unwrap();
        conn.execute_raw(
            "UPDATE messages SET thread_id = 'newer-committed' WHERE id = 4000; COMMIT",
        )
        .unwrap();
        drop(conn);

        let rebuilt = directory.path().join("rebuilt.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive_with_private_salvage(
            &rebuilt, &root, &source,
        )
        .unwrap();
        stats.require_recovery_state().unwrap();
        let conn = CanonicalDbConn::open_file(rebuilt.to_str().unwrap()).unwrap();
        let rows = conn
            .query_sync("SELECT thread_id FROM messages WHERE id = 4000", &[])
            .unwrap();
        assert_eq!(
            rows[0].get_named::<String>("thread_id").unwrap(),
            "newer-committed"
        );
    }

    #[test]
    fn thread_assignment_replay_restores_proven_body_prefix_and_refuses_reused_identity() {
        let source = mailbox();
        source
            .execute_raw(
                "UPDATE messages SET body_md = char(10) || char(13) || 'body' WHERE id = 4000",
            )
            .unwrap();
        source.execute_raw("BEGIN IMMEDIATE").unwrap();
        crate::recovery_state::record_thread_assignment(&source, 4000, None, "destination")
            .unwrap();
        source
            .execute_raw("UPDATE messages SET thread_id = 'destination' WHERE id = 4000; COMMIT")
            .unwrap();
        let rows = source
            .query_sync(
                "SELECT assignment_json FROM message_thread_assignments WHERE message_id = 4000",
                &[],
            )
            .unwrap();
        let assignment = crate::recovery_state::decode_thread_assignment(
            &rows[0].get_named::<String>("assignment_json").unwrap(),
        )
        .unwrap();
        let target = mailbox();
        restore_thread_assignment(&target, assignment.clone()).unwrap();
        let rows = target
            .query_sync(
                "SELECT thread_id, body_md FROM messages WHERE id = 4000",
                &[],
            )
            .unwrap();
        assert_eq!(
            rows[0].get_named::<String>("thread_id").unwrap(),
            "destination"
        );
        assert_eq!(rows[0].get_named::<String>("body_md").unwrap(), "\n\rbody");
        let remapped = mailbox();
        remapped
            .execute_raw("UPDATE messages SET body_md = 'unrelated generation' WHERE id = 4000")
            .unwrap();
        for (id, body) in [
            (4100, "first unrelated body"),
            (4200, "second unrelated body"),
            (4300, "third unrelated body"),
            (5000, "body"),
            (i64::MAX, "body"),
        ] {
            remapped
                .execute_sync(
                    "INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts) \
                     SELECT ?,project_id,sender_id,subject,?,created_ts FROM messages WHERE id = 4000",
                    &[Value::BigInt(id), Value::Text(body.to_string())],
                )
                .unwrap();
        }
        let ambiguity = restore_thread_assignment(&remapped, assignment.clone()).unwrap_err();
        assert!(ambiguity.to_string().contains("identity is ambiguous"));
        assert!(
            remapped
                .query_sync("SELECT message_id FROM message_thread_assignments", &[])
                .unwrap()
                .is_empty()
        );
        remapped
            .execute_sync(
                "UPDATE messages SET body_md = 'different final body' WHERE id = ?",
                &[Value::BigInt(i64::MAX)],
            )
            .unwrap();
        restore_thread_assignment(&remapped, assignment.clone()).unwrap();
        let rows = remapped
            .query_sync(
                "SELECT id,thread_id FROM messages WHERE id IN (4000,5000) ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(
            rows[0].get_named::<Option<String>>("thread_id").unwrap(),
            None
        );
        assert_eq!(
            rows[1].get_named::<String>("thread_id").unwrap(),
            "destination"
        );
        let ledger = remapped
            .query_sync("SELECT message_id FROM message_thread_assignments", &[])
            .unwrap();
        assert_eq!(ledger[0].get_named::<i64>("message_id").unwrap(), 5000);
        let mismatched = mailbox();
        mismatched
            .execute_raw("UPDATE messages SET body_md = 'unrelated message' WHERE id = 4000")
            .unwrap();
        assert!(restore_thread_assignment(&mismatched, assignment).is_err());
        assert!(
            mismatched
                .query_sync("SELECT message_id FROM message_thread_assignments", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn archive_only_rebuild_restores_checkpoint_and_later_receipts_and_contact_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts=100 WHERE message_id=4000 AND agent_id=121; \
             INSERT INTO agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id,status,reason,created_ts,updated_ts) \
             VALUES(41,120,41,121,'approved','initial',10,20);",
        ).unwrap();
        crate::recovery_state::checkpoint_all(&conn, &root).unwrap();
        record_issued_cursor(&root, 70000).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts=200 WHERE message_id=4000 AND agent_id=121; \
             INSERT INTO project_mailbox_receipts(message_id,agent_id,read_ts,ack_ts) VALUES(4001,121,300,400); \
             UPDATE agent_links SET status='blocked',reason='latest block',updated_ts=15;",
        ).unwrap();
        crate::recovery_state::persist_receipts(&conn, &root, 121, &[4000, 4001]).unwrap();
        crate::recovery_state::persist_contact(&conn, &root, 120, 121).unwrap();
        drop(conn);
        // No salvage path is supplied. Move the old file out of the way to
        // make the only recovery authority the archive and its state records.
        std::fs::rename(&source, directory.path().join("quarantined.sqlite3")).unwrap();
        let rebuilt = directory.path().join("rebuilt.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&rebuilt, &root).unwrap();
        let conn = CanonicalDbConn::open_file(rebuilt.to_str().unwrap()).unwrap();
        let direct = conn.query_sync("SELECT read_ts,ack_ts FROM message_recipients WHERE message_id=4000 AND agent_id=121", &[]).unwrap();
        assert_eq!(direct[0].get_named::<i64>("read_ts").unwrap(), 100);
        assert_eq!(direct[0].get_named::<i64>("ack_ts").unwrap(), 200);
        let shared = conn.query_sync("SELECT read_ts,ack_ts FROM project_mailbox_receipts WHERE message_id=4001 AND agent_id=121", &[]).unwrap();
        assert_eq!(shared[0].get_named::<i64>("read_ts").unwrap(), 300);
        assert_eq!(shared[0].get_named::<i64>("ack_ts").unwrap(), 400);
        let inbox = conn
            .query_sync(
                "SELECT total_count,unread_count,ack_pending_count FROM inbox_stats WHERE agent_id=121",
                &[],
            )
            .unwrap();
        assert_eq!(inbox[0].get_named::<i64>("total_count").unwrap(), 1);
        assert_eq!(inbox[0].get_named::<i64>("unread_count").unwrap(), 0);
        assert_eq!(inbox[0].get_named::<i64>("ack_pending_count").unwrap(), 0);
        let contacts = conn
            .query_sync(
                "SELECT status,reason FROM agent_links WHERE a_agent_id=120 AND b_agent_id=121",
                &[],
            )
            .unwrap();
        assert_eq!(
            contacts[0].get_named::<String>("status").unwrap(),
            "blocked"
        );
        assert_eq!(
            contacts[0].get_named::<String>("reason").unwrap(),
            "latest block"
        );
        assert!(matches!(
            inbox_delivery_events_from_conn(&conn, 41, 121, Some(70000), 10),
            Err(InboxDeliveryEventError::CursorExpired { .. })
        ));
        assert!(
            conn.query_sync("PRAGMA foreign_key_check", &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn readable_salvage_supplies_missing_profiles_before_archive_receipts_are_replayed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        archive(&root);
        let source = directory.path().join("original.sqlite3");
        crate::reconstruct::reconstruct_from_archive(&source, &root).unwrap();
        let conn = CanonicalDbConn::open_file(source.to_str().unwrap()).unwrap();
        conn.execute_raw(
            "INSERT INTO agents(id,project_id,name,program,model,inception_ts,last_active_ts) \
             VALUES(190,41,'Unarchived','test','test',1,1); \
             INSERT INTO messages(id,project_id,sender_id,subject,body_md,created_ts,ack_required) \
             VALUES(4002,41,120,'DB-only message','body',1795132800000001,1); \
             INSERT INTO message_recipients(message_id,agent_id,kind,read_ts,ack_ts) \
             VALUES(4002,190,'to',111,222); \
             INSERT INTO agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id,status,reason,created_ts,updated_ts) \
             VALUES(41,120,41,190,'approved','old approval',10,20);",
        )
        .unwrap();
        crate::recovery_state::checkpoint_all(&conn, &root).unwrap();
        // The live source is authoritative even if its clock moved backwards.
        conn.execute_raw(
            "UPDATE agent_links SET status='blocked',reason='source block',updated_ts=7; \
             UPDATE message_recipients SET ack_ts=333 WHERE message_id=4002;",
        )
        .unwrap();
        drop(conn);
        let rebuilt = directory.path().join("rebuilt.sqlite3");
        let stats = crate::reconstruct::reconstruct_from_archive_with_private_salvage(
            &rebuilt, &root, &source,
        )
        .unwrap();
        assert!(stats.recovery_checkpoint_present);
        assert!(stats.recovery_state_from_salvage);
        assert_eq!(
            stats.salvage,
            crate::reconstruct::ReconstructionSalvage::Merged
        );
        assert_eq!(stats.salvaged_rows_skipped_unmapped, 0);
        stats.require_recovery_state().unwrap();
        assert_eq!(stats.salvaged_messages, 1);
        let conn = CanonicalDbConn::open_file(rebuilt.to_str().unwrap()).unwrap();
        let rows = conn
            .query_sync(
                "SELECT r.read_ts,r.ack_ts,l.status,l.reason,l.created_ts,l.updated_ts FROM agents a \
             JOIN message_recipients r ON r.agent_id=a.id \
             JOIN agent_links l ON l.b_agent_id=a.id WHERE a.name='Unarchived'",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), 111);
        assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 333);
        assert_eq!(rows[0].get_named::<i64>("created_ts").unwrap(), 10);
        assert_eq!(rows[0].get_named::<i64>("updated_ts").unwrap(), 7);
        assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
        assert_eq!(
            rows[0].get_named::<String>("reason").unwrap(),
            "source block"
        );
        assert!(
            conn.query_sync("PRAGMA foreign_key_check", &[])
                .unwrap()
                .is_empty()
        );
    }
}
