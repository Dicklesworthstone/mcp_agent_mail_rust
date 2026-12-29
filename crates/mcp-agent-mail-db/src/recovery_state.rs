//! Durable read/ack, contact and product state for archive-only reconstruction.
//!
//! A bounded, streamed baseline is published once per database generation.
//! Subsequent mutations replace only their affected records. Publication takes
//! the same inter-process lock before rereading committed database state, so a
//! delayed contact approval cannot overwrite a newer block. No database or
//! readable salvage source is needed to consume the published state.

use crate::error::{DbError, DbResult};
use crate::pool::SyncQuery;
use crate::turn_queue::{Place, SQLITE_WRITER_WAIT, SharedLine, SharedLines, SharedTurn, Turn};
use mcp_agent_mail_core::journal_io::{JournalDirectory, JournalFileMode, LINKED_JOURNAL};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlmodel_core::{Row, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead as _, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const DIRECTORY: &str = "recovery-state";
const MANIFEST_FILE: &str = "active.json";
const BASELINE_FILE: &str = "baseline.jsonl";
const SUPERSEDED_FILE: &str = "superseded.json";
const LOCK_FILE: &str = ".state.lock";
const READ_REVISION_FILE: &str = "read-revision.json";
// Runtime-only, write-ahead debt shared by all receipt/contact publishers.
// In-memory hints wake the coalescer; they are never completeness authority.
const GIT_PENDING_FILE: &str = ".git-pending.jsonl";
const MAX_GIT_PENDING_RECORD_BYTES: u64 = 1024;
const MAX_GIT_PENDING_BYTES: u64 = 64 * 1024 * 1024;
const SCHEMA_VERSION: u32 = 1;
const READ_REVISION_VERSION: u32 = 2;
const BATCH_ROWS: usize = 256;
/// Most message IDs in one receipt lookup. The native engine's cost for an
/// `IN` list grows with its square: 32 keys took 1.2 ms and 500 took 168 ms.
pub(crate) const RECEIPT_LOOKUP_IDS: usize = 32;
const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;
/// Most records published together, and so named by one write-ahead marker.
const MAX_RECORD_BATCH: usize = 32;
/// Room for a marker that names [`MAX_RECORD_BATCH`] records.
const MAX_READ_REVISION_BYTES: u64 = 16 * 1024;
/// Longest a publisher waits for the recovery-state lock, its turn included.
///
/// Giving up is not cheap: the caller reports an error or queues a retry, and
/// that joins the back of the same line. With 2 s here, 59 of 1,037 inbox reads
/// failed under 60 agents (br-kp1in.13). A send may wait here twice while it
/// introduces two agents, and that has to fit the 30 s dispatch deadline.
pub(crate) const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// A hold this long uses up much of every waiter's [`LOCK_TIMEOUT`].
const LONG_LOCK_HOLD: Duration = Duration::from_secs(1);
/// Most callers whose committed changes are published in one hold of the lock.
const MAX_SHARED_PUBLICATIONS: usize = 32;
const ERROR_PREFIX: &str = "archive recovery state ";
const MAX_PENDING_STATE_RECORDS: usize = 32;
const FOREGROUND_RECEIPT_PAGE_RECORDS: usize = 1_000;

/// Per-worker scan positions. The three lanes alternate within each bounded
/// batch. Positions advance only after publication and acknowledgement succeed.
#[derive(Debug, Default, Clone)]
pub struct PendingStateCursor {
    receipt_after: i64,
    contact_after: i64,
    product_after: i64,
    contact_first: bool,
    product_next: bool,
}

#[derive(Debug, Default)]
pub struct PendingStateReport {
    pub attempted: usize,
    pub published: usize,
    pub more: bool,
    pub contended: bool,
    pub interrupted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingStateKind {
    Receipt,
    Contact,
    Product,
}

#[derive(Clone, Copy)]
enum PendingStateScope {
    All,
    ProjectReceipts { project_id: i64, agent_id: i64 },
}

impl PendingStateKind {
    const ALL: [Self; 3] = [Self::Receipt, Self::Contact, Self::Product];

    const fn table(self) -> &'static str {
        match self {
            Self::Receipt => "recovery_receipt_outbox",
            Self::Contact => "recovery_contact_outbox",
            Self::Product => "recovery_product_outbox",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Receipt => 0,
            Self::Contact => 1,
            Self::Product => 2,
        }
    }
}

impl PendingStateCursor {
    const fn next_kind(&mut self) -> PendingStateKind {
        if self.product_next {
            self.product_next = false;
            PendingStateKind::Product
        } else if self.contact_first {
            self.contact_first = false;
            self.product_next = true;
            PendingStateKind::Contact
        } else {
            self.contact_first = true;
            PendingStateKind::Receipt
        }
    }

    const fn after_mut(&mut self, kind: PendingStateKind) -> &mut i64 {
        match kind {
            PendingStateKind::Receipt => &mut self.receipt_after,
            PendingStateKind::Contact => &mut self.contact_after,
            PendingStateKind::Product => &mut self.product_after,
        }
    }
}

#[derive(Default)]
struct PendingPaths {
    paths: BTreeSet<String>,
    claimed: bool,
    waiting_for_repository: bool,
}

static PENDING_ARCHIVE_PATHS: LazyLock<Mutex<BTreeMap<PathBuf, PendingPaths>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

#[cfg(test)]
thread_local! {
    static AFTER_RECORD_INTENT_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_RECORD_REPLACE_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_CHECKPOINT_ACTIVATION_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Hand completed state artifacts to the normal Git commit coalescer.
///
/// Durable files remain recoverable even if the process exits before this hint drains;
/// startup requeues the active generation without trusting an in-memory queue.
pub fn note_pending_archive_paths(root: &Path, paths: impl IntoIterator<Item = String>) {
    let mut pending = PENDING_ARCHIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = pending.entry(root.to_path_buf()).or_default();
    entry.waiting_for_repository = false;
    entry.paths.extend(paths);
    drop(pending);
}

/// Take pending root-relative paths. A publisher must requeue failed groups.
pub fn take_pending_archive_paths() -> Vec<(PathBuf, Vec<String>)> {
    let mut pending = PENDING_ARCHIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut groups = Vec::new();
    pending.retain(|root, entry| {
        if entry.claimed {
            return true;
        }
        groups.push((
            root.clone(),
            std::mem::take(&mut entry.paths).into_iter().collect(),
        ));
        false
    });
    groups
}

/// Include roots currently claimed by another publisher. A flush must keep
/// that root pending until the claim completes or restores its paths.
#[must_use]
pub fn pending_archive_roots(include_claimed: bool) -> Vec<PathBuf> {
    PENDING_ARCHIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|(_, entry)| include_claimed || !entry.claimed)
        .map(|(root, _)| root.clone())
        .collect()
}

/// In-memory recovery publication debt, including active claims.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveFlushState {
    /// Roots with queued paths or an active publication claim.
    pub pending_roots: usize,
    /// Unclaimed roots a worker observed before their Git repository existed.
    /// This is retained debt, not successful publication.
    pub deferred_roots: usize,
}

fn try_archive_flush_state_inner(reset_deferrals: bool) -> Option<ArchiveFlushState> {
    let mut pending = match PENDING_ARCHIVE_PATHS.try_lock() {
        Ok(pending) => pending,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    if reset_deferrals {
        for entry in pending.values_mut() {
            entry.waiting_for_repository = false;
        }
    }
    Some(ArchiveFlushState {
        pending_roots: pending.len(),
        deferred_roots: pending
            .values()
            .filter(|entry| !entry.claimed && entry.waiting_for_repository)
            .count(),
    })
}

/// Begin a flush without waiting for a publisher or performing filesystem I/O.
///
/// Previous no-repository observations are invalidated so each flush requests
/// a fresh worker attempt. Durable debt and active claims remain untouched.
#[must_use]
pub fn try_begin_archive_flush() -> Option<ArchiveFlushState> {
    try_archive_flush_state_inner(true)
}

/// Sample pending and claimed recovery debt without waiting on its mutex.
#[must_use]
pub fn try_archive_flush_state() -> Option<ArchiveFlushState> {
    try_archive_flush_state_inner(false)
}

/// Record a worker's no-repository observation without acknowledging any debt.
///
/// A concurrent repository creation may make the observation stale; callers
/// must treat deferral as incomplete publication and retry on their next flush.
pub fn defer_archive_until_repository(root: &Path) {
    let mut pending = PENDING_ARCHIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = pending.get_mut(root)
        && !entry.claimed
    {
        entry.waiting_for_repository = true;
    }
}

/// Paths owned by one publication attempt. Producers can keep adding fresh
/// hints to the same root while Git runs. Dropping the claim retries it.
pub struct ArchivePublicationClaim<'a> {
    root: &'a Path,
    paths: Vec<String>,
    completed: bool,
}

/// Call under the archive publication fence. Keep the root visible until
/// the attempt has committed or restored its paths, including on unwind.
pub fn claim_archive_paths(root: &Path) -> Option<ArchivePublicationClaim<'_>> {
    let mut pending = PENDING_ARCHIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = pending.get_mut(root)?;
    if entry.claimed {
        return None;
    }
    entry.claimed = true;
    entry.waiting_for_repository = false;
    let paths = std::mem::take(&mut entry.paths).into_iter().collect();
    drop(pending);
    Some(ArchivePublicationClaim {
        root,
        paths,
        completed: false,
    })
}

impl ArchivePublicationClaim<'_> {
    #[must_use]
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    pub fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for ArchivePublicationClaim<'_> {
    fn drop(&mut self) {
        let mut pending = PENDING_ARCHIVE_PATHS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = pending.get_mut(self.root) {
            entry.claimed = false;
            entry.waiting_for_repository = false;
            if !self.completed {
                entry.paths.extend(self.paths.drain(..));
            }
            if entry.paths.is_empty() && self.completed {
                pending.remove(self.root);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectIdentity {
    pub id: i64,
    pub slug: String,
    pub human_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdentity {
    pub id: i64,
    pub name: String,
    pub project: ProjectIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRecord {
    pub message_id: i64,
    pub message_project: ProjectIdentity,
    pub message_created_ts: i64,
    pub message_subject: String,
    pub agent: AgentIdentity,
    pub shared: bool,
    pub read_ts: Option<i64>,
    pub ack_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactRecord {
    pub id: i64,
    pub from: AgentIdentity,
    pub to: AgentIdentity,
    #[serde(deserialize_with = "deserialize_contact_status")]
    pub status: String,
    pub reason: String,
    pub created_ts: i64,
    pub updated_ts: i64,
    pub expires_ts: Option<i64>,
}

/// Stable product identity, including the original numeric key and creation time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductRecord {
    pub id: i64,
    pub product_uid: String,
    pub name: String,
    pub created_at: i64,
}

/// A product association bound to both original identities, never bare row IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductLinkRecord {
    pub product: ProductRecord,
    pub project: ProjectIdentity,
    pub created_at: i64,
}

/// Explicit authority for a logical thread change. The original envelope stays
/// immutable; the identity prevents a reused numeric ID from inheriting a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadAssignmentRecord {
    pub message_id: i64,
    pub message_project: ProjectIdentity,
    pub sender: AgentIdentity,
    pub message_created_ts: i64,
    pub message_subject: String,
    pub message_body_sha256: String,
    /// Reconstruction historically removes leading blank lines. Retaining
    /// exactly that prefix lets the digest prove and restore the original body.
    pub message_body_prefix: String,
    pub original_thread_id: Option<String>,
    pub thread_id: String,
    pub revision: i64,
}

fn deserialize_contact_status<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|status| status.trim().to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum RecoveryRecord {
    Project(ProjectIdentity),
    Agent(AgentIdentity),
    Receipt(ReceiptRecord),
    Contact(ContactRecord),
    Product(ProductRecord),
    ProductLink(ProductLinkRecord),
    ThreadAssignment(ThreadAssignmentRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub generation: String,
    pub baseline_sha256: String,
    pub projects: u64,
    pub agents: u64,
    pub receipts: u64,
    pub contacts: u64,
    #[serde(default)]
    pub thread_assignments: u64,
    #[serde(default)]
    pub products: u64,
    #[serde(default)]
    pub product_links: u64,
    /// Older checkpoints omit product state; zero counts alone do not prove it.
    #[serde(default)]
    pub product_state_complete: bool,
}

/// Opaque, bounded witness for reusing an archive read snapshot. Equality
/// binds the completed publication token to its exact active checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReadWitness {
    manifest: Manifest,
    revision: String,
    inventory: IncrementalInventory,
}

impl RecoveryReadWitness {
    /// Logical database generation whose completed recovery state this witness covers.
    #[must_use]
    pub fn generation(&self) -> &str {
        &self.manifest.generation
    }

    pub(crate) fn matches_manifest(&self, manifest: &Manifest) -> bool {
        &self.manifest == manifest
    }

    pub(crate) fn matches_inventory(&self, inventory: &IncrementalInventory) -> bool {
        &self.inventory == inventory
    }
}

/// Order-independent omission/corruption checksum over the current incremental
/// files. Each contribution is SHA-256 of its filename and exact bytes; count
/// distinguishes an omitted record even if its contribution were all zero.
/// This XOR accumulator is not an authenticated or collision-resistant
/// commitment against adversarially chosen sets. It protects partial/damaged
/// archives while keeping normal publication proportional to the changed keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IncrementalInventory {
    generation: String,
    count: u64,
    xor_sha256: [u8; 32],
}

impl IncrementalInventory {
    fn empty(generation: &str) -> Self {
        Self {
            generation: generation.to_string(),
            count: 0,
            xor_sha256: [0; 32],
        }
    }

    fn replace(&mut self, before: Option<&[u8; 32]>, after: &[u8; 32]) -> DbResult<()> {
        if let Some(before) = before {
            if self.count == 0 {
                return Err(state_error(
                    "incremental inventory",
                    "replacement has no recorded key",
                ));
            }
            for (sum, byte) in self.xor_sha256.iter_mut().zip(before) {
                *sum ^= *byte;
            }
        } else {
            self.count = self
                .count
                .checked_add(1)
                .ok_or_else(|| state_error("incremental inventory", "record count overflow"))?;
        }
        for (sum, byte) in self.xor_sha256.iter_mut().zip(after) {
            *sum ^= *byte;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    name: String,
    before: Option<[u8; 32]>,
    after: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRevision {
    schema_version: u32,
    generation: String,
    revision: String,
    /// None invalidates old snapshots before any journal record can change.
    /// An interrupted publication stays uncacheable until a successful retry.
    manifest: Option<Manifest>,
    /// The previous complete set, advanced only after a changed file is durable.
    /// During a generation switch this may still belong to the prior manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory: Option<IncrementalInventory>,
    /// The write-ahead transitions of one batch: on interruption each named
    /// file must match its exact before or after checksum before any later
    /// writer may complete.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_records: Vec<PendingRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordDocument {
    schema_version: u32,
    generation: String,
    record: RecoveryRecord,
}

fn state_error(context: &str, error: impl std::fmt::Display) -> DbError {
    DbError::Internal(format!(
        "{ERROR_PREFIX}{context}: {error}; recovery completeness is not confirmed"
    ))
}

/// Distinguish failed durable recovery publication from an ordinary best-effort
/// database operation.
///
/// The database receipt may already have committed: after
/// archive access is repaired, explicitly retry its read or ACK to finish
/// publication without replacing the original receipt timestamps.
#[must_use]
pub fn is_publication_error(error: &DbError) -> bool {
    matches!(error, DbError::Internal(message) | DbError::ResourceBusy(message)
        if message.starts_with(ERROR_PREFIX))
}

fn query(conn: &impl SyncQuery, sql: &str, params: &[Value]) -> DbResult<Vec<Row>> {
    conn.query_sync(sql, params)
        .map_err(|error| state_error("database query", error))
}

fn generation_directory(generation: &str) -> DbResult<String> {
    if generation.is_empty()
        || generation.len() > 256
        || !generation
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(state_error(
            "generation",
            "invalid database generation token",
        ));
    }
    Ok(format!("g{generation}"))
}

/// Read the persisted generation, seeding a fresh migrated database once.
/// Existing malformed identities are never replaced with a fabricated token.
pub fn ensure_generation(conn: &impl SyncQuery) -> DbResult<String> {
    let mut rows = query(conn, crate::queries::SELECT_DB_GENERATION_SQL, &[])?;
    if rows.is_empty() {
        let token = mcp_agent_mail_core::setup::generate_token()
            .map_err(|error| state_error("generation token", error))?;
        generation_directory(&token)?;
        conn.execute_raw(&format!(
            "INSERT OR IGNORE INTO db_identity (singleton, generation_id) VALUES (0, '{token}')"
        ))
        .map_err(|error| state_error("generation seed", error))?;
        rows = query(conn, crate::queries::SELECT_DB_GENERATION_SQL, &[])?;
    }
    let generation: String = rows
        .first()
        .ok_or_else(|| state_error("generation", "database identity is absent"))?
        .get_named("generation_id")
        .map_err(|error| state_error("generation", error))?;
    generation_directory(&generation)?;
    Ok(generation)
}

struct LockedState {
    directory: JournalDirectory,
    lock: File,
    /// Declared after `lock`, so the next in line finds the lock released.
    turn: Option<Turn>,
    since: Instant,
    holder: &'static std::panic::Location<'static>,
}

impl Drop for LockedState {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        if held >= LONG_LOCK_HOLD {
            tracing::warn!(
                held_ms = u64::try_from(held.as_millis()).unwrap_or(u64::MAX),
                holder = %self.holder,
                queued = self.turn.is_some(),
                "recovery-state lock was held for a long time; inbox reads and acknowledgements waited"
            );
        }
    }
}

impl LockedState {
    /// Take the lock in arrival order among this process's publishers.
    #[track_caller]
    fn open(root: &Path, create: bool) -> DbResult<Self> {
        Self::open_in_line(root, create)?.ok_or_else(receipt_publication_busy)
    }

    /// [`Self::open`], or `None` if the lock stayed taken for [`LOCK_TIMEOUT`].
    #[track_caller]
    fn open_in_line(root: &Path, create: bool) -> DbResult<Option<Self>> {
        let deadline = Instant::now() + LOCK_TIMEOUT;
        let turn =
            crate::turn_queue::recovery_state(root)
                .wait(Place::Back, LOCK_TIMEOUT, &|| Ok::<(), DbError>(()))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut state = Self::acquire(root, create, remaining)?;
        if let Some(state) = &mut state {
            state.turn = turn;
        }
        Ok(state)
    }

    /// Take the lock without a turn: either the caller holds one already, or it
    /// does not wait at all.
    #[track_caller]
    fn acquire(root: &Path, create: bool, wait: Duration) -> DbResult<Option<Self>> {
        Self::acquire_while(root, create, wait, &|| Ok(()))
    }

    #[track_caller]
    fn acquire_while<E: From<DbError>>(
        root: &Path,
        create: bool,
        wait: Duration,
        checkpoint: &dyn Fn() -> Result<(), E>,
    ) -> Result<Option<Self>, E> {
        let directory = JournalDirectory::open(root, DIRECTORY, create)
            .map_err(|error| state_error("directory", error))?;
        let lock = directory
            .open_file(LOCK_FILE, JournalFileMode::Lock)
            .map_err(|error| state_error("lock file", error))?;
        let deadline = Instant::now() + wait;
        loop {
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => break,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    checkpoint()?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Ok(None);
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(5)));
                }
                Err(error) => return Err(state_error("lock acquisition", error).into()),
            }
        }
        directory
            .validate_file(LOCK_FILE, &lock)
            .map_err(|error| state_error("lock binding", error))?;
        Ok(Some(Self {
            directory,
            lock,
            turn: None,
            since: Instant::now(),
            holder: std::panic::Location::caller(),
        }))
    }

    fn validate(&self) -> DbResult<()> {
        self.directory
            .validate_file(LOCK_FILE, &self.lock)
            .map_err(|error| state_error("lock binding", error))
    }

    fn generation(&self, generation: &str, create: bool) -> DbResult<JournalDirectory> {
        self.validate()?;
        JournalDirectory::open(
            &self.directory.directory_path(),
            &generation_directory(generation)?,
            create,
        )
        .map_err(|error| state_error("generation directory", error))
    }
}

fn read_json<T: serde::de::DeserializeOwned>(
    directory: &JournalDirectory,
    name: &str,
) -> DbResult<Option<T>> {
    read_json_bounded(directory, name, MAX_RECORD_BYTES)
}

fn read_json_bounded<T: serde::de::DeserializeOwned>(
    directory: &JournalDirectory,
    name: &str,
    limit: u64,
) -> DbResult<Option<T>> {
    read_bytes_bounded(directory, name, limit)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| state_error("decode", error)))
        .transpose()
}

fn read_bytes_bounded(
    directory: &JournalDirectory,
    name: &str,
    limit: u64,
) -> DbResult<Option<Vec<u8>>> {
    let mut file = match directory.open_file(name, JournalFileMode::Read) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_error("read", error)),
    };
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| state_error("read", error))?;
    if bytes.len() as u64 > limit {
        return Err(state_error("read", "record exceeds bounded size limit"));
    }
    directory
        .validate_file(name, &file)
        .map_err(|error| state_error("read binding", error))?;
    Ok(Some(bytes))
}

fn validate_manifest(manifest: &Manifest) -> DbResult<()> {
    generation_directory(&manifest.generation)?;
    if manifest.schema_version != SCHEMA_VERSION
        || manifest.baseline_sha256.len() != 64
        || !manifest
            .baseline_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(state_error(
            "manifest",
            "invalid version or baseline checksum",
        ));
    }
    Ok(())
}

fn read_manifest(directory: &JournalDirectory) -> DbResult<Option<Manifest>> {
    let manifest = read_json::<Manifest>(directory, MANIFEST_FILE)?;
    if let Some(manifest) = &manifest {
        validate_manifest(manifest)?;
    }
    Ok(manifest)
}

fn read_revision(directory: &JournalDirectory) -> DbResult<Option<ReadRevision>> {
    let revision =
        read_json_bounded::<ReadRevision>(directory, READ_REVISION_FILE, MAX_READ_REVISION_BYTES)?;
    if let Some(revision) = &revision {
        generation_directory(&revision.generation)?;
        generation_directory(&revision.revision)?;
        match revision.schema_version {
            1 if revision.inventory.is_none() && revision.pending_records.is_empty() => {}
            READ_REVISION_VERSION => {
                let inventory = revision.inventory.as_ref().ok_or_else(|| {
                    state_error("read revision", "incremental inventory is missing")
                })?;
                generation_directory(&inventory.generation)?;
                if inventory.count == 0 && inventory.xor_sha256 != [0; 32] {
                    return Err(state_error(
                        "read revision",
                        "empty incremental inventory has a nonempty checksum",
                    ));
                }
                let mut names = BTreeSet::new();
                let mut replaced = 0u64;
                for pending in &revision.pending_records {
                    validate_incremental_name(&pending.name)?;
                    replaced += u64::from(pending.before.is_some());
                    if pending.before.as_ref() == Some(&pending.after)
                        || replaced > inventory.count
                        || !names.insert(&pending.name)
                    {
                        return Err(state_error(
                            "read revision",
                            "invalid pending record transition",
                        ));
                    }
                }
                if revision.manifest.is_some()
                    && (inventory.generation != revision.generation
                        || !revision.pending_records.is_empty())
                {
                    return Err(state_error(
                        "read revision",
                        "completed inventory differs from its generation or has pending writes",
                    ));
                }
            }
            _ => return Err(state_error("read revision", "unsupported schema version")),
        }
        if let Some(manifest) = &revision.manifest {
            validate_manifest(manifest)?;
            if manifest.generation != revision.generation {
                return Err(state_error(
                    "read revision",
                    "checkpoint generation mismatch",
                ));
            }
        }
    }
    Ok(revision)
}

/// Read a constant-size cache witness without changing files or walking
/// journal history.
///
/// A missing or unsealed legacy revision, or pending publication, returns
/// `None`: callers may rebuild for inspection but must not reuse a cached
/// receipt snapshot. Malformed, unreadable or mismatched metadata is an
/// error, never evidence that a previously cached snapshot remains current.
pub fn read_revision_witness(root: &Path) -> DbResult<Option<RecoveryReadWitness>> {
    let directory = match JournalDirectory::open(root, DIRECTORY, false) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_error("read revision directory", error)),
    };
    let Some(before) = read_revision(&directory)? else {
        return Ok(None);
    };
    let (Some(expected_manifest), Some(inventory)) = (&before.manifest, &before.inventory) else {
        return Ok(None);
    };
    let manifest =
        read_json_bounded::<Manifest>(&directory, MANIFEST_FILE, MAX_READ_REVISION_BYTES)?
            .ok_or_else(|| state_error("read revision", "active checkpoint is missing"))?;
    validate_manifest(&manifest)?;
    if read_revision(&directory)?.as_ref() != Some(&before) {
        return Ok(None);
    }
    if &manifest != expected_manifest {
        return Err(state_error(
            "read revision",
            "active checkpoint differs from the completed publication",
        ));
    }
    Ok(Some(RecoveryReadWitness {
        manifest,
        revision: before.revision.clone(),
        inventory: inventory.clone(),
    }))
}

fn write_revision(state: &LockedState, revision: &ReadRevision) -> DbResult<()> {
    state.validate()?;
    let bytes =
        serde_json::to_vec(revision).map_err(|error| state_error("read revision encode", error))?;
    state
        .directory
        .atomic_write(READ_REVISION_FILE, |file| file.write_all(&bytes))
        .map_err(|error| state_error("read revision publication", error))?;
    state.validate()
}

fn with_read_revision<T>(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    publish: impl FnOnce(&mut ReadRevision) -> DbResult<T>,
) -> DbResult<T> {
    let publication = begin_read_revision(state, generation, Unseal::Now)?;
    finish_read_revision(state, conn, root, generation, publication, |revision| {
        Ok((publish(revision)?, PublicationChange::MayHaveChanged))
    })
}

#[derive(PartialEq, Eq)]
enum PublicationChange {
    MayHaveChanged,
    Unchanged,
}

impl PublicationChange {
    const fn from_record_writes(wrote: bool) -> Self {
        if wrote {
            Self::MayHaveChanged
        } else {
            Self::Unchanged
        }
    }
}

/// When a publication takes back the seal that calls the archive complete.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unseal {
    /// Before anything else: the database has yet to commit these records.
    Now,
    /// With the first record that changes, or when the publication fails. The
    /// database committed these records earlier, so until then the seal says
    /// no more than it did while they waited for the lock.
    OnChange,
}

struct PendingReadRevision {
    active: Option<Manifest>,
    reconcile_pending: bool,
    /// Whether `revision` is on disk in place of `previous_completed`.
    unsealed: bool,
    revision: ReadRevision,
    previous_completed: Option<ReadRevision>,
}

/// With [`Unseal::Now`] the invalidation is durable before the database can
/// commit. Keep its lock until completion so another publisher cannot
/// accidentally reseal this gap.
fn begin_read_revision(
    state: &LockedState,
    generation: &str,
    unseal: Unseal,
) -> DbResult<PendingReadRevision> {
    // Validate existing authority before writing even an invalidation marker.
    // In particular, a malformed manifest must retain its original evidence.
    let active = read_manifest(&state.directory)?;
    validate_checkpoint_generation(state, generation, active.as_ref())?;
    let previous_revision = read_revision(&state.directory)?;
    if let Some(expected) = previous_revision
        .as_ref()
        .and_then(|revision| revision.manifest.as_ref())
        && active.as_ref() != Some(expected)
    {
        return Err(state_error(
            "read revision",
            "active checkpoint differs from the completed publication",
        ));
    }
    let reconcile_pending = active.is_some()
        && previous_revision
            .as_ref()
            .is_none_or(|revision| revision.manifest.is_none() || revision.inventory.is_none());
    let inventory = publication_inventory(
        state,
        active.as_ref(),
        generation,
        previous_revision.as_ref(),
    )?;
    // read_revision checked that completed inventory and manifest agree with
    // the revision generation, and the active manifest matched above.
    let previous_completed = previous_revision.filter(|revision| {
        revision.generation == generation
            && revision.manifest.is_some()
            && revision.inventory.is_some()
    });
    let revision = ReadRevision {
        schema_version: READ_REVISION_VERSION,
        generation: generation.to_string(),
        revision: mcp_agent_mail_core::setup::generate_token()
            .map_err(|error| state_error("read revision token", error))?,
        manifest: None,
        inventory: Some(inventory),
        pending_records: Vec::new(),
    };
    ensure_git_pending_journal(state)?;
    // Otherwise a checkpoint or its reconciliation is written before records.
    let complete = !reconcile_pending
        && previous_completed.is_some()
        && active
            .as_ref()
            .is_some_and(|active| active.generation == generation && active.product_state_complete);
    let unsealed = unseal == Unseal::Now || !complete;
    if unsealed {
        write_revision(state, &revision)?;
    }
    Ok(PendingReadRevision {
        active,
        reconcile_pending,
        unsealed,
        revision,
        previous_completed,
    })
}

fn finish_read_revision<T>(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    publication: PendingReadRevision,
    publish: impl FnOnce(&mut ReadRevision) -> DbResult<(T, PublicationChange)>,
) -> DbResult<T> {
    let sealed = (!publication.unsealed).then(|| {
        (
            publication.previous_completed.clone(),
            publication.revision.clone(),
        )
    });
    let finished = complete_read_revision(state, conn, root, generation, publication, publish);
    if finished.is_err()
        && let Some((seal, unsealed)) = sealed
        && read_revision(&state.directory).is_ok_and(|current| current == seal)
    {
        // The refused records are still owed. Until they are published, older
        // ones must not count as current.
        write_revision(state, &unsealed)?;
    }
    finished
}

fn complete_read_revision<T>(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    publication: PendingReadRevision,
    publish: impl FnOnce(&mut ReadRevision) -> DbResult<(T, PublicationChange)>,
) -> DbResult<T> {
    let PendingReadRevision {
        active,
        reconcile_pending,
        unsealed,
        mut revision,
        previous_completed,
    } = publication;
    let manifest = checkpoint_locked(state, conn, root, generation)?;
    let activated_checkpoint = active
        .as_ref()
        .is_none_or(|active| active.generation != manifest.generation);
    #[cfg(test)]
    if activated_checkpoint {
        let hook = AFTER_CHECKPOINT_ACTIVATION_TEST_HOOK.with(|hook| hook.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
    if revision
        .inventory
        .as_ref()
        .is_none_or(|inventory| inventory.generation != manifest.generation)
    {
        // A newly activated baseline contains all initial state. Generation
        // validation already refused any preexisting incremental records.
        revision.inventory = Some(IncrementalInventory::empty(&manifest.generation));
        write_revision(state, &revision)?;
    }
    if reconcile_pending || activated_checkpoint {
        // The expected inventory was verified before reconciliation. A later
        // successful write must neither hide missing old records nor forget an
        // earlier receipt/contact publication that stopped partway through.
        // A new baseline contains live rows only: retained outbox snapshots
        // also have to be published before this generation can be sealed.
        reconcile_checkpoint_state(
            state,
            conn,
            root,
            generation,
            &mut revision,
            reconcile_pending,
        )?;
    }
    let upgrade_products = !manifest.product_state_complete;
    if upgrade_products {
        upgrade_product_checkpoint(state, conn, root, &manifest, &mut revision)?;
    }
    let (result, change) = publish(&mut revision)?;
    let manifest = read_manifest(&state.directory)?
        .ok_or_else(|| state_error("read revision", "publication has no active checkpoint"))?;
    if manifest.generation != generation
        || revision
            .inventory
            .as_ref()
            .is_none_or(|inventory| inventory.generation != generation)
        || !revision.pending_records.is_empty()
    {
        return Err(state_error(
            "read revision",
            "publication changed the active database generation or left a pending record",
        ));
    }
    let completed = if change == PublicationChange::Unchanged
        && !activated_checkpoint
        && !reconcile_pending
        && !upgrade_products
        && let Some(previous) = previous_completed
        && previous.manifest.as_ref() == Some(&manifest)
        && previous.inventory == revision.inventory
    {
        // The publisher verified its selected records under the state lock.
        // No recovery artifact changed during the temporary invalidation.
        unsealed.then_some(previous)
    } else {
        revision.manifest = Some(manifest);
        Some(revision)
    };
    // `None`: the previous seal was never taken back.
    if let Some(completed) = &completed {
        write_revision(state, completed)?;
    }
    // A previous publisher may have left durable Git debt without a wakeup
    // hint in this process. Wake the publisher even when the witness is reused.
    note_pending_archive_paths(root, [format!("{DIRECTORY}/{READ_REVISION_FILE}")]);
    Ok(result)
}

fn project(row: &Row, prefix: &str) -> DbResult<ProjectIdentity> {
    Ok(ProjectIdentity {
        id: row
            .get_named(&format!("{prefix}project_id"))
            .map_err(|error| state_error("project identity", error))?,
        slug: row
            .get_named(&format!("{prefix}project_slug"))
            .map_err(|error| state_error("project identity", error))?,
        human_key: row
            .get_named(&format!("{prefix}project_human_key"))
            .map_err(|error| state_error("project identity", error))?,
    })
}

fn agent(row: &Row, prefix: &str) -> DbResult<AgentIdentity> {
    Ok(AgentIdentity {
        id: row
            .get_named(&format!("{prefix}agent_id"))
            .map_err(|error| state_error("agent identity", error))?,
        name: row
            .get_named(&format!("{prefix}agent_name"))
            .map_err(|error| state_error("agent identity", error))?,
        project: project(row, prefix)?,
    })
}

/// The receipts as one join returns them: what the reads by key must equal.
#[cfg(test)]
fn receipt_select(shared: bool) -> String {
    let table = if shared {
        "project_mailbox_receipts"
    } else {
        "message_recipients"
    };
    format!(
        "SELECT r.message_id, r.read_ts, r.ack_ts, \
         m.created_ts AS message_created_ts, m.subject AS message_subject, \
         p.id AS message_project_id, p.slug AS message_project_slug, \
         p.human_key AS message_project_human_key, \
         a.id AS agent_id, a.name AS agent_name, \
         ap.id AS project_id, ap.slug AS project_slug, ap.human_key AS project_human_key \
         FROM {table} r JOIN messages m ON m.id = r.message_id \
         JOIN projects p ON p.id = m.project_id JOIN agents a ON a.id = r.agent_id \
         JOIN projects ap ON ap.id = a.project_id"
    )
}

fn receipt(row: &Row, shared: bool) -> DbResult<ReceiptRecord> {
    Ok(ReceiptRecord {
        message_id: row
            .get_named("message_id")
            .map_err(|e| state_error("receipt", e))?,
        message_project: project(row, "message_")?,
        message_created_ts: row
            .get_named("message_created_ts")
            .map_err(|e| state_error("receipt", e))?,
        message_subject: row
            .get_named("message_subject")
            .map_err(|e| state_error("receipt", e))?,
        agent: agent(row, "")?,
        shared,
        read_ts: row
            .get_named("read_ts")
            .map_err(|e| state_error("receipt", e))?,
        ack_ts: row
            .get_named("ack_ts")
            .map_err(|e| state_error("receipt", e))?,
    })
}

/// One agent's committed receipts for `message_ids`, as a join with their
/// messages, agent and projects would return them: a receipt that lacks one of
/// these is left out.
///
/// Each table is read by its own key. The native engine scans the joined
/// tables, so reading one receipt back took 37 ms at 8,000 messages, and this
/// runs while the caller holds the recovery-state lock (br-kp1in.13).
fn committed_receipts(
    conn: &impl SyncQuery,
    shared: bool,
    agent_id: i64,
    message_ids: &[i64],
) -> DbResult<Vec<ReceiptRecord>> {
    let table = if shared {
        "project_mailbox_receipts"
    } else {
        "message_recipients"
    };
    let ids = std::iter::repeat_n("?", message_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let mut params = vec![Value::BigInt(agent_id)];
    params.extend(message_ids.iter().copied().map(Value::BigInt));
    let receipts = query(
        conn,
        &format!(
            "SELECT message_id, read_ts, ack_ts FROM {table} \
             WHERE agent_id = ? AND message_id IN ({ids}) \
             AND (read_ts IS NOT NULL OR ack_ts IS NOT NULL)"
        ),
        &params,
    )?;
    receipt_records(
        conn,
        shared,
        agent_id,
        &receipts,
        &mut Identities::default(),
    )
}

/// Complete one agent's receipt `rows` (`message_id`, `read_ts`, `ack_ts`).
fn receipt_records(
    conn: &impl SyncQuery,
    shared: bool,
    agent_id: i64,
    rows: &[Row],
    identities: &mut Identities,
) -> DbResult<Vec<ReceiptRecord>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let Some(agent) = identities.agent(conn, agent_id)? else {
        return Ok(Vec::new());
    };
    let read = |error: sqlmodel_core::Error| state_error("receipt", error);
    let mut records = Vec::with_capacity(rows.len());
    for rows in rows.chunks(RECEIPT_LOOKUP_IDS) {
        let ids = rows
            .iter()
            .map(|row| row.get_named("message_id").map(Value::BigInt))
            .collect::<Result<Vec<_>, _>>()
            .map_err(read)?;
        let marks = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let messages = query(
            conn,
            &format!(
                "SELECT id, project_id, created_ts, subject FROM messages WHERE id IN ({marks})"
            ),
            &ids,
        )?;
        let mut sources = BTreeMap::new();
        for row in &messages {
            let id: i64 = row.get_named("id").map_err(read)?;
            let project_id: i64 = row.get_named("project_id").map_err(read)?;
            let created_ts: i64 = row.get_named("created_ts").map_err(read)?;
            let subject: String = row.get_named("subject").map_err(read)?;
            sources.insert(id, (project_id, created_ts, subject));
        }
        for row in rows {
            let message_id: i64 = row.get_named("message_id").map_err(read)?;
            let Some((project_id, created_ts, subject)) = sources.get(&message_id) else {
                continue;
            };
            let Some(message_project) = identities.project(conn, *project_id)? else {
                continue;
            };
            records.push(ReceiptRecord {
                message_id,
                message_project,
                message_created_ts: *created_ts,
                message_subject: subject.clone(),
                agent: agent.clone(),
                shared,
                read_ts: row.get_named("read_ts").map_err(read)?,
                ack_ts: row.get_named("ack_ts").map_err(read)?,
            });
        }
    }
    Ok(records)
}

/// Record the receipts that `agent_id` is about to get for `message_ids`: read
/// at `read_ts`, not acknowledged. The caller owns the write transaction.
///
/// The receipt triggers would do this row by row, at about 6 ms each. They skip
/// a receipt that is already recorded as it will be, so this only saves time:
/// one left out here, such as for another project's message, is still recorded
/// by its trigger.
///
/// Returns how many of the messages exist, or 0 if it had no reason to look.
#[allow(clippy::result_large_err)]
pub(crate) fn record_reads_ahead(
    conn: &crate::DbConn,
    shared: bool,
    agent_id: i64,
    read_ts: i64,
    message_ids: &[i64],
) -> Result<usize, sqlmodel_core::Error> {
    let mut existing = 0;
    if message_ids.is_empty() {
        return Ok(existing);
    }
    if let Err(error) = conn.query_sync("SELECT 1 FROM recovery_receipt_outbox LIMIT 1", &[]) {
        // A mailbox that still awaits migration has no triggers either.
        let missing = error.to_string();
        if crate::project_mailbox::missing_table_name(&missing) == Some("recovery_receipt_outbox") {
            return Ok(existing);
        }
        return Err(error);
    }
    let agents = conn.query_sync(
        "SELECT name, project_id FROM agents WHERE id = ?",
        &[Value::BigInt(agent_id)],
    )?;
    let Some(agent) = agents.first() else {
        return Ok(existing);
    };
    let project_id: i64 = agent.get_named("project_id")?;
    let projects = conn.query_sync(
        "SELECT slug, human_key FROM projects WHERE id = ?",
        &[Value::BigInt(project_id)],
    )?;
    let Some(project) = projects.first() else {
        return Ok(existing);
    };
    let agent_name = Value::Text(agent.get_named("name")?);
    let project = [
        Value::BigInt(project_id),
        Value::Text(project.get_named("slug")?),
        Value::Text(project.get_named("human_key")?),
    ];
    for ids in message_ids.chunks(RECEIPT_LOOKUP_IDS) {
        let marks = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let messages = conn.query_sync(
            &format!(
                "SELECT id, project_id, created_ts, subject FROM messages WHERE id IN ({marks})"
            ),
            &ids.iter().copied().map(Value::BigInt).collect::<Vec<_>>(),
        )?;
        existing += messages.len();
        let mut rows = Vec::with_capacity(messages.len());
        let mut params = Vec::with_capacity(messages.len() * 13);
        for message in &messages {
            if message.get_named::<i64>("project_id")? != project_id {
                continue;
            }
            rows.push("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
            params.extend([
                Value::BigInt(message.get_named("id")?),
                Value::BigInt(agent_id),
                Value::BigInt(i64::from(shared)),
                Value::BigInt(read_ts),
                Value::BigInt(message.get_named("created_ts")?),
                Value::Text(message.get_named("subject")?),
            ]);
            params.extend(project.iter().cloned());
            params.push(agent_name.clone());
            params.extend(project.iter().cloned());
        }
        if rows.is_empty() {
            continue;
        }
        conn.execute_sync(
            &format!(
                "INSERT INTO recovery_receipt_outbox \
                 (message_id, agent_id, shared, read_ts, message_created_ts, message_subject, \
                  message_project_id, message_project_slug, message_project_human_key, \
                  agent_name, project_id, project_slug, project_human_key) \
                 VALUES {} ON CONFLICT DO NOTHING",
                rows.join(", ")
            ),
            &params,
        )?;
    }
    Ok(existing)
}

/// Agents and projects by key, each read once for all the records that name
/// them. `None`: there is no such row.
#[derive(Default)]
struct Identities {
    projects: BTreeMap<i64, Option<ProjectIdentity>>,
    agents: BTreeMap<i64, Option<AgentIdentity>>,
}

impl Identities {
    fn project(&mut self, conn: &impl SyncQuery, id: i64) -> DbResult<Option<ProjectIdentity>> {
        if let Some(known) = self.projects.get(&id) {
            return Ok(known.clone());
        }
        let rows = query(
            conn,
            "SELECT id AS project_id, slug AS project_slug, human_key AS project_human_key \
             FROM projects WHERE id = ?",
            &[Value::BigInt(id)],
        )?;
        let found = rows.first().map(|row| project(row, "")).transpose()?;
        self.projects.insert(id, found.clone());
        Ok(found)
    }

    /// An agent whose project is gone counts as absent too.
    fn agent(&mut self, conn: &impl SyncQuery, id: i64) -> DbResult<Option<AgentIdentity>> {
        if let Some(known) = self.agents.get(&id) {
            return Ok(known.clone());
        }
        let rows = query(
            conn,
            "SELECT name, project_id FROM agents WHERE id = ?",
            &[Value::BigInt(id)],
        )?;
        let found = match rows.first() {
            Some(row) => {
                let name = row
                    .get_named("name")
                    .map_err(|error| state_error("agent identity", error))?;
                let project_id = row
                    .get_named("project_id")
                    .map_err(|error| state_error("agent identity", error))?;
                self.project(conn, project_id)?
                    .map(|project| AgentIdentity { id, name, project })
            }
            None => None,
        };
        self.agents.insert(id, found.clone());
        Ok(found)
    }
}

/// The links as one join returns them: what the reads by key must equal.
#[cfg(test)]
const CONTACT_SELECT: &str = "SELECT l.id, l.status, l.reason, l.created_ts, l.updated_ts, l.expires_ts, \
     a.id AS from_agent_id, a.name AS from_agent_name, \
     ap.id AS from_project_id, ap.slug AS from_project_slug, ap.human_key AS from_project_human_key, \
     b.id AS to_agent_id, b.name AS to_agent_name, \
     bp.id AS to_project_id, bp.slug AS to_project_slug, bp.human_key AS to_project_human_key \
     FROM agent_links l JOIN agents a ON a.id = l.a_agent_id AND a.project_id = l.a_project_id \
     JOIN projects ap ON ap.id = a.project_id \
     JOIN agents b ON b.id = l.b_agent_id AND b.project_id = l.b_project_id \
     JOIN projects bp ON bp.id = b.project_id";

fn contact(row: &Row) -> DbResult<ContactRecord> {
    contact_between(row, agent(row, "from_")?, agent(row, "to_")?)
}

fn contact_between(row: &Row, from: AgentIdentity, to: AgentIdentity) -> DbResult<ContactRecord> {
    let status: String = row
        .get_named("status")
        .map_err(|e| state_error("contact", e))?;
    Ok(ContactRecord {
        id: row.get_named("id").map_err(|e| state_error("contact", e))?,
        from,
        to,
        status: status.trim().to_ascii_lowercase(),
        reason: row
            .get_named("reason")
            .map_err(|e| state_error("contact", e))?,
        created_ts: row
            .get_named("created_ts")
            .map_err(|e| state_error("contact", e))?,
        updated_ts: row
            .get_named("updated_ts")
            .map_err(|e| state_error("contact", e))?,
        expires_ts: row
            .get_named("expires_ts")
            .map_err(|e| state_error("contact", e))?,
    })
}

/// Read one committed contact decision, by keys only.
///
/// To join them the engine reads every link and every agent: 34 ms with 9,000
/// links, while all other publishers wait for the lock.
fn committed_contact(
    conn: &impl SyncQuery,
    from_agent_id: i64,
    to_agent_id: i64,
) -> DbResult<ContactRecord> {
    let absent = || state_error("contact publication", "committed contact row is absent");
    let identity = |id: i64| {
        let rows = query(
            conn,
            "SELECT a.id AS agent_id, a.name AS agent_name, \
             p.id AS project_id, p.slug AS project_slug, p.human_key AS project_human_key \
             FROM agents a JOIN projects p ON p.id = a.project_id WHERE a.id = ?",
            &[Value::BigInt(id)],
        )?;
        agent(rows.first().ok_or_else(absent)?, "")
    };
    let (from, to) = (identity(from_agent_id)?, identity(to_agent_id)?);
    let rows = query(
        conn,
        "SELECT id, status, reason, created_ts, updated_ts, expires_ts FROM agent_links \
         WHERE a_project_id = ? AND a_agent_id = ? AND b_project_id = ? AND b_agent_id = ?",
        &[
            Value::BigInt(from.project.id),
            Value::BigInt(from.id),
            Value::BigInt(to.project.id),
            Value::BigInt(to.id),
        ],
    )?;
    let row = rows.first().ok_or_else(absent)?;
    contact_between(row, from, to)
}

const PRODUCT_SELECT: &str = "SELECT id AS product_id, product_uid, name AS product_name, \
     created_at AS product_created_at FROM products";
const PRODUCT_LINK_SELECT: &str = "SELECT p.id AS product_id, p.product_uid, p.name AS product_name, \
     p.created_at AS product_created_at, j.id AS project_id, j.slug AS project_slug, \
     j.human_key AS project_human_key, l.created_at AS link_created_at \
     FROM product_project_links l JOIN products p ON p.id = l.product_id \
     JOIN projects j ON j.id = l.project_id";

fn product(row: &Row) -> DbResult<ProductRecord> {
    let record = ProductRecord {
        id: row
            .get_named("product_id")
            .map_err(|e| state_error("product", e))?,
        product_uid: row
            .get_named("product_uid")
            .map_err(|e| state_error("product", e))?,
        name: row
            .get_named("product_name")
            .map_err(|e| state_error("product", e))?,
        created_at: row
            .get_named("product_created_at")
            .map_err(|e| state_error("product", e))?,
    };
    validate_product(&record)?;
    Ok(record)
}

fn product_link(row: &Row) -> DbResult<ProductLinkRecord> {
    let record = ProductLinkRecord {
        product: product(row)?,
        project: project(row, "")?,
        created_at: row
            .get_named("link_created_at")
            .map_err(|e| state_error("product link", e))?,
    };
    validate_product_link(&record)?;
    Ok(record)
}

fn validate_product(record: &ProductRecord) -> DbResult<()> {
    if record.id <= 0 || record.product_uid.trim().is_empty() || record.name.trim().is_empty() {
        return Err(state_error("product", "incomplete product identity"));
    }
    Ok(())
}

fn validate_product_link(record: &ProductLinkRecord) -> DbResult<()> {
    validate_product(&record.product)?;
    if record.project.id <= 0
        || record.project.slug.is_empty()
        || !Path::new(&record.project.human_key).is_absolute()
    {
        return Err(state_error("product link", "incomplete project identity"));
    }
    Ok(())
}

const THREAD_MESSAGE_SELECT: &str = "SELECT m.id, m.project_id, m.sender_id, \
    m.created_ts, m.subject, m.body_md, m.thread_id, \
    p.slug AS project_slug, p.human_key AS project_key, a.name AS sender, \
    a.project_id AS sender_project_id, sp.slug AS sender_project_slug, \
    sp.human_key AS sender_project_key, t.assignment_json AS thread_assignment_json \
    FROM messages m JOIN projects p ON p.id = m.project_id \
    JOIN agents a ON a.id = m.sender_id JOIN projects sp ON sp.id = a.project_id \
    LEFT JOIN message_thread_assignments t ON t.message_id = m.id";

fn thread_assignment_identity(
    row: &Row,
    original_thread_id: Option<String>,
    thread_id: String,
    revision: i64,
) -> DbResult<ThreadAssignmentRecord> {
    let text = |name| {
        row.get_named::<String>(name)
            .map_err(|error| state_error("thread identity", error))
    };
    let number = |name| {
        row.get_named::<i64>(name)
            .map_err(|error| state_error("thread identity", error))
    };
    let body = text("body_md")?;
    let prefix_bytes = body.len() - body.trim_start_matches(['\n', '\r']).len();
    Ok(ThreadAssignmentRecord {
        message_id: number("id")?,
        message_project: ProjectIdentity {
            id: number("project_id")?,
            slug: text("project_slug")?,
            human_key: text("project_key")?,
        },
        sender: AgentIdentity {
            id: number("sender_id")?,
            name: text("sender")?,
            project: ProjectIdentity {
                id: number("sender_project_id")?,
                slug: text("sender_project_slug")?,
                human_key: text("sender_project_key")?,
            },
        },
        message_created_ts: number("created_ts")?,
        message_subject: text("subject")?,
        message_body_sha256: hex::encode(Sha256::digest(body.as_bytes())),
        message_body_prefix: body[..prefix_bytes].to_string(),
        original_thread_id,
        thread_id,
        revision,
    })
}

pub(crate) fn decode_thread_assignment(raw: &str) -> DbResult<ThreadAssignmentRecord> {
    if raw.len() as u64 > MAX_RECORD_BYTES {
        return Err(state_error(
            "thread assignment",
            "record exceeds bounded size limit",
        ));
    }
    let assignment: ThreadAssignmentRecord =
        serde_json::from_str(raw).map_err(|error| state_error("thread assignment", error))?;
    validate_thread_assignment(&assignment)?;
    Ok(assignment)
}

fn validate_thread_assignment(record: &ThreadAssignmentRecord) -> DbResult<()> {
    if record.message_id <= 0
        || record.message_project.id <= 0
        || record.sender.id <= 0
        || record.sender.project.id <= 0
        || record.revision <= 0
        || record.thread_id.trim_matches(' ').is_empty()
        || !record
            .message_body_prefix
            .bytes()
            .all(|byte| matches!(byte, b'\r' | b'\n'))
        || record.message_body_sha256.len() != 64
        || !record
            .message_body_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(state_error(
            "thread assignment",
            "invalid identity, revision, or target",
        ));
    }
    Ok(())
}

fn assignment_from_message_row(row: &Row) -> DbResult<Option<ThreadAssignmentRecord>> {
    let raw: Option<String> = row
        .get_named("thread_assignment_json")
        .map_err(|error| state_error("thread assignment", error))?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let assignment = decode_thread_assignment(&raw)?;
    let current: Option<String> = row
        .get_named("thread_id")
        .map_err(|error| state_error("thread assignment", error))?;
    if current.as_deref() != Some(assignment.thread_id.as_str())
        || thread_assignment_identity(
            row,
            assignment.original_thread_id.clone(),
            assignment.thread_id.clone(),
            assignment.revision,
        )? != assignment
    {
        return Err(state_error(
            "thread assignment",
            "logical thread or immutable message identity disagrees with its assignment",
        ));
    }
    Ok(Some(assignment))
}

/// Return the original archive thread only when the same observation proves
/// the explicit assignment still belongs to the live message.
///
/// The projection retains both logical thread and assignment bytes for
/// retention's recheck.
pub fn archive_thread_id(row: &Row) -> DbResult<Option<String>> {
    if let Some(assignment) = assignment_from_message_row(row)? {
        Ok(assignment.original_thread_id)
    } else {
        row.get_named("thread_id")
            .map_err(|error| state_error("thread assignment", error))
    }
}

pub(crate) fn store_thread_assignment(
    conn: &impl SyncQuery,
    assignment: &ThreadAssignmentRecord,
) -> DbResult<()> {
    validate_thread_assignment(assignment)?;
    let raw = serde_json::to_string(assignment)
        .map_err(|error| state_error("thread assignment encode", error))?;
    if raw.len() as u64 > MAX_RECORD_BYTES {
        return Err(state_error(
            "thread assignment",
            "record exceeds bounded size limit",
        ));
    }
    // SyncQuery serves both database engines and exposes only raw execution.
    // JSON escapes NULs; doubling every quote makes this one SQL text literal.
    conn.execute_raw(&format!(
        "INSERT INTO message_thread_assignments(message_id, assignment_json) VALUES ({}, '{}') \
         ON CONFLICT(message_id) DO UPDATE SET assignment_json = excluded.assignment_json",
        assignment.message_id,
        raw.replace('\'', "''"),
    ))
    .map_err(|error| state_error("thread assignment write", error))?;
    Ok(())
}

/// Record a guarded move inside the caller's existing write transaction,
/// immediately before updating `messages.thread_id`.
///
/// Repeated moves preserve the first exact envelope thread, including NULL
/// and whitespace.
pub fn record_thread_assignment(
    conn: &impl SyncQuery,
    message_id: i64,
    old_raw_thread: Option<&str>,
    target: &str,
) -> DbResult<()> {
    let rows = query(
        conn,
        &format!("{THREAD_MESSAGE_SELECT} WHERE m.id = ?"),
        &[Value::BigInt(message_id)],
    )?;
    let row = rows.first().ok_or_else(|| {
        state_error(
            "thread assignment",
            "message or its immutable identity is missing",
        )
    })?;
    let current: Option<String> = row
        .get_named("thread_id")
        .map_err(|error| state_error("thread assignment", error))?;
    if current.as_deref() != old_raw_thread {
        return Err(state_error("thread assignment", "source thread changed"));
    }
    let mut assignment = if let Some(mut previous) = assignment_from_message_row(row)? {
        previous.revision = previous
            .revision
            .checked_add(1)
            .ok_or_else(|| state_error("thread assignment", "revision space exhausted"))?;
        previous
    } else {
        thread_assignment_identity(row, current, target.to_string(), 1)?
    };
    assignment.thread_id = target.to_string();
    store_thread_assignment(conn, &assignment)
}

fn current_thread_assignment(
    conn: &impl SyncQuery,
    message_id: i64,
) -> DbResult<Option<ThreadAssignmentRecord>> {
    let rows = query(
        conn,
        "SELECT assignment_json FROM message_thread_assignments WHERE message_id = ?",
        &[Value::BigInt(message_id)],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let raw: String = row
        .get_named("assignment_json")
        .map_err(|error| state_error("thread assignment", error))?;
    let assignment = decode_thread_assignment(&raw)?;
    if assignment.message_id != message_id {
        return Err(state_error(
            "thread assignment",
            "ledger key differs from its identity",
        ));
    }
    let messages = query(
        conn,
        &format!("{THREAD_MESSAGE_SELECT} WHERE m.id = ?"),
        &[Value::BigInt(message_id)],
    )?;
    if let Some(message) = messages.first() {
        assignment_from_message_row(message)?;
    } else if !query(
        conn,
        "SELECT id FROM messages WHERE id = ?",
        &[Value::BigInt(message_id)],
    )?
    .is_empty()
    {
        return Err(state_error(
            "thread assignment",
            "live message identity is incomplete",
        ));
    }
    // Retention removes live rows, but their immutable archive and logical
    // assignment remain recoverable through every later baseline.
    Ok(Some(assignment))
}

fn record_name(record: &RecoveryRecord) -> DbResult<String> {
    let (kind, identity) = match record {
        RecoveryRecord::Project(project) => ("project", serde_json::to_vec(project)),
        RecoveryRecord::Agent(agent) => ("agent", serde_json::to_vec(agent)),
        RecoveryRecord::Receipt(receipt) => (
            "receipt",
            serde_json::to_vec(&(
                receipt.message_id,
                &receipt.message_project,
                receipt.message_created_ts,
                &receipt.message_subject,
                &receipt.agent,
                receipt.shared,
            )),
        ),
        RecoveryRecord::Contact(contact) => (
            "contact",
            serde_json::to_vec(&(contact.id, &contact.from, &contact.to)),
        ),
        RecoveryRecord::Product(product) => ("product", serde_json::to_vec(product)),
        RecoveryRecord::ProductLink(link) => ("product-link", serde_json::to_vec(link)),
        RecoveryRecord::ThreadAssignment(assignment) => (
            "thread",
            serde_json::to_vec(&(
                assignment.message_id,
                &assignment.message_project,
                &assignment.sender,
                assignment.message_created_ts,
                &assignment.message_subject,
                &assignment.message_body_sha256,
                &assignment.original_thread_id,
            )),
        ),
    };
    let identity = identity.map_err(|error| state_error("record identity", error))?;
    Ok(format!(
        "{kind}-{}.json",
        hex::encode(Sha256::digest(identity))
    ))
}

fn validate_document(document: &RecordDocument, generation: &str) -> DbResult<()> {
    if document.schema_version != SCHEMA_VERSION || document.generation != generation {
        return Err(state_error(
            "record",
            "schema or database generation mismatch",
        ));
    }
    match &document.record {
        RecoveryRecord::Project(_) | RecoveryRecord::Agent(_) => {}
        RecoveryRecord::Receipt(record) => {
            if record.read_ts.is_none() && record.ack_ts.is_none() {
                return Err(state_error(
                    "receipt",
                    "empty receipt carries no recoverable state",
                ));
            }
        }
        RecoveryRecord::Contact(record) => {
            if !matches!(
                record.status.trim().to_ascii_lowercase().as_str(),
                "pending" | "approved" | "blocked"
            ) {
                return Err(state_error("contact", "unknown contact decision"));
            }
        }
        RecoveryRecord::Product(record) => validate_product(record)?,
        RecoveryRecord::ProductLink(record) => validate_product_link(record)?,
        RecoveryRecord::ThreadAssignment(record) => validate_thread_assignment(record)?,
    }
    Ok(())
}

fn encode_record(generation: &str, mut record: RecoveryRecord) -> DbResult<Vec<u8>> {
    if let RecoveryRecord::Contact(contact) = &mut record {
        contact.status = contact.status.trim().to_ascii_lowercase();
    }
    let document = RecordDocument {
        schema_version: SCHEMA_VERSION,
        generation: generation.to_string(),
        record,
    };
    validate_document(&document, generation)?;
    let mut bytes = serde_json::to_vec(&document).map_err(|e| state_error("encode", e))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(state_error("encode", "record exceeds bounded size limit"));
    }
    Ok(bytes)
}

fn validate_incremental_name(name: &str) -> DbResult<()> {
    let digest = name
        .strip_prefix("receipt-")
        .or_else(|| name.strip_prefix("contact-"))
        .or_else(|| name.strip_prefix("thread-"))
        .or_else(|| name.strip_prefix("product-link-"))
        .or_else(|| name.strip_prefix("product-"))
        .and_then(|suffix| suffix.strip_suffix(".json"));
    if !digest.is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err(state_error(
            "record identity",
            "invalid incremental record filename",
        ));
    }
    Ok(())
}

fn incremental_digest(name: &str, bytes: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"agent-mail-recovery-incremental-v1\0");
    digest.update(name.as_bytes());
    digest.update([0]);
    digest.update(bytes);
    digest.finalize().into()
}

fn read_incremental_record(
    directory: &JournalDirectory,
    name: &str,
    generation: &str,
) -> DbResult<Option<(RecordDocument, [u8; 32])>> {
    validate_incremental_name(name)?;
    let Some(bytes) = read_bytes_bounded(directory, name, MAX_RECORD_BYTES)? else {
        return Ok(None);
    };
    let document: RecordDocument =
        serde_json::from_slice(&bytes).map_err(|error| state_error("record decode", error))?;
    validate_document(&document, generation)?;
    if record_name(&document.record)? != name {
        return Err(state_error(
            "record identity",
            "record does not match its filename",
        ));
    }
    Ok(Some((document, incremental_digest(name, &bytes))))
}

fn verify_incremental_inventory(
    directory: &JournalDirectory,
    expected: &IncrementalInventory,
) -> DbResult<()> {
    let actual = visit_incremental_records(directory, &expected.generation, &mut |_| Ok(()))?;
    if actual != *expected {
        return Err(state_error(
            "incremental inventory",
            "record count or contents differ from the sealed publication",
        ));
    }
    Ok(())
}

/// Preserve the last expected set when resuming an interrupted writer. Only its
/// last write-ahead records can each be in either state; all other keys must
/// still match the previous seal. Reconciliation must never bless a partial copy.
fn publication_inventory(
    state: &LockedState,
    active: Option<&Manifest>,
    generation: &str,
    previous: Option<&ReadRevision>,
) -> DbResult<IncrementalInventory> {
    let Some(active) = active else {
        if previous.is_some_and(|revision| {
            !revision.pending_records.is_empty()
                || revision
                    .inventory
                    .as_ref()
                    .is_some_and(|inventory| inventory.count != 0)
        }) {
            return Err(state_error(
                "incremental inventory",
                "incremental authority exists without its active checkpoint",
            ));
        }
        return Ok(IncrementalInventory::empty(generation));
    };
    let directory = state.generation(&active.generation, false)?;
    let Some(previous) = previous.filter(|revision| revision.inventory.is_some()) else {
        // Version 1 recorded no per-key completeness evidence. Import its
        // existing valid files, then reconcile the live database before sealing.
        return visit_incremental_records(&directory, &active.generation, &mut |_| Ok(()));
    };
    let mut inventory = previous
        .inventory
        .clone()
        .ok_or_else(|| state_error("incremental inventory", "previous seal is missing"))?;
    if inventory.generation != active.generation {
        // A switch can publish its new baseline before the pending revision is
        // advanced. No incremental write is admitted until that advancement.
        if previous.manifest.is_some()
            || !previous.pending_records.is_empty()
            || previous.generation != active.generation
        {
            return Err(state_error(
                "incremental inventory",
                "pending inventory does not cover the active generation",
            ));
        }
        inventory = IncrementalInventory::empty(&active.generation);
        verify_incremental_inventory(&directory, &inventory)?;
        return Ok(inventory);
    }
    for pending in &previous.pending_records {
        let current = read_incremental_record(&directory, &pending.name, &inventory.generation)?
            .map(|(_, digest)| digest);
        if current.as_ref() == Some(&pending.after) {
            inventory.replace(pending.before.as_ref(), &pending.after)?;
        } else if current != pending.before {
            return Err(state_error(
                "incremental inventory",
                "interrupted record matches neither its before nor after contents",
            ));
        }
    }
    if previous.manifest.is_none() {
        verify_incremental_inventory(&directory, &inventory)?;
    }
    Ok(inventory)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GitPendingEntry {
    schema_version: u32,
    /// A missing path requests one complete inventory after upgrading an older
    /// archive or checking it out without its runtime-only publication journal.
    path: Option<String>,
}

fn ensure_git_pending_journal(state: &LockedState) -> DbResult<()> {
    match state
        .directory
        .open_file(GIT_PENDING_FILE, JournalFileMode::Read)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut bytes = serde_json::to_vec(&GitPendingEntry {
                schema_version: SCHEMA_VERSION,
                path: None,
            })
            .map_err(|error| state_error("Git pending initialization", error))?;
            bytes.push(b'\n');
            state
                .directory
                .atomic_write(GIT_PENDING_FILE, |file| file.write_all(&bytes))
                .map_err(|error| state_error("Git pending initialization", error))
        }
        Err(error) => Err(state_error("Git pending open", error)),
    }
}

/// Return the artifact filename and its optional database generation. Runtime
/// locks, temporary files and the outbox itself are never publication inputs.
fn git_artifact_parts(path: &str) -> DbResult<(&str, Option<&str>)> {
    let invalid = || state_error("Git publication", "path is not a recovery artifact");
    let mut parts = path.split('/');
    if parts.next() != Some(DIRECTORY) {
        return Err(invalid());
    }
    let first = parts.next().ok_or_else(invalid)?;
    let Some(name) = parts.next() else {
        return if matches!(
            first,
            MANIFEST_FILE | READ_REVISION_FILE | "delivery-cursor.json"
        ) {
            Ok((first, None))
        } else {
            Err(invalid())
        };
    };
    if parts.next().is_some() {
        return Err(invalid());
    }
    let generation = first.strip_prefix('g').ok_or_else(invalid)?;
    generation_directory(generation)?;
    if !matches!(name, BASELINE_FILE | SUPERSEDED_FILE) && validate_incremental_name(name).is_err()
    {
        return Err(invalid());
    }
    Ok((name, Some(generation)))
}

fn append_git_pending_path(state: &LockedState, path: &str) -> DbResult<()> {
    append_git_pending_paths(state, &[path.to_string()])?;
    state
        .directory
        .sync()
        .map_err(|error| state_error("Git pending sync", error))
}

/// The path debt must reach durable storage before its artifacts can change.
/// A later publisher in any process can then include every changed key with
/// the current completed revision, even if the producer exits before enqueue.
///
/// This flushes the journal but not its name in the directory: the caller must
/// sync the directory, for example with a revision, before changing artifacts.
fn append_git_pending_paths(state: &LockedState, paths: &[String]) -> DbResult<()> {
    ensure_git_pending_journal(state)?;
    let mut lines = Vec::with_capacity(paths.len());
    for path in paths {
        git_artifact_parts(path)?;
        let mut line = serde_json::to_vec(&GitPendingEntry {
            schema_version: SCHEMA_VERSION,
            path: Some(path.clone()),
        })
        .map_err(|error| state_error("Git pending encode", error))?;
        line.push(b'\n');
        if line.len() as u64 > MAX_GIT_PENDING_RECORD_BYTES {
            return Err(state_error(
                "Git pending append",
                "path exceeds bounded record size",
            ));
        }
        lines.push(line);
    }
    let added = lines.iter().map(|line| line.len() as u64).sum::<u64>();
    let mut file = state
        .directory
        .open_file(GIT_PENDING_FILE, JournalFileMode::Append)
        .map_err(|error| state_error("Git pending append", error))?;
    let length = file
        .metadata()
        .map_err(|error| state_error("Git pending metadata", error))?
        .len();
    if length > MAX_GIT_PENDING_BYTES.saturating_sub(added) {
        return Err(state_error(
            "Git pending append",
            "publication debt exceeds bounded size",
        ));
    }
    if length > 0 {
        file.seek(io::SeekFrom::End(-1))
            .map_err(|error| state_error("Git pending tail", error))?;
        let mut last = [0u8];
        file.read_exact(&mut last)
            .map_err(|error| state_error("Git pending tail", error))?;
        if last != *b"\n" {
            return Err(state_error(
                "Git pending tail",
                "incomplete publication record",
            ));
        }
    }
    // One write per line: a process killed between two of them leaves whole
    // lines, and a torn last line would refuse every later publication.
    lines
        .iter()
        .try_for_each(|line| file.write_all(line))
        .and_then(|()| file.sync_all())
        .map_err(|error| state_error("Git pending append", error))?;
    state
        .directory
        .validate_file(GIT_PENDING_FILE, &file)
        .map_err(|error| state_error("Git pending binding", error))
}

#[derive(Default)]
struct GitPublicationPaths {
    paths: BTreeSet<String>,
    bytes: u64,
}

impl GitPublicationPaths {
    fn insert(&mut self, path: String) -> DbResult<()> {
        git_artifact_parts(&path)?;
        if self.paths.contains(&path) {
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(path.len() as u64);
        if self.bytes > MAX_GIT_PENDING_BYTES {
            return Err(state_error(
                "Git publication inventory",
                "paths exceed bounded size",
            ));
        }
        self.paths.insert(path);
        Ok(())
    }
}

fn collect_git_pending_paths(
    state: &LockedState,
    paths: &mut GitPublicationPaths,
) -> DbResult<bool> {
    let file = state
        .directory
        .open_file(GIT_PENDING_FILE, JournalFileMode::Read)
        .map_err(|error| state_error("Git pending open", error))?;
    let length = file
        .metadata()
        .map_err(|error| state_error("Git pending metadata", error))?
        .len();
    if length > MAX_GIT_PENDING_BYTES {
        return Err(state_error(
            "Git pending read",
            "publication debt exceeds bounded size",
        ));
    }
    let mut reader = io::BufReader::new(&file);
    let mut consumed = 0u64;
    let mut inventory = false;
    loop {
        let mut bytes = Vec::new();
        let count = reader
            .by_ref()
            .take(MAX_GIT_PENDING_RECORD_BYTES + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|error| state_error("Git pending read", error))?;
        if count == 0 {
            break;
        }
        consumed = consumed.saturating_add(count as u64);
        if consumed > MAX_GIT_PENDING_BYTES
            || count as u64 > MAX_GIT_PENDING_RECORD_BYTES
            || bytes.last() != Some(&b'\n')
        {
            return Err(state_error(
                "Git pending read",
                "oversized or incomplete publication record",
            ));
        }
        let entry: GitPendingEntry = serde_json::from_slice(&bytes)
            .map_err(|error| state_error("Git pending decode", error))?;
        if entry.schema_version != SCHEMA_VERSION {
            return Err(state_error(
                "Git pending decode",
                "unsupported schema version",
            ));
        }
        if let Some(path) = entry.path {
            paths.insert(path)?;
        } else {
            inventory = true;
        }
    }
    if consumed != length
        || file
            .metadata()
            .map_err(|error| state_error("Git pending metadata", error))?
            .len()
            != length
    {
        return Err(state_error(
            "Git pending read",
            "publication debt changed during inspection",
        ));
    }
    state
        .directory
        .validate_file(GIT_PENDING_FILE, &file)
        .map_err(|error| state_error("Git pending binding", error))?;
    Ok(inventory)
}

/// Legacy archives and fresh Git checkouts have no outbox. Inventory their
/// active generation once; later publications inspect only accumulated debt.
fn collect_git_generation_inventory(
    state: &LockedState,
    manifest: Option<&Manifest>,
    paths: &mut GitPublicationPaths,
) -> DbResult<()> {
    if let Some(manifest) = manifest {
        let directory = state.generation(&manifest.generation, false)?;
        for entry in std::fs::read_dir(directory.directory_path())
            .map_err(|error| state_error("Git generation inventory", error))?
        {
            let name = entry
                .map_err(|error| state_error("Git generation inventory", error))?
                .file_name();
            let Some(name) = name.to_str() else {
                return Err(state_error(
                    "Git generation inventory",
                    "non-UTF-8 recovery filename",
                ));
            };
            if name.starts_with("receipt-")
                || name.starts_with("contact-")
                || name.starts_with("thread-")
                || name.starts_with("product-")
            {
                paths.insert(format!(
                    "{DIRECTORY}/{}/{name}",
                    generation_directory(&manifest.generation)?
                ))?;
            }
        }
    }
    // Retain supersession witnesses too: a restored old database must not
    // reactivate an already abandoned archive generation after a Git checkout.
    for entry in std::fs::read_dir(state.directory.directory_path())
        .map_err(|error| state_error("Git generation inventory", error))?
    {
        let name = entry
            .map_err(|error| state_error("Git generation inventory", error))?
            .file_name();
        let Some(generation) = name.to_str().and_then(|name| name.strip_prefix('g')) else {
            continue;
        };
        let directory = state.generation(generation, false)?;
        if let Some(manifest) = read_json::<Manifest>(&directory, SUPERSEDED_FILE)? {
            validate_manifest(&manifest)?;
            if manifest.generation != generation {
                return Err(state_error(
                    "Git generation inventory",
                    "superseded generation identity mismatch",
                ));
            }
            paths.insert(format!(
                "{DIRECTORY}/{}/{SUPERSEDED_FILE}",
                generation_directory(generation)?
            ))?;
        }
    }
    Ok(())
}

/// Changed records waiting to be published together.
///
/// Publishing a record on its own costs about nine syncs under the recovery
/// lock, all but one for the path journal, the marker and the directories.
/// The records of a batch share those (br-kp1in.13).
struct RecordBatch<'a> {
    state: &'a LockedState,
    root: &'a Path,
    directory: &'a JournalDirectory,
    generation: &'a str,
    revision: &'a mut ReadRevision,
    pending: Vec<PendingRecord>,
    /// The new contents of each pending record, in the same order.
    contents: Vec<Vec<u8>>,
    bytes: u64,
    wrote: bool,
}

impl RecordBatch<'_> {
    /// Add `record` unless the archive already holds it.
    fn push(&mut self, mut record: RecoveryRecord) -> DbResult<()> {
        let name = record_name(&record)?;
        if self.pending.iter().any(|pending| pending.name == name) {
            // This record replaces one of the batch, so that one goes first.
            self.publish()?;
        }
        let previous = read_incremental_record(self.directory, &name, self.generation)?;
        if let Some((previous, _)) = &previous {
            if let (
                RecoveryRecord::ThreadAssignment(current),
                RecoveryRecord::ThreadAssignment(old),
            ) = (&record, &previous.record)
                && (current.revision < old.revision
                    || (current.revision == old.revision && current != old))
            {
                return Err(state_error(
                    "thread assignment publication",
                    "database assignment is older than or conflicts with the archived revision",
                ));
            }
            if let (RecoveryRecord::Receipt(current), RecoveryRecord::Receipt(old)) =
                (&mut record, &previous.record)
            {
                current.read_ts = current.read_ts.into_iter().chain(old.read_ts).min();
                current.ack_ts = current.ack_ts.into_iter().chain(old.ack_ts).min();
            }
            if record == previous.record {
                return Ok(());
            }
        }
        let bytes = encode_record(self.generation, record)?;
        let length = bytes.len() as u64;
        if self.pending.len() == MAX_RECORD_BATCH
            || self.bytes.saturating_add(length) > MAX_RECORD_BYTES
        {
            self.publish()?;
        }
        self.pending.push(PendingRecord {
            after: incremental_digest(&name, &bytes),
            before: previous.map(|(_, digest)| digest),
            name,
        });
        self.contents.push(bytes);
        self.bytes += length;
        Ok(())
    }

    fn publish(&mut self) -> DbResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        let contents = std::mem::take(&mut self.contents);
        self.bytes = 0;
        let mut inventory =
            self.revision.inventory.clone().ok_or_else(|| {
                state_error("record publication", "incremental inventory is missing")
            })?;
        if inventory.generation != self.generation
            || self.revision.manifest.is_some()
            || !self.revision.pending_records.is_empty()
        {
            return Err(state_error(
                "record publication",
                "records do not belong to an admitted pending publication",
            ));
        }
        for record in &pending {
            inventory.replace(record.before.as_ref(), &record.after)?;
        }
        let generation = generation_directory(self.generation)?;
        let paths = pending
            .iter()
            .map(|record| format!("{DIRECTORY}/{generation}/{}", record.name))
            .collect::<Vec<_>>();
        append_git_pending_paths(self.state, &paths)?;
        // Preserve the old seal plus the exact before/after transition of each
        // record before replacing any file. A crash can leave either version
        // of each, but never permits silently recomputing a seal from whatever
        // subset happened to survive.
        self.revision.pending_records = pending;
        // This also flushes the directory that names the journal.
        write_revision(self.state, self.revision)?;
        #[cfg(test)]
        {
            let hook = AFTER_RECORD_INTENT_TEST_HOOK.with(|hook| hook.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let entries = self
            .revision
            .pending_records
            .iter()
            .zip(&contents)
            .map(|(record, bytes)| (record.name.as_str(), bytes.as_slice()))
            .collect::<Vec<_>>();
        self.directory
            .atomic_write_all(&entries)
            .map_err(|error| state_error("record publication", error))?;
        #[cfg(test)]
        {
            let hook = AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| hook.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        self.revision.inventory = Some(inventory);
        self.revision.pending_records.clear();
        note_pending_archive_paths(self.root, paths);
        self.wrote = true;
        Ok(())
    }
}

/// Publish every record that `fill` pushes, and tell whether any changed.
///
/// If `fill` fails, the records it had pushed are still published: they are
/// committed state, and the error leaves the revision unsealed either way.
fn with_record_batch<T>(
    state: &LockedState,
    root: &Path,
    directory: &JournalDirectory,
    generation: &str,
    revision: &mut ReadRevision,
    fill: impl FnOnce(&mut RecordBatch<'_>) -> DbResult<T>,
) -> DbResult<(T, bool)> {
    let mut batch = RecordBatch {
        state,
        root,
        directory,
        generation,
        revision,
        pending: Vec::new(),
        contents: Vec::new(),
        bytes: 0,
        wrote: false,
    };
    let filled = fill(&mut batch);
    let published = batch.publish();
    let value = filled?;
    published?;
    Ok((value, batch.wrote))
}

fn write_record(
    state: &LockedState,
    root: &Path,
    directory: &JournalDirectory,
    generation: &str,
    revision: &mut ReadRevision,
    record: RecoveryRecord,
) -> DbResult<bool> {
    with_record_batch(state, root, directory, generation, revision, |batch| {
        batch.push(record)
    })
    .map(|((), wrote)| wrote)
}

struct BaselineWriter<'a> {
    file: &'a mut File,
    manifest: Manifest,
    digest: Sha256,
}

impl BaselineWriter<'_> {
    fn push(&mut self, record: RecoveryRecord) -> DbResult<()> {
        match &record {
            RecoveryRecord::Project(_) => self.manifest.projects += 1,
            RecoveryRecord::Agent(_) => self.manifest.agents += 1,
            RecoveryRecord::Receipt(_) => self.manifest.receipts += 1,
            RecoveryRecord::Contact(_) => self.manifest.contacts += 1,
            RecoveryRecord::Product(_) => self.manifest.products += 1,
            RecoveryRecord::ProductLink(_) => self.manifest.product_links += 1,
            RecoveryRecord::ThreadAssignment(_) => self.manifest.thread_assignments += 1,
        }
        let bytes = encode_record(&self.manifest.generation, record)?;
        self.file
            .write_all(&bytes)
            .map_err(|error| state_error("baseline write", error))?;
        self.digest.update(&bytes);
        Ok(())
    }
}

fn checkpoint_identities(conn: &impl SyncQuery, writer: &mut BaselineWriter<'_>) -> DbResult<()> {
    let mut last_id = i64::MIN;
    loop {
        let rows = query(
            conn,
            &format!(
                "SELECT id AS project_id, slug AS project_slug, human_key AS project_human_key \
             FROM projects WHERE id > ? ORDER BY id LIMIT {BATCH_ROWS}"
            ),
            &[Value::BigInt(last_id)],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let identity = project(row, "")?;
            last_id = identity.id;
            writer.push(RecoveryRecord::Project(identity))?;
        }
    }
    last_id = i64::MIN;
    loop {
        let rows = query(
            conn,
            &format!(
                "SELECT a.id AS agent_id, a.name AS agent_name, \
             p.id AS project_id, p.slug AS project_slug, p.human_key AS project_human_key \
             FROM agents a JOIN projects p ON p.id = a.project_id \
             WHERE a.id > ? ORDER BY a.id LIMIT {BATCH_ROWS}"
            ),
            &[Value::BigInt(last_id)],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let identity = agent(row, "")?;
            last_id = identity.id;
            writer.push(RecoveryRecord::Agent(identity))?;
        }
    }
    Ok(())
}

/// Every committed receipt, by agent and message, at most [`BATCH_ROWS`] at a
/// time.
///
/// The native engine cannot start a page of the join in the middle: it joins
/// the whole table for each. With 200,000 messages that was 700 pages of about
/// two seconds, at the first start after an upgrade (br-kp1in.116). It does
/// find one agent's receipts at once.
fn visit_current_receipts(
    conn: &impl SyncQuery,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let read = |error: sqlmodel_core::Error| state_error("receipt", error);
    let mut identities = Identities::default();
    for (shared, table) in [
        (false, "message_recipients"),
        (true, "project_mailbox_receipts"),
    ] {
        let agents = query(
            conn,
            &format!(
                "SELECT DISTINCT r.agent_id AS agent_id FROM {table} r \
                 WHERE r.read_ts IS NOT NULL OR r.ack_ts IS NOT NULL ORDER BY r.agent_id"
            ),
            &[],
        )?;
        let page = format!(
            "SELECT r.message_id AS message_id, r.read_ts AS read_ts, r.ack_ts AS ack_ts \
             FROM {table} r WHERE r.agent_id = ? AND r.message_id > ? \
             AND (r.read_ts IS NOT NULL OR r.ack_ts IS NOT NULL) \
             ORDER BY r.message_id LIMIT {BATCH_ROWS}"
        );
        for agent in &agents {
            let agent_id = agent.get_named("agent_id").map_err(read)?;
            let mut last_message = i64::MIN;
            loop {
                let rows = query(
                    conn,
                    &page,
                    &[Value::BigInt(agent_id), Value::BigInt(last_message)],
                )?;
                for record in receipt_records(conn, shared, agent_id, &rows, &mut identities)? {
                    visit(RecoveryRecord::Receipt(record))?;
                }
                match rows.last() {
                    Some(last) if rows.len() == BATCH_ROWS => {
                        last_message = last.get_named("message_id").map_err(read)?;
                    }
                    _ => break,
                }
            }
        }
    }
    Ok(())
}

/// Every committed contact decision whose two agents exist where it says.
fn visit_current_contacts(
    conn: &impl SyncQuery,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let read = |error: sqlmodel_core::Error| state_error("contact", error);
    let mut identities = Identities::default();
    // As the joins did: an agent that is gone or in another project is none.
    let mut party = |row: &Row, agent: &str, project: &str| {
        let agent_id = row.get_named(agent).map_err(read)?;
        let project_id: i64 = row.get_named(project).map_err(read)?;
        let found = identities.agent(conn, agent_id)?;
        DbResult::Ok(found.filter(|agent| agent.project.id == project_id))
    };
    let mut last_id = i64::MIN;
    loop {
        let rows = query(
            conn,
            &format!(
                "SELECT l.id AS id, l.a_project_id AS a_project_id, l.a_agent_id AS a_agent_id, \
                 l.b_project_id AS b_project_id, l.b_agent_id AS b_agent_id, l.status AS status, \
                 l.reason AS reason, l.created_ts AS created_ts, l.updated_ts AS updated_ts, \
                 l.expires_ts AS expires_ts \
                 FROM agent_links l WHERE l.id > ? ORDER BY l.id LIMIT {BATCH_ROWS}"
            ),
            &[Value::BigInt(last_id)],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            last_id = row.get_named("id").map_err(read)?;
            let from = party(row, "a_agent_id", "a_project_id")?;
            let to = party(row, "b_agent_id", "b_project_id")?;
            if let (Some(from), Some(to)) = (from, to) {
                visit(RecoveryRecord::Contact(contact_between(row, from, to)?))?;
            }
        }
    }
    Ok(())
}

fn visit_current_products(
    conn: &impl SyncQuery,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let mut after = i64::MIN;
    loop {
        let rows = query(
            conn,
            &format!("{PRODUCT_SELECT} WHERE id > ? ORDER BY id LIMIT {BATCH_ROWS}"),
            &[Value::BigInt(after)],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let record = product(row)?;
            after = record.id;
            visit(RecoveryRecord::Product(record))?;
        }
    }
    let (mut after_product, mut after_project) = (i64::MIN, i64::MIN);
    loop {
        let rows = query(
            conn,
            &format!(
                "{PRODUCT_LINK_SELECT} WHERE l.product_id > ? \
                 OR (l.product_id = ? AND l.project_id > ?) \
                 ORDER BY l.product_id, l.project_id LIMIT {BATCH_ROWS}"
            ),
            &[
                Value::BigInt(after_product),
                Value::BigInt(after_product),
                Value::BigInt(after_project),
            ],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let record = product_link(row)?;
            after_product = record.product.id;
            after_project = record.project.id;
            visit(RecoveryRecord::ProductLink(record))?;
        }
    }
    Ok(())
}

pub(crate) fn visit_current_thread_assignments(
    conn: &impl SyncQuery,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let mut last_id = i64::MIN;
    loop {
        let rows = query(
            conn,
            &format!(
                "SELECT message_id FROM message_thread_assignments \
                      WHERE message_id > ? ORDER BY message_id LIMIT {BATCH_ROWS}"
            ),
            &[Value::BigInt(last_id)],
        )?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            last_id = row
                .get_named("message_id")
                .map_err(|error| state_error("thread assignment", error))?;
            let assignment = current_thread_assignment(conn, last_id)?.ok_or_else(|| {
                state_error(
                    "thread assignment",
                    "ledger row disappeared during its snapshot",
                )
            })?;
            visit(RecoveryRecord::ThreadAssignment(assignment))?;
        }
    }
    Ok(())
}

fn verify_checkpoint_counts(conn: &impl SyncQuery, manifest: &Manifest) -> DbResult<()> {
    verify_recovery_counts(
        conn,
        &[
            ("projects", manifest.projects),
            ("agents", manifest.agents),
            ("receipts", manifest.receipts),
            ("contacts", manifest.contacts),
            ("thread_assignments", manifest.thread_assignments),
            ("products", manifest.products),
            ("product_links", manifest.product_links),
        ],
    )
}

/// Source rows each checkpoint stream must account for.
///
/// [`verify_recovery_counts`] accepts a stream that is short by exactly the
/// orphans of [`recovery_orphan_lanes`], and looks for those only when a count
/// differs: the joins that find them cost far more than these counts.
const RECOVERY_SOURCE_COUNTS_SQL: &str = "SELECT (SELECT COUNT(*) FROM projects) AS projects, \
     (SELECT COUNT(*) FROM agents) AS agents, \
     (SELECT COUNT(*) FROM message_recipients WHERE read_ts IS NOT NULL OR ack_ts IS NOT NULL) \
       + (SELECT COUNT(*) FROM project_mailbox_receipts \
        WHERE read_ts IS NOT NULL OR ack_ts IS NOT NULL) AS receipts, \
     (SELECT COUNT(*) FROM agent_links) AS contacts, \
     (SELECT COUNT(*) FROM message_thread_assignments) AS thread_assignments, \
     (SELECT COUNT(*) FROM products) AS products, \
     (SELECT COUNT(*) FROM product_project_links) AS product_links";

/// A live row the recovery checkpoint leaves out, because an identity it
/// names is gone.
///
/// The row stays in the database, but an archive-only rebuild cannot be relied
/// on to restore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOrphanRow {
    /// Table holding the row.
    pub table: &'static str,
    /// The row's key, for example `product_id=101 project_id=999`.
    pub key: String,
    /// The missing identities, for example `project`.
    pub missing: String,
}

/// The orphans [`recovery_orphan_rows`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryOrphans {
    /// Row count per table, for the tables that have any.
    pub totals: Vec<(&'static str, u64)>,
    /// Up to the requested number of rows per table, in key order.
    pub rows: Vec<RecoveryOrphanRow>,
}

impl RecoveryOrphans {
    /// Orphan rows across all tables.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.totals.iter().map(|(_, count)| count).sum()
    }
}

/// One table's rows that no checkpoint can restore.
struct OrphanLane {
    /// The [`RECOVERY_SOURCE_COUNTS_SQL`] column that counts the table.
    count: &'static str,
    table: &'static str,
    /// Every table `sql` reads.
    reads: &'static [&'static str],
    /// What `k1` and `k2` are called.
    keys: [&'static str; 2],
    /// Yields `k1`, `k2` and `missing`, without `ORDER BY`.
    sql: String,
}

impl OrphanLane {
    /// How many rows it finds; none when the database lacks a table it reads.
    fn total(&self, conn: &impl SyncQuery) -> DbResult<u64> {
        for table in self.reads {
            let found = query(
                conn,
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
                &[Value::Text((*table).to_string())],
            )?;
            if found.is_empty() {
                return Ok(0);
            }
        }
        let total: i64 = query(
            conn,
            &format!("SELECT COUNT(*) AS n FROM ({})", self.sql),
            &[],
        )?
        .first()
        .ok_or_else(|| state_error("recovery orphans", "missing count row"))?
        .get_named("n")
        .map_err(|error| state_error("recovery orphans", error))?;
        Ok(u64::try_from(total).unwrap_or_default())
    }
}

/// The rows a checkpoint leaves out: each names an agent, project or product
/// that is gone, and every restore needs both identities. The product keeps
/// them as history, so they must not stop a mailbox from opening (GH#404,
/// br-gihfx). [`recovery_orphan_rows`] lists them for `am doctor`.
///
/// Any other row a stream cannot represent still refuses publication, among
/// them a receipt whose message is gone. Joins, not correlated `EXISTS`:
/// `FrankenSQLite` runs those row by row (see `ACTIVE_RESERVATION_PREDICATE`).
fn recovery_orphan_lanes() -> [OrphanLane; 5] {
    let receipts = |table: &'static str, reads: &'static [&'static str]| OrphanLane {
        count: "receipts",
        table,
        reads,
        keys: ["message_id", "agent_id"],
        sql: format!(
            "SELECT r.message_id AS k1, r.agent_id AS k2, \
             CASE WHEN a.id IS NULL THEN 'agent' WHEN ap.id IS NULL THEN 'agent project' \
                  ELSE 'message project' END AS missing \
             FROM {table} r LEFT JOIN agents a ON a.id = r.agent_id \
             LEFT JOIN projects ap ON ap.id = a.project_id \
             LEFT JOIN messages m ON m.id = r.message_id \
             LEFT JOIN projects mp ON mp.id = m.project_id \
             WHERE (r.read_ts IS NOT NULL OR r.ack_ts IS NOT NULL) \
               AND (a.id IS NULL OR ap.id IS NULL OR (m.id IS NOT NULL AND mp.id IS NULL))"
        ),
    };
    [
        OrphanLane {
            count: "agents",
            table: "agents",
            reads: &["agents", "projects"],
            keys: ["id", "project_id"],
            sql: "SELECT a.id AS k1, a.project_id AS k2, 'project' AS missing \
                  FROM agents a LEFT JOIN projects p ON p.id = a.project_id WHERE p.id IS NULL"
                .to_string(),
        },
        receipts(
            "message_recipients",
            &["message_recipients", "agents", "messages", "projects"],
        ),
        receipts(
            "project_mailbox_receipts",
            &["project_mailbox_receipts", "agents", "messages", "projects"],
        ),
        OrphanLane {
            count: "contacts",
            table: "agent_links",
            reads: &["agent_links", "agents", "projects"],
            keys: ["a_agent_id", "b_agent_id"],
            sql: "SELECT l.a_agent_id AS k1, l.b_agent_id AS k2, \
                  rtrim(CASE WHEN a.id IS NULL THEN 'from agent, ' ELSE '' END \
                     || CASE WHEN ap.id IS NULL THEN 'from project, ' ELSE '' END \
                     || CASE WHEN b.id IS NULL THEN 'to agent, ' ELSE '' END \
                     || CASE WHEN bp.id IS NULL THEN 'to project, ' ELSE '' END, ', ') AS missing \
                  FROM agent_links l LEFT JOIN agents a ON a.id = l.a_agent_id \
                  LEFT JOIN projects ap ON ap.id = l.a_project_id \
                  LEFT JOIN agents b ON b.id = l.b_agent_id \
                  LEFT JOIN projects bp ON bp.id = l.b_project_id \
                  WHERE a.id IS NULL OR ap.id IS NULL OR b.id IS NULL OR bp.id IS NULL"
                .to_string(),
        },
        OrphanLane {
            count: "product_links",
            table: "product_project_links",
            reads: &["product_project_links", "products", "projects"],
            keys: ["product_id", "project_id"],
            sql: "SELECT l.product_id AS k1, l.project_id AS k2, \
             CASE WHEN p.id IS NULL AND j.id IS NULL THEN 'product, project' \
                  WHEN p.id IS NULL THEN 'product' ELSE 'project' END AS missing \
             FROM product_project_links l LEFT JOIN products p ON p.id = l.product_id \
             LEFT JOIN projects j ON j.id = l.project_id WHERE p.id IS NULL OR j.id IS NULL"
                .to_string(),
        },
    ]
}

/// List the orphan rows a checkpoint leaves out.
///
/// Returns up to `rows_per_table` exact rows per table plus each table's
/// total. Read-only: nothing is changed or deleted. A table the database does
/// not have contributes nothing.
pub fn recovery_orphan_rows(
    conn: &impl SyncQuery,
    rows_per_table: usize,
) -> DbResult<RecoveryOrphans> {
    let mut report = RecoveryOrphans::default();
    for lane in recovery_orphan_lanes() {
        let total = lane.total(conn)?;
        if total == 0 {
            continue;
        }
        let OrphanLane {
            table, keys, sql, ..
        } = lane;
        report.totals.push((table, total));
        let listed = query(
            conn,
            &format!("{sql} ORDER BY k1, k2 LIMIT {rows_per_table}"),
            &[],
        )?;
        for row in &listed {
            let get = |column: &str| -> DbResult<i64> {
                row.get_named(column)
                    .map_err(|error| state_error("recovery orphans", error))
            };
            report.rows.push(RecoveryOrphanRow {
                table,
                key: format!("{}={} {}={}", keys[0], get("k1")?, keys[1], get("k2")?),
                missing: row
                    .get_named("missing")
                    .map_err(|error| state_error("recovery orphans", error))?,
            });
        }
    }
    Ok(report)
}

fn verify_recovery_counts(conn: &impl SyncQuery, written_counts: &[(&str, u64)]) -> DbResult<()> {
    let counts = query(conn, RECOVERY_SOURCE_COUNTS_SQL, &[])?;
    let counts = counts
        .first()
        .ok_or_else(|| state_error("baseline counts", "missing count row"))?;
    for &(column, written) in written_counts {
        let actual: i64 = counts
            .get_named(column)
            .map_err(|error| state_error("baseline counts", error))?;
        let actual = u64::try_from(actual).unwrap_or_default();
        if actual == written {
            continue;
        }
        let mut orphans = 0;
        for lane in recovery_orphan_lanes() {
            if lane.count == column {
                orphans += lane.total(conn)?;
            }
        }
        if written.checked_add(orphans) != Some(actual) {
            return Err(state_error(
                "baseline counts",
                format!(
                    "{column}: wrote {written} of {actual}; refusing incomplete identity joins"
                ),
            ));
        }
    }
    Ok(())
}

fn stream_checkpoint(
    conn: &impl SyncQuery,
    file: &mut File,
    generation: &str,
) -> DbResult<Manifest> {
    let mut writer = BaselineWriter {
        file,
        manifest: Manifest {
            schema_version: SCHEMA_VERSION,
            generation: generation.to_string(),
            baseline_sha256: String::new(),
            projects: 0,
            agents: 0,
            receipts: 0,
            contacts: 0,
            thread_assignments: 0,
            products: 0,
            product_links: 0,
            product_state_complete: true,
        },
        digest: Sha256::new(),
    };
    checkpoint_identities(conn, &mut writer)?;
    visit_current_products(conn, &mut |record| writer.push(record))?;
    visit_current_receipts(conn, &mut |record| writer.push(record))?;
    visit_current_contacts(conn, &mut |record| writer.push(record))?;
    visit_current_thread_assignments(conn, &mut |record| writer.push(record))?;
    verify_checkpoint_counts(conn, &writer.manifest)?;
    writer.manifest.baseline_sha256 = hex::encode(writer.digest.finalize());
    Ok(writer.manifest)
}

fn publish_checkpoint(
    conn: &impl SyncQuery,
    directory: &JournalDirectory,
    generation: &str,
) -> DbResult<Manifest> {
    crate::sync::with_read_snapshot(conn, || {
        let mut checkpoint = None;
        let publication = directory.atomic_write(BASELINE_FILE, |file| {
            checkpoint = Some(stream_checkpoint(conn, file, generation));
            match checkpoint.as_ref() {
                Some(Ok(_)) => Ok(()),
                Some(Err(error)) => Err(io::Error::other(error.to_string())),
                None => Err(io::Error::other("checkpoint writer did not run")),
            }
        });
        let manifest = checkpoint.ok_or_else(|| {
            state_error("baseline publication", "checkpoint writer was not admitted")
        })??;
        publication.map_err(|error| state_error("baseline publication", error))?;
        Ok(manifest)
    })
    .map_err(|error| state_error("baseline snapshot", error))
}

fn validate_checkpoint_generation(
    state: &LockedState,
    generation: &str,
    active: Option<&Manifest>,
) -> DbResult<()> {
    if active.is_some_and(|manifest| manifest.generation == generation) {
        return Ok(());
    }
    state.validate()?;
    let directory = match JournalDirectory::open(
        &state.directory.directory_path(),
        &generation_directory(generation)?,
        false,
    ) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(state_error("generation directory", error)),
    };
    if read_json::<Manifest>(&directory, SUPERSEDED_FILE)?.is_some() {
        return Err(state_error(
            "checkpoint",
            "refusing to reactivate a superseded database generation; restore the matching archive checkpoint with this database backup, or reconstruct a fresh database from the active archive",
        ));
    }
    for entry in std::fs::read_dir(directory.directory_path())
        .map_err(|error| state_error("generation inventory", error))?
    {
        let name = entry
            .map_err(|error| state_error("generation inventory", error))?
            .file_name();
        let name = name.to_string_lossy();
        if name.starts_with("receipt-")
            || name.starts_with("contact-")
            || name.starts_with("thread-")
            || name.starts_with("product-")
        {
            return Err(state_error(
                "checkpoint",
                "refusing to reactivate an abandoned generation with incremental records",
            ));
        }
    }
    Ok(())
}

fn checkpoint_locked(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
) -> DbResult<Manifest> {
    let active = read_manifest(&state.directory)?;
    if let Some(manifest) = active.as_ref()
        && manifest.generation == generation
    {
        // The baseline was atomically completed before this marker. Hot writes
        // do not scan mailbox history or fsync an unchanged checkpoint.
        state
            .generation(generation, false)?
            .open_file(BASELINE_FILE, JournalFileMode::Read)
            .map_err(|error| state_error("active baseline", error))?;
        return Ok(manifest.clone());
    }
    validate_checkpoint_generation(state, generation, active.as_ref())?;
    let directory = state.generation(generation, true)?;
    if let Some(previous) = active {
        // Record previous activation before changing active.json. An orphan
        // baseline created by an interrupted first publication has no such
        // marker and can safely be regenerated. The old active generation
        // remains usable if the attempted switch fails before publication.
        let prior_directory = state.generation(&previous.generation, false)?;
        let bytes = serde_json::to_vec(&previous)
            .map_err(|error| state_error("superseded manifest encode", error))?;
        let superseded_path = format!(
            "{DIRECTORY}/{}/{SUPERSEDED_FILE}",
            generation_directory(&previous.generation)?
        );
        append_git_pending_path(state, &superseded_path)?;
        prior_directory
            .atomic_write(SUPERSEDED_FILE, |file| file.write_all(&bytes))
            .map_err(|error| state_error("superseded generation publication", error))?;
        note_pending_archive_paths(root, [superseded_path]);
    }
    append_git_pending_path(state, &format!("{DIRECTORY}/{MANIFEST_FILE}"))?;
    append_git_pending_path(
        state,
        &format!(
            "{DIRECTORY}/{}/{BASELINE_FILE}",
            generation_directory(generation)?
        ),
    )?;
    let manifest = publish_checkpoint(conn, &directory, generation)?;
    state.validate()?;
    let bytes =
        serde_json::to_vec(&manifest).map_err(|error| state_error("manifest encode", error))?;
    state
        .directory
        .atomic_write(MANIFEST_FILE, |file| file.write_all(&bytes))
        .map_err(|error| state_error("manifest publication", error))?;
    state.validate()?;
    note_pending_archive_paths(
        root,
        [
            format!("{DIRECTORY}/{MANIFEST_FILE}"),
            format!(
                "{DIRECTORY}/{}/{BASELINE_FILE}",
                generation_directory(generation)?
            ),
        ],
    );
    Ok(manifest)
}

/// Complete interrupted publications or carry retained state into a new
/// checkpoint before publishing a reusable, authoritative revision.
fn reconcile_checkpoint_state(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    revision: &mut ReadRevision,
    incomplete_publication: bool,
) -> DbResult<()> {
    checkpoint_locked(state, conn, root, generation)?;
    let directory = state.generation(generation, false)?;
    with_record_batch(state, root, &directory, generation, revision, |batch| {
        crate::sync::with_read_snapshot(conn, || {
            // A failed publication can outlive the live rows that supplied it.
            // Retention must not let an unrelated writer seal an older receipt or
            // contact decision while its committed replacement remains in the
            // outbox. Publish retained snapshots first, then let current live
            // state win within this same source snapshot. Only the bounded outbox
            // worker acknowledges versions; repairing a seal does not retire debt.
            let pending = inspect_pending_state_source(conn)?;
            if !incomplete_publication && !pending.has_pending {
                // The newly activated baseline already captured every live row.
                // Without retained debt, do not scan and duplicate that history
                // into incremental files on ordinary initialization or upgrades.
                return Ok(());
            }
            visit_pending_state(conn, &pending, |record| batch.push(record))?;
            let mut receipts = 0u64;
            visit_current_receipts(conn, &mut |record| {
                batch.push(record)?;
                receipts += 1;
                Ok(())
            })?;
            let mut contacts = 0u64;
            visit_current_contacts(conn, &mut |record| {
                batch.push(record)?;
                contacts += 1;
                Ok(())
            })?;
            let mut thread_assignments = 0u64;
            visit_current_thread_assignments(conn, &mut |record| {
                batch.push(record)?;
                thread_assignments += 1;
                Ok(())
            })?;
            let (mut products, mut product_links) = (0u64, 0u64);
            visit_current_products(conn, &mut |record| {
                match &record {
                    RecoveryRecord::Product(_) => products += 1,
                    RecoveryRecord::ProductLink(_) => product_links += 1,
                    _ => unreachable!("product visitor only emits products and links"),
                }
                batch.push(record)
            })?;
            // The baseline may predate new projects/agents. Check the two mutable
            // state lanes against their raw table counts so missing identity joins
            // cannot turn a partial refresh into completed publication authority.
            verify_recovery_counts(
                conn,
                &[
                    ("receipts", receipts),
                    ("contacts", contacts),
                    ("thread_assignments", thread_assignments),
                    ("products", products),
                    ("product_links", product_links),
                ],
            )
        })
    })
    .map_err(|error| state_error("incomplete publication reconciliation", error))?;
    state.validate()
}

/// Add product authority to a legacy checkpoint without replacing its baseline.
/// That baseline can contain receipts whose live messages were already retained
/// away. Rebuilding it from only current rows would silently discard that state.
/// The incomplete revision remains visible until every new record, the manifest
/// capability and the final inventory seal have all been published.
fn upgrade_product_checkpoint(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    manifest: &Manifest,
    revision: &mut ReadRevision,
) -> DbResult<()> {
    let directory = state.generation(&manifest.generation, false)?;
    with_record_batch(
        state,
        root,
        &directory,
        &manifest.generation,
        revision,
        |batch| {
            crate::sync::with_read_snapshot(conn, || {
                let pending = inspect_pending_state_source(conn)?;
                if pending.tables[PendingStateKind::Product.index()] {
                    let mut after = 0;
                    while let Some(pending) =
                        next_pending_state(conn, PendingStateKind::Product, after)?
                    {
                        batch.push(pending.record?)?;
                        after = pending.version;
                    }
                }
                let (mut products, mut links) = (0u64, 0u64);
                visit_current_products(conn, &mut |record| {
                    match &record {
                        RecoveryRecord::Product(_) => products += 1,
                        RecoveryRecord::ProductLink(_) => links += 1,
                        _ => unreachable!("product visitor only emits products and links"),
                    }
                    batch.push(record)
                })?;
                verify_recovery_counts(conn, &[("products", products), ("product_links", links)])
            })
        },
    )?;
    let mut upgraded = manifest.clone();
    upgraded.product_state_complete = true;
    let bytes = serde_json::to_vec(&upgraded)
        .map_err(|error| state_error("product checkpoint manifest", error))?;
    let relative = format!("{DIRECTORY}/{MANIFEST_FILE}");
    append_git_pending_path(state, &relative)?;
    state
        .directory
        .atomic_write(MANIFEST_FILE, |file| file.write_all(&bytes))
        .map_err(|error| state_error("product checkpoint publication", error))?;
    note_pending_archive_paths(root, [relative]);
    state.validate()
}

/// Refuse a mailbox whose recovery journals are also linked under another
/// name, for example by a snapshot with `cp -al`. [`ensure_checkpoint`] opens
/// the same files and reports every other fault in them.
pub(crate) fn refuse_linked_journals(root: &Path) -> DbResult<()> {
    let Ok(directory) = JournalDirectory::open(root, DIRECTORY, false) else {
        return Ok(());
    };
    for name in [
        LOCK_FILE,
        MANIFEST_FILE,
        crate::reconstruct_state::CURSOR_FILE,
        crate::reconstruct_state::CURSOR_LOCK,
    ] {
        if let Err(error) = directory.open_file(name, JournalFileMode::Read)
            && error.to_string().contains(LINKED_JOURNAL)
        {
            return Err(state_error("journal", error));
        }
    }
    Ok(())
}

/// Publish the initial consistent baseline unless this generation already has
/// one. The generation's incremental snapshots remain authoritative thereafter.
pub fn ensure_checkpoint(conn: &impl SyncQuery, root: &Path) -> DbResult<Manifest> {
    let state = LockedState::open(root, true)?;
    let generation = ensure_generation(conn)?;
    with_read_revision(&state, conn, root, &generation, |revision| {
        let manifest = checkpoint_locked(&state, conn, root, &generation)?;
        // Startup verifies the existing seal too. Healthy selected-key writers
        // carry the expected inventory without rescanning mailbox history.
        let Some((observed, inventory)) = visit_records_with_inventory(root, |_| Ok(()))? else {
            return Err(state_error(
                "startup checkpoint",
                "completed generation disappeared during validation",
            ));
        };
        if observed != manifest || revision.inventory.as_ref() != Some(&inventory) {
            return Err(state_error(
                "startup checkpoint",
                "incremental inventory or checkpoint differs from the sealed publication",
            ));
        }
        queue_superseded_generations(&state, root)?;
        let directory = state.generation(&generation, false)?;
        // A process may stop after the SQL move commits but before the first
        // journal write. Startup republishes the small assignment ledger from
        // one current snapshot, including retained archive-only messages.
        with_record_batch(&state, root, &directory, &generation, revision, |batch| {
            crate::sync::with_read_snapshot(conn, || {
                visit_current_thread_assignments(conn, &mut |record| batch.push(record))
            })
        })?;
        note_pending_archive_paths(
            root,
            [
                format!("{DIRECTORY}/{MANIFEST_FILE}"),
                format!(
                    "{DIRECTORY}/{}/{BASELINE_FILE}",
                    generation_directory(&generation)?
                ),
            ],
        );
        for entry in std::fs::read_dir(directory.directory_path())
            .map_err(|error| state_error("publication inventory", error))?
        {
            let name = entry
                .map_err(|error| state_error("publication inventory", error))?
                .file_name();
            let Some(name) = name.to_str() else {
                return Err(state_error(
                    "publication inventory",
                    "non-UTF-8 recovery filename",
                ));
            };
            // Recovery filenames are a case-sensitive on-disk schema. A
            // differently cased extension is not a canonical record.
            #[allow(clippy::case_sensitive_file_extension_comparisons)]
            if (name.starts_with("receipt-")
                || name.starts_with("contact-")
                || name.starts_with("thread-")
                || name.starts_with("product-"))
                && name.ends_with(".json")
            {
                note_pending_archive_paths(
                    root,
                    [format!(
                        "{DIRECTORY}/{}/{name}",
                        generation_directory(&generation)?
                    )],
                );
            }
        }
        state.validate()?;
        Ok(manifest)
    })
}

fn queue_superseded_generations(state: &LockedState, root: &Path) -> DbResult<()> {
    for entry in std::fs::read_dir(state.directory.directory_path())
        .map_err(|error| state_error("generation publication inventory", error))?
    {
        let entry =
            entry.map_err(|error| state_error("generation publication inventory", error))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(state_error(
                "generation publication inventory",
                "non-UTF-8 recovery filename",
            ));
        };
        let Some(generation) = name.strip_prefix('g') else {
            continue;
        };
        let directory = state.generation(generation, false)?;
        if let Some(manifest) = read_json::<Manifest>(&directory, SUPERSEDED_FILE)? {
            validate_manifest(&manifest)?;
            if manifest.generation != generation {
                return Err(state_error(
                    "superseded generation",
                    "marker identity differs from its directory",
                ));
            }
            note_pending_archive_paths(root, [format!("{DIRECTORY}/{name}/{SUPERSEDED_FILE}")]);
        }
    }
    Ok(())
}

/// Checkpoint all currently recoverable state on first initialization.
pub fn checkpoint_all(conn: &impl SyncQuery, root: &Path) -> DbResult<Manifest> {
    ensure_checkpoint(conn, root)
}

/// Bind a Git commit's completed witness to every changed recovery artifact.
///
/// The storage publisher holds its own archive locks outside this function;
/// state writers append durable path debt before changing files and never call
/// back into Git while locked. The caller's pending paths are only process-local
/// wakeup hints: they can predate the latest revision or omit another process.
pub fn with_archive_publication<T>(
    root: &Path,
    pending: &[String],
    publish: impl FnOnce(&[String]) -> DbResult<T>,
) -> DbResult<T> {
    publish_locked(&LockedState::open(root, false)?, pending, publish)
}

/// Attempt publication without waiting behind a receipt or checkpoint writer.
///
/// `None` means the state lock was contended; the callback did not run and
/// all durable publication debt remains owed. Other errors stay errors.
pub fn try_with_archive_publication<T>(
    root: &Path,
    pending: &[String],
    publish: impl FnOnce(&[String]) -> DbResult<T>,
) -> DbResult<Option<T>> {
    let Some(state) = LockedState::acquire(root, false, Duration::ZERO)? else {
        return Ok(None);
    };
    publish_locked(&state, pending, publish).map(Some)
}

/// Retain one generation authority while validating its sorted publication
/// paths. Reopening it for every receipt repeats directory discovery under the
/// shared state lock and can silently accept a replaced generation midway
/// through a batch. Leaf opens still revalidate the retained directory, and
/// every artifact rechecks the lock that serializes recovery-state publishers.
#[derive(Default)]
struct GitPublicationReader {
    generation: Option<(String, JournalDirectory)>,
}

impl GitPublicationReader {
    fn directory<'a>(
        &'a mut self,
        state: &'a LockedState,
        generation: Option<&str>,
    ) -> DbResult<&'a JournalDirectory> {
        state.validate()?;
        let Some(generation) = generation else {
            self.generation = None;
            return Ok(&state.directory);
        };
        if self
            .generation
            .as_ref()
            .is_none_or(|(current, _)| current != generation)
        {
            // Close the previous generation before opening its replacement,
            // keeping descriptor use independent of the number of generations.
            self.generation = None;
            self.generation = Some((generation.to_string(), state.generation(generation, false)?));
        }
        self.generation
            .as_ref()
            .map(|(_, directory)| directory)
            .ok_or_else(|| state_error("Git generation", "generation reader is unavailable"))
    }
}

fn publish_locked<T>(
    state: &LockedState,
    pending: &[String],
    publish: impl FnOnce(&[String]) -> DbResult<T>,
) -> DbResult<T> {
    ensure_git_pending_journal(state)?;
    let mut paths = GitPublicationPaths::default();
    for path in pending {
        paths.insert(path.clone())?;
    }
    let inventory = collect_git_pending_paths(state, &mut paths)?;
    let manifest = read_manifest(&state.directory)?;
    if inventory {
        collect_git_generation_inventory(state, manifest.as_ref(), &mut paths)?;
    }
    if let Some(manifest) = &manifest {
        let generation = state.generation(&manifest.generation, false)?;
        generation
            .open_file(BASELINE_FILE, JournalFileMode::Read)
            .map_err(|error| state_error("Git baseline", error))?;
        paths.insert(format!("{DIRECTORY}/{MANIFEST_FILE}"))?;
        paths.insert(format!(
            "{DIRECTORY}/{}/{BASELINE_FILE}",
            generation_directory(&manifest.generation)?
        ))?;
    }
    if let Some(revision) = read_revision(&state.directory)? {
        if revision
            .manifest
            .as_ref()
            .is_some_and(|expected| manifest.as_ref() != Some(expected))
        {
            return Err(state_error(
                "Git publication",
                "completed revision differs from its active manifest",
            ));
        }
        paths.insert(format!("{DIRECTORY}/{READ_REVISION_FILE}"))?;
    }
    // Cursors have a separate lock and a monotonic ceiling, so include their
    // current file even when the originating process's hint was lost.
    match state
        .directory
        .open_file("delivery-cursor.json", JournalFileMode::Read)
    {
        Ok(_) => paths.insert(format!("{DIRECTORY}/delivery-cursor.json"))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(state_error("Git cursor", error)),
    }
    // A write-ahead entry can survive a failed artifact write. Never let Git's
    // missing-path behavior turn that debt into removal of a committed file.
    let mut publication = Vec::with_capacity(paths.paths.len());
    let mut reader = GitPublicationReader::default();
    for path in paths.paths {
        let (name, generation) = git_artifact_parts(&path)?;
        let file = reader
            .directory(state, generation)?
            .open_file(name, JournalFileMode::Read);
        if let Err(error) = file {
            // An interrupted generation switch can leave intent for a baseline
            // that never became active, or for superseding the still-active
            // generation. Neither absent file is current recovery authority.
            // Skip them without touching their existing Git entries, if any.
            let abandoned_switch = manifest.as_ref().is_some_and(|active| {
                generation.is_some_and(|generation| {
                    (name == BASELINE_FILE && generation != active.generation.as_str())
                        || (name == SUPERSEDED_FILE && generation == active.generation.as_str())
                })
            });
            if error.kind() == io::ErrorKind::NotFound && abandoned_switch {
                continue;
            }
            return Err(state_error("Git artifact", error));
        }
        publication.push(path);
    }
    drop(reader);
    let result = publish(&publication)?;
    state.validate()?;
    // On an error or unwind the old debt is untouched. A crash after Git's
    // commit but before this compaction merely republishes the same paths.
    state
        .directory
        .atomic_write(GIT_PENDING_FILE, |_| Ok(()))
        .map_err(|error| state_error("Git pending completion", error))?;
    state.validate()?;
    Ok(result)
}

const PENDING_STATE_RECOVERY_ERROR_PREFIX: &str = "pending coordination recovery refused: ";

/// Source authority observed inside reconstruction's existing read snapshot.
/// Debt may outlive its source rows, so a later merge failure cannot authorize
/// dropping it in favor of an older archive-only candidate.
pub(crate) struct PendingStateRecovery {
    tables: [bool; 3],
    has_pending: bool,
}

impl PendingStateRecovery {
    pub(crate) fn protect_merge<T>(&self, result: DbResult<T>) -> DbResult<T> {
        if self.has_pending {
            result.map_err(protect_pending_state_recovery_error)
        } else {
            result
        }
    }
}

pub(crate) fn is_pending_state_recovery_refusal(error: &DbError) -> bool {
    matches!(error, DbError::Internal(message) if message.starts_with(PENDING_STATE_RECOVERY_ERROR_PREFIX))
}

fn protect_pending_state_recovery_error(error: DbError) -> DbError {
    if is_pending_state_recovery_refusal(&error) {
        error
    } else {
        DbError::Internal(format!(
            "{PENDING_STATE_RECOVERY_ERROR_PREFIX}committed receipt/contact/product snapshots must survive salvage: {error}"
        ))
    }
}

fn pending_state_real_table(conn: &impl SyncQuery, name: &str) -> DbResult<bool> {
    let rows = query(
        conn,
        "SELECT type FROM sqlite_master WHERE name = ? COLLATE NOCASE",
        &[Value::Text(name.to_string())],
    )?;
    if rows.is_empty() {
        return Ok(false);
    }
    if rows.len() != 1
        || rows[0]
            .get_named::<String>("type")
            .map_err(|error| state_error("outbox schema", error))?
            != "table"
    {
        return Err(state_error("outbox schema", "expected one real table"));
    }
    Ok(true)
}

const fn pending_state_payload_columns(kind: PendingStateKind) -> &'static str {
    match kind {
        PendingStateKind::Receipt => {
            "message_id, agent_id, shared, read_ts, ack_ts, message_created_ts, message_subject, \
             message_project_id, message_project_slug, message_project_human_key, \
             agent_name, project_id, project_slug, project_human_key"
        }
        PendingStateKind::Contact => {
            "contact_id AS id, status, reason, created_ts, updated_ts, expires_ts, \
             from_agent_id, from_agent_name, from_project_id, from_project_slug, from_project_human_key, \
             to_agent_id, to_agent_name, to_project_id, to_project_slug, to_project_human_key"
        }
        PendingStateKind::Product => {
            "product_id, product_uid, product_name, product_created_at, \
             project_id, project_slug, project_human_key, link_created_at"
        }
    }
}

/// Recognize legacy sources before any merge can degrade to archive-only.
/// A recorded installation, impostor table, invalid cursor or unreadable schema
/// is a refusal, never evidence that committed publication debt was absent.
pub(crate) fn inspect_pending_state_source(
    conn: &impl SyncQuery,
) -> DbResult<PendingStateRecovery> {
    let inspect = || {
        let mut recovery = PendingStateRecovery {
            tables: [false; 3],
            has_pending: false,
        };
        for kind in PendingStateKind::ALL {
            let table = kind.table();
            if !pending_state_real_table(conn, table)? {
                if pending_state_real_table(conn, crate::schema::MIGRATIONS_TABLE_NAME)?
                    && !query(
                        conn,
                        "SELECT 1 FROM mcp_agent_mail_migrations WHERE id = ? LIMIT 1",
                        &[Value::Text(format!("v1_create_table_{table}"))],
                    )?
                    .is_empty()
                {
                    return Err(state_error(
                        "outbox schema",
                        format!("migration ledger requires missing table {table}"),
                    ));
                }
                continue;
            }
            recovery.tables[kind.index()] = true;
            // Validate even an empty table's complete payload projection.
            query(
                conn,
                &format!(
                    "SELECT version, {} FROM {table} LIMIT 0",
                    pending_state_payload_columns(kind),
                ),
                &[],
            )?;
            if !query(
                conn,
                &format!(
                    "SELECT 1 FROM {table} \
                     WHERE typeof(version) <> 'integer' OR version <= 0 LIMIT 1"
                ),
                &[],
            )?
            .is_empty()
            {
                return Err(state_error("outbox version", "expected a positive integer"));
            }
            let key = match kind {
                PendingStateKind::Receipt => "message_id, agent_id, shared",
                PendingStateKind::Contact => "from_agent_id, to_agent_id",
                PendingStateKind::Product => "product_id, project_id",
            };
            for columns in ["version", key] {
                if !query(
                    conn,
                    &format!(
                        "SELECT 1 FROM {table} GROUP BY {columns} HAVING COUNT(*) > 1 LIMIT 1"
                    ),
                    &[],
                )?
                .is_empty()
                {
                    return Err(state_error(
                        "outbox schema",
                        "duplicate version or snapshot key",
                    ));
                }
            }
            recovery.has_pending |=
                !query(conn, &format!("SELECT 1 FROM {table} LIMIT 1"), &[])?.is_empty();
        }
        Ok(recovery)
    };
    inspect().map_err(protect_pending_state_recovery_error)
}

/// Visit committed snapshots without acknowledging or changing their source.
/// The caller retains the inspected source snapshot for the whole merge. Each
/// payload is size-checked before loading, and no more than one page of them
/// ([`pending_state_page`]) is resident.
pub(crate) fn visit_pending_state(
    conn: &impl SyncQuery,
    recovery: &PendingStateRecovery,
    mut visit: impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let mut replay = || {
        for kind in PendingStateKind::ALL {
            if !recovery.tables[kind.index()] {
                continue;
            }
            let mut after = 0;
            loop {
                let page = pending_state_page(conn, kind, after)?;
                if page.is_empty() {
                    break;
                }
                for (version, record) in page {
                    // Apply the same semantic and encoded-size admission as the
                    // archive publisher, without assigning or writing a generation.
                    encode_record("salvage", record.clone())?;
                    visit(record)?;
                    after = version;
                }
            }
        }
        Ok(())
    };
    replay().map_err(protect_pending_state_recovery_error)
}

#[cfg(test)]
fn pending_state_exists(conn: &impl SyncQuery) -> DbResult<bool> {
    pending_state_exists_in_scope(conn, PendingStateScope::All)
}

fn pending_state_exists_in_scope(
    conn: &impl SyncQuery,
    scope: PendingStateScope,
) -> DbResult<bool> {
    let rows = match scope {
        PendingStateScope::All => query(
            conn,
            "SELECT EXISTS(SELECT 1 FROM recovery_receipt_outbox) \
                    OR EXISTS(SELECT 1 FROM recovery_contact_outbox) \
                    OR EXISTS(SELECT 1 FROM recovery_product_outbox) AS pending",
            &[],
        )?,
        PendingStateScope::ProjectReceipts {
            project_id,
            agent_id,
        } => query(
            conn,
            "SELECT EXISTS(SELECT 1 FROM recovery_receipt_outbox \
             WHERE agent_id = ? AND message_project_id = ?) AS pending",
            &[Value::BigInt(agent_id), Value::BigInt(project_id)],
        )?,
    };
    let pending: i64 = rows
        .first()
        .ok_or_else(|| state_error("outbox", "missing pending-state observation"))?
        .get_named("pending")
        .map_err(|error| state_error("outbox", error))?;
    Ok(pending != 0)
}

struct PendingStateRow {
    version: i64,
    record: DbResult<RecoveryRecord>,
}

fn next_pending_state(
    conn: &impl SyncQuery,
    kind: PendingStateKind,
    after: i64,
) -> DbResult<Option<PendingStateRow>> {
    next_pending_state_in_scope(conn, kind, after, PendingStateScope::All, None)
}

/// The size of a row's texts, for a look at it before they are loaded.
const fn pending_state_text_size(kind: PendingStateKind) -> &'static str {
    match kind {
        PendingStateKind::Receipt => {
            "length(CAST(message_subject AS BLOB)) + length(CAST(message_project_slug AS BLOB)) \
             + length(CAST(message_project_human_key AS BLOB)) + length(CAST(agent_name AS BLOB)) \
             + length(CAST(project_slug AS BLOB)) + length(CAST(project_human_key AS BLOB))"
        }
        PendingStateKind::Contact => {
            "length(CAST(status AS BLOB)) + length(CAST(reason AS BLOB)) \
             + length(CAST(from_agent_name AS BLOB)) + length(CAST(from_project_slug AS BLOB)) \
             + length(CAST(from_project_human_key AS BLOB)) + length(CAST(to_agent_name AS BLOB)) \
             + length(CAST(to_project_slug AS BLOB)) + length(CAST(to_project_human_key AS BLOB))"
        }
        PendingStateKind::Product => {
            "length(CAST(product_uid AS BLOB)) + length(CAST(product_name AS BLOB)) \
             + length(CAST(project_slug AS BLOB)) + length(CAST(project_human_key AS BLOB))"
        }
    }
}

/// The next records of `kind` after version `after`, for a replay of them all:
/// at most [`BATCH_ROWS`], and no more text than a single record may hold.
///
/// A start after a crash replays every record still waiting. With queries of
/// its own for each, 7,300 receipts took 8 seconds before any agent was served.
fn pending_state_page(
    conn: &impl SyncQuery,
    kind: PendingStateKind,
    after: i64,
) -> DbResult<Vec<(i64, RecoveryRecord)>> {
    let table = kind.table();
    let sizes = query(
        conn,
        &format!(
            "SELECT version, {} AS payload_bytes FROM {table} \
             WHERE version > ? ORDER BY version LIMIT {BATCH_ROWS}",
            pending_state_text_size(kind),
        ),
        &[Value::BigInt(after)],
    )?;
    let ambiguous = || {
        state_error(
            "outbox snapshot",
            "selected version disappeared or is ambiguous",
        )
    };
    let mut versions: Vec<i64> = Vec::with_capacity(sizes.len());
    let mut total = 0;
    for row in &sizes {
        let version: i64 = row
            .get_named("version")
            .map_err(|error| state_error("outbox version", error))?;
        if versions.last().is_some_and(|last| version <= *last) {
            return Err(ambiguous());
        }
        let bytes = row
            .get_named::<i64>("payload_bytes")
            .ok()
            .and_then(|bytes| u64::try_from(bytes).ok())
            .filter(|bytes| *bytes <= MAX_RECORD_BYTES)
            .ok_or_else(|| state_error("outbox", "record exceeds bounded size limit"))?;
        if !versions.is_empty() && total + bytes > MAX_RECORD_BYTES {
            break;
        }
        total += bytes;
        versions.push(version);
    }
    let Some(&last) = versions.last() else {
        return Ok(Vec::new());
    };
    // One row more than was measured would show a version that occurs twice.
    let rows = query(
        conn,
        &format!(
            "SELECT version, {} FROM {table} \
             WHERE version > ? AND version <= ? ORDER BY version LIMIT {}",
            pending_state_payload_columns(kind),
            versions.len() + 1,
        ),
        &[Value::BigInt(after), Value::BigInt(last)],
    )?;
    if rows.len() != versions.len() {
        return Err(ambiguous());
    }
    versions
        .into_iter()
        .zip(&rows)
        .map(|(version, row)| {
            let loaded: i64 = row
                .get_named("version")
                .map_err(|error| state_error("outbox version", error))?;
            if loaded != version {
                return Err(ambiguous());
            }
            Ok((version, pending_state_record(kind, row)?))
        })
        .collect()
}

fn next_pending_state_in_scope(
    conn: &impl SyncQuery,
    kind: PendingStateKind,
    after: i64,
    scope: PendingStateScope,
    through: Option<i64>,
) -> DbResult<Option<PendingStateRow>> {
    let text_size = pending_state_text_size(kind);
    // Inspect the size before materializing user-controlled text. Both reads
    // belong to the caller's snapshot, so replacement cannot mix versions.
    let mut params = vec![Value::BigInt(after)];
    let scope_filter = match scope {
        PendingStateScope::All => "",
        PendingStateScope::ProjectReceipts {
            project_id,
            agent_id,
        } => {
            debug_assert!(kind == PendingStateKind::Receipt);
            params.extend([Value::BigInt(agent_id), Value::BigInt(project_id)]);
            " AND agent_id = ? AND message_project_id = ?"
        }
    };
    let upper_filter = if let Some(through) = through {
        params.push(Value::BigInt(through));
        " AND version <= ?"
    } else {
        ""
    };
    let rows = query(
        conn,
        &format!(
            "SELECT version, {text_size} AS payload_bytes FROM {} \
             WHERE version > ?{scope_filter}{upper_filter} ORDER BY version LIMIT 1",
            kind.table(),
        ),
        &params,
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let version = row
        .get_named("version")
        .map_err(|error| state_error("outbox version", error))?;
    let payload_bytes = row
        .get_named::<i64>("payload_bytes")
        .map_err(|error| state_error("outbox size", error));
    if !payload_bytes
        .as_ref()
        .is_ok_and(|bytes| u64::try_from(*bytes).is_ok_and(|bytes| bytes <= MAX_RECORD_BYTES))
    {
        return Ok(Some(PendingStateRow {
            version,
            record: Err(state_error("outbox", "record exceeds bounded size limit")),
        }));
    }
    // Inspect only versions while refusing ambiguity. A second damaged row
    // has not passed the payload-size check and must not be materialized.
    let rows = query(
        conn,
        &format!(
            "SELECT version FROM {} WHERE version = ? LIMIT 2",
            kind.table(),
        ),
        &[Value::BigInt(version)],
    )?;
    if rows.len() != 1 {
        return Err(state_error(
            "outbox snapshot",
            "selected version disappeared or is ambiguous",
        ));
    }
    let columns = pending_state_payload_columns(kind);
    let rows = query(
        conn,
        &format!(
            "SELECT {columns} FROM {} WHERE version = ? LIMIT 1",
            kind.table()
        ),
        &[Value::BigInt(version)],
    )?;
    let row = rows
        .first()
        .ok_or_else(|| state_error("outbox snapshot", "selected version disappeared"))?;
    Ok(Some(PendingStateRow {
        version,
        record: pending_state_record(kind, row),
    }))
}

/// Decode a row read with [`pending_state_payload_columns`].
fn pending_state_record(kind: PendingStateKind, row: &Row) -> DbResult<RecoveryRecord> {
    match kind {
        PendingStateKind::Receipt => row
            .get_named::<i64>("shared")
            .map_err(|error| state_error("outbox receipt", error))
            .and_then(|shared| {
                if !matches!(shared, 0 | 1) {
                    return Err(state_error("outbox receipt", "invalid shared flag"));
                }
                receipt(row, shared == 1).map(RecoveryRecord::Receipt)
            }),
        PendingStateKind::Contact => contact(row).map(RecoveryRecord::Contact),
        PendingStateKind::Product => row
            .get_named::<i64>("project_id")
            .map_err(|error| state_error("outbox product", error))
            .and_then(|project_id| {
                if project_id == 0 {
                    let slug: String = row
                        .get_named("project_slug")
                        .map_err(|error| state_error("outbox product", error))?;
                    let human_key: String = row
                        .get_named("project_human_key")
                        .map_err(|error| state_error("outbox product", error))?;
                    let created_at: i64 = row
                        .get_named("link_created_at")
                        .map_err(|error| state_error("outbox product", error))?;
                    if !slug.is_empty() || !human_key.is_empty() || created_at != 0 {
                        return Err(state_error(
                            "outbox product",
                            "product-only record carries project state",
                        ));
                    }
                    product(row).map(RecoveryRecord::Product)
                } else {
                    product_link(row).map(RecoveryRecord::ProductLink)
                }
            }),
    }
}

fn retire_pending_state(
    conn: &impl SyncQuery,
    completed: &[(PendingStateKind, i64)],
) -> DbResult<()> {
    if completed.is_empty() {
        return Ok(());
    }
    // Take a place in the writer line: its members pass the slot on directly,
    // so a write that only polls for it can wait out its whole busy timeout.
    let _writer_turn = match conn
        .database_path()
        .and_then(crate::turn_queue::sqlite_writer)
    {
        Some(line) => line.wait(Place::Back, SQLITE_WRITER_WAIT, &|| Ok::<(), DbError>(()))?,
        None => None,
    };
    let run = |sql: &str| {
        conn.execute_raw(sql)
            .map_err(|error| state_error("outbox completion", error))
    };
    // Never a lone statement here: after a page conflict the engine repeats an
    // autocommit write for its whole busy timeout, and the conflict can last
    // until another connection commits. In this line no other writer comes, so
    // everyone waited out their turn. An explicit transaction reports the
    // conflict instead, and the records stay queued (br-dw0vz).
    run("BEGIN IMMEDIATE")?;
    let retired = (|| {
        for kind in PendingStateKind::ALL {
            let versions = completed
                .iter()
                .filter(|(completed_kind, _)| *completed_kind == kind)
                .map(|(_, version)| version.to_string())
                .collect::<Vec<_>>();
            if versions.is_empty() {
                continue;
            }
            // Only typed, database-issued integers are interpolated here.
            // Clearing an old version cannot retire a concurrent replacement
            // of its key.
            run(&format!(
                "DELETE FROM {} WHERE version IN ({})",
                kind.table(),
                versions.join(","),
            ))?;
        }
        run("COMMIT")
    })();
    if retired.is_err() {
        // A COMMIT that failed may have ended the transaction already.
        let _ = conn.execute_raw("ROLLBACK");
    }
    retired
}

/// Reconcile an already-checked-out live connection under recovery admission.
///
/// Checkout must precede this call: initializing a cold pool can itself need
/// exclusive recovery admission. The lease spans publication and retirement.
pub fn try_reconcile_pending_state_for_pool(
    pool: &crate::DbPool,
    conn: &crate::DbConn,
    cursor: &mut PendingStateCursor,
    max_records: usize,
    should_continue: &dyn Fn() -> bool,
) -> DbResult<PendingStateReport> {
    if !should_continue() {
        return Ok(PendingStateReport {
            interrupted: true,
            more: true,
            ..PendingStateReport::default()
        });
    }
    if pool.sqlite_path() == ":memory:" {
        return Ok(PendingStateReport::default());
    }
    let Some(_write) = crate::write_barrier::try_begin_write_activity() else {
        return Ok(PendingStateReport {
            contended: true,
            more: true,
            ..PendingStateReport::default()
        });
    };
    if pool.is_closed() {
        return Err(DbError::ResourceBusy(
            "recovery state outbox pool was retired by recovery; retry".to_string(),
        ));
    }
    pool.verify_sqlite_authority("recovery state outbox")?;
    let root = pool.validated_storage_root("recovery state outbox")?;
    try_reconcile_pending_state(conn, root, cursor, max_records, should_continue)
}

/// Publish a bounded page of transaction-coupled receipt/contact snapshots.
///
/// The caller owns live-database write admission and authority for `conn` and
/// `root`. Publication never waits for the state lock. The checkpoint callback
/// is tested between records; once files have changed, their revision seal and
/// exact-version acknowledgement finish even if the turn subsequently expires.
/// At most 32 records are examined, and payloads are published before 8 MiB of
/// them are resident.
///
/// Invalid records abort without sealing: an older approval or stale receipt
/// must never regain authority after its latest state failed publication.
/// Source SQL or archive I/O failures remain errors. No live source row is
/// needed: retention may have removed it after its snapshot was committed.
pub fn try_reconcile_pending_state(
    conn: &impl SyncQuery,
    root: &Path,
    cursor: &mut PendingStateCursor,
    max_records: usize,
    should_continue: &dyn Fn() -> bool,
) -> DbResult<PendingStateReport> {
    try_reconcile_pending_state_in_scope(
        conn,
        root,
        cursor,
        max_records.min(MAX_PENDING_STATE_RECORDS),
        should_continue,
        PendingStateScope::All,
    )
}

#[allow(clippy::too_many_lines)]
fn try_reconcile_pending_state_in_scope(
    conn: &impl SyncQuery,
    root: &Path,
    cursor: &mut PendingStateCursor,
    limit: usize,
    should_continue: &dyn Fn() -> bool,
    scope: PendingStateScope,
) -> DbResult<PendingStateReport> {
    if limit == 0 {
        return Err(state_error(
            "outbox limit",
            "at least one record is required",
        ));
    }
    let mut report = PendingStateReport::default();
    if !should_continue() {
        report.interrupted = true;
        report.more = true;
        return Ok(report);
    }
    // An idle worker has nothing to publish. In particular it must not hold
    // the receipt writers' exclusive archive lock while SQLite is reading an
    // empty outbox, or schedule contention retries merely because Git is busy.
    // Foreground retries must still validate the generation's baseline when
    // their own debt is empty. A diagnostic/nonmigrating pool may not have
    // established it at startup, and missing authority must remain an error.
    if !pending_state_exists_in_scope(conn, scope)? && matches!(scope, PendingStateScope::All) {
        return Ok(report);
    }
    if !should_continue() {
        report.interrupted = true;
        report.more = true;
        return Ok(report);
    }
    let state = match scope {
        PendingStateScope::All => LockedState::acquire(root, true, Duration::ZERO)?,
        // The caller's receipts are committed and its answer waits only for
        // this, so it takes a place in line like every other receipt. Under
        // load the lock is rarely free at the first look, and giving up there
        // failed one `mark_all_read` in three.
        PendingStateScope::ProjectReceipts { .. } => LockedState::open_in_line(root, true)?,
    };
    let Some(state) = state else {
        report.contended = true;
        report.more = true;
        return Ok(report);
    };
    // A different worker may have drained the observed versions before we
    // acquired the lock. Only the under-lock snapshot can authorize changes.
    if !pending_state_exists_in_scope(conn, scope)? && matches!(scope, PendingStateScope::All) {
        return Ok(report);
    }
    let generation = ensure_generation(conn)?;
    let mut completed = Vec::with_capacity(limit.min(FOREGROUND_RECEIPT_PAGE_RECORDS));
    let mut next_cursor = cursor.clone();
    let mut unpublished = false;
    let publication = begin_read_revision(&state, &generation, Unseal::OnChange)?;
    finish_read_revision(&state, conn, root, &generation, publication, |revision| {
        let directory = state.generation(&generation, false)?;
        // Select payloads AFTER checkpoint/reconciliation, under the state
        // lock. Loading an old approval before a newer baseline could otherwise
        // overwrite the latest blocked decision when the old debt is drained.
        let ((), wrote_record) =
            with_record_batch(&state, root, &directory, &generation, revision, |batch| {
                crate::sync::with_read_snapshot(conn, || {
                    // Deliberate full-scope callers may request usize::MAX. Elect a
                    // finite high-water mark in this pinned snapshot so concurrent
                    // receipt arrivals cannot extend the current drain indefinitely.
                    let through = match scope {
                        PendingStateScope::All => None,
                        PendingStateScope::ProjectReceipts {
                            project_id,
                            agent_id,
                        } => {
                            let rows = query(
                                conn,
                                "SELECT version FROM recovery_receipt_outbox \
                         WHERE agent_id = ? AND message_project_id = ? \
                         ORDER BY version DESC LIMIT 1",
                                &[Value::BigInt(agent_id), Value::BigInt(project_id)],
                            )?;
                            Some(rows.first().map_or(Ok(0), |row| {
                                row.get_named("version").map_err(|error| {
                                    state_error("receipt outbox high-water mark", error)
                                })
                            })?)
                        }
                    };
                    let mut finished = match scope {
                        PendingStateScope::All => [false; 3],
                        PendingStateScope::ProjectReceipts { .. } => [false, true, true],
                    };
                    while report.attempted < limit && !finished.iter().all(|done| *done) {
                        if !should_continue() {
                            report.interrupted = true;
                            break;
                        }
                        let kind = match scope {
                            PendingStateScope::All => next_cursor.next_kind(),
                            PendingStateScope::ProjectReceipts { .. } => PendingStateKind::Receipt,
                        };
                        if finished[kind.index()] {
                            continue;
                        }
                        let Some(pending) = next_pending_state_in_scope(
                            conn,
                            kind,
                            *next_cursor.after_mut(kind),
                            scope,
                            through,
                        )?
                        else {
                            *next_cursor.after_mut(kind) = 0;
                            finished[kind.index()] = true;
                            continue;
                        };
                        report.attempted += 1;
                        let record = pending.record?;
                        // Validate before touching this record's inventory entry.
                        // Any refusal leaves the publication incomplete and every
                        // version owed, including already-written records in this batch.
                        encode_record(&generation, record.clone())?;
                        if !should_continue() {
                            report.interrupted = true;
                            break;
                        }
                        batch.push(record)?;
                        *next_cursor.after_mut(kind) = pending.version;
                        completed.push((kind, pending.version));
                    }
                    unpublished = through.is_some_and(|through| {
                        !finished[PendingStateKind::Receipt.index()]
                            && next_cursor.receipt_after < through
                    });
                    Ok(())
                })
            })?;
        // A pass that wrote no record left the archive as its seal describes
        // it, also when its turn ran out before the last one. A new seal would
        // be a commit without content: after 60 busy agents the worker made
        // one every 10 to 20 seconds while it cleared receipts already filed.
        Ok(((), PublicationChange::from_record_writes(wrote_record)))
    })?;
    // The read snapshot has ended and the completed revision is durably sealed.
    // A crash before this acknowledgement only causes idempotent publication.
    if ensure_generation(conn)? != generation {
        return Err(state_error(
            "outbox completion",
            "database generation changed",
        ));
    }
    // Live-database admission still protects this generation. The files and
    // revision are sealed, so SQL acknowledgement must not retain the archive
    // lock while waiting for a writer. Exact versions preserve a newer receipt
    // or contact committed and published during this cleanup.
    drop(state);
    retire_pending_state(conn, &completed)?;
    *cursor = next_cursor;
    report.published = completed.len();
    report.more = match scope {
        PendingStateScope::All => pending_state_exists_in_scope(conn, scope)?,
        // This caller answers for the receipts it found. Looking again here
        // failed a `mark_all_read` that had published all of its own because
        // another receipt was pending by then.
        PendingStateScope::ProjectReceipts { .. } => unpublished,
    };
    Ok(report)
}

/// Persist actual committed direct and shared receipts for the selected agent.
/// Missing/non-recipient message IDs never fabricate a recovery receipt.
pub fn persist_receipts(
    conn: &impl SyncQuery,
    root: &Path,
    agent_id: i64,
    message_ids: &[i64],
) -> DbResult<()> {
    if message_ids.is_empty() {
        return Ok(());
    }
    let state = LockedState::open(root, true)?;
    publish_committed_receipts(&state, conn, root, &[(agent_id, message_ids)])
}

/// [`persist_receipts`] for the database at `sqlite_path`, together with other
/// committed receipts that are waiting for the same lock.
pub(crate) fn persist_receipts_with_waiting(
    conn: &impl SyncQuery,
    sqlite_path: &str,
    root: &Path,
    agent_id: i64,
    message_ids: &[i64],
) -> DbResult<()> {
    static WAITING: LazyLock<SharedLines<(i64, Vec<i64>), ()>> = LazyLock::new(Mutex::default);

    if message_ids.is_empty() {
        return Ok(());
    }
    let own = (agent_id, message_ids.to_vec());
    publish_with_waiting(&WAITING, sqlite_path, root, own, |state, requests| {
        let receipts: Vec<_> = requests
            .iter()
            .map(|(agent_id, ids)| (*agent_id, ids.as_slice()))
            .collect();
        publish_committed_receipts(state, conn, root, &receipts)
    })
}

/// Publish `own` under the recovery-state lock, together with what other
/// callers in the same line want published from the same database.
///
/// All of it has been committed, so whoever holds the lock can reread it. Each
/// caller used to take the lock on its own; under 60 agents about eleven
/// receipts or thirty contact decisions were in line at any time, each keeping
/// a pooled connection from the other agents (br-kp1in.13).
fn publish_with_waiting<T>(
    lines: &SharedLines<T, ()>,
    sqlite_path: &str,
    root: &Path,
    own: T,
    publish: impl Fn(&LockedState, &[&T]) -> DbResult<()>,
) -> DbResult<()> {
    let publishers = crate::turn_queue::recovery_state(root);
    let line = SharedLine::of(lines, sqlite_path, root);
    let waited = line.wait(&publishers, own, LOCK_TIMEOUT, &|| Ok::<(), DbError>(()))?;
    // `place` stays in scope for as long as this call does its own work.
    let (place, turn, deadline) = match waited {
        SharedTurn::Done(()) => return Ok(()),
        SharedTurn::Own {
            place,
            turn,
            deadline,
        } => (place, turn, deadline),
    };
    let taken = line.take(turn.as_ref(), MAX_SHARED_PUBLICATIONS - 1);
    let remaining = deadline.saturating_duration_since(Instant::now());
    // Released before `turn`, so the next in line finds the lock free.
    let state =
        LockedState::acquire(root, true, remaining)?.ok_or_else(receipt_publication_busy)?;
    if !taken.is_empty() {
        let requests: Vec<_> = std::iter::once(place.work()).chain(taken.works()).collect();
        match publish(&state, &requests) {
            Ok(()) => {
                taken.settle(std::iter::repeat(()));
                return Ok(());
            }
            // It may concern only one of them, and must not reach the others.
            Err(error) => tracing::debug!(
                requests = requests.len(),
                %error,
                "shared recovery publication refused; publishing each request on its own"
            ),
        }
    }
    drop(taken);
    publish(&state, &[place.work()])
}

fn publish_committed_receipts(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    receipts: &[(i64, &[i64])],
) -> DbResult<()> {
    let generation = ensure_generation(conn)?;
    let publication = begin_read_revision(state, &generation, Unseal::OnChange)?;
    finish_read_revision(state, conn, root, &generation, publication, |revision| {
        let change = write_all_receipts(state, conn, root, &generation, revision, receipts)?;
        Ok(((), change))
    })
}

pub(crate) fn receipt_publication_busy() -> DbError {
    DbError::ResourceBusy(format!(
        "{ERROR_PREFIX}lock acquisition: {}; recovery completeness is not confirmed",
        fs2::lock_contended_error()
    ))
}

/// Whether `error` is [`receipt_publication_busy`]: a write found the
/// recovery-state lock held (by an archive flush) when it came to publish.
///
/// Writers refuse at once instead of waiting while they hold the SQL writer,
/// so the refused transaction has rolled back and can be rerun whole.
pub(crate) fn is_publication_busy(error: &DbError) -> bool {
    matches!(error, DbError::ResourceBusy(message) if message.starts_with(ERROR_PREFIX))
}

/// Wait, outside any SQL transaction, up to `wait` for the recovery-state lock
/// under `root` to be free. The lock itself is not kept, but the returned turn
/// keeps this process's other publishers from taking it in the meantime.
pub(crate) fn wait_for_publication_lock(
    root: &Path,
    wait: Duration,
    checkpoint: &dyn Fn() -> Result<(), crate::sync::ReceiptWriteError>,
) -> Result<Option<Turn>, crate::sync::ReceiptWriteError> {
    let deadline = Instant::now() + wait;
    let turn = crate::turn_queue::recovery_state(root).wait(Place::Back, wait, checkpoint)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let free = LockedState::acquire_while(root, true, remaining, checkpoint)?.is_some();
    Ok(turn.filter(|_| free))
}

pub(crate) fn receipt_publication_error(error: DbError) -> DbError {
    if is_publication_error(&error) {
        error
    } else {
        state_error("receipt transaction outcome", error)
    }
}

/// Resolve the database generation before opening the receipt transaction.
/// [`Self::open`] then prepares the archive, also before that transaction.
pub(crate) struct ReceiptPublication<'a> {
    root: &'a Path,
    generation: String,
    /// Each agent's message IDs, in the order they are published.
    receipts: Vec<(i64, &'a [i64])>,
}

impl<'a> ReceiptPublication<'a> {
    pub(crate) fn prepare(
        conn: &impl SyncQuery,
        root: &'a Path,
        agent_id: i64,
        message_ids: &'a [i64],
    ) -> DbResult<Self> {
        Self::prepare_shared(conn, root, vec![(agent_id, message_ids)])
    }

    /// Publish the receipts of several requests that share one transaction.
    pub(crate) fn prepare_shared(
        conn: &impl SyncQuery,
        root: &'a Path,
        receipts: Vec<(i64, &'a [i64])>,
    ) -> DbResult<Self> {
        Ok(Self {
            root,
            generation: ensure_generation(conn)?,
            receipts,
        })
    }

    /// Wait for the turn that orders this process's publications. Hold it from
    /// before [`Self::open`] until the publication has ended. `None` means the
    /// wait ran out; the lock itself then decides, as it does between processes.
    pub(crate) fn wait_for_turn(
        &self,
        wait: Duration,
        checkpoint: &dyn Fn() -> Result<(), crate::sync::ReceiptWriteError>,
    ) -> Result<Option<Turn>, crate::sync::ReceiptWriteError> {
        crate::turn_queue::recovery_state(self.root).wait(Place::Back, wait, checkpoint)
    }

    /// Lock the archive and durably withdraw the seal that calls it complete.
    ///
    /// Do this before the SQL transaction begins. Both wait for the disk, and
    /// inside the transaction every other writer waited along, about 30 ms for
    /// each group of receipts (br-kp1in.13). The lock may be held while waiting
    /// for the SQLite writer, because nobody waits for the lock while holding
    /// that writer.
    ///
    /// Without a `turn` the line did not reach us in time. Then only look once.
    pub(crate) fn open(
        &self,
        turn: Option<&Turn>,
        deadline: Instant,
        checkpoint: &dyn Fn() -> Result<(), crate::sync::ReceiptWriteError>,
    ) -> Result<OpenReceiptPublication<'_>, crate::sync::ReceiptWriteError> {
        let wait = turn.map_or(Duration::ZERO, |_| {
            deadline.saturating_duration_since(Instant::now())
        });
        let Some(state) = LockedState::acquire_while(self.root, true, wait, checkpoint)? else {
            return Err(crate::sync::ReceiptWriteError::ArchiveBusy);
        };
        let revision = begin_read_revision(&state, &self.generation, Unseal::Now)?;
        Ok(OpenReceiptPublication {
            publication: self,
            seal: WithdrawnSeal {
                previous: revision.previous_completed.clone(),
                state,
            },
            revision,
        })
    }
}

/// An archive that is locked and no longer called complete, ready for the
/// receipt transaction. Dropping it before COMMIT is attempted restores it.
pub(crate) struct OpenReceiptPublication<'a> {
    publication: &'a ReceiptPublication<'a>,
    revision: PendingReadRevision,
    seal: WithdrawnSeal,
}

/// Puts back the seal that a refused transaction did not need to withdraw.
struct WithdrawnSeal {
    /// `None` once COMMIT is attempted, or if an earlier interrupted
    /// publication had left no complete revision to restore.
    previous: Option<ReadRevision>,
    state: LockedState,
}

impl Drop for WithdrawnSeal {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take()
            && let Err(error) = write_revision(&self.state, &previous)
        {
            // The archive then only counts as incomplete, which the next
            // publication repairs. The refusal itself is what the caller needs.
            tracing::warn!(%error, "archive seal was not restored after a refused receipt");
        }
    }
}

impl OpenReceiptPublication<'_> {
    /// The caller owns the SQLite writer during both callbacks. The checkpoint
    /// only checks liveness, so a refusal there leaves the prior seal valid.
    pub(crate) fn commit<T>(
        self,
        conn: &impl SyncQuery,
        checkpoint: impl FnOnce() -> Result<(), crate::sync::ReceiptWriteError>,
        commit: impl FnOnce() -> Result<T, crate::sync::ReceiptWriteError>,
    ) -> Result<T, crate::sync::ReceiptWriteError> {
        let Self {
            publication,
            revision,
            mut seal,
        } = self;
        let (root, generation) = (publication.root, &publication.generation);
        if &ensure_generation(conn)? != generation {
            return Err(state_error("receipt publication", "database generation changed").into());
        }
        // The withdrawal counts only while the lock is still the archive's own.
        seal.state.validate()?;
        checkpoint()?;
        // An attempted COMMIT may have made the receipt durable even if the
        // reply was lost. Leave the invalidation for reconciliation on error.
        seal.previous = None;
        let value = commit().map_err(crate::sync::ReceiptWriteError::for_publication)?;
        finish_read_revision(&seal.state, conn, root, generation, revision, |revision| {
            let change = write_all_receipts(
                &seal.state,
                conn,
                root,
                generation,
                revision,
                &publication.receipts,
            )?;
            Ok((value, change))
        })
        .map_err(crate::sync::ReceiptWriteError::from)
    }
}

/// Write each agent's receipts for the given message IDs, in order.
fn write_all_receipts(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    revision: &mut ReadRevision,
    receipts: &[(i64, &[i64])],
) -> DbResult<PublicationChange> {
    let directory = state.generation(generation, true)?;
    let ((), wrote) = with_record_batch(state, root, &directory, generation, revision, |batch| {
        for &(agent_id, message_ids) in receipts {
            crate::sync::with_read_snapshot(conn, || {
                for shared in [false, true] {
                    for ids in message_ids.chunks(RECEIPT_LOOKUP_IDS) {
                        for receipt in committed_receipts(conn, shared, agent_id, ids)? {
                            batch.push(RecoveryRecord::Receipt(receipt))?;
                        }
                    }
                }
                Ok(())
            })
            .map_err(|error| state_error("receipt snapshot", error))?;
        }
        Ok(())
    })?;
    state.validate()?;
    Ok(PublicationChange::from_record_writes(wrote))
}

/// Reconcile committed receipts for one project from a finite outbox snapshot.
///
/// A retry may select no unread rows after an earlier database commit whose
/// archive publication failed. The transaction-coupled outbox retains that
/// publication debt without requiring a scan of the agent's settled history.
pub fn persist_project_receipts(
    conn: &impl SyncQuery,
    root: &Path,
    project_id: i64,
    agent_id: i64,
) -> DbResult<()> {
    persist_project_receipts_if_live(conn, root, project_id, agent_id, usize::MAX, &|| true)
}

/// Request-aware foreground publication. Ordinary bounded calls load/write at
/// most 1,000 scoped snapshots. Larger explicit mutation limits keep their
/// corresponding publication budget, and usize::MAX drains one finite snapshot.
/// Scope filtering can still scan pending outbox debt; it is not an indexed-seek
/// guarantee. Initial baseline creation or interrupted-revision repair retains
/// the existing complete-state reconciliation contract.
pub(crate) fn persist_project_receipts_if_live(
    conn: &impl SyncQuery,
    root: &Path,
    project_id: i64,
    agent_id: i64,
    max_records: usize,
    should_continue: &dyn Fn() -> bool,
) -> DbResult<()> {
    let report = try_reconcile_pending_state_in_scope(
        conn,
        root,
        &mut PendingStateCursor::default(),
        max_records.max(FOREGROUND_RECEIPT_PAGE_RECORDS),
        should_continue,
        PendingStateScope::ProjectReceipts {
            project_id,
            agent_id,
        },
    )
    .map_err(|error| {
        // The receipt transaction already committed. Snapshot SAVEPOINT or
        // RELEASE errors must not escape as SQLite/MVCC retry signals, which
        // could make the outer mutation consume another unread batch.
        if matches!(&error, DbError::Internal(_)) && is_publication_error(&error) {
            error
        } else {
            state_error("bulk receipt publication", error)
        }
    })?;
    if report.contended {
        return Err(state_error(
            "bulk receipt publication",
            "publication lock is occupied after the database commit; retry to finish retained receipts",
        ));
    }
    if report.interrupted || report.more {
        // The SQL batch already committed. Do not return a database-lock
        // error that the MVCC wrapper could retry by consuming another batch.
        return Err(state_error(
            "bulk receipt publication",
            "publication is incomplete after the database commit; retry to finish retained receipts",
        ));
    }
    Ok(())
}

/// Publish the current contact decision, reread while holding the publication
/// lock. The timestamps in a delayed caller's earlier return value are not used
/// to order approvals and blocks.
pub fn persist_contact(
    conn: &impl SyncQuery,
    root: &Path,
    from_agent_id: i64,
    to_agent_id: i64,
) -> DbResult<()> {
    let state = LockedState::open(root, true)?;
    publish_committed_contacts(&state, conn, root, &[&(from_agent_id, to_agent_id)])
}

/// [`persist_contact`] for several contacts of the database at `sqlite_path`,
/// together with other committed contact decisions that are waiting for the same
/// lock.
pub(crate) fn persist_contacts_with_waiting(
    conn: &impl SyncQuery,
    sqlite_path: &str,
    root: &Path,
    contacts: &[(i64, i64)],
) -> DbResult<()> {
    static WAITING: LazyLock<SharedLines<Vec<(i64, i64)>, ()>> = LazyLock::new(Mutex::default);

    publish_with_waiting(
        &WAITING,
        sqlite_path,
        root,
        contacts.to_vec(),
        |state, callers| {
            let contacts: Vec<_> = callers.iter().flat_map(|own| own.iter()).collect();
            publish_committed_contacts(state, conn, root, &contacts)
        },
    )
}

fn publish_committed_contacts(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    contacts: &[&(i64, i64)],
) -> DbResult<()> {
    let generation = ensure_generation(conn)?;
    let publication = begin_read_revision(state, &generation, Unseal::OnChange)?;
    finish_read_revision(state, conn, root, &generation, publication, |revision| {
        let directory = state.generation(&generation, true)?;
        let ((), wrote) =
            with_record_batch(state, root, &directory, &generation, revision, |batch| {
                crate::sync::with_read_snapshot(conn, || {
                    for &&(from_agent_id, to_agent_id) in contacts {
                        batch.push(RecoveryRecord::Contact(committed_contact(
                            conn,
                            from_agent_id,
                            to_agent_id,
                        )?))?;
                    }
                    Ok(())
                })
                .map_err(|error| state_error("contact snapshot", error))
            })?;
        state.validate()?;
        Ok(((), PublicationChange::from_record_writes(wrote)))
    })
}

/// Prepare before opening the SQL transaction, then acquire the archive lock
/// without waiting after SQL writer admission. The returned guard bridges the
/// async tracked commit and synchronous durable publication.
pub(crate) struct ProductPublication {
    root: PathBuf,
    generation: String,
}

pub(crate) struct PendingProductPublication {
    root: PathBuf,
    generation: String,
    state: LockedState,
    revision: PendingReadRevision,
}

impl ProductPublication {
    pub(crate) fn prepare(conn: &impl SyncQuery, root: &Path) -> DbResult<Self> {
        Ok(Self {
            root: root.to_path_buf(),
            generation: ensure_generation(conn)?,
        })
    }

    pub(crate) fn before_commit(
        self,
        conn: &impl SyncQuery,
    ) -> DbResult<PendingProductPublication> {
        if ensure_generation(conn)? != self.generation {
            return Err(state_error(
                "product publication",
                "database generation changed",
            ));
        }
        let Some(state) = LockedState::acquire(&self.root, true, Duration::ZERO)? else {
            return Err(receipt_publication_busy());
        };
        let revision = begin_read_revision(&state, &self.generation, Unseal::Now)?;
        Ok(PendingProductPublication {
            root: self.root,
            generation: self.generation,
            state,
            revision,
        })
    }
}

impl PendingProductPublication {
    pub(crate) fn publish(self, conn: &impl SyncQuery, product_id: i64) -> DbResult<()> {
        let Self {
            root,
            generation,
            state,
            revision,
        } = self;
        if ensure_generation(conn)? != generation {
            return Err(state_error(
                "product publication",
                "database generation changed",
            ));
        }
        finish_read_revision(&state, conn, &root, &generation, revision, |revision| {
            write_product(&state, conn, &root, &generation, revision, product_id)?;
            Ok(((), PublicationChange::MayHaveChanged))
        })
    }
}

/// Publish one product and its current associations from one locked snapshot.
///
/// The schema's transaction-coupled outbox retains these complete identities
/// if publication fails or the process exits after the database commit.
pub fn persist_product(conn: &impl SyncQuery, root: &Path, product_id: i64) -> DbResult<()> {
    let state = LockedState::open(root, true)?;
    let generation = ensure_generation(conn)?;
    with_read_revision(&state, conn, root, &generation, |revision| {
        write_product(&state, conn, root, &generation, revision, product_id)
    })
}

fn write_product(
    state: &LockedState,
    conn: &impl SyncQuery,
    root: &Path,
    generation: &str,
    revision: &mut ReadRevision,
    product_id: i64,
) -> DbResult<()> {
    let directory = state.generation(generation, true)?;
    with_record_batch(state, root, &directory, generation, revision, |batch| {
        crate::sync::with_read_snapshot(conn, || {
            let products = query(
                conn,
                &format!("{PRODUCT_SELECT} WHERE id = ?"),
                &[Value::BigInt(product_id)],
            )?;
            if products.len() != 1 {
                return Err(state_error(
                    "product publication",
                    "committed product row is absent or ambiguous",
                ));
            }
            batch.push(RecoveryRecord::Product(product(&products[0])?))?;
            let mut after = i64::MIN;
            let mut written = 0u64;
            loop {
                let rows = query(
                    conn,
                    &format!(
                        "{PRODUCT_LINK_SELECT} WHERE l.product_id = ? AND l.project_id > ? \
                              ORDER BY l.project_id LIMIT {BATCH_ROWS}"
                    ),
                    &[Value::BigInt(product_id), Value::BigInt(after)],
                )?;
                if rows.is_empty() {
                    break;
                }
                for row in &rows {
                    let record = product_link(row)?;
                    after = record.project.id;
                    batch.push(RecoveryRecord::ProductLink(record))?;
                    written += 1;
                }
            }
            let counts = query(
                conn,
                "SELECT COUNT(*) AS n FROM product_project_links WHERE product_id = ?",
                &[Value::BigInt(product_id)],
            )?;
            let actual: i64 = counts
                .first()
                .ok_or_else(|| state_error("product publication", "missing link count"))?
                .get_named("n")
                .map_err(|error| state_error("product publication", error))?;
            if u64::try_from(actual).ok() != Some(written) {
                return Err(state_error(
                    "product publication",
                    "incomplete association identity joins",
                ));
            }
            Ok(())
        })
    })?;
    state.validate()
}

/// Publish the latest committed assignment under the journal's inter-process
/// lock.
///
/// A delayed caller rereads current state, so it cannot overwrite a newer move.
/// Calling this after an unchanged retry also completes prior disk debt.
pub fn persist_thread_assignment(
    conn: &impl SyncQuery,
    root: &Path,
    message_id: i64,
) -> DbResult<Vec<String>> {
    let state = LockedState::open(root, true)?;
    let generation = ensure_generation(conn)?;
    with_read_revision(&state, conn, root, &generation, |revision| {
        let directory = state.generation(&generation, true)?;
        let mut paths = Vec::new();
        crate::sync::with_read_snapshot(conn, || {
            if let Some(assignment) = current_thread_assignment(conn, message_id)? {
                let record = RecoveryRecord::ThreadAssignment(assignment);
                paths.push(format!(
                    "{DIRECTORY}/{}/{}",
                    generation_directory(&generation)?,
                    record_name(&record)?
                ));
                write_record(&state, root, &directory, &generation, revision, record)?;
            }
            Ok(())
        })?;
        state.validate()?;
        Ok(paths)
    })
}

fn checked_baseline(generation: &JournalDirectory, manifest: &Manifest) -> DbResult<File> {
    let mut baseline = generation
        .open_file(BASELINE_FILE, JournalFileMode::Read)
        .map_err(|error| state_error("baseline open", error))?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024].into_boxed_slice();
    loop {
        let size = baseline
            .read(&mut buffer)
            .map_err(|error| state_error("baseline checksum", error))?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    if hex::encode(digest.finalize()) != manifest.baseline_sha256 {
        return Err(state_error(
            "baseline checksum",
            "checkpoint bytes differ from the completed manifest",
        ));
    }
    baseline
        .rewind()
        .map_err(|error| state_error("baseline rewind", error))?;
    Ok(baseline)
}

fn visit_baseline(
    generation: &JournalDirectory,
    manifest: &Manifest,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<()> {
    let baseline = checked_baseline(generation, manifest)?;
    let mut reader = io::BufReader::new(&baseline);
    let mut receipts = 0u64;
    let mut contacts = 0u64;
    let mut projects = 0u64;
    let mut agents = 0u64;
    let mut thread_assignments = 0u64;
    let mut products = 0u64;
    let mut product_links = 0u64;
    loop {
        let mut bytes = Vec::new();
        let size = reader
            .by_ref()
            .take(MAX_RECORD_BYTES + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|error| state_error("baseline read", error))?;
        if size == 0 {
            break;
        }
        if size as u64 > MAX_RECORD_BYTES || bytes.last() != Some(&b'\n') {
            return Err(state_error(
                "baseline read",
                "oversized or incomplete checkpoint record",
            ));
        }
        let document: RecordDocument = serde_json::from_slice(&bytes)
            .map_err(|error| state_error("baseline decode", error))?;
        validate_document(&document, &manifest.generation)?;
        match &document.record {
            RecoveryRecord::Project(_) => projects += 1,
            RecoveryRecord::Agent(_) => agents += 1,
            RecoveryRecord::Receipt(_) => receipts += 1,
            RecoveryRecord::Contact(_) => contacts += 1,
            RecoveryRecord::Product(_) => products += 1,
            RecoveryRecord::ProductLink(_) => product_links += 1,
            RecoveryRecord::ThreadAssignment(_) => thread_assignments += 1,
        }
        visit(document.record)?;
    }
    if projects != manifest.projects
        || agents != manifest.agents
        || receipts != manifest.receipts
        || contacts != manifest.contacts
        || thread_assignments != manifest.thread_assignments
        || products != manifest.products
        || product_links != manifest.product_links
    {
        return Err(state_error(
            "baseline count",
            "checkpoint record counts differ from the completed manifest",
        ));
    }
    generation
        .validate_file(BASELINE_FILE, &baseline)
        .map_err(|error| state_error("baseline binding", error))?;
    Ok(())
}

fn visit_incremental_records(
    directory: &JournalDirectory,
    generation: &str,
    visit: &mut impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<IncrementalInventory> {
    let mut inventory = IncrementalInventory::empty(generation);
    for entry in std::fs::read_dir(directory.directory_path())
        .map_err(|error| state_error("record inventory", error))?
    {
        let entry = entry.map_err(|error| state_error("record inventory", error))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(state_error(
                "record inventory",
                "non-UTF-8 recovery filename",
            ));
        };
        if !name.starts_with("receipt-")
            && !name.starts_with("contact-")
            && !name.starts_with("thread-")
            && !name.starts_with("product-")
        {
            continue;
        }
        let (document, digest) =
            read_incremental_record(directory, name, generation)?.ok_or_else(|| {
                state_error(
                    "record inventory",
                    "recovery record disappeared during inspection",
                )
            })?;
        inventory.replace(None, &digest)?;
        visit(document.record)?;
    }
    Ok(inventory)
}

/// Visit the checked baseline first, followed by per-key updates from its one
/// active generation.
///
/// Missing legacy metadata is `None`; malformed or incomplete
/// metadata is an error and must never be promoted as a successful recovery.
pub fn visit_records(
    root: &Path,
    visit: impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<Option<Manifest>> {
    visit_records_with_inventory(root, visit).map(|records| records.map(|(manifest, _)| manifest))
}

pub(crate) fn visit_records_with_inventory(
    root: &Path,
    mut visit: impl FnMut(RecoveryRecord) -> DbResult<()>,
) -> DbResult<Option<(Manifest, IncrementalInventory)>> {
    let publication_before = read_revision_witness(root).ok().flatten();
    let directory = match JournalDirectory::open(root, DIRECTORY, false) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_error("directory", error)),
    };
    let Some(manifest) = read_manifest(&directory)? else {
        for entry in std::fs::read_dir(directory.directory_path())
            .map_err(|error| state_error("incomplete checkpoint inventory", error))?
        {
            let entry =
                entry.map_err(|error| state_error("incomplete checkpoint inventory", error))?;
            if entry.file_name().to_string_lossy().starts_with('g') {
                return Err(state_error(
                    "manifest",
                    "generation files exist without a completed active checkpoint",
                ));
            }
        }
        return Ok(None);
    };
    let generation = JournalDirectory::open(
        &directory.directory_path(),
        &generation_directory(&manifest.generation)?,
        false,
    )
    .map_err(|error| state_error("generation directory", error))?;
    visit_baseline(&generation, &manifest, &mut visit)?;
    let inventory = visit_incremental_records(&generation, &manifest.generation, &mut visit)?;
    if read_manifest(&directory)?.as_ref() != Some(&manifest) {
        return Err(state_error(
            "manifest",
            "active generation changed while reading recovery state",
        ));
    }
    let publication_after = read_revision_witness(root).ok().flatten();
    if let Some(before) = publication_before
        && publication_after.as_ref() == Some(&before)
        && before.matches_manifest(&manifest)
        && !before.matches_inventory(&inventory)
    {
        return Err(state_error(
            "incremental inventory",
            "record count or contents differ from the sealed publication",
        ));
    }
    Ok(Some((manifest, inventory)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> crate::CanonicalDbConn {
        let conn = crate::CanonicalDbConn::open_memory().unwrap();
        populate_database(&conn);
        conn
    }

    fn populate_database(conn: &impl SyncQuery) {
        conn.execute_raw(
            "CREATE TABLE db_identity (singleton INTEGER PRIMARY KEY, generation_id TEXT NOT NULL);
             CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, human_key TEXT NOT NULL);
             CREATE TABLE agents (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, name TEXT NOT NULL);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, created_ts INTEGER NOT NULL, subject TEXT NOT NULL, sender_id INTEGER NOT NULL DEFAULT 17, body_md TEXT NOT NULL DEFAULT 'body', thread_id TEXT);
             CREATE TABLE message_thread_assignments (message_id INTEGER PRIMARY KEY, assignment_json TEXT NOT NULL);
             CREATE TABLE products (id INTEGER PRIMARY KEY, product_uid TEXT NOT NULL UNIQUE, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL);
             CREATE TABLE product_project_links (product_id INTEGER NOT NULL, project_id INTEGER NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(product_id,project_id));
             CREATE TABLE message_recipients (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id));
             CREATE TABLE project_mailbox_receipts (message_id INTEGER, agent_id INTEGER, read_ts INTEGER, ack_ts INTEGER, PRIMARY KEY(message_id, agent_id));
             CREATE TABLE project_mailbox_deliveries (message_id INTEGER PRIMARY KEY, project_id INTEGER, kind TEXT, delivered_ts INTEGER);
             CREATE TABLE agent_links (id INTEGER PRIMARY KEY, a_project_id INTEGER, a_agent_id INTEGER, b_project_id INTEGER, b_agent_id INTEGER, status TEXT, reason TEXT, created_ts INTEGER, updated_ts INTEGER, expires_ts INTEGER);
             INSERT INTO projects VALUES (7, 'sender-project', '/work/sender'), (19, 'recipient-project', '/work/recipient');
             INSERT INTO agents VALUES (17, 7, 'BlueLake'), (29, 19, 'RedFox');
             INSERT INTO messages(id, project_id, created_ts, subject) VALUES (41, 19, 100, 'Cross-project message'), (52, 19, 200, 'Shared project message');
             INSERT INTO message_recipients VALUES (41, 29, 111, NULL);
             INSERT INTO project_mailbox_receipts VALUES (52, 29, 222, 333);
             INSERT INTO project_mailbox_deliveries VALUES (52, 19, 'to', 200);
             INSERT INTO agent_links VALUES (93, 7, 17, 19, 29, 'ApPrOvEd', 'review', 10, 20, 999999);",
        ).unwrap();
    }

    fn records(root: &Path) -> (Manifest, Vec<RecoveryRecord>) {
        let mut records = Vec::new();
        let manifest = visit_records(root, |record| {
            records.push(record);
            Ok(())
        })
        .unwrap()
        .unwrap();
        (manifest, records)
    }

    fn install_pending_state_schema(conn: &impl SyncQuery) {
        for migration in crate::schema::schema_migrations_base() {
            if matches!(
                migration.id.as_str(),
                "v1_create_table_recovery_receipt_outbox"
                    | "v1_create_table_recovery_contact_outbox"
                    | "v1_create_table_recovery_product_outbox"
            ) || migration.id.starts_with("v38_trg_recovery_")
                || migration.id.starts_with("v41_trg_recovery_product")
                || migration.id == crate::schema::RECOVERY_CONTACT_SOURCE_JOIN_MIGRATION
                || migration.id == crate::schema::RECOVERY_RECEIPT_LOOKUP_MIGRATION
                || migration.id == crate::schema::RECOVERY_RECEIPT_SKIP_MIGRATION
            {
                for sql in crate::schema::migration_sql_statements(&migration) {
                    conn.execute_raw(sql).unwrap();
                }
            }
        }
    }

    fn assert_pending_state_replays_retained_snapshots(conn: &impl SyncQuery, root: &Path) {
        populate_database(conn);
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts = NULL, ack_ts = NULL; \
             UPDATE project_mailbox_receipts SET read_ts = NULL, ack_ts = NULL; \
             UPDATE agent_links SET status = 'pending'",
        )
        .unwrap();
        install_pending_state_schema(conn);
        let manifest = ensure_checkpoint(conn, root).unwrap();
        conn.execute_raw(
            "BEGIN IMMEDIATE; \
             DELETE FROM message_recipients WHERE message_id = 41; \
             INSERT INTO message_recipients VALUES (41,29,111,NULL); \
             UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
             DELETE FROM project_mailbox_receipts WHERE message_id = 52; \
             INSERT INTO project_mailbox_receipts VALUES (52,29,222,NULL); \
             UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52; \
             DELETE FROM agent_links WHERE id = 93; \
             INSERT INTO agent_links VALUES (94,7,17,19,29,'pending','new lifetime',30,40,NULL); \
             UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 94; \
             COMMIT",
        )
        .unwrap_or_else(|error| {
            let observations = [
                (
                    "agents",
                    "SELECT COUNT(*) AS n FROM agents \
                     WHERE (id = 17 AND project_id = 7) OR (id = 29 AND project_id = 19)",
                ),
                (
                    "projects",
                    "SELECT COUNT(*) AS n FROM projects WHERE id IN (7,19)",
                ),
                (
                    "replacement contact",
                    "SELECT COUNT(*) AS n FROM agent_links WHERE id = 94",
                ),
                (
                    "literal contact source",
                    "SELECT COUNT(*) AS n FROM agents a \
                     JOIN projects ap ON ap.id = a.project_id \
                     JOIN agents b ON b.id = 29 AND b.project_id = 19 \
                     JOIN projects bp ON bp.id = b.project_id \
                     WHERE a.id = 17 AND a.project_id = 7",
                ),
            ]
            .map(|(label, sql)| {
                (
                    label,
                    query(conn, sql, &[]).map(|rows| rows[0].get_named::<i64>("n")),
                )
            });
            panic!(
                "{} pending-state mutation failed: {error:?}; {observations:?}",
                std::any::type_name_of_val(conn)
            );
        });
        // Model a process exit before any filesystem publication, followed by
        // retention or metadata cleanup. Only the committed outbox survives.
        conn.execute_raw(
            "DELETE FROM message_recipients; DELETE FROM project_mailbox_receipts; \
             DELETE FROM project_mailbox_deliveries; DELETE FROM messages; DELETE FROM agent_links",
        )
        .unwrap();
        let report = try_reconcile_pending_state(
            conn,
            root,
            &mut PendingStateCursor::default(),
            32,
            &|| true,
        )
        .unwrap();
        assert_eq!((report.attempted, report.published), (3, 3));
        assert!(!report.more);
        assert_sealed_inventory(root);

        // A real reconstruction consumer restores the source-deleted snapshots
        // onto the matching canonical message/identity rows.
        let recovered = database();
        recovered
            .execute_raw(
                "CREATE UNIQUE INDEX recovery_contact_pair ON agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id); \
                 UPDATE message_recipients SET read_ts = NULL, ack_ts = NULL; \
                 UPDATE project_mailbox_receipts SET read_ts = NULL, ack_ts = NULL; \
                 DELETE FROM agent_links",
            )
            .unwrap();
        crate::reconstruct_state::restore(&recovered, root, true, Some(&manifest)).unwrap();
        for (table, read, ack) in [
            ("message_recipients", 111, 444),
            ("project_mailbox_receipts", 222, 555),
        ] {
            let rows = query(
                &recovered,
                &format!("SELECT read_ts, ack_ts FROM {table}"),
                &[],
            )
            .unwrap();
            assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), read);
            assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), ack);
        }
        let rows = query(
            &recovered,
            "SELECT status, updated_ts FROM agent_links",
            &[],
        )
        .unwrap();
        assert_eq!(rows[0].get_named::<String>("status").unwrap(), "blocked");
        assert_eq!(rows[0].get_named::<i64>("updated_ts").unwrap(), 7);
    }

    #[test]
    fn pending_state_salvage_distinguishes_legacy_missing_and_impostor_schema() {
        let legacy = crate::CanonicalDbConn::open_memory().unwrap();
        let recovery = inspect_pending_state_source(&legacy).unwrap();
        assert!(!recovery.has_pending);
        visit_pending_state(&legacy, &recovery, |_| {
            panic!("legacy source has no pending coordination state")
        })
        .unwrap();

        for table in [
            "recovery_receipt_outbox",
            "recovery_contact_outbox",
            "recovery_product_outbox",
        ] {
            let required = crate::CanonicalDbConn::open_memory().unwrap();
            required
                .execute_raw(&format!(
                    "CREATE TABLE mcp_agent_mail_migrations(id TEXT PRIMARY KEY); \
                     INSERT INTO mcp_agent_mail_migrations VALUES('v1_create_table_{table}')"
                ))
                .unwrap();
            let error = inspect_pending_state_source(&required)
                .err()
                .expect("a missing installed outbox must refuse salvage");
            assert!(is_pending_state_recovery_refusal(&error));

            let impostor = crate::CanonicalDbConn::open_memory().unwrap();
            impostor
                .execute_raw(&format!("CREATE VIEW {table} AS SELECT 1 AS version"))
                .unwrap();
            let error = inspect_pending_state_source(&impostor)
                .err()
                .expect("a view cannot attest durable publication debt");
            assert!(is_pending_state_recovery_refusal(&error));
        }

        let incomplete = crate::CanonicalDbConn::open_memory().unwrap();
        incomplete
            .execute_raw("CREATE TABLE recovery_receipt_outbox(version INTEGER PRIMARY KEY)")
            .unwrap();
        assert!(inspect_pending_state_source(&incomplete).is_err());
    }

    #[test]
    fn pending_state_salvage_is_read_only_bounded_and_protects_earlier_merge_errors() {
        let conn = database();
        install_pending_state_schema(&conn);
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
             UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93; \
             PRAGMA query_only = ON; BEGIN DEFERRED",
        )
        .unwrap();

        struct ReadOnlySource<'a>(&'a crate::CanonicalDbConn);
        impl SyncQuery for ReadOnlySource<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                let rows = self.0.query_sync(sql, params)?;
                assert!(rows.len() <= 1, "salvage must page bounded payloads");
                Ok(rows)
            }

            fn execute_raw(&self, _sql: &str) -> Result<(), sqlmodel_core::Error> {
                panic!("salvage must not acknowledge or mutate its source")
            }
        }

        let source = ReadOnlySource(&conn);
        let recovery = inspect_pending_state_source(&source).unwrap();
        let error = recovery
            .protect_merge::<()>(Err(DbError::Sqlite(
                "database disk image is malformed".to_string(),
            )))
            .unwrap_err();
        assert!(is_pending_state_recovery_refusal(&error));
        let mut received = 0;
        visit_pending_state(&source, &recovery, |record| {
            match record {
                RecoveryRecord::Receipt(receipt) => {
                    assert_eq!(receipt.ack_ts, Some(444));
                }
                RecoveryRecord::Contact(contact) => {
                    assert_eq!(contact.status, "blocked");
                }
                _ => panic!("unexpected pending record"),
            }
            received += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(received, 2);
        assert!(pending_state_exists(&conn).unwrap());
        conn.execute_raw("ROLLBACK").unwrap();
    }

    #[test]
    fn pending_state_duplicate_version_cannot_select_one_snapshot() {
        fn check(conn: &impl SyncQuery) {
            populate_database(conn);
            install_pending_state_schema(conn);
            conn.execute_raw(
                "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
                 UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52; \
                 UPDATE agent_links SET status = 'blocked' WHERE id = 93; \
                 INSERT INTO agent_links VALUES (94,19,29,7,17,'approved','reverse',11,21,NULL)",
            )
            .unwrap();
            for kind in [PendingStateKind::Receipt, PendingStateKind::Contact] {
                let first = next_pending_state(conn, kind, 0).unwrap().unwrap();
                first.record.unwrap();
                // Simulate loss of the unique constraint while retaining two
                // different, individually valid source snapshots.
                let table = kind.table();
                conn.execute_raw(&format!(
                    "ALTER TABLE {table} RENAME TO retained_{table}; \
                     CREATE TABLE {table} AS SELECT * FROM retained_{table}; \
                     UPDATE {table} SET version = 1",
                ))
                .unwrap();
                let error = match next_pending_state(conn, kind, 0) {
                    Ok(_) => panic!("ambiguous version selected a snapshot"),
                    Err(error) => error,
                };
                assert!(error.to_string().contains("ambiguous"), "{error}");
                assert_eq!(
                    query(conn, &format!("SELECT COUNT(*) AS n FROM {table}"), &[]).unwrap()[0]
                        .get_named::<i64>("n")
                        .unwrap(),
                    2,
                    "refusal must retain both pending snapshots",
                );
            }
        }
        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    #[test]
    fn pending_state_salvage_refuses_invalid_versions_and_payloads() {
        for invalid in ["version", "oversized", "decision", "duplicate"] {
            let conn = database();
            install_pending_state_schema(&conn);
            conn.execute_raw("UPDATE agent_links SET status = 'blocked' WHERE id = 93")
                .unwrap();
            match invalid {
                "version" => conn
                    .execute_raw("UPDATE recovery_contact_outbox SET version = 0")
                    .unwrap(),
                "oversized" => conn
                    .execute_sync(
                        "UPDATE recovery_contact_outbox SET reason = ?",
                        &[Value::Text(
                            "x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap() + 1),
                        )],
                    )
                    .map(|_| ())
                    .unwrap(),
                "decision" => conn
                    .execute_raw("UPDATE recovery_contact_outbox SET status = 'unknown'")
                    .unwrap(),
                _ => conn
                    .execute_raw(
                        "ALTER TABLE recovery_contact_outbox RENAME TO retained_outbox; \
                         CREATE TABLE recovery_contact_outbox AS \
                         SELECT * FROM retained_outbox UNION ALL SELECT * FROM retained_outbox",
                    )
                    .unwrap(),
            }
            let result = inspect_pending_state_source(&conn).and_then(|recovery| {
                visit_pending_state(&conn, &recovery, |_| {
                    panic!("invalid state must never reach the reconstruction consumer")
                })
            });
            let error = result.unwrap_err();
            assert!(is_pending_state_recovery_refusal(&error), "{invalid}");
            assert!(pending_state_exists(&conn).unwrap());
        }
    }

    #[test]
    fn a_replay_reads_a_long_outbox_in_pages_and_misses_nothing() {
        use std::cell::Cell;

        struct Counted<'a, C> {
            conn: &'a C,
            queries: Cell<usize>,
        }
        impl<C: SyncQuery> SyncQuery for Counted<'_, C> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                self.queries.set(self.queries.get() + 1);
                self.conn.query_sync(sql, params)
            }

            fn execute_raw(&self, _sql: &str) -> Result<(), sqlmodel_core::Error> {
                panic!("a replay must not change its source")
            }
        }

        fn check(conn: &impl SyncQuery) {
            populate_database(conn);
            install_pending_state_schema(conn);
            let rows = (1..=603)
                .map(|id| {
                    format!(
                        "({id}, 29, 0, 111, NULL, 100, 'short', 19, 'recipient-project', \
                         '/work/recipient', 'RedFox', 19, 'recipient-project', '/work/recipient')"
                    )
                })
                .collect::<Vec<_>>();
            for some in rows.chunks(100) {
                conn.execute_raw(&format!(
                    "INSERT INTO recovery_receipt_outbox (message_id, agent_id, shared, read_ts, \
                     ack_ts, message_created_ts, message_subject, message_project_id, \
                     message_project_slug, message_project_human_key, agent_name, project_id, \
                     project_slug, project_human_key) VALUES {}",
                    some.join(","),
                ))
                .unwrap();
            }
            // Three texts of 3 MiB, of which two fill a page.
            conn.execute_raw(
                "UPDATE recovery_receipt_outbox SET message_subject = hex(zeroblob(1572864)) \
                 WHERE message_id > 600",
            )
            .unwrap();
            let recovery = inspect_pending_state_source(conn).unwrap();
            let source = Counted {
                conn,
                queries: Cell::new(0),
            };
            let mut seen = Vec::new();
            visit_pending_state(&source, &recovery, |record| {
                if let RecoveryRecord::Receipt(receipt) = record {
                    seen.push(receipt.message_id);
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, (1..=603).collect::<Vec<i64>>());
            // Four pages of receipts, and a look at each table that ends it.
            assert_eq!(source.queries.get(), 4 * 2 + 3);
        }

        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    #[test]
    fn pending_state_replays_retained_snapshots_on_both_database_engines() {
        let canonical_root = tempfile::tempdir().unwrap();
        assert_pending_state_replays_retained_snapshots(
            &crate::CanonicalDbConn::open_memory().unwrap(),
            canonical_root.path(),
        );
        let runtime_root = tempfile::tempdir().unwrap();
        assert_pending_state_replays_retained_snapshots(
            &crate::DbConn::open_memory().unwrap(),
            runtime_root.path(),
        );
    }

    fn assert_single_contact_source_row(conn: &impl SyncQuery) {
        let links = query(conn, "SELECT * FROM agent_links ORDER BY id", &[]).unwrap();
        assert_eq!(links.len(), 1, "rejected mutation left another contact");
        let row = &links[0];
        assert_eq!(
            [
                "id",
                "a_project_id",
                "a_agent_id",
                "b_project_id",
                "b_agent_id"
            ]
            .map(|name| row.get_named::<i64>(name).unwrap()),
            [93, 7, 17, 19, 29]
        );
        assert_eq!(row.get_named::<String>("status").unwrap(), "blocked");
        assert_eq!(
            row.get_named::<String>("reason").unwrap(),
            "guarded snapshot"
        );
        assert_eq!(row.get_named::<i64>("created_ts").unwrap(), 10);
        assert_eq!(row.get_named::<i64>("updated_ts").unwrap(), 7);
        assert_eq!(row.get_named::<Option<i64>>("expires_ts").unwrap(), None);
        let queued = query(
            conn,
            "SELECT COUNT(*) AS n FROM recovery_contact_outbox",
            &[],
        )
        .unwrap();
        assert_eq!(queued[0].get_named::<i64>("n").unwrap(), 1);
    }

    fn assert_contact_source_guards(conn: &impl SyncQuery) {
        populate_database(conn);
        install_pending_state_schema(conn);
        conn.execute_raw(
            "UPDATE agent_links SET status='blocked', reason='guarded snapshot', \
             created_ts=10, updated_ts=7, expires_ts=NULL WHERE id=93",
        )
        .expect("valid contact must publish its complete snapshot");
        let observe = || {
            let pending = next_pending_state(conn, PendingStateKind::Contact, 0)
                .unwrap()
                .expect("contact snapshot must remain queued");
            let RecoveryRecord::Contact(contact) = pending.record.unwrap() else {
                panic!("wrong pending record kind");
            };
            (pending.version, contact)
        };
        let before = observe();
        assert_eq!(
            before.1,
            ContactRecord {
                id: 93,
                from: AgentIdentity {
                    id: 17,
                    name: "BlueLake".into(),
                    project: ProjectIdentity {
                        id: 7,
                        slug: "sender-project".into(),
                        human_key: "/work/sender".into(),
                    },
                },
                to: AgentIdentity {
                    id: 29,
                    name: "RedFox".into(),
                    project: ProjectIdentity {
                        id: 19,
                        slug: "recipient-project".into(),
                        human_key: "/work/recipient".into(),
                    },
                },
                status: "blocked".into(),
                reason: "guarded snapshot".into(),
                created_ts: 10,
                updated_ts: 7,
                expires_ts: None,
            }
        );
        assert_single_contact_source_row(conn);
        for invalid in [
            "INSERT INTO agent_links VALUES(94,7,999,19,29,'pending','missing sender',30,40,NULL)",
            "INSERT INTO agent_links VALUES(94,7,17,19,999,'pending','missing recipient',30,40,NULL)",
            "UPDATE agent_links SET a_project_id=19 WHERE id=93",
            "UPDATE agent_links SET b_project_id=7 WHERE id=93",
        ] {
            let error = conn
                .execute_raw(invalid)
                .expect_err("invalid contact source");
            assert!(
                error
                    .to_string()
                    .contains("recovery contact source identity is missing")
            );
            assert_eq!(observe(), before, "rejected mutation changed queued truth");
            assert_single_contact_source_row(conn);
        }
        for (id, slug, key) in [
            (7, "sender-project", "/work/sender"),
            (19, "recipient-project", "/work/recipient"),
        ] {
            conn.execute_raw(&format!("DELETE FROM projects WHERE id={id}"))
                .unwrap();
            let error = conn
                .execute_raw("UPDATE agent_links SET status='approved' WHERE id=93")
                .expect_err("missing project must not publish a partial identity");
            assert!(
                error
                    .to_string()
                    .contains("recovery contact source identity is missing")
            );
            assert_eq!(observe(), before);
            assert_single_contact_source_row(conn);
            conn.execute_raw(&format!(
                "INSERT INTO projects VALUES({id},'{slug}','{key}')"
            ))
            .unwrap();
        }
    }

    #[test]
    fn pending_state_contact_source_guards_match_both_engines() {
        assert_contact_source_guards(&crate::CanonicalDbConn::open_memory().unwrap());
        assert_contact_source_guards(&crate::DbConn::open_memory().unwrap());
    }

    struct ReceiptDuringRetirement<'a, C> {
        source: &'a C,
        peer: &'a C,
        root: &'a Path,
        interleaved: std::cell::Cell<bool>,
    }

    impl<C: SyncQuery> SyncQuery for ReceiptDuringRetirement<'_, C> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            self.source.query_sync(sql, params)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            if sql == "BEGIN IMMEDIATE" && !self.interleaved.replace(true) {
                // Pause the actual SQL acknowledgement after publication has
                // sealed. Another connection must be able to commit and
                // publish its newer receipt before this transaction may delete
                // the old one.
                assert_sealed_inventory(self.root);
                self.peer
                    .execute_raw("UPDATE message_recipients SET ack_ts=999 WHERE message_id=41")?;
                persist_receipts(self.peer, self.root, 29, &[41])
                    .expect("sealed outbox cleanup must not hold the archive state lock");
                assert_sealed_inventory(self.root);
            }
            self.source.execute_raw(sql)
        }
    }

    fn assert_retirement_allows_receipt_publication<C: SyncQuery>(conn: &C, peer: &C, root: &Path) {
        conn.execute_raw("UPDATE message_recipients SET read_ts=444 WHERE message_id=41")
            .unwrap();
        let original = next_pending_state(conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .unwrap();
        let source = ReceiptDuringRetirement {
            source: conn,
            peer,
            root,
            interleaved: std::cell::Cell::new(false),
        };
        let mut cursor = PendingStateCursor::default();
        let first = try_reconcile_pending_state(&source, root, &mut cursor, 1, &|| true).unwrap();
        assert!(source.interleaved.get(), "real acknowledgement was paused");
        assert_eq!((first.attempted, first.published, first.more), (1, 1, true));
        let newer = next_pending_state(conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .expect("retiring an old version must retain its concurrent replacement");
        assert!(newer.version > original.version);
        assert!(
            matches!(newer.record.unwrap(), RecoveryRecord::Receipt(receipt)
            if receipt.read_ts == Some(444) && receipt.ack_ts == Some(999))
        );
        let second = try_reconcile_pending_state(conn, root, &mut cursor, 1, &|| true).unwrap();
        assert_eq!(
            (second.attempted, second.published, second.more),
            (1, 1, false)
        );
        assert_sealed_inventory(root);

        let (manifest, _) = records(root);
        let recovered = database();
        recovered
            .execute_raw(
                "CREATE UNIQUE INDEX recovery_contact_pair \
                 ON agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id); \
                 UPDATE message_recipients SET read_ts=NULL, ack_ts=NULL \
                 WHERE message_id=41 AND agent_id=29",
            )
            .unwrap();
        crate::reconstruct_state::restore(&recovered, root, true, Some(&manifest)).unwrap();
        let rows = query(
            &recovered,
            "SELECT read_ts, ack_ts FROM message_recipients WHERE message_id=41 AND agent_id=29",
            &[],
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), 444);
        assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 999);
    }

    fn prepare_retirement_database(conn: &impl SyncQuery, root: &Path) {
        populate_database(conn);
        // Ordinary consuming fetch preserves the first read timestamp. Start
        // unread before sealing the baseline so 444 is a real first read.
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts=NULL, ack_ts=NULL \
             WHERE message_id=41 AND agent_id=29",
        )
        .unwrap();
        install_pending_state_schema(conn);
        ensure_checkpoint(conn, root).unwrap();
    }

    #[test]
    fn pending_state_retirement_releases_archive_lock_before_sql_acknowledgement() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("canonical.sqlite3");
        let root = temporary.path().join("canonical-archive");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        prepare_retirement_database(&conn, &root);
        let peer = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        assert_retirement_allows_receipt_publication(&conn, &peer, &root);

        let path = temporary.path().join("native.sqlite3");
        let root = temporary.path().join("native-archive");
        let conn = crate::DbConn::open_file(path.to_str().unwrap()).unwrap();
        prepare_retirement_database(&conn, &root);
        let peer = crate::DbConn::open_file(path.to_str().unwrap()).unwrap();
        assert_retirement_allows_receipt_publication(&conn, &peer, &root);
    }

    #[test]
    fn a_refused_retirement_keeps_every_record_and_ends_its_transaction() {
        fn check(conn: &impl SyncQuery, root: &Path) {
            prepare_retirement_database(conn, root);
            let contacts = PendingStateKind::Contact.table();
            conn.execute_raw("UPDATE message_recipients SET ack_ts=444 WHERE message_id=41")
                .unwrap();
            conn.execute_raw("UPDATE agent_links SET status='blocked', updated_ts=7 WHERE id=93")
                .unwrap();
            conn.execute_raw(&format!(
                "CREATE TRIGGER keep_contacts BEFORE DELETE ON {contacts} \
                 BEGIN SELECT RAISE(ABORT, 'contacts stay'); END"
            ))
            .unwrap();
            let mut cursor = PendingStateCursor::default();
            let error =
                try_reconcile_pending_state(conn, root, &mut cursor, 32, &|| true).unwrap_err();
            assert!(error.to_string().contains("contacts stay"), "{error}");
            // The receipt went first and must come back with the contact.
            for kind in [PendingStateKind::Receipt, PendingStateKind::Contact] {
                assert!(
                    next_pending_state(conn, kind, 0).unwrap().is_some(),
                    "{} lost its record",
                    kind.table()
                );
            }
            conn.execute_raw("BEGIN IMMEDIATE")
                .expect("the refused retirement must not leave its transaction open");
            conn.execute_raw("ROLLBACK").unwrap();

            conn.execute_raw("DROP TRIGGER keep_contacts").unwrap();
            let retried =
                try_reconcile_pending_state(conn, root, &mut cursor, 32, &|| true).unwrap();
            assert_eq!((retried.published, retried.more), (2, false));
            assert!(!pending_state_exists(conn).unwrap());
        }

        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("canonical.sqlite3");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        check(&conn, &temporary.path().join("canonical-archive"));

        let path = temporary.path().join("native.sqlite3");
        let conn = crate::DbConn::open_file(path.to_str().unwrap()).unwrap();
        check(&conn, &temporary.path().join("native-archive"));
    }

    #[test]
    fn pending_state_survives_reopen_without_a_publication_intent() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("outbox.sqlite3");
        let root = temporary.path().join("archive");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        populate_database(&conn);
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, &root).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        let previous = read_revision_witness(&root).unwrap().unwrap();
        drop(conn);

        let reopened = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        assert_eq!(read_revision_witness(&root).unwrap().unwrap(), previous);
        let report = try_reconcile_pending_state(
            &reopened,
            &root,
            &mut PendingStateCursor::default(),
            1,
            &|| true,
        )
        .unwrap();
        assert_eq!(report.published, 1);
        assert!(!report.more);
        assert_ne!(read_revision_witness(&root).unwrap().unwrap(), previous);
        assert!(records(&root).1.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 && receipt.ack_ts == Some(444))));
        assert_sealed_inventory(&root);
    }

    #[test]
    fn pending_state_cancellation_does_not_skip_the_selected_version() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        let mut cursor = PendingStateCursor::default();
        let checkpoints = std::cell::Cell::new(0);
        let report = try_reconcile_pending_state(&conn, root.path(), &mut cursor, 1, &|| {
            checkpoints.set(checkpoints.get() + 1);
            checkpoints.get() < 4
        })
        .unwrap();
        assert!(report.interrupted && report.more);
        assert_eq!((report.attempted, report.published), (1, 0));
        assert_eq!(cursor.receipt_after, 0);

        conn.execute_raw("UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52")
            .unwrap();
        let report =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 1, &|| true).unwrap();
        assert_eq!(report.published, 1);
        assert!(report.more);
        let remaining =
            query(&conn, "SELECT message_id FROM recovery_receipt_outbox", &[]).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].get_named::<i64>("message_id").unwrap(), 52);
    }

    #[test]
    fn a_replay_that_writes_nothing_keeps_the_seal_even_when_its_turn_runs_out() {
        fn check(conn: &impl SyncQuery) {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            populate_database(conn);
            install_pending_state_schema(conn);
            ensure_checkpoint(conn, root).unwrap();
            conn.execute_raw(
                "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
                 UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52",
            )
            .unwrap();
            // The request files its receipts; clearing the queue is left to
            // the background worker, whose turns end at any point.
            persist_receipts(conn, root, 29, &[41, 52]).unwrap();
            let sealed = read_revision_witness(root).unwrap();
            assert!(sealed.is_some());
            for (calls_allowed, published) in [(3, 0), (4, 1)] {
                let calls = std::cell::Cell::new(0);
                let report = try_reconcile_pending_state(
                    conn,
                    root,
                    &mut PendingStateCursor::default(),
                    32,
                    &|| {
                        calls.set(calls.get() + 1);
                        calls.get() <= calls_allowed
                    },
                )
                .unwrap();
                assert!(report.interrupted && report.more);
                assert_eq!((report.attempted, report.published), (1, published));
                assert_eq!(read_revision_witness(root).unwrap(), sealed);
            }
            let mut cursor = PendingStateCursor::default();
            let rest = try_reconcile_pending_state(conn, root, &mut cursor, 32, &|| true).unwrap();
            assert_eq!((rest.published, rest.more), (1, false));
            assert_eq!(read_revision_witness(root).unwrap(), sealed);
            assert_sealed_inventory(root);
        }

        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    #[test]
    fn pending_state_replacement_survives_acknowledging_an_older_snapshot() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("racing-outbox.sqlite3");
        let root = temporary.path().join("archive");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        conn.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        populate_database(&conn);
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, &root).unwrap();
        conn.execute_raw("UPDATE agent_links SET reason = 'first publication' WHERE id = 93")
            .unwrap();
        let first_version: i64 = query(&conn, "SELECT version FROM recovery_contact_outbox", &[])
            .unwrap()[0]
            .get_named("version")
            .unwrap();
        let peer = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                // A later committed block replaces this exact key while the
                // publisher still reads its earlier WAL snapshot.
                peer.execute_raw(
                    "UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93",
                )
                .unwrap();
            }));
        });
        let mut cursor = PendingStateCursor::default();
        let first = try_reconcile_pending_state(&conn, &root, &mut cursor, 1, &|| true).unwrap();
        assert_eq!(first.published, 1);
        assert!(first.more);
        let pending = query(
            &conn,
            "SELECT version, status FROM recovery_contact_outbox",
            &[],
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].get_named::<i64>("version").unwrap() > first_version);
        assert_eq!(pending[0].get_named::<String>("status").unwrap(), "blocked");
        assert_sealed_inventory(&root);

        // A newer foreground publication may win before the next background
        // turn. Draining its retained version must not restore the old approval.
        persist_contact(&conn, &root, 17, 29).unwrap();
        let second = try_reconcile_pending_state(&conn, &root, &mut cursor, 1, &|| true).unwrap();
        assert_eq!(second.published, 1);
        assert!(!second.more);
        let latest = records(&root)
            .1
            .into_iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::Contact(contact) => Some(contact),
                _ => None,
            })
            .unwrap();
        assert_eq!(latest.status, "blocked");
        assert_eq!(latest.updated_ts, 7);
        assert_sealed_inventory(&root);
    }

    #[test]
    fn pending_state_interrupted_publication_keeps_all_versions_and_cursor() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
             UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93",
        )
        .unwrap();
        let mut cursor = PendingStateCursor::default();
        AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("exit before final publication seal")));
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true)
        }));
        assert!(interrupted.is_err());
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert!(pending_state_exists(&conn).unwrap());
        assert_eq!((cursor.receipt_after, cursor.contact_after), (0, 0));
        let pending = query(
            &conn,
            "SELECT (SELECT COUNT(*) FROM recovery_receipt_outbox) \
                    + (SELECT COUNT(*) FROM recovery_contact_outbox) AS count",
            &[],
        )
        .unwrap();
        assert_eq!(pending[0].get_named::<i64>("count").unwrap(), 2);
        let retried =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
        assert_eq!(retried.published, 2);
        assert!(!retried.more);
        assert_sealed_inventory(root.path());
    }

    fn assert_new_checkpoint_preserves_retained_state(
        conn: &impl SyncQuery,
        root: &Path,
        replace_generation: bool,
    ) {
        let previous = replace_generation.then(|| ensure_checkpoint(&database(), root).unwrap());
        populate_database(conn);
        install_pending_state_schema(conn);
        conn.execute_raw(
            "BEGIN IMMEDIATE; \
             UPDATE message_recipients SET read_ts=777, ack_ts=888; \
             UPDATE project_mailbox_receipts SET read_ts=999, ack_ts=1111; \
             UPDATE agent_links SET status='blocked', updated_ts=7; \
             COMMIT; \
             DELETE FROM message_recipients; DELETE FROM project_mailbox_receipts; \
             DELETE FROM project_mailbox_deliveries; DELETE FROM messages; DELETE FROM agent_links",
        )
        .unwrap();

        // There has been no archive publication in this source generation.
        // Its first baseline has no live receipt/contact rows left to capture.
        let manifest = ensure_checkpoint(conn, root).unwrap();
        assert_eq!((manifest.receipts, manifest.contacts), (0, 0));
        if let Some(previous) = previous {
            assert_ne!(manifest.generation, previous.generation);
        }
        assert_sealed_inventory(root);
        assert!(pending_state_exists(conn).unwrap());
        assert_eq!(
            query(
                conn,
                "SELECT COUNT(*) AS n FROM recovery_receipt_outbox",
                &[]
            )
            .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            2,
            "checkpoint publication must not acknowledge the worker's debt"
        );

        let recovered = database();
        recovered
            .execute_raw(
                "CREATE UNIQUE INDEX recovery_contact_pair \
                 ON agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id); \
                 UPDATE message_recipients SET read_ts=NULL, ack_ts=NULL; \
                 UPDATE project_mailbox_receipts SET read_ts=NULL, ack_ts=NULL; \
                 DELETE FROM agent_links",
            )
            .unwrap();
        crate::reconstruct_state::restore(&recovered, root, true, Some(&manifest)).unwrap();
        for (table, read, ack) in [
            ("message_recipients", 777, 888),
            ("project_mailbox_receipts", 999, 1111),
        ] {
            let rows = query(
                &recovered,
                &format!("SELECT read_ts, ack_ts FROM {table}"),
                &[],
            )
            .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), read);
            assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), ack);
        }
        let contacts = query(
            &recovered,
            "SELECT status, updated_ts FROM agent_links",
            &[],
        )
        .unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0].get_named::<String>("status").unwrap(),
            "blocked"
        );
        assert_eq!(contacts[0].get_named::<i64>("updated_ts").unwrap(), 7);
    }

    #[test]
    fn new_checkpoint_preserves_retained_state_on_both_database_engines() {
        for replace_generation in [false, true] {
            let canonical_root = tempfile::tempdir().unwrap();
            assert_new_checkpoint_preserves_retained_state(
                &crate::CanonicalDbConn::open_memory().unwrap(),
                canonical_root.path(),
                replace_generation,
            );
            let runtime_root = tempfile::tempdir().unwrap();
            assert_new_checkpoint_preserves_retained_state(
                &crate::DbConn::open_memory().unwrap(),
                runtime_root.path(),
                replace_generation,
            );
        }
    }

    #[test]
    fn new_checkpoint_without_pending_state_does_not_duplicate_live_history() {
        for with_outbox_schema in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            if with_outbox_schema {
                install_pending_state_schema(&conn);
                assert!(!pending_state_exists(&conn).unwrap());
            }
            let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
            assert_eq!((manifest.receipts, manifest.contacts), (2, 1));
            assert_eq!(
                assert_sealed_inventory(root.path()).count,
                0,
                "ordinary initialization must not duplicate live rows into incremental files"
            );
        }
    }

    #[test]
    fn new_checkpoint_cannot_seal_invalid_retained_contact_debt() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        conn.execute_raw(
            "UPDATE agent_links SET status='invalid' WHERE id=93; DELETE FROM agent_links",
        )
        .unwrap();
        assert!(ensure_checkpoint(&conn, root.path()).is_err());
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert!(pending_state_exists(&conn).unwrap());

        conn.execute_raw("UPDATE recovery_contact_outbox SET status='blocked', updated_ts=7")
            .unwrap();
        ensure_checkpoint(&conn, root.path()).unwrap();
        assert_sealed_inventory(root.path());
        assert!(records(root.path()).1.iter().any(|record| matches!(record,
            RecoveryRecord::Contact(contact) if contact.status == "blocked" && contact.updated_ts == 7
        )));
        assert!(pending_state_exists(&conn).unwrap());
    }

    #[test]
    fn foreground_reconciliation_preserves_source_deleted_pending_state() {
        for shared in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            let (table, message_id, unrelated_message_id) = if shared {
                ("project_mailbox_receipts", 52, 41)
            } else {
                ("message_recipients", 41, 52)
            };
            conn.execute_raw(&format!("UPDATE {table} SET read_ts=NULL, ack_ts=NULL"))
                .unwrap();
            install_pending_state_schema(&conn);
            let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
            conn.execute_raw(&format!(
                "UPDATE {table} SET read_ts=777, ack_ts=888; \
                 UPDATE agent_links SET status='blocked', updated_ts=7 WHERE id=93"
            ))
            .unwrap();
            AFTER_RECORD_INTENT_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|| panic!("exit before receipt replacement")));
            });
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    try_reconcile_pending_state(
                        &conn,
                        root.path(),
                        &mut PendingStateCursor::default(),
                        32,
                        &|| true,
                    )
                }))
                .is_err()
            );
            assert!(read_revision_witness(root.path()).unwrap().is_none());

            // Retention/cleanup removes the live state after its SQL commit.
            // An unrelated foreground receipt must not seal the old unread
            // receipt and approved contact merely because the raw tables now
            // have fewer rows. The durable outbox remains source authority.
            conn.execute_raw(&format!("DELETE FROM {table}; DELETE FROM agent_links"))
                .unwrap();
            persist_receipts(&conn, root.path(), 29, &[unrelated_message_id]).unwrap();
            assert_sealed_inventory(root.path());
            assert!(pending_state_exists(&conn).unwrap());

            let recovered = database();
            recovered
                .execute_raw(&format!(
                    "CREATE UNIQUE INDEX recovery_contact_pair \
                     ON agent_links(a_project_id,a_agent_id,b_project_id,b_agent_id); \
                     UPDATE {table} SET read_ts=NULL, ack_ts=NULL; DELETE FROM agent_links"
                ))
                .unwrap();
            crate::reconstruct_state::restore(&recovered, root.path(), true, Some(&manifest))
                .unwrap();
            let receipt = query(
                &recovered,
                &format!("SELECT read_ts, ack_ts FROM {table} WHERE message_id=?"),
                &[Value::BigInt(message_id)],
            )
            .unwrap();
            assert_eq!(receipt[0].get_named::<i64>("read_ts").unwrap(), 777);
            assert_eq!(receipt[0].get_named::<i64>("ack_ts").unwrap(), 888);
            let contacts = query(
                &recovered,
                "SELECT status, updated_ts FROM agent_links",
                &[],
            )
            .unwrap();
            assert_eq!(
                contacts[0].get_named::<String>("status").unwrap(),
                "blocked"
            );
            assert_eq!(contacts[0].get_named::<i64>("updated_ts").unwrap(), 7);
        }
    }

    #[test]
    fn foreground_reconciliation_cannot_hide_invalid_retained_contact_debt() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("UPDATE agent_links SET status='invalid' WHERE id=93")
            .unwrap();
        assert!(
            try_reconcile_pending_state(
                &conn,
                root.path(),
                &mut PendingStateCursor::default(),
                32,
                &|| true,
            )
            .is_err()
        );
        conn.execute_raw("DELETE FROM agent_links").unwrap();
        assert!(
            persist_receipts(&conn, root.path(), 29, &[41]).is_err(),
            "an unrelated receipt cannot make the older approval authoritative"
        );
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert!(pending_state_exists(&conn).unwrap());

        // Correcting the retained payload is sufficient; the deleted live
        // contact need not be fabricated to recover its final decision.
        conn.execute_raw("UPDATE recovery_contact_outbox SET status='blocked', updated_ts=7")
            .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        assert_sealed_inventory(root.path());
        assert!(records(root.path()).1.iter().any(|record| matches!(record,
            RecoveryRecord::Contact(contact) if contact.status == "blocked" && contact.updated_ts == 7
        )));
    }

    #[test]
    fn foreground_reconciliation_cannot_hide_invalid_retained_receipt_debt() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts=444 WHERE message_id=41")
            .unwrap();
        conn.execute_sync(
            "UPDATE recovery_receipt_outbox SET message_subject=? WHERE message_id=41",
            &[Value::Text(
                "x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap() + 1),
            )],
        )
        .unwrap();
        assert!(
            try_reconcile_pending_state(
                &conn,
                root.path(),
                &mut PendingStateCursor::default(),
                32,
                &|| true,
            )
            .is_err()
        );
        conn.execute_raw("DELETE FROM message_recipients").unwrap();
        assert!(
            persist_contact(&conn, root.path(), 17, 29).is_err(),
            "a contact publication cannot seal an unpublishable retained receipt"
        );
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert!(pending_state_exists(&conn).unwrap());
        conn.execute_raw(
            "UPDATE recovery_receipt_outbox SET message_subject='Cross-project message' \
             WHERE message_id=41",
        )
        .unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        assert_sealed_inventory(root.path());
        assert!(records(root.path()).1.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 && receipt.ack_ts == Some(444)
        )));
    }

    #[test]
    fn foreground_reconciliation_keeps_live_state_over_older_pending_snapshots() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts=444 WHERE message_id=41; \
             UPDATE agent_links SET status='blocked', updated_ts=7 WHERE id=93; \
             UPDATE recovery_receipt_outbox SET ack_ts=NULL; \
             UPDATE recovery_contact_outbox SET status='approved', updated_ts=999",
        )
        .unwrap();
        // Deliberately retain older payloads to test foreground merge
        // precedence. Normal mutation triggers replace each key atomically;
        // this control does not assert that the background worker accepts
        // arbitrary stale/corrupted outbox contents as the current live state.
        AFTER_RECORD_INTENT_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("exit before receipt replacement")));
        });
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                try_reconcile_pending_state(
                    &conn,
                    root.path(),
                    &mut PendingStateCursor::default(),
                    32,
                    &|| true,
                )
            }))
            .is_err()
        );
        persist_receipts(&conn, root.path(), 29, &[52]).unwrap();
        assert_sealed_inventory(root.path());
        let recovered = records(root.path()).1;
        let contact = recovered.iter().rev().find_map(|record| match record {
            RecoveryRecord::Contact(contact) => Some(contact),
            _ => None,
        });
        assert_eq!(contact.unwrap().status, "blocked");
        assert_eq!(contact.unwrap().updated_ts, 7);
        let receipt = recovered.iter().rev().find_map(|record| match record {
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 => Some(receipt),
            _ => None,
        });
        assert_eq!(receipt.unwrap().ack_ts, Some(444));
        assert!(pending_state_exists(&conn).unwrap());
    }

    #[test]
    fn pending_state_invalid_contacts_never_reseal_an_older_approval() {
        for oversized in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            install_pending_state_schema(&conn);
            ensure_checkpoint(&conn, root.path()).unwrap();
            persist_contact(&conn, root.path(), 17, 29).unwrap();
            if oversized {
                conn.execute_sync(
                    "UPDATE agent_links SET status = 'blocked', reason = ? WHERE id = 93",
                    &[Value::Text(
                        "x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap() + 1),
                    )],
                )
                .unwrap();
            } else {
                conn.execute_raw("UPDATE agent_links SET status = 'unknown' WHERE id = 93")
                    .unwrap();
            }
            let mut cursor = PendingStateCursor::default();
            assert!(
                try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).is_err()
            );
            assert!(read_revision_witness(root.path()).unwrap().is_none());
            assert!(pending_state_exists(&conn).unwrap());
            assert_eq!((cursor.receipt_after, cursor.contact_after), (0, 0));

            conn.execute_raw(
                "UPDATE agent_links SET status = 'blocked', reason = 'valid block', updated_ts = 7 WHERE id = 93",
            )
            .unwrap();
            let repaired =
                try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
            assert_eq!(repaired.published, 1);
            assert!(!repaired.more);
            assert_sealed_inventory(root.path());
        }
    }

    #[test]
    fn pending_state_invalid_receipt_keeps_the_revision_unsealed() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        conn.execute_sync(
            "UPDATE recovery_receipt_outbox SET message_subject = ? WHERE message_id = 41",
            &[Value::Text(
                "x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap() + 1),
            )],
        )
        .unwrap();
        let mut cursor = PendingStateCursor::default();
        assert!(
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).is_err()
        );
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert!(pending_state_exists(&conn).unwrap());
        assert_eq!(cursor.receipt_after, 0);
        conn.execute_raw(
            "UPDATE recovery_receipt_outbox SET message_subject = 'Cross-project message' WHERE message_id = 41",
        )
        .unwrap();
        let repaired =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
        assert_eq!(repaired.published, 1);
        assert!(!repaired.more);
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn pending_state_batches_bound_work_without_scanning_receipt_history() {
        struct BoundedSource<'a> {
            conn: &'a crate::CanonicalDbConn,
            maximum_rows: std::cell::Cell<usize>,
        }
        impl SyncQuery for BoundedSource<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                assert!(!sql.contains("ORDER BY r.message_id LIMIT"));
                assert!(!sql.contains("WHERE l.id > ?"));
                let rows = self.conn.query_sync(sql, params)?;
                self.maximum_rows
                    .set(self.maximum_rows.get().max(rows.len()));
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        for id in 1000..1080 {
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,created_ts,subject) VALUES({id},19,{id},'queued'); \
                 INSERT INTO message_recipients VALUES({id},29,111,444)"
            )).unwrap();
        }
        let bounded = BoundedSource {
            conn: &conn,
            maximum_rows: std::cell::Cell::new(0),
        };
        let mut cursor = PendingStateCursor::default();
        let mut published = 0;
        for expected in [32, 32, 16] {
            let report =
                try_reconcile_pending_state(&bounded, root.path(), &mut cursor, 1000, &|| true)
                    .unwrap();
            assert_eq!(report.attempted, expected);
            assert_eq!(report.published, expected);
            published += report.published;
            assert_eq!(report.more, published < 80);
        }
        assert_eq!(published, 80);
        assert_eq!(bounded.maximum_rows.get(), 1);
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn pending_state_respects_cancellation_and_never_waits_for_the_state_lock() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        let absent = root.path().join("not-created");
        let mut cursor = PendingStateCursor::default();
        let cancelled =
            try_reconcile_pending_state(&conn, &absent, &mut cursor, 32, &|| false).unwrap();
        assert!(cancelled.interrupted && cancelled.more);
        assert_eq!(cancelled.attempted, 0);
        assert!(!absent.exists());

        let idle = try_reconcile_pending_state(&conn, &absent, &mut cursor, 32, &|| true).unwrap();
        assert!(!idle.more && !idle.contended);
        assert!(!absent.exists(), "idle polling created recovery state");
        ensure_checkpoint(&conn, root.path()).unwrap();
        let state = LockedState::open(root.path(), false).unwrap();
        let idle =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
        assert!(!idle.more && !idle.contended);
        assert_eq!((idle.attempted, idle.published), (0, 0));
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        let checkpoints = std::cell::Cell::new(0);
        let cancelled_after_probe =
            try_reconcile_pending_state(&conn, &absent, &mut cursor, 32, &|| {
                checkpoints.set(checkpoints.get() + 1);
                checkpoints.get() < 2
            })
            .unwrap();
        assert!(cancelled_after_probe.interrupted && cancelled_after_probe.more);
        assert_eq!(cancelled_after_probe.attempted, 0);
        assert!(!absent.exists());
        let started = Instant::now();
        let contended =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
        assert!(contended.contended && contended.more);
        assert_eq!(contended.attempted, 0);
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(state);
        let resumed =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
        assert_eq!(resumed.published, 1);
        assert!(!resumed.more);
    }

    fn assert_sealed_inventory(root: &Path) -> IncrementalInventory {
        let witness = read_revision_witness(root).unwrap().unwrap();
        let (manifest, inventory) = visit_records_with_inventory(root, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert!(witness.matches_manifest(&manifest));
        assert!(witness.matches_inventory(&inventory));
        inventory
    }

    #[test]
    fn receipts_read_by_key_are_the_ones_the_join_returns() {
        fn check(conn: &impl SyncQuery) {
            populate_database(conn);
            // Beside the two receipts already there: one unread, one for a
            // message from another project, one whose message is gone and one
            // whose message has lost its project, in both tables; then an
            // agent without a project and one that is gone.
            conn.execute_raw(
                "INSERT INTO messages(id, project_id, created_ts, subject) VALUES \
                 (60, 19, 300, 'unread'), (61, 7, 400, 'from elsewhere'), (62, 99, 500, 'no project'); \
                 INSERT INTO agents VALUES (31, 99, 'GrayOwl'); \
                 INSERT INTO message_recipients VALUES (60, 29, NULL, NULL), (61, 29, 5, 6), \
                 (62, 29, 7, NULL), (63, 29, 8, NULL), (41, 31, 9, NULL), (41, 33, 9, NULL); \
                 INSERT INTO project_mailbox_receipts VALUES (60, 29, NULL, NULL), (61, 29, NULL, 6), \
                 (62, 29, 7, NULL), (63, 29, 8, NULL), (52, 31, 9, NULL), (52, 33, 9, NULL)",
            )
            .unwrap();
            let ids = [41, 52, 60, 61, 62, 63, 64];
            let list = ids.map(|id| id.to_string()).join(",");
            for shared in [false, true] {
                for (agent_id, count) in [(29, 2), (31, 0), (33, 0)] {
                    let mut by_key = committed_receipts(conn, shared, agent_id, &ids).unwrap();
                    by_key.sort_by_key(|receipt| receipt.message_id);
                    let joined = query(
                        conn,
                        &format!(
                            "{} WHERE r.agent_id = {agent_id} AND r.message_id IN ({list}) \
                             AND (r.read_ts IS NOT NULL OR r.ack_ts IS NOT NULL) \
                             ORDER BY r.message_id",
                            receipt_select(shared)
                        ),
                        &[],
                    )
                    .unwrap()
                    .iter()
                    .map(|row| receipt(row, shared).unwrap())
                    .collect::<Vec<_>>();
                    assert_eq!(by_key, joined, "shared={shared}, agent {agent_id}");
                    assert_eq!(by_key.len(), count, "shared={shared}, agent {agent_id}");
                }
            }

            // The walk over all of them, and the one over the contacts beside
            // links to an agent that is gone or is in another project.
            conn.execute_raw(
                "INSERT INTO agent_links VALUES (94, 7, 17, 19, 999, 'pending', '', 30, 40, NULL), \
                 (95, 19, 17, 19, 29, 'pending', '', 30, 40, NULL), \
                 (96, 19, 29, 7, 17, 'blocked', 'no', 50, 60, NULL)",
            )
            .unwrap();
            let mut joined = Vec::new();
            for shared in [false, true] {
                let sql = format!(
                    "{} WHERE r.read_ts IS NOT NULL OR r.ack_ts IS NOT NULL \
                     ORDER BY r.agent_id, r.message_id",
                    receipt_select(shared)
                );
                for row in &query(conn, &sql, &[]).unwrap() {
                    joined.push(RecoveryRecord::Receipt(receipt(row, shared).unwrap()));
                }
            }
            assert_eq!(joined.len(), 4);
            for row in &query(conn, &format!("{CONTACT_SELECT} ORDER BY l.id"), &[]).unwrap() {
                joined.push(RecoveryRecord::Contact(contact(row).unwrap()));
            }
            assert_eq!(joined.len(), 6);
            let mut walked = Vec::new();
            let mut keep = |record| {
                walked.push(record);
                Ok(())
            };
            visit_current_receipts(conn, &mut keep).unwrap();
            visit_current_contacts(conn, &mut keep).unwrap();
            assert_eq!(walked, joined);
        }
        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    #[test]
    fn a_publication_longer_than_one_lookup_records_every_receipt() {
        fn check(conn: &impl SyncQuery) {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            populate_database(conn);
            install_pending_state_schema(conn);
            ensure_checkpoint(conn, root).unwrap();
            let ids = (100_i64..)
                .take(2 * RECEIPT_LOOKUP_IDS + 1)
                .collect::<Vec<_>>();
            for id in &ids {
                conn.execute_raw(&format!(
                    "INSERT INTO messages(id, project_id, created_ts, subject) \
                     VALUES ({id}, 19, {id}, 'one of many'); \
                     INSERT INTO message_recipients VALUES ({id}, 29, {id}, NULL)"
                ))
                .unwrap();
            }

            persist_receipts(conn, root, 29, &ids).unwrap();

            let mut published = records(root)
                .1
                .iter()
                .filter_map(|record| match record {
                    RecoveryRecord::Receipt(receipt) if receipt.message_id >= 100 => {
                        assert_eq!(receipt.read_ts, Some(receipt.message_id));
                        Some(receipt.message_id)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            published.sort_unstable();
            assert_eq!(published, ids);
        }

        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    #[test]
    fn foreground_receipt_retries_keep_the_completed_witness_until_a_receipt_changes() {
        fn check(conn: &impl SyncQuery) {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            populate_database(conn);
            install_pending_state_schema(conn);
            ensure_checkpoint(conn, root).unwrap();
            let receipts = [41, 52];
            persist_receipts(conn, root, 29, &receipts).unwrap();
            let before = read_revision_witness(root).unwrap().unwrap();
            let revision_path = root.join(DIRECTORY).join(READ_REVISION_FILE);
            let bytes = std::fs::read(&revision_path).unwrap();
            let seal = same_file::Handle::from_path(&revision_path).unwrap();

            persist_receipts(conn, root, 29, &receipts).unwrap();
            assert_eq!(std::fs::read(&revision_path).unwrap(), bytes);
            persist_project_receipts(conn, root, 19, 29).unwrap();
            assert_eq!(std::fs::read(&revision_path).unwrap(), bytes);
            assert_eq!(
                same_file::Handle::from_path(&revision_path).unwrap(),
                seal,
                "records that the archive already holds cost no write"
            );

            let publication = ReceiptPublication::prepare(conn, root, 29, &receipts).unwrap();
            let open = || publication.open(None, Instant::now(), &|| Ok(())).unwrap();
            let commit = || {
                conn.execute_raw("COMMIT")
                    .map_err(|error| state_error("test receipt commit", error))?;
                Ok(())
            };
            // Refused receipts leave the archive as complete as it was.
            let opened = open();
            assert!(read_revision_witness(root).unwrap().is_none());
            drop(opened);
            assert_eq!(read_revision_witness(root).unwrap().unwrap(), before);

            let opened = open();
            conn.execute_raw("BEGIN IMMEDIATE").unwrap();
            opened.commit(conn, || Ok(()), commit).unwrap();
            assert_eq!(read_revision_witness(root).unwrap().unwrap(), before);

            let opened = open();
            conn.execute_raw(
                "BEGIN IMMEDIATE; UPDATE message_recipients SET ack_ts=444 WHERE message_id=41",
            )
            .unwrap();
            opened.commit(conn, || Ok(()), commit).unwrap();
            let after = read_revision_witness(root).unwrap().unwrap();
            assert_ne!(after, before);
            assert_eq!(assert_sealed_inventory(root).count, 2);
            assert!(records(root).1.iter().any(|record| matches!(record,
                RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 && receipt.ack_ts == Some(444))));
            persist_project_receipts(conn, root, 19, 29).unwrap();
            assert_eq!(read_revision_witness(root).unwrap().unwrap(), after);
        }

        check(&crate::CanonicalDbConn::open_memory().unwrap());
        check(&crate::DbConn::open_memory().unwrap());
    }

    struct ScopedReceiptSource<'a> {
        conn: &'a crate::CanonicalDbConn,
        payloads: std::cell::Cell<usize>,
        stop_after: Option<usize>,
        live: std::cell::Cell<bool>,
    }

    impl SyncQuery for ScopedReceiptSource<'_> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            assert!(
                !sql.contains("FROM message_recipients r"),
                "settled direct history was scanned"
            );
            assert!(
                !sql.contains("FROM project_mailbox_receipts r"),
                "settled shared history was scanned"
            );
            let rows = self.conn.query_sync(sql, params)?;
            if sql.starts_with("SELECT message_id, agent_id, shared, read_ts, ack_ts,") {
                let count = self.payloads.get() + rows.len();
                self.payloads.set(count);
                if self.stop_after.is_some_and(|limit| count >= limit) {
                    self.live.set(false);
                }
            }
            Ok(rows)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.conn.execute_raw(sql)
        }
    }

    #[test]
    fn foreground_receipts_scope_debt_by_message_project_and_survive_source_loss() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts=444 WHERE message_id=41;
             UPDATE project_mailbox_receipts SET ack_ts=555 WHERE message_id=52;
             INSERT INTO messages(id,project_id,created_ts,subject) VALUES(60,7,300,'foreign project');
             INSERT INTO message_recipients VALUES(60,29,666,777),(41,17,888,999);
             UPDATE agent_links SET status='blocked',updated_ts=7 WHERE id=93;
             INSERT INTO products VALUES(31,'suite-main','Main Suite',10);
             DELETE FROM message_recipients WHERE message_id=41 AND agent_id=29;
             DELETE FROM project_mailbox_receipts WHERE message_id=52;",
        ).unwrap();
        let source = ScopedReceiptSource {
            conn: &conn,
            payloads: std::cell::Cell::new(0),
            stop_after: None,
            live: std::cell::Cell::new(true),
        };
        persist_project_receipts(&source, root.path(), 19, 29).unwrap();
        assert_eq!(
            source.payloads.get(),
            2,
            "only this scope's direct/shared debt is loaded"
        );
        assert!(
            !pending_state_exists_in_scope(
                &conn,
                PendingStateScope::ProjectReceipts {
                    project_id: 19,
                    agent_id: 29
                }
            )
            .unwrap()
        );
        assert!(
            pending_state_exists(&conn).unwrap(),
            "unrelated debt stays queued"
        );
        let pending = query(
            &conn,
            "SELECT message_id,agent_id FROM recovery_receipt_outbox ORDER BY message_id",
            &[],
        )
        .unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|row| (
                    row.get_named::<i64>("message_id").unwrap(),
                    row.get_named::<i64>("agent_id").unwrap(),
                ))
                .collect::<Vec<_>>(),
            vec![(41, 17), (60, 29)]
        );
        let archived = records(root.path()).1;
        for (message_id, read_ts, ack_ts, shared) in [(41, 111, 444, false), (52, 222, 555, true)] {
            assert!(archived.iter().any(|record| matches!(record,
                RecoveryRecord::Receipt(receipt) if receipt.message_id == message_id
                    && receipt.agent.id == 29 && receipt.shared == shared
                    && receipt.read_ts == Some(read_ts) && receipt.ack_ts == Some(ack_ts))));
        }
        let before = read_revision_witness(root.path()).unwrap().unwrap();
        persist_project_receipts(&source, root.path(), 19, 29).unwrap();
        assert_eq!(
            source.payloads.get(),
            2,
            "empty retry reads no receipt payloads"
        );
        assert_eq!(read_revision_witness(root.path()).unwrap().unwrap(), before);

        // Agent 29 lives in project 19, but the pending message belongs to 7.
        persist_project_receipts(&source, root.path(), 7, 29).unwrap();
        assert_eq!(source.payloads.get(), 3);
        assert!(
            !pending_state_exists_in_scope(
                &conn,
                PendingStateScope::ProjectReceipts {
                    project_id: 7,
                    agent_id: 29
                }
            )
            .unwrap()
        );
        assert!(pending_state_exists(&conn).unwrap());
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn foreground_receipt_budget_bounds_retries_and_honors_larger_explicit_limits() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        for id in 1000..2001 {
            conn.execute_raw(&format!(
                "INSERT INTO messages(id,project_id,created_ts,subject) VALUES({id},19,{id},'queued'); \
                 INSERT INTO message_recipients VALUES({id},29,111,444)"
            )).unwrap();
        }
        conn.execute_raw("COMMIT").unwrap();
        let source = ScopedReceiptSource {
            conn: &conn,
            payloads: std::cell::Cell::new(0),
            stop_after: None,
            live: std::cell::Cell::new(true),
        };
        let error = persist_project_receipts_if_live(&source, root.path(), 19, 29, 1, &|| true)
            .unwrap_err();
        assert!(is_publication_error(&error));
        assert_eq!(
            source.payloads.get(),
            1000,
            "ordinary calls cannot drain unlimited old debt"
        );
        let pending = query(&conn, "SELECT message_id FROM recovery_receipt_outbox", &[]).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].get_named::<i64>("message_id").unwrap(), 2000);
        assert_sealed_inventory(root.path());
        persist_project_receipts_if_live(&source, root.path(), 19, 29, 1, &|| true).unwrap();
        assert_eq!(source.payloads.get(), 1001);
        assert!(!pending_state_exists(&conn).unwrap());

        conn.execute_raw("UPDATE message_recipients SET ack_ts=555 WHERE message_id>=1000")
            .unwrap();
        source.payloads.set(0);
        persist_project_receipts_if_live(&source, root.path(), 19, 29, 1001, &|| true).unwrap();
        assert_eq!(
            source.payloads.get(),
            1001,
            "a larger caller budget retains its completion contract"
        );
        assert!(!pending_state_exists(&conn).unwrap());
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn reads_recorded_ahead_leave_what_the_triggers_alone_would() {
        const COLUMNS: &str = "message_id, agent_id, shared, read_ts, ack_ts, \
            message_created_ts, message_subject, message_project_id, message_project_slug, \
            message_project_human_key, agent_name, project_id, project_slug, project_human_key";
        let outbox = |conn: &crate::DbConn, columns: &str| {
            query(
                conn,
                &format!(
                    "SELECT {columns} FROM recovery_receipt_outbox ORDER BY message_id, shared"
                ),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| format!("{:?}", row.values().collect::<Vec<_>>()))
            .collect::<Vec<_>>()
        };
        for (shared, table) in [
            (false, "message_recipients"),
            (true, "project_mailbox_receipts"),
        ] {
            let recorded = [false, true].map(|ahead| {
                let conn = crate::DbConn::open_memory().unwrap();
                populate_database(&conn);
                install_pending_state_schema(&conn);
                // Two ordinary messages, one that is acknowledged but not
                // read, one with an older receipt still to publish and, for
                // direct mail, one from another project.
                let foreign = if shared { 19 } else { 7 };
                conn.execute_raw(&format!(
                    "INSERT INTO messages(id, project_id, created_ts, subject) VALUES \
                     (60, 19, 300, 'it''s one'), (61, 19, 301, 'two'), (62, 19, 302, 'acknowledged'), \
                     (63, 19, 303, 'recorded before'), (64, {foreign}, 304, 'from elsewhere'); \
                     INSERT INTO project_mailbox_deliveries VALUES (60, 19, 'to', 1), (61, 19, 'to', 1), \
                     (62, 19, 'to', 1), (63, 19, 'to', 1), (64, 19, 'to', 1); \
                     INSERT INTO {table} VALUES (60, 29, NULL, NULL), (61, 29, NULL, NULL), \
                     (62, 29, NULL, 6), (63, 29, 5, NULL), (64, 29, NULL, NULL); \
                     DELETE FROM recovery_receipt_outbox WHERE message_id = 62; \
                     UPDATE {table} SET read_ts = NULL WHERE message_id = 63"
                ))
                .unwrap();
                let ids = [60, 61, 62, 63, 64, 999];
                if ahead {
                    record_reads_ahead(&conn, shared, 29, 77, &ids).unwrap();
                }
                let before = outbox(&conn, "version, message_id");
                conn.execute_raw(&format!(
                    "UPDATE {table} SET read_ts = 77 WHERE agent_id = 29 AND message_id >= 60"
                ))
                .unwrap();
                let after = outbox(&conn, "version, message_id");
                let kept = before.iter().filter(|row| after.contains(row)).count();
                // The triggers skipped the two ordinary messages, plus shared
                // message 64, and recorded the others themselves.
                assert_eq!(kept, if ahead { 2 + usize::from(shared) } else { 0 }, "{table}");
                outbox(&conn, COLUMNS)
            });
            assert_eq!(recorded[0].len(), 5, "{table}");
            assert_eq!(recorded[0], recorded[1], "{table}");
        }
        // Before its migration a mailbox has no outbox to record anything in.
        let conn = crate::DbConn::open_memory().unwrap();
        populate_database(&conn);
        record_reads_ahead(&conn, false, 29, 77, &[41]).unwrap();
    }

    #[test]
    fn foreground_full_receipt_drain_has_a_finite_snapshot_under_concurrent_arrivals() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scoped-arrivals.sqlite3");
        let root = directory.path().join("archive");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        conn.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        prepare_retirement_database(&conn, &root);
        let peer = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET read_ts=444 WHERE message_id=41")
            .unwrap();
        AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                peer.execute_raw(
                    "INSERT INTO messages(id,project_id,created_ts,subject) VALUES(60,19,300,'new arrival');
                     INSERT INTO message_recipients VALUES(60,29,666,777)",
                ).unwrap();
            }));
        });
        let source = ScopedReceiptSource {
            conn: &conn,
            payloads: std::cell::Cell::new(0),
            stop_after: None,
            live: std::cell::Cell::new(true),
        };
        // The arrival is not one of the receipts this call answers for.
        persist_project_receipts(&source, &root, 19, 29).unwrap();
        assert_eq!(
            source.payloads.get(),
            1,
            "usize::MAX cannot extend beyond the admitted snapshot"
        );
        let pending = query(&conn, "SELECT message_id FROM recovery_receipt_outbox", &[]).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].get_named::<i64>("message_id").unwrap(), 60);
        persist_project_receipts(&source, &root, 19, 29).unwrap();
        assert_eq!(source.payloads.get(), 2);
        assert!(!pending_state_exists(&conn).unwrap());
        assert_sealed_inventory(&root);
    }

    #[test]
    fn foreground_receipt_cancellation_seals_a_prefix_and_preserves_retry_debt() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts=444 WHERE message_id=41;
             UPDATE project_mailbox_receipts SET ack_ts=555 WHERE message_id=52;",
        )
        .unwrap();
        let source = ScopedReceiptSource {
            conn: &conn,
            payloads: std::cell::Cell::new(0),
            stop_after: Some(2),
            live: std::cell::Cell::new(true),
        };
        let error = persist_project_receipts_if_live(&source, root.path(), 19, 29, 1, &|| {
            source.live.get()
        })
        .unwrap_err();
        assert!(is_publication_error(&error));
        assert_eq!(source.payloads.get(), 2);
        assert_sealed_inventory(root.path());
        let pending = query(&conn, "SELECT message_id FROM recovery_receipt_outbox", &[]).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].get_named::<i64>("message_id").unwrap(), 52);
        persist_project_receipts(&conn, root.path(), 19, 29).unwrap();
        assert!(!pending_state_exists(&conn).unwrap());
        let archived = records(root.path()).1;
        for (message_id, read_ts, ack_ts) in [(41, 111, 444), (52, 222, 555)] {
            assert!(archived.iter().any(|record| matches!(record,
                RecoveryRecord::Receipt(receipt) if receipt.message_id == message_id
                    && receipt.read_ts == Some(read_ts) && receipt.ack_ts == Some(ack_ts))));
        }
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn foreground_receipt_snapshot_failures_cannot_restart_a_committed_mutation() {
        struct SnapshotControlFailure<'a> {
            conn: &'a crate::CanonicalDbConn,
            command: &'static str,
            fired: std::cell::Cell<bool>,
        }

        impl SyncQuery for SnapshotControlFailure<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                self.conn.query_sync(sql, params)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                if sql == self.command && !self.fired.replace(true) {
                    return Err(sqlmodel_core::Error::Custom(
                        "database is locked".to_string(),
                    ));
                }
                self.conn.execute_raw(sql)
            }
        }

        for command in ["SAVEPOINT am_inbox_read", "RELEASE SAVEPOINT am_inbox_read"] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            install_pending_state_schema(&conn);
            ensure_checkpoint(&conn, root.path()).unwrap();
            conn.execute_raw(
                "BEGIN IMMEDIATE;
                 UPDATE message_recipients SET ack_ts=444 WHERE message_id=41;
                 COMMIT;",
            )
            .unwrap();
            let source = SnapshotControlFailure {
                conn: &conn,
                command,
                fired: std::cell::Cell::new(false),
            };
            let error = persist_project_receipts_if_live(&source, root.path(), 19, 29, 1, &|| true)
                .unwrap_err();
            assert!(
                source.fired.get(),
                "the post-commit snapshot control failed"
            );
            assert!(is_publication_error(&error));
            assert!(
                matches!(error, DbError::Internal(_)),
                "a SQL lock error after COMMIT cannot ask the MVCC wrapper to repeat the write"
            );
            assert!(read_revision_witness(root.path()).unwrap().is_none());
            assert!(pending_state_exists(&conn).unwrap());
            let receipt = query(
                &conn,
                "SELECT read_ts,ack_ts FROM message_recipients WHERE message_id=41",
                &[],
            )
            .unwrap();
            assert_eq!(receipt[0].get_named::<i64>("read_ts").unwrap(), 111);
            assert_eq!(receipt[0].get_named::<i64>("ack_ts").unwrap(), 444);
            persist_project_receipts(&conn, root.path(), 19, 29).unwrap();
            assert!(!pending_state_exists(&conn).unwrap());
            assert_sealed_inventory(root.path());
        }
    }

    #[test]
    fn foreground_receipt_retirement_keeps_concurrent_replacements() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scoped-retirement.sqlite3");
        let root = directory.path().join("archive");
        let conn = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        prepare_retirement_database(&conn, &root);
        let peer = crate::CanonicalDbConn::open_file(path.to_str().unwrap()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET read_ts=444 WHERE message_id=41")
            .unwrap();
        let old_version = next_pending_state(&conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .unwrap()
            .version;
        let source = ReceiptDuringRetirement {
            source: &conn,
            peer: &peer,
            root: &root,
            interleaved: std::cell::Cell::new(false),
        };
        persist_project_receipts(&source, &root, 19, 29)
            .expect("a receipt committed in the meantime is not this caller's to publish");
        assert!(
            source.interleaved.get(),
            "cleanup released the archive lock before SQL retirement"
        );
        let replacement = next_pending_state(&conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .unwrap();
        assert!(replacement.version > old_version);
        assert!(
            matches!(replacement.record.unwrap(), RecoveryRecord::Receipt(receipt)
            if receipt.read_ts == Some(444) && receipt.ack_ts == Some(999))
        );
        persist_project_receipts(&conn, &root, 19, 29).unwrap();
        assert!(!pending_state_exists(&conn).unwrap());
        assert_sealed_inventory(&root);
    }

    #[test]
    fn foreground_empty_receipts_validate_baseline_and_wait_in_line_for_publication() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("archive");
        let conn = database();
        install_pending_state_schema(&conn);
        assert!(!pending_state_exists(&conn).unwrap());
        assert!(persist_project_receipts_if_live(&conn, &root, 19, 29, 1, &|| false).is_err());
        assert!(
            !root.exists(),
            "an expired request does not initialize publication"
        );

        persist_project_receipts(&conn, &root, 19, 29).unwrap();
        let before = read_revision_witness(&root).unwrap().unwrap();
        // Another publisher that finishes delays this one but does not fail it.
        let hold = Duration::from_millis(300);
        let state = LockedState::open(&root, false).unwrap();
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(hold);
                drop(state);
            });
            persist_project_receipts(&conn, &root, 19, 29).unwrap();
        });
        assert!(started.elapsed() >= hold);
        assert_eq!(read_revision_witness(&root).unwrap().unwrap(), before);

        // One that never does ends the wait after `LOCK_TIMEOUT`.
        let state = LockedState::open(&root, false).unwrap();
        let started = Instant::now();
        let error = persist_project_receipts(&conn, &root, 19, 29).unwrap_err();
        assert!(is_publication_error(&error));
        assert!(
            matches!(error, DbError::Internal(_)),
            "post-commit contention cannot request an MVCC retry"
        );
        let waited = started.elapsed();
        assert!(
            waited >= LOCK_TIMEOUT && waited < LOCK_TIMEOUT + Duration::from_secs(5),
            "{waited:?}"
        );
        drop(state);
        persist_project_receipts(&conn, &root, 19, 29).unwrap();
        assert_eq!(read_revision_witness(&root).unwrap().unwrap(), before);

        let baseline = root
            .join(DIRECTORY)
            .join(generation_directory(&before.manifest.generation).unwrap())
            .join(BASELINE_FILE);
        std::fs::rename(&baseline, baseline.with_extension("retained")).unwrap();
        let error = persist_project_receipts(&conn, &root, 19, 29).unwrap_err();
        assert!(
            is_publication_error(&error),
            "empty debt cannot conceal missing baseline authority"
        );
    }

    #[test]
    fn product_outbox_shares_bounded_batches_and_survives_source_row_loss() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        let baseline = ensure_checkpoint(&conn, root.path()).unwrap();
        assert!(baseline.product_state_complete);
        assert_eq!((baseline.products, baseline.product_links), (0, 0));
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41;
             UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93;
             INSERT INTO products VALUES (31, 'suite-main', 'Main Suite', 10);
             INSERT INTO product_project_links VALUES (31, 7, 20);
             DELETE FROM product_project_links WHERE product_id = 31;
             DELETE FROM products WHERE id = 31;",
        )
        .unwrap();
        let mut cursor = PendingStateCursor::default();
        let first =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 3, &|| true).unwrap();
        assert_eq!((first.attempted, first.published), (3, 3));
        assert!(first.more);
        for kind in [PendingStateKind::Receipt, PendingStateKind::Contact] {
            assert!(
                query(&conn, &format!("SELECT version FROM {}", kind.table()), &[])
                    .unwrap()
                    .is_empty()
            );
        }
        let debt = query(&conn, "SELECT project_id FROM recovery_product_outbox", &[]).unwrap();
        assert_eq!(debt.len(), 1);
        assert_eq!(debt[0].get_named::<i64>("project_id").unwrap(), 7);
        assert_sealed_inventory(root.path());

        let second =
            try_reconcile_pending_state(&conn, root.path(), &mut cursor, 1, &|| true).unwrap();
        assert_eq!((second.attempted, second.published), (1, 1));
        assert!(!second.more);
        let recovered = records(root.path()).1;
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Product(product) if product.id == 31
                && product.product_uid == "suite-main" && product.name == "Main Suite"
                && product.created_at == 10)));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::ProductLink(link) if link.product.id == 31
                && link.project.id == 7 && link.project.human_key == "/work/sender"
                && link.created_at == 20)));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41
                && receipt.ack_ts == Some(444))));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Contact(contact) if contact.id == 93 && contact.status == "blocked")));
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn product_commit_exit_before_archive_is_reconciled_from_durable_intent() {
        const CHILD: &str = "AM_TEST_PRODUCT_COMMIT_WITHOUT_ARCHIVE";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let conn =
                crate::CanonicalDbConn::open_file(root.join("mail.sqlite3").to_str().unwrap())
                    .unwrap();
            let publication = ProductPublication::prepare(&conn, &root.join("archive")).unwrap();
            conn.execute_raw(
                "BEGIN IMMEDIATE;
                 INSERT INTO products VALUES (31, 'suite-main', 'Main Suite', 10);
                 INSERT INTO product_project_links VALUES (31, 7, 20);",
            )
            .unwrap();
            let _pending = publication.before_commit(&conn).unwrap();
            conn.execute_raw("COMMIT").unwrap();
            // Exit without destructors immediately after the durable SQL
            // commit. No product record or completed witness was published.
            std::process::exit(73);
        }

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("archive");
        let database_path = temporary.path().join("mail.sqlite3");
        {
            let conn = crate::CanonicalDbConn::open_file(database_path.to_str().unwrap()).unwrap();
            populate_database(&conn);
            install_pending_state_schema(&conn);
            ensure_checkpoint(&conn, &root).unwrap();
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recovery_state::tests::product_commit_exit_before_archive_is_reconciled_from_durable_intent", "--nocapture"])
            .env(CHILD, temporary.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        assert!(read_revision_witness(&root).unwrap().is_none());
        assert!(!records(&root).1.iter().any(|record| matches!(
            record,
            RecoveryRecord::Product(_) | RecoveryRecord::ProductLink(_)
        )));
        let conn = crate::CanonicalDbConn::open_file(database_path.to_str().unwrap()).unwrap();
        assert!(pending_state_exists(&conn).unwrap());
        let manifest = ensure_checkpoint(&conn, &root).unwrap();
        assert!(manifest.product_state_complete);
        let recovered = records(&root).1;
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Product(product) if product.id == 31
                && product.product_uid == "suite-main" && product.created_at == 10)));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::ProductLink(link) if link.product.id == 31
                && link.project.id == 7 && link.created_at == 20)));
        assert_sealed_inventory(&root);
        let drained = try_reconcile_pending_state(
            &conn,
            &root,
            &mut PendingStateCursor::default(),
            32,
            &|| true,
        )
        .unwrap();
        assert_eq!(drained.published, 2);
        assert!(!drained.more);
    }

    #[test]
    fn product_publication_refuses_archive_contention_before_sql_commit() {
        fn assert_send<T: Send>() {}
        assert_send::<ProductPublication>();
        assert_send::<PendingProductPublication>();

        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        let witness = read_revision_witness(root.path()).unwrap().unwrap();
        let publication = ProductPublication::prepare(&conn, root.path()).unwrap();
        let _held = LockedState::open(root.path(), false).unwrap();
        conn.execute_raw(
            "BEGIN IMMEDIATE;
             INSERT INTO products VALUES (31, 'suite-main', 'Main Suite', 10);",
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert!(matches!(
            publication.before_commit(&conn),
            Err(DbError::ResourceBusy(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        conn.execute_raw("ROLLBACK").unwrap();
        assert!(
            query(&conn, "SELECT id FROM products", &[])
                .unwrap()
                .is_empty()
        );
        assert!(!pending_state_exists(&conn).unwrap());
        assert_eq!(
            read_revision_witness(root.path()).unwrap().unwrap(),
            witness
        );
    }

    #[test]
    fn legacy_product_upgrade_preserves_historic_baseline_and_seals_new_inventory() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        let baseline = ensure_checkpoint(&conn, root.path()).unwrap();
        let baseline_path = root
            .path()
            .join(DIRECTORY)
            .join(generation_directory(&baseline.generation).unwrap())
            .join(BASELINE_FILE);
        let baseline_bytes = std::fs::read(&baseline_path).unwrap();
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        // A pre-product checkpoint omitted all three fields. Its publication
        // seal must still deserialize as the exact same legacy authority.
        let mut legacy = serde_json::to_value(&baseline).unwrap();
        for name in ["products", "product_links", "product_state_complete"] {
            legacy.as_object_mut().unwrap().remove(name);
        }
        let mut revision =
            serde_json::to_value(read_revision(&directory).unwrap().unwrap()).unwrap();
        revision["manifest"] = legacy.clone();
        directory
            .atomic_write(MANIFEST_FILE, |file| {
                file.write_all(&serde_json::to_vec(&legacy).unwrap())
            })
            .unwrap();
        directory
            .atomic_write(READ_REVISION_FILE, |file| {
                file.write_all(&serde_json::to_vec(&revision).unwrap())
            })
            .unwrap();
        assert!(
            !read_revision_witness(root.path())
                .unwrap()
                .unwrap()
                .manifest
                .product_state_complete
        );
        conn.execute_raw(
            "DELETE FROM message_recipients WHERE message_id = 41;
             DELETE FROM messages WHERE id = 41;
             INSERT INTO products VALUES (31, 'suite-main', 'Main Suite', 10);
             INSERT INTO product_project_links VALUES (31, 7, 20);",
        )
        .unwrap();

        let upgraded = ensure_checkpoint(&conn, root.path()).unwrap();
        assert!(upgraded.product_state_complete);
        assert_eq!((upgraded.products, upgraded.product_links), (0, 0));
        assert_eq!(std::fs::read(&baseline_path).unwrap(), baseline_bytes);
        let recovered = records(root.path()).1;
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41
                && receipt.read_ts == Some(111))));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Product(product) if product.id == 31)));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::ProductLink(link) if link.product.id == 31 && link.project.id == 7)));
        assert!(
            pending_state_exists(&conn).unwrap(),
            "upgrade cannot acknowledge worker debt"
        );
        assert_eq!(assert_sealed_inventory(root.path()).count, 2);
        assert_eq!(ensure_checkpoint(&conn, root.path()).unwrap(), upgraded);
        assert_eq!(std::fs::read(&baseline_path).unwrap(), baseline_bytes);
    }

    #[test]
    fn invalid_product_outbox_never_seals_or_acknowledges_partial_publication() {
        for malformed in ["sentinel", "oversized", "identity"] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            install_pending_state_schema(&conn);
            ensure_checkpoint(&conn, root.path()).unwrap();
            conn.execute_raw(
                "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41;
                 INSERT INTO products VALUES (31, 'suite-main', 'Main Suite', 10);",
            )
            .unwrap();
            match malformed {
                "sentinel" => conn.execute_raw(
                    "UPDATE recovery_product_outbox SET project_slug = 'discarded-project' WHERE project_id = 0"
                ).unwrap(),
                "oversized" => {
                    conn.execute_sync(
                        "UPDATE recovery_product_outbox SET product_name = ?",
                        &[Value::Text("x".repeat(usize::try_from(MAX_RECORD_BYTES).unwrap() + 1))],
                    ).unwrap();
                }
                "identity" => conn.execute_raw(
                    "UPDATE recovery_product_outbox SET product_uid = ''"
                ).unwrap(),
                _ => unreachable!(),
            }
            let mut cursor = PendingStateCursor::default();
            assert!(
                try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).is_err()
            );
            assert!(read_revision_witness(root.path()).unwrap().is_none());
            assert_eq!(
                (
                    cursor.receipt_after,
                    cursor.contact_after,
                    cursor.product_after
                ),
                (0, 0, 0)
            );
            assert_eq!(
                query(&conn, "SELECT version FROM recovery_receipt_outbox", &[])
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                query(&conn, "SELECT version FROM recovery_product_outbox", &[])
                    .unwrap()
                    .len(),
                1
            );
            let source = inspect_pending_state_source(&conn).unwrap();
            let failure = visit_pending_state(&conn, &source, |_| Ok(())).unwrap_err();
            assert!(is_pending_state_recovery_refusal(&failure));

            // A later trigger replaces the invalid debt with a full valid
            // snapshot; retry must finish both lanes before clearing either.
            conn.execute_raw("UPDATE products SET name = 'Repaired Suite' WHERE id = 31")
                .unwrap();
            let report =
                try_reconcile_pending_state(&conn, root.path(), &mut cursor, 32, &|| true).unwrap();
            assert_eq!(report.published, 2);
            assert!(!report.more);
            assert_sealed_inventory(root.path());
        }
    }

    #[cfg(unix)]
    #[test]
    fn startup_replays_receipt_commit_killed_before_archive_files() {
        use std::os::unix::process::ExitStatusExt as _;

        const CHILD: &str = "AM_TEST_RECEIPT_PRECOMMIT_WITNESS_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let archive = root.join("archive");
            let conn =
                crate::DbConn::open_file(root.join("mailbox.sqlite3").to_str().unwrap()).unwrap();
            let publication = ReceiptPublication::prepare(&conn, &archive, 29, &[41, 52]).unwrap();
            let opened = publication.open(None, Instant::now(), &|| Ok(())).unwrap();
            conn.execute_raw(
                "BEGIN IMMEDIATE;
                 UPDATE message_recipients SET read_ts = 444 WHERE message_id = 41;
                 UPDATE project_mailbox_receipts SET read_ts = 555 WHERE message_id = 52;",
            )
            .unwrap();
            let _: Result<(), _> = opened.commit(
                &conn,
                || Ok(()),
                || {
                    assert!(read_revision_witness(&archive).unwrap().is_none());
                    conn.execute_raw("COMMIT").unwrap();
                    std::fs::write(root.join("committed"), b"committed").unwrap();
                    loop {
                        std::thread::park();
                    }
                },
            );
            panic!("child returned before committing the receipt");
        }

        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("archive");
        let database = root.path().join("mailbox.sqlite3");
        let conn = crate::DbConn::open_file(database.to_str().unwrap()).unwrap();
        conn.execute_raw("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .unwrap();
        populate_database(&conn);
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts = NULL;
             UPDATE project_mailbox_receipts SET read_ts = NULL, ack_ts = NULL;",
        )
        .unwrap();
        install_pending_state_schema(&conn);
        assert_eq!(ensure_checkpoint(&conn, &archive).unwrap().receipts, 0);
        crate::close_db_conn(conn, "receipt crash fixture before child");
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--test-threads=1"])
            .env(CHILD, root.path())
            .spawn()
            .unwrap();
        let committed = root.path().join("committed");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !committed.exists() && Instant::now() < deadline {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before COMMIT"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        assert!(
            committed.is_file(),
            "the child did not reach the post-COMMIT window"
        );
        assert!(read_revision_witness(&archive).unwrap().is_none());
        assert!(
            !records(&archive)
                .1
                .iter()
                .any(|record| matches!(record, RecoveryRecord::Receipt(_)))
        );

        let conn = crate::DbConn::open_file(database.to_str().unwrap()).unwrap();
        assert_eq!(
            query(
                &conn,
                "SELECT COUNT(*) AS n FROM recovery_receipt_outbox",
                &[]
            )
            .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            2
        );
        let cancelled_retry = ReceiptPublication::prepare(&conn, &archive, 29, &[41, 52]).unwrap();
        let opened = cancelled_retry
            .open(None, Instant::now(), &|| Ok(()))
            .unwrap();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        let result: Result<(), _> = opened.commit(
            &conn,
            || {
                Err(crate::sync::ReceiptWriteError::Cancelled(
                    asupersync::CancelReason::user("cancelled recovery retry"),
                ))
            },
            || panic!("a cancelled retry must not attempt COMMIT"),
        );
        conn.execute_raw("ROLLBACK").unwrap();
        assert!(matches!(
            result,
            Err(crate::sync::ReceiptWriteError::Cancelled(_))
        ));
        assert!(read_revision_witness(&archive).unwrap().is_none());
        assert_eq!(ensure_checkpoint(&conn, &archive).unwrap().receipts, 0);
        assert_sealed_inventory(&archive);
        let (_, records) = records(&archive);
        let observed: BTreeSet<_> = records
            .into_iter()
            .filter_map(|record| {
                if let RecoveryRecord::Receipt(receipt) = record {
                    Some((
                        receipt.message_id,
                        receipt.shared,
                        receipt.read_ts,
                        receipt.ack_ts,
                    ))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            observed,
            BTreeSet::from([(41, false, Some(444), None), (52, true, Some(555), None)])
        );
        let report = try_reconcile_pending_state(
            &conn,
            &archive,
            &mut PendingStateCursor::default(),
            32,
            &|| true,
        )
        .unwrap();
        assert_eq!(report.published, 2);
        assert!(!report.more);
        assert_eq!(
            query(
                &conn,
                "SELECT COUNT(*) AS n FROM recovery_receipt_outbox",
                &[]
            )
            .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            0
        );
        assert_sealed_inventory(&archive);
    }

    fn direct_receipt_filename(conn: &crate::CanonicalDbConn) -> String {
        let rows = query(
            conn,
            &format!(
                "{} WHERE r.message_id = 41 AND r.agent_id = 29",
                receipt_select(false)
            ),
            &[],
        )
        .unwrap();
        record_name(&RecoveryRecord::Receipt(receipt(&rows[0], false).unwrap())).unwrap()
    }

    fn move_test_message(conn: &impl SyncQuery, old: Option<&str>, target: &str) {
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        record_thread_assignment(conn, 41, old, target).unwrap();
        conn.execute_raw(&format!(
            "UPDATE messages SET thread_id = '{}' WHERE id = 41",
            target.replace('\'', "''"),
        ))
        .unwrap();
        conn.execute_raw("COMMIT").unwrap();
    }

    #[test]
    fn thread_assignments_preserve_original_and_latest_state_after_retention_and_new_baseline() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        move_test_message(&conn, None, "first:thread");
        persist_thread_assignment(&conn, root.path(), 41).unwrap();
        move_test_message(&conn, Some("first:thread"), "reviewer's thread");
        // The delayed first caller publishes the current revision, not a
        // retained event payload. A later retry is idempotent.
        persist_thread_assignment(&conn, root.path(), 41).unwrap();
        persist_thread_assignment(&conn, root.path(), 41).unwrap();
        let (_, all) = records(root.path());
        let assignment = all
            .iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::ThreadAssignment(assignment) => Some(assignment),
                _ => None,
            })
            .unwrap();
        assert_eq!(assignment.original_thread_id, None);
        assert_eq!(assignment.thread_id, "reviewer's thread");
        assert_eq!(assignment.revision, 2);
        assert_sealed_inventory(root.path());

        conn.execute_raw(
            "DELETE FROM message_recipients WHERE message_id = 41; \
                          DELETE FROM messages WHERE id = 41; \
                          UPDATE db_identity SET generation_id = 'replacement'",
        )
        .unwrap();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        assert_eq!(manifest.thread_assignments, 1);
        let (_, all) = records(root.path());
        assert!(all.iter().any(|record| matches!(record,
            RecoveryRecord::ThreadAssignment(assignment)
                if assignment.original_thread_id.is_none()
                    && assignment.thread_id == "reviewer's thread"
                    && assignment.revision == 2)));
        assert_sealed_inventory(root.path());
    }

    #[test]
    fn thread_assignment_startup_repairs_commit_before_publication_and_rejects_identity_drift() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        move_test_message(&conn, None, "new-thread");
        // Model exit after COMMIT, before the mutation could start a journal
        // publication. Startup must not accept the old complete seal as enough.
        ensure_checkpoint(&conn, root.path()).unwrap();
        let (_, all) = records(root.path());
        assert!(all.iter().any(|record| matches!(record,
            RecoveryRecord::ThreadAssignment(assignment) if assignment.thread_id == "new-thread")));
        assert_sealed_inventory(root.path());
        conn.execute_raw("UPDATE messages SET body_md = 'different identity' WHERE id = 41")
            .unwrap();
        let error = persist_thread_assignment(&conn, root.path(), 41).unwrap_err();
        assert!(error.to_string().contains("immutable message identity"));
    }

    #[test]
    fn thread_assignment_transaction_rollback_cannot_leave_an_overlay() {
        let conn = database();
        conn.execute_raw("BEGIN IMMEDIATE").unwrap();
        record_thread_assignment(&conn, 41, None, "destination").unwrap();
        conn.execute_raw("ROLLBACK").unwrap();
        assert!(current_thread_assignment(&conn, 41).unwrap().is_none());
        assert!(record_thread_assignment(&conn, 41, Some("stale-source"), "destination").is_err());
        assert!(current_thread_assignment(&conn, 41).unwrap().is_none());
    }

    #[test]
    fn incremental_seal_resumes_interrupted_record_creation_and_replacement() {
        for existing in [false, true] {
            for after_replace in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let conn = database();
                let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
                if existing {
                    persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
                }
                let generation = root
                    .path()
                    .join(DIRECTORY)
                    .join(generation_directory(&manifest.generation).unwrap());
                let path = generation.join(direct_receipt_filename(&conn));
                let before = std::fs::read(&path).ok();
                conn.execute_raw(
                    "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
                     UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93;",
                )
                .unwrap();
                if after_replace {
                    AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| {
                        *hook.borrow_mut() =
                            Some(Box::new(|| panic!("stop after record replacement")));
                    });
                } else {
                    AFTER_RECORD_INTENT_TEST_HOOK.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(|| panic!("stop after record intent")));
                    });
                }
                let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    persist_receipts(&conn, root.path(), 29, &[41])
                }));
                assert!(interrupted.is_err());
                assert!(read_revision_witness(root.path()).unwrap().is_none());
                let actual = std::fs::read(&path).ok();
                if after_replace {
                    assert_ne!(actual, before, "the real record replacement completed");
                    let document: RecordDocument = serde_json::from_slice(
                        actual.as_ref().expect("replacement published the record"),
                    )
                    .unwrap();
                    assert!(matches!(document.record, RecoveryRecord::Receipt(receipt)
                        if receipt.ack_ts == Some(444)));
                } else {
                    assert_eq!(actual, before, "only the durable intent was published");
                }

                // A different operation must finish all committed receipt debt
                // after validating the exact interrupted before/after state.
                persist_contact(&conn, root.path(), 17, 29).unwrap();
                assert_sealed_inventory(root.path());
                let recovered = records(root.path()).1;
                assert!(recovered.iter().any(|record| matches!(record,
                    RecoveryRecord::Receipt(receipt)
                        if receipt.message_id == 41 && receipt.ack_ts == Some(444)
                )));
                assert!(recovered.iter().any(|record| matches!(record,
                    RecoveryRecord::Contact(contact) if contact.status == "blocked"
                )));
            }
        }
    }

    #[test]
    fn an_interrupted_batch_resumes_from_any_mix_of_old_and_new_files() {
        const NEW: std::ops::Range<i64> = 100..120;
        let conn = database();
        let (whole, cut) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for root in [&whole, &cut] {
            ensure_checkpoint(&conn, root.path()).unwrap();
            persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        }
        let generation = ensure_generation(&conn).unwrap();
        let files = |root: &Path| {
            root.join(DIRECTORY)
                .join(generation_directory(&generation).unwrap())
        };
        // One batch: receipt 41 changes and twenty others are new.
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        for id in NEW {
            conn.execute_raw(&format!(
                "INSERT INTO messages(id, project_id, created_ts, subject) \
                 VALUES ({id}, 19, {id}, 'one of many'); \
                 INSERT INTO message_recipients VALUES ({id}, 29, {id}, NULL)"
            ))
            .unwrap();
        }
        let ids = std::iter::once(41).chain(NEW).collect::<Vec<_>>();
        persist_receipts(&conn, whole.path(), 29, &ids).unwrap();
        AFTER_RECORD_INTENT_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("stop after the batch's marker")));
        });
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            persist_receipts(&conn, cut.path(), 29, &ids)
        }))
        .unwrap_err();
        let directory = JournalDirectory::open(cut.path(), DIRECTORY, false).unwrap();
        let pending = read_revision(&directory).unwrap().unwrap().pending_records;
        assert_eq!(pending.len(), ids.len(), "one marker names the whole batch");
        assert_eq!(pending.iter().filter(|one| one.before.is_some()).count(), 1);

        // The crash let every other rename through. The contents are those
        // that the same batch published under the other root.
        for one in pending.iter().step_by(2) {
            std::fs::copy(
                files(whole.path()).join(&one.name),
                files(cut.path()).join(&one.name),
            )
            .unwrap();
        }
        // A file in neither state stops any later writer, and stays as it is.
        let damaged = files(cut.path()).join(&pending[2].name);
        let complete = std::fs::read(&damaged).unwrap();
        let mut document: RecordDocument = serde_json::from_slice(&complete).unwrap();
        let RecoveryRecord::Receipt(receipt) = &mut document.record else {
            panic!("the batch holds receipts only");
        };
        receipt.ack_ts = Some(999);
        std::fs::write(
            &damaged,
            encode_record(&generation, document.record).unwrap(),
        )
        .unwrap();
        let failure = persist_contact(&conn, cut.path(), 17, 29).unwrap_err();
        assert!(
            failure
                .to_string()
                .contains("neither its before nor after contents"),
            "{failure}"
        );
        assert!(read_revision_witness(cut.path()).unwrap().is_none());
        std::fs::write(&damaged, complete).unwrap();

        // An unrelated writer finishes the batch before it may seal anything.
        persist_contact(&conn, cut.path(), 17, 29).unwrap();
        assert_sealed_inventory(cut.path());
        for one in &pending {
            assert_eq!(
                std::fs::read(files(cut.path()).join(&one.name)).unwrap(),
                std::fs::read(files(whole.path()).join(&one.name)).unwrap(),
                "{}",
                one.name
            );
        }
    }

    #[test]
    fn records_pushed_before_a_failure_or_twice_are_each_published() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let generation = ensure_generation(&conn).unwrap();
        let state = LockedState::open(root.path(), false).unwrap();
        let directory = state.generation(&generation, false).unwrap();
        let contact = |status: &str| {
            let rows = query(&conn, CONTACT_SELECT, &[]).unwrap();
            let mut contact = contact(&rows[0]).unwrap();
            contact.status = status.to_string();
            RecoveryRecord::Contact(contact)
        };
        let name = record_name(&contact("blocked")).unwrap();
        let mut revision = begin_read_revision(&state, &generation, Unseal::Now)
            .unwrap()
            .revision;

        let mut publish = |fill: &dyn Fn(&mut RecordBatch<'_>) -> DbResult<()>| {
            with_record_batch(
                &state,
                root.path(),
                &directory,
                &generation,
                &mut revision,
                fill,
            )
            .map(|((), wrote)| wrote)
        };
        assert!(
            publish(&|batch| {
                batch.push(contact("pending"))?;
                batch.push(contact("blocked"))
            })
            .unwrap()
        );
        assert!(!publish(&|batch| batch.push(contact("blocked"))).unwrap());
        let stored = || {
            read_incremental_record(&directory, &name, &generation)
                .unwrap()
                .unwrap()
                .0
                .record
        };
        assert_eq!(stored(), contact("blocked"), "the later record wins");

        let failure = publish(&|batch| {
            batch.push(contact("approved"))?;
            Err(state_error("test", "the next query failed"))
        })
        .unwrap_err();
        assert!(failure.to_string().contains("the next query failed"));
        assert_eq!(stored(), contact("approved"));
    }

    #[test]
    fn a_marker_has_room_for_the_largest_batch() {
        let revision = ReadRevision {
            schema_version: READ_REVISION_VERSION,
            generation: "g".repeat(256),
            revision: "r".repeat(256),
            manifest: None,
            inventory: Some(IncrementalInventory {
                generation: "g".repeat(256),
                count: u64::MAX,
                xor_sha256: [255; 32],
            }),
            pending_records: (0..MAX_RECORD_BATCH)
                .map(|index| PendingRecord {
                    name: format!("product-link-{index:064x}.json"),
                    before: Some([255; 32]),
                    after: [254; 32],
                })
                .collect(),
        };
        assert!(serde_json::to_vec(&revision).unwrap().len() as u64 <= MAX_READ_REVISION_BYTES);
    }

    #[test]
    fn interrupted_seal_refuses_changed_current_or_missing_untouched_records() {
        for missing_untouched in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
            persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
            persist_contact(&conn, root.path(), 17, 29).unwrap();
            conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
                .unwrap();
            AFTER_RECORD_REPLACE_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|| panic!("stop before completing seal")));
            });
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    persist_receipts(&conn, root.path(), 29, &[41])
                }))
                .is_err()
            );
            let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
            let pending =
                std::fs::read(root.path().join(DIRECTORY).join(READ_REVISION_FILE)).unwrap();
            let generation = JournalDirectory::open(
                &directory.directory_path(),
                &generation_directory(&manifest.generation).unwrap(),
                false,
            )
            .unwrap();
            let receipt_name = direct_receipt_filename(&conn);
            let (mut document, _) =
                read_incremental_record(&generation, &receipt_name, &manifest.generation)
                    .unwrap()
                    .unwrap();
            let (damaged_path, preserved) = if missing_untouched {
                let contact_name = std::fs::read_dir(generation.directory_path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .find(|name| name.starts_with("contact-"))
                    .unwrap();
                let path = generation.directory_path().join(contact_name);
                let preserved = std::fs::read(&path).unwrap();
                std::fs::rename(&path, root.path().join("held-contact.json")).unwrap();
                (path, preserved)
            } else {
                let path = generation.directory_path().join(&receipt_name);
                let preserved = std::fs::read(&path).unwrap();
                let RecoveryRecord::Receipt(receipt) = &mut document.record else {
                    panic!("fixture must contain a direct receipt");
                };
                receipt.ack_ts = Some(999);
                std::fs::write(
                    &path,
                    encode_record(&manifest.generation, document.record).unwrap(),
                )
                .unwrap();
                (path, preserved)
            };
            let failure = persist_contact(&conn, root.path(), 17, 29)
                .expect_err("reconciliation must preserve the earlier expected set");
            let expected = if missing_untouched {
                "record count or contents differ"
            } else {
                "neither its before nor after"
            };
            assert!(failure.to_string().contains(expected), "{failure}");
            assert_eq!(
                std::fs::read(root.path().join(DIRECTORY).join(READ_REVISION_FILE)).unwrap(),
                pending,
                "a failed resume must not replace its original recovery evidence",
            );
            assert!(read_revision_witness(root.path()).unwrap().is_none());
            std::fs::write(&damaged_path, preserved).unwrap();
            persist_contact(&conn, root.path(), 17, 29).unwrap();
            assert_sealed_inventory(root.path());
        }
    }

    #[test]
    fn incremental_seal_preserves_old_generation_until_activation_and_resumes_new_baseline() {
        let root = tempfile::tempdir().unwrap();
        let old = database();
        let initial = ensure_checkpoint(&old, root.path()).unwrap();
        old.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        persist_receipts(&old, root.path(), 29, &[41]).unwrap();
        let original = assert_sealed_inventory(root.path());
        assert_eq!(original.count, 1);

        let broken = database();
        broken.execute_raw("DROP TABLE agents").unwrap();
        ensure_checkpoint(&broken, root.path()).expect_err("the new baseline cannot complete");
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        let interrupted = read_revision(&directory).unwrap().unwrap();
        assert!(interrupted.manifest.is_none());
        assert_eq!(interrupted.inventory.as_ref(), Some(&original));
        assert_eq!(read_manifest(&directory).unwrap().unwrap(), initial);
        persist_receipts(&old, root.path(), 29, &[41]).unwrap();
        assert_sealed_inventory(root.path());

        let replacement = database();
        AFTER_CHECKPOINT_ACTIVATION_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("stop after generation activation")));
        });
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ensure_checkpoint(&replacement, root.path())
            }))
            .is_err()
        );
        let active = read_manifest(&directory).unwrap().unwrap();
        assert_ne!(active.generation, initial.generation);
        let interrupted = read_revision(&directory).unwrap().unwrap();
        assert!(interrupted.manifest.is_none());
        assert_eq!(interrupted.generation, active.generation);
        assert_eq!(
            interrupted.inventory.as_ref().unwrap().generation,
            initial.generation,
            "the pending marker still carries the prior generation's expected set",
        );
        persist_contact(&replacement, root.path(), 17, 29).unwrap();
        let restored = assert_sealed_inventory(root.path());
        assert_eq!(restored.generation, active.generation);
        assert_eq!(
            read_revision_witness(root.path())
                .unwrap()
                .unwrap()
                .generation(),
            active.generation
        );
        assert!(
            ensure_checkpoint(&old, root.path()).is_err(),
            "superseded authority stays retired"
        );
    }

    #[test]
    fn legacy_revision_is_unsealed_until_live_reconciliation_migrates_its_inventory() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        conn.execute_raw("UPDATE project_mailbox_receipts SET read_ts = NULL, ack_ts = NULL")
            .unwrap();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        let mut legacy = read_revision(&directory).unwrap().unwrap();
        legacy.schema_version = 1;
        legacy.inventory = None;
        legacy.pending_records.clear();
        write_revision(&LockedState::open(root.path(), false).unwrap(), &legacy).unwrap();
        assert!(read_revision_witness(root.path()).unwrap().is_none());
        assert_eq!(
            records(root.path()).0,
            manifest,
            "legacy history remains inspectable"
        );

        conn.execute_raw(
            "UPDATE project_mailbox_receipts SET read_ts = 222, ack_ts = 555; \
             UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93;",
        )
        .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let complete = read_revision(&directory).unwrap().unwrap();
        assert_eq!(complete.schema_version, READ_REVISION_VERSION);
        assert_eq!(complete.pending_records, [] as [PendingRecord; 0]);
        assert_sealed_inventory(root.path());
        let recovered = records(root.path()).1;
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.shared && receipt.ack_ts == Some(555)
        )));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Contact(contact) if contact.status == "blocked"
        )));
    }

    #[test]
    fn healthy_selected_write_keeps_missing_unrelated_record_in_the_expected_seal() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        let before = assert_sealed_inventory(root.path());
        let generation = root
            .path()
            .join(DIRECTORY)
            .join(generation_directory(&manifest.generation).unwrap());
        let contact = std::fs::read_dir(&generation)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("contact-")
            })
            .unwrap();
        std::fs::rename(&contact, root.path().join("held-contact.json")).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let witness = read_revision_witness(root.path()).unwrap().unwrap();
        assert_eq!(
            witness.inventory.count, before.count,
            "untouched keys remain expected"
        );
        let failure = visit_records(root.path(), |_| Ok(()))
            .expect_err("a selected-key update cannot reseal a damaged subset");
        assert!(
            failure
                .to_string()
                .contains("record count or contents differ"),
            "{failure}"
        );
        assert!(
            ensure_checkpoint(&conn, root.path()).is_err(),
            "startup also refuses the subset"
        );
    }

    #[test]
    fn read_revision_tracks_checkpoint_and_each_writer_without_git_publication() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_revision_witness(root.path()).unwrap(), None);
        assert!(!root.path().join(DIRECTORY).exists());
        let conn = database();
        install_pending_state_schema(&conn);
        let baseline = ensure_checkpoint(&conn, root.path()).unwrap();
        let mut previous = read_revision_witness(root.path()).unwrap().unwrap();
        assert_eq!(previous.manifest, baseline);
        assert_eq!(
            read_revision_witness(root.path()).unwrap().as_ref(),
            Some(&previous),
            "read-only witness probes do not invalidate a snapshot"
        );
        assert_eq!(ensure_checkpoint(&conn, root.path()).unwrap(), baseline);
        let next = read_revision_witness(root.path()).unwrap().unwrap();
        assert_ne!(next, previous, "successful checkpoint has a fresh revision");
        previous = next;

        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let next = read_revision_witness(root.path()).unwrap().unwrap();
        assert_ne!(
            next, previous,
            "direct receipt publication invalidates readers"
        );
        previous = next;
        conn.execute_raw("UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52")
            .unwrap();
        persist_project_receipts(&conn, root.path(), 19, 29).unwrap();
        let next = read_revision_witness(root.path()).unwrap().unwrap();
        assert_ne!(
            next, previous,
            "bulk receipt publication invalidates readers"
        );
        previous = next;
        conn.execute_raw("UPDATE agent_links SET status = 'blocked', updated_ts = 7 WHERE id = 93")
            .unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        let next = read_revision_witness(root.path()).unwrap().unwrap();
        assert_ne!(next, previous, "contact publication invalidates readers");
        assert_eq!(next.manifest, baseline);
        assert!(!root.path().join(".git").exists());
        assert!(
            std::fs::metadata(root.path().join(DIRECTORY).join(READ_REVISION_FILE))
                .unwrap()
                .len()
                < MAX_READ_REVISION_BYTES
        );
    }

    #[test]
    fn read_revision_stays_uncacheable_after_partial_publication_until_retry() {
        struct FailShared<'a>(&'a crate::CanonicalDbConn);
        impl SyncQuery for FailShared<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                if sql.contains("FROM project_mailbox_receipts WHERE agent_id") {
                    return Err(sqlmodel_core::Error::Custom(
                        "injected shared receipt read failure".to_string(),
                    ));
                }
                self.0.query_sync(sql, params)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.0.execute_raw(sql)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let before = read_revision_witness(root.path()).unwrap().unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        let failure = persist_receipts(&FailShared(&conn), root.path(), 29, &[41]).unwrap_err();
        assert!(
            failure
                .to_string()
                .contains("injected shared receipt read failure")
        );
        assert_eq!(read_revision_witness(root.path()).unwrap(), None);
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        let pending = read_revision(&directory).unwrap().unwrap();
        assert!(pending.manifest.is_none());
        assert_ne!(pending.revision, before.revision);
        assert!(records(root.path()).1.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 && receipt.ack_ts == Some(444)
        )), "the failure follows an actual durable per-key record change");
        with_archive_publication(root.path(), &[], |paths| {
            assert!(paths.contains(&format!("{DIRECTORY}/{READ_REVISION_FILE}")));
            Ok(())
        })
        .unwrap();

        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let after = read_revision_witness(root.path()).unwrap().unwrap();
        assert_ne!(after.revision, pending.revision);
        assert_ne!(after, before);
    }

    #[test]
    fn interrupted_receipt_publication_is_reconciled_before_unrelated_success() {
        for retry in ["contact", "startup", "receipt"] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            let baseline = ensure_checkpoint(&conn, root.path()).unwrap();
            conn.execute_raw(
                "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
                 UPDATE project_mailbox_receipts SET ack_ts = 555 WHERE message_id = 52; \
                 UPDATE agent_links SET status = 'blocked', updated_ts = 15; \
                 INSERT INTO projects VALUES (31, 'new-project', '/work/new'); \
                 INSERT INTO agents VALUES (37, 31, 'GreenLake'); \
                 CREATE TEMP VIEW project_mailbox_receipts AS \
                 SELECT * FROM missing_shared_receipts;",
            )
            .unwrap();
            let failure = persist_receipts(&conn, root.path(), 29, &[41, 52])
                .expect_err("the real shared query fails after direct publication");
            assert!(
                failure.to_string().contains("receipt snapshot"),
                "{failure}"
            );
            assert_eq!(read_revision_witness(root.path()).unwrap(), None);
            assert!(records(root.path()).1.iter().any(|record| matches!(
                record,
                RecoveryRecord::Receipt(receipt)
                    if receipt.message_id == 41 && receipt.ack_ts == Some(444)
            )));
            let shared = conn
                .query_sync(
                    "SELECT ack_ts FROM main.project_mailbox_receipts WHERE message_id = 52",
                    &[],
                )
                .unwrap();
            assert_eq!(shared[0].get_named::<i64>("ack_ts").unwrap(), 555);

            let failure = persist_contact(&conn, root.path(), 17, 29)
                .expect_err("an unrelated write must not seal incomplete receipts");
            assert!(
                failure
                    .to_string()
                    .contains("incomplete publication reconciliation"),
                "{failure}"
            );
            assert_eq!(read_revision_witness(root.path()).unwrap(), None);
            conn.execute_raw("DROP VIEW temp.project_mailbox_receipts")
                .unwrap();

            match retry {
                "contact" => persist_contact(&conn, root.path(), 17, 29),
                "startup" => ensure_checkpoint(&conn, root.path()).map(|_| ()),
                // Retrying only the direct message must also settle the
                // earlier failure for the different shared message.
                _ => persist_receipts(&conn, root.path(), 29, &[41]),
            }
            .unwrap();
            let witness = read_revision_witness(root.path()).unwrap().unwrap();
            assert!(witness.matches_manifest(&baseline));
            let (manifest, recovered) = records(root.path());
            assert_eq!(manifest, baseline, "repair retains the original baseline");
            for (id, shared, expected_ack) in [(41, false, 444), (52, true, 555)] {
                let latest = recovered
                    .iter()
                    .rev()
                    .find_map(|record| match record {
                        RecoveryRecord::Receipt(receipt)
                            if receipt.message_id == id && receipt.shared == shared =>
                        {
                            Some(receipt)
                        }
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(latest.ack_ts, Some(expected_ack), "{retry}");
            }
            let latest = recovered
                .iter()
                .rev()
                .find_map(|record| match record {
                    RecoveryRecord::Contact(contact) if contact.id == 93 => Some(contact),
                    _ => None,
                })
                .unwrap();
            assert_eq!(latest.status, "blocked", "{retry}");
            assert_eq!(
                latest.updated_ts, 15,
                "clock order must not restore approval"
            );
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum AckAttempt {
        DuringRead,
        AfterReconciliation,
        BeforeSeal,
    }

    fn assert_concurrent_ack_retry<C: SyncQuery>(
        conn: &C,
        peer: &C,
        root: &Path,
        when: AckAttempt,
    ) {
        struct ConcurrentAck<'a, C> {
            source: &'a C,
            peer: &'a C,
            root: &'a Path,
            when: AckAttempt,
            reconciliation_seen: std::cell::Cell<bool>,
            snapshots_released: std::cell::Cell<u8>,
            attempted: std::cell::Cell<bool>,
            committed: std::cell::Cell<bool>,
        }

        impl<C: SyncQuery> ConcurrentAck<'_, C> {
            fn attempt_ack(&self) {
                if self.attempted.replace(true) {
                    return;
                }
                let before = query(
                    self.peer,
                    "SELECT ack_ts FROM message_recipients WHERE message_id=41",
                    &[],
                )
                .unwrap();
                assert_eq!(before[0].get_named::<Option<i64>>("ack_ts").unwrap(), None);
                match self.peer.execute_raw(
                    "UPDATE message_recipients SET ack_ts=COALESCE(ack_ts,999) WHERE message_id=41",
                ) {
                    Ok(()) => {
                        self.committed.set(true);
                        let error = persist_receipts(self.peer, self.root, 29, &[41])
                            .expect_err("the repair still owns the archive state lock");
                        assert!(error.to_string().contains("lock acquisition"), "{error}");
                    }
                    Err(error) => {
                        let detail = error.to_string().to_ascii_lowercase();
                        assert!(
                            detail.contains("locked") || detail.contains("busy"),
                            "unexpected competing commit failure: {error}"
                        );
                    }
                }
            }
        }

        impl<C: SyncQuery> SyncQuery for ConcurrentAck<'_, C> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                let rows = self.source.query_sync(sql, params)?;
                if sql.contains("ORDER BY r.message_id LIMIT") {
                    self.reconciliation_seen.set(true);
                    if self.when == AckAttempt::DuringRead {
                        // Attempt a real first ACK after the repair reads the
                        // old receipt, while its snapshot is still open.
                        self.attempt_ack();
                    }
                }
                Ok(rows)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.source.execute_raw(sql)?;
                if self.reconciliation_seen.get() && sql == "RELEASE SAVEPOINT am_inbox_read" {
                    let released = self.snapshots_released.get() + 1;
                    self.snapshots_released.set(released);
                    // Exercise both gaps: after the full reconciliation
                    // snapshot, and after the selected contact publication's
                    // snapshot but before the completed revision is sealed.
                    // Forward the real RELEASE before attempting the commit;
                    // a lingering read transaction must not mask either gap.
                    if matches!(
                        (self.when, released),
                        (AckAttempt::AfterReconciliation, 1) | (AckAttempt::BeforeSeal, 2)
                    ) {
                        self.attempt_ack();
                    }
                }
                Ok(())
            }
        }

        peer.execute_raw("PRAGMA busy_timeout=0").unwrap();
        // Start without a direct read/ACK so the interrupted operation is
        // the first read, and the competing operation is the first ACK.
        conn.execute_raw("UPDATE message_recipients SET read_ts=NULL WHERE message_id=41")
            .unwrap();
        ensure_checkpoint(conn, root).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET read_ts=444 WHERE message_id=41; \
             CREATE TEMP VIEW project_mailbox_receipts AS SELECT * FROM missing_shared_receipts;",
        )
        .unwrap();
        let error = persist_receipts(conn, root, 29, &[41]).unwrap_err();
        assert!(
            error.to_string().contains("missing_shared_receipts"),
            "{error}"
        );
        assert_eq!(read_revision_witness(root).unwrap(), None);
        assert!(records(root).1.iter().any(|record| matches!(
            record,
            RecoveryRecord::Receipt(receipt)
                if receipt.message_id == 41 && !receipt.shared
                    && receipt.read_ts == Some(444) && receipt.ack_ts.is_none()
        )));
        conn.execute_raw("DROP VIEW temp.project_mailbox_receipts")
            .unwrap();

        let concurrent = ConcurrentAck {
            source: conn,
            peer,
            root,
            when,
            reconciliation_seen: std::cell::Cell::new(false),
            snapshots_released: std::cell::Cell::new(0),
            attempted: std::cell::Cell::new(false),
            committed: std::cell::Cell::new(false),
        };
        persist_contact(&concurrent, root, 17, 29).unwrap();
        assert!(
            concurrent.attempted.get(),
            "the competing commit was exercised at {when:?}"
        );
        assert!(
            read_revision_witness(root).unwrap().is_some(),
            "the successful contact publication must complete its own revision"
        );
        if !concurrent.committed.get() {
            // Writer exclusion is one valid solution. Once repair releases
            // admission, the ordinary commit and publication must still work.
            peer.execute_raw(
                "UPDATE message_recipients SET ack_ts=COALESCE(ack_ts,999) WHERE message_id=41",
            )
            .unwrap();
        }
        // A committed SQL update whose archive publication failed still
        // requires an explicit retry (RECOVERY_RUNBOOK.md). Do not demand
        // automatic durability from the failed competing publication.
        // The committed-ACK replay publishes without changing its timestamp.
        persist_receipts(peer, root, 29, &[41]).unwrap();
        let committed = query(
            peer,
            "SELECT ack_ts FROM message_recipients WHERE message_id=41",
            &[],
        )
        .unwrap();
        assert_eq!(committed[0].get_named::<i64>("ack_ts").unwrap(), 999);
        assert!(read_revision_witness(root).unwrap().is_some());
        let recovered = records(root).1;
        let latest = recovered
            .iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::Receipt(receipt) if receipt.message_id == 41 && !receipt.shared => {
                    Some(receipt)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            latest.ack_ts,
            Some(999),
            "the explicit retry must retain the first committed ACK at {when:?}"
        );
        assert_eq!(latest.read_ts, Some(444), "the first read must survive too");
    }

    fn canonical_concurrent_ack_retry(when: AckAttempt) {
        let directory = tempfile::tempdir().unwrap().keep();
        eprintln!("Retained canonical ACK fixture at {directory:?}; schedule {when:?}");
        let database = directory.join("canonical.sqlite3");
        let conn = crate::CanonicalDbConn::open_file(database.to_str().unwrap()).unwrap();
        conn.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        populate_database(&conn);
        let peer = crate::CanonicalDbConn::open_file(database.to_str().unwrap()).unwrap();
        assert_concurrent_ack_retry(&conn, &peer, &directory.join("archive"), when);
    }

    fn runtime_concurrent_ack_retry(when: AckAttempt) {
        let directory = tempfile::tempdir().unwrap().keep();
        eprintln!("Retained runtime ACK fixture at {directory:?}; schedule {when:?}");
        let database = directory.join("runtime.sqlite3");
        let conn = crate::guard_db_conn(
            crate::DbConn::open_file(database.to_str().unwrap()).unwrap(),
            "concurrent ACK repair source",
        );
        conn.execute_raw("PRAGMA journal_mode=WAL").unwrap();
        populate_database(&*conn);
        let peer = crate::guard_db_conn(
            crate::DbConn::open_file(database.to_str().unwrap()).unwrap(),
            "concurrent ACK repair peer",
        );
        peer.execute_raw(crate::pool::AUTOCOMMIT_CONCURRENT_MODE_PRAGMA)
            .unwrap();
        assert_concurrent_ack_retry(&*conn, &*peer, &directory.join("archive"), when);
    }

    #[test]
    fn concurrent_ack_retry_preserves_first_timestamp_on_canonical_database() {
        canonical_concurrent_ack_retry(AckAttempt::DuringRead);
    }

    #[test]
    fn concurrent_ack_retry_after_snapshot_preserves_first_timestamp_on_canonical_database() {
        canonical_concurrent_ack_retry(AckAttempt::AfterReconciliation);
    }

    #[test]
    fn concurrent_ack_retry_before_seal_preserves_first_timestamp_on_canonical_database() {
        canonical_concurrent_ack_retry(AckAttempt::BeforeSeal);
    }

    #[test]
    fn concurrent_ack_retry_preserves_first_timestamp_on_runtime_database() {
        runtime_concurrent_ack_retry(AckAttempt::DuringRead);
    }

    #[test]
    fn concurrent_ack_retry_after_snapshot_preserves_first_timestamp_on_runtime_database() {
        runtime_concurrent_ack_retry(AckAttempt::AfterReconciliation);
    }

    #[test]
    fn concurrent_ack_retry_before_seal_preserves_first_timestamp_on_runtime_database() {
        runtime_concurrent_ack_retry(AckAttempt::BeforeSeal);
    }

    #[test]
    fn incomplete_publication_cannot_hide_receipts_with_missing_identity_joins() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw(
            "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41; \
             CREATE TEMP VIEW project_mailbox_receipts AS \
             SELECT * FROM missing_shared_receipts;",
        )
        .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap_err();
        conn.execute_raw(
            "DROP VIEW temp.project_mailbox_receipts; \
             INSERT INTO project_mailbox_receipts VALUES (63, 29, 600, 700);",
        )
        .unwrap();

        let failure = persist_contact(&conn, root.path(), 17, 29)
            .expect_err("an omitted identity join must retain incomplete authority");
        assert!(
            failure
                .to_string()
                .contains("refusing incomplete identity joins"),
            "{failure}"
        );
        assert_eq!(read_revision_witness(root.path()).unwrap(), None);
        conn.execute_raw("INSERT INTO messages(id, project_id, created_ts, subject) VALUES (63, 19, 300, 'Restored message identity')")
            .unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        assert!(read_revision_witness(root.path()).unwrap().is_some());
        assert!(records(root.path()).1.iter().any(|record| matches!(
            record,
            RecoveryRecord::Receipt(receipt)
                if receipt.message_id == 63 && receipt.ack_ts == Some(700)
        )));
    }

    #[test]
    fn checkpoint_leaves_out_unrestorable_orphans_and_lists_them() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        // Legacy orphans no restore can use: read receipts whose agent is gone
        // and product links whose project, product or both are gone. The
        // unread row is not a receipt at all.
        conn.execute_raw(
            "INSERT INTO message_recipients VALUES (41, 77, 500, NULL), (52, 79, NULL, NULL); \
             INSERT INTO project_mailbox_receipts VALUES (52, 78, NULL, 600); \
             INSERT INTO products VALUES (31, 'prod-a', 'Product A', 5); \
             INSERT INTO product_project_links VALUES \
                 (31, 19, 6), (31, 999, 7), (32, 19, 8), (33, 998, 9);",
        )
        .unwrap();

        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        assert_eq!(
            (manifest.receipts, manifest.products, manifest.product_links),
            (2, 1, 1)
        );
        let orphans = recovery_orphan_rows(&conn, 10).unwrap();
        assert_eq!(
            orphans.totals,
            vec![
                ("message_recipients", 1),
                ("project_mailbox_receipts", 1),
                ("product_project_links", 3),
            ]
        );
        assert_eq!(
            orphans
                .rows
                .iter()
                .map(|row| (row.table, row.key.as_str(), row.missing.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("message_recipients", "message_id=41 agent_id=77", "agent"),
                (
                    "project_mailbox_receipts",
                    "message_id=52 agent_id=78",
                    "agent"
                ),
                (
                    "product_project_links",
                    "product_id=31 project_id=999",
                    "project"
                ),
                (
                    "product_project_links",
                    "product_id=32 project_id=19",
                    "product"
                ),
                (
                    "product_project_links",
                    "product_id=33 project_id=998",
                    "product, project"
                ),
            ]
        );
        let first = recovery_orphan_rows(&conn, 1).unwrap();
        assert_eq!((first.total(), first.rows.len()), (5, 3));

        // A receipt whose message is gone is not one of these orphans: the
        // checkpoint still refuses to drop it.
        let strict_root = tempfile::tempdir().unwrap();
        let strict = database();
        strict
            .execute_raw("INSERT INTO message_recipients VALUES (63, 29, 700, NULL)")
            .unwrap();
        let failure = ensure_checkpoint(&strict, strict_root.path())
            .expect_err("a receipt with a missing message must not be dropped");
        assert!(
            failure.to_string().contains("receipts: wrote 2 of 3"),
            "{failure}"
        );
    }

    #[test]
    fn checkpoint_covers_what_a_deleted_agent_or_project_leaves_intact() {
        // What to delete, then the agents, receipts and contacts still
        // recorded, then the rows left out.
        type Case<'a> = (&'a str, (u64, u64, u64), &'a [(&'a str, &'a str, &'a str)]);

        fn check(conn: &impl SyncQuery, (change, recorded, left_out): Case<'_>) {
            let root = tempfile::tempdir().unwrap();
            conn.execute_raw(change).unwrap();
            let manifest = ensure_checkpoint(conn, root.path())
                .unwrap_or_else(|error| panic!("{change}: {error}"));
            assert_eq!(
                (manifest.agents, manifest.receipts, manifest.contacts),
                recorded,
                "{change}"
            );
            let orphans = recovery_orphan_rows(conn, 10).unwrap();
            let rows = orphans
                .rows
                .iter()
                .map(|row| (row.table, row.key.as_str(), row.missing.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(rows, left_out, "{change}");
        }

        let cases: [Case<'_>; 4] = [
            (
                "DELETE FROM agents WHERE id = 17",
                (1, 2, 0),
                &[("agent_links", "a_agent_id=17 b_agent_id=29", "from agent")],
            ),
            (
                "DELETE FROM projects WHERE id = 7",
                (1, 2, 0),
                &[
                    ("agents", "id=17 project_id=7", "project"),
                    ("agent_links", "a_agent_id=17 b_agent_id=29", "from project"),
                ],
            ),
            (
                "DELETE FROM agents WHERE id = 29; DELETE FROM projects WHERE id = 19",
                (1, 0, 0),
                &[
                    ("message_recipients", "message_id=41 agent_id=29", "agent"),
                    (
                        "project_mailbox_receipts",
                        "message_id=52 agent_id=29",
                        "agent",
                    ),
                    (
                        "agent_links",
                        "a_agent_id=17 b_agent_id=29",
                        "to agent, to project",
                    ),
                ],
            ),
            (
                "UPDATE messages SET project_id = 998 WHERE id = 41",
                (2, 1, 1),
                &[(
                    "message_recipients",
                    "message_id=41 agent_id=29",
                    "message project",
                )],
            ),
        ];
        for case in cases {
            check(&database(), case);
            let runtime = crate::DbConn::open_memory().unwrap();
            populate_database(&runtime);
            check(&runtime, case);
        }

        // Both agents and both projects exist, but the link pairs them wrongly.
        // Nothing is gone, so leaving the link out would hide damage, also
        // beside a link that may be left out.
        let conn = database();
        conn.execute_raw(
            "UPDATE agent_links SET b_project_id = 7 WHERE id = 93; \
             INSERT INTO agent_links VALUES (94, 7, 17, 19, 999, 'pending', '', 30, 40, NULL);",
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let failure = ensure_checkpoint(&conn, root.path())
            .unwrap_err()
            .to_string();
        assert!(failure.contains("contacts: wrote 0 of 2"), "{failure}");
    }

    #[test]
    fn complete_publications_keep_selected_receipt_and_contact_writes_bounded() {
        struct RefuseFullScan<'a>(&'a crate::CanonicalDbConn);
        impl SyncQuery for RefuseFullScan<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                if sql.contains("ORDER BY r.message_id LIMIT")
                    || sql.contains("WHERE l.id > ?")
                    || sql.contains("AS receipts")
                {
                    return Err(sqlmodel_core::Error::Custom(
                        "healthy selected writes must not scan all recovery state".to_string(),
                    ));
                }
                self.0.query_sync(sql, params)
            }

            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.0.execute_raw(sql)
            }
        }

        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let guarded = RefuseFullScan(&conn);
        persist_receipts(&guarded, root.path(), 29, &[41]).unwrap();
        persist_contact(&guarded, root.path(), 17, 29).unwrap();
        assert!(read_revision_witness(root.path()).unwrap().is_some());
    }

    #[test]
    fn read_revision_refuses_malformed_oversized_and_mismatched_authority() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        let current = read_revision(&directory).unwrap().unwrap();
        for bytes in [
            b"malformed revision".to_vec(),
            vec![b' '; usize::try_from(MAX_READ_REVISION_BYTES + 1).unwrap()],
            serde_json::to_vec(&ReadRevision {
                generation: "different-generation".to_string(),
                ..current.clone()
            })
            .unwrap(),
        ] {
            directory
                .atomic_write(READ_REVISION_FILE, |file| file.write_all(&bytes))
                .unwrap();
            assert!(read_revision_witness(root.path()).is_err());
            assert_eq!(
                std::fs::read(root.path().join(DIRECTORY).join(READ_REVISION_FILE)).unwrap(),
                bytes,
                "a read probe must preserve malformed revision evidence"
            );
        }
        directory
            .atomic_write(READ_REVISION_FILE, |file| {
                file.write_all(&serde_json::to_vec(&current).unwrap())
            })
            .unwrap();
        let mut mismatched = current.manifest.clone().unwrap();
        mismatched.contacts += 1;
        directory
            .atomic_write(MANIFEST_FILE, |file| {
                file.write_all(&serde_json::to_vec(&mismatched).unwrap())
            })
            .unwrap();
        let failure = read_revision_witness(root.path()).unwrap_err();
        assert!(failure.to_string().contains("active checkpoint differs"));
    }

    #[test]
    fn older_checkpoints_remain_inspectable_without_a_cache_revision() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        std::fs::rename(
            root.path().join(DIRECTORY).join(READ_REVISION_FILE),
            root.path().join("held-read-revision.json"),
        )
        .unwrap();
        assert_eq!(read_revision_witness(root.path()).unwrap(), None);
        assert_eq!(records(root.path()).0, manifest);
        assert!(
            !root
                .path()
                .join(DIRECTORY)
                .join(READ_REVISION_FILE)
                .exists()
        );
        ensure_checkpoint(&conn, root.path()).unwrap();
        assert!(read_revision_witness(root.path()).unwrap().is_some());
    }

    #[test]
    fn complete_baseline_and_incremental_state_preserve_receipts_and_contact_decisions() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        let baseline = ensure_checkpoint(&conn, root.path()).unwrap();
        assert_eq!(
            (
                baseline.projects,
                baseline.agents,
                baseline.receipts,
                baseline.contacts
            ),
            (2, 2, 2, 1)
        );
        let (_, initial) = records(root.path());
        assert!(matches!(&initial[0], RecoveryRecord::Project(project) if project.id == 7));
        assert!(
            matches!(&initial[2], RecoveryRecord::Agent(agent) if agent.id == 17 && agent.project.id == 7)
        );
        assert!(initial.iter().any(
            |record| matches!(record, RecoveryRecord::Contact(link) if link.status == "approved")
        ));

        // An older call may have captured the approval before a block committed.
        // Publication must reread the current decision under its own lock,
        // including when the caller's timestamp would have sorted newer.
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41;
                          UPDATE agent_links SET status = 'blocked', updated_ts = 15, expires_ts = NULL WHERE id = 93;").unwrap();
        persist_receipts(&conn, root.path(), 29, &[41, 52, 999]).unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        let (after, recovered) = records(root.path());
        assert_eq!(
            after, baseline,
            "incremental writes do not rewrite the baseline"
        );
        let direct = recovered
            .iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::Receipt(receipt) if !receipt.shared => Some(receipt),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (direct.message_id, direct.read_ts, direct.ack_ts),
            (41, Some(111), Some(444))
        );
        assert_eq!((direct.agent.id, direct.agent.project.id), (29, 19));
        assert_eq!(direct.message_project.human_key, "/work/recipient");
        let shared = recovered
            .iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::Receipt(receipt) if receipt.shared => Some(receipt),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (shared.message_id, shared.read_ts, shared.ack_ts),
            (52, Some(222), Some(333))
        );
        let link = recovered
            .iter()
            .rev()
            .find_map(|record| match record {
                RecoveryRecord::Contact(link) => Some(link),
                _ => None,
            })
            .unwrap();
        assert_eq!(link.status, "blocked");
        assert_eq!(link.updated_ts, 15);
        assert_eq!(link.expires_ts, None);
        assert_eq!((link.from.project.id, link.to.project.id), (7, 19));
        assert!(!recovered.iter().any(
            |record| matches!(record, RecoveryRecord::Receipt(receipt) if receipt.message_id == 999)
        ));
    }

    #[test]
    fn checkpoint_streams_more_than_one_page_from_a_real_database() {
        struct Observed<'a> {
            conn: &'a crate::CanonicalDbConn,
            maximum_page: std::cell::Cell<usize>,
        }
        impl SyncQuery for Observed<'_> {
            fn query_sync(
                &self,
                sql: &str,
                params: &[Value],
            ) -> Result<Vec<Row>, sqlmodel_core::Error> {
                // The native engine repeats a join of all receipts or links in
                // full for each page of it.
                assert!(!sql.contains("JOIN messages") && !sql.contains("JOIN agents"));
                let rows = self.conn.query_sync(sql, params)?;
                self.maximum_page
                    .set(self.maximum_page.get().max(rows.len()));
                Ok(rows)
            }
            fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
                self.conn.execute_raw(sql)
            }
        }
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        conn.execute_raw(
            "WITH RECURSIVE ids(id) AS (SELECT 1000 UNION ALL SELECT id + 1 FROM ids WHERE id < 1599)
             INSERT INTO messages(id, project_id, created_ts, subject) SELECT id, 19, id, 'Historical message' FROM ids;
             INSERT INTO message_recipients SELECT id, 29, 888, 999 FROM messages WHERE id >= 1000;",
        ).unwrap();
        let observed = Observed {
            conn: &conn,
            maximum_page: std::cell::Cell::new(0),
        };
        let manifest = checkpoint_all(&observed, root.path()).unwrap();
        assert_eq!(manifest.receipts, 602);
        assert_eq!(observed.maximum_page.get(), BATCH_ROWS);
        let (_, records) = records(root.path());
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record, RecoveryRecord::Receipt(_)))
                .count(),
            602
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn production_pool_mutations_archive_committed_state_and_retry_failed_ack_publication() {
        use crate::queries;

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("archive");
        let config = crate::DbPoolConfig {
            database_url: format!(
                "sqlite:///{}",
                temporary.path().join("mail.sqlite3").display()
            ),
            storage_root: Some(root.clone()),
            min_connections: 1,
            max_connections: 1,
            warmup_connections: 0,
            ..Default::default()
        };
        let pool = crate::create_pool(&config).unwrap();
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        let (message_id, bulk_message_id, recipient_id, read_ts, ack_ts, product_id) = runtime.block_on(async {
            let cx = asupersync::Cx::current().unwrap();
            let from_project = queries::ensure_project(&cx, &pool, "/work/recovery-sender")
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            let to_project = queries::ensure_project(&cx, &pool, "/work/recovery-recipient")
                .await
                .into_result()
                .unwrap()
                .id
                .unwrap();
            let product = queries::ensure_product(&cx, &pool, Some("recovery-suite"), Some("Recovery Suite"))
                .await.into_result().unwrap();
            let product_id = product.id.unwrap();
            assert_eq!(queries::link_product_to_projects(
                &cx, &pool, product_id, &[from_project, to_project, from_project],
            ).await.into_result().unwrap(), 2);
            assert_eq!(queries::ensure_product(&cx, &pool, Some("recovery-suite"), Some("Recovery Suite"))
                .await.into_result().unwrap().id, Some(product_id));
            assert_eq!(queries::link_product_to_projects(&cx, &pool, product_id, &[to_project])
                .await.into_result().unwrap(), 0);
            let sender = queries::register_agent(
                &cx,
                &pool,
                from_project,
                "BlueLake",
                "test",
                "test",
                None,
                None,
                None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let recipient = queries::register_agent(
                &cx, &pool, to_project, "RedFox", "test", "test", None, None, None,
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            queries::request_contact(
                &cx,
                &pool,
                from_project,
                sender,
                to_project,
                recipient,
                "recovery probe",
                3600,
            )
            .await
            .into_result()
            .unwrap();
            queries::respond_contact(
                &cx,
                &pool,
                from_project,
                sender,
                to_project,
                recipient,
                true,
                3600,
            )
            .await
            .into_result()
            .unwrap();
            let message_id = queries::create_message_with_recipients(
                &cx,
                &pool,
                to_project,
                sender,
                "Recovery proof",
                "Body",
                None,
                "normal",
                true,
                "[]",
                &[(recipient, "to")],
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            let read_ts = queries::mark_message_read(&cx, &pool, recipient, message_id)
                .await
                .into_result()
                .unwrap();

            let active_path = root.join(DIRECTORY).join(MANIFEST_FILE);
            let prior_manifest = std::fs::read(&active_path).unwrap();
            std::fs::write(&active_path, b"invalid recovery manifest").unwrap();
            let claim = crate::IdempotencyClaim {
                project_id: to_project,
                tool: "acknowledge_message",
                key: "recovery-ack",
                fingerprint: "recovery-ack-fingerprint",
            };
            let failed =
                queries::acknowledge_message_idempotent(&cx, &pool, recipient, message_id, claim)
                    .await
                    .into_result();
            assert!(
                failed.is_err(),
                "a database commit alone must not report recovery durability"
            );
            let journal = JournalDirectory::open(&root, DIRECTORY, false).unwrap();
            journal
                .atomic_write(MANIFEST_FILE, |file| file.write_all(&prior_manifest))
                .unwrap();
            let replay =
                queries::acknowledge_message_idempotent(&cx, &pool, recipient, message_id, claim)
                    .await
                    .into_result()
                    .unwrap();
            let crate::IdempotentOutcome::Replayed((replayed_read, ack_ts)) = replay else {
                panic!(
                    "failed archive publication must replay the committed ACK without mutating it"
                );
            };
            assert_eq!(replayed_read, read_ts);
            let bulk_message_id = queries::create_message_with_recipients(
                &cx,
                &pool,
                to_project,
                sender,
                "Bulk recovery proof",
                "Body",
                None,
                "normal",
                false,
                "[]",
                &[(recipient, "to")],
            )
            .await
            .into_result()
            .unwrap()
            .id
            .unwrap();
            std::fs::write(&active_path, b"invalid recovery manifest").unwrap();
            let failed_bulk = queries::mark_messages_read_bulk(
                &cx, &pool, to_project, recipient, None, 100,
            )
            .await
            .into_result();
            assert!(failed_bulk.is_err());
            journal
                .atomic_write(MANIFEST_FILE, |file| file.write_all(&prior_manifest))
                .unwrap();
            let retried_bulk = queries::mark_messages_read_bulk(
                &cx, &pool, to_project, recipient, None, 100,
            )
            .await
            .into_result()
            .unwrap();
            assert_eq!(
                retried_bulk.marked, 0,
                "retry must archive rows already marked read by the failed call"
            );
            assert!(!retried_bulk.more);
            queries::respond_contact(
                &cx,
                &pool,
                from_project,
                sender,
                to_project,
                recipient,
                false,
                3600,
            )
            .await
            .into_result()
            .unwrap();
            (message_id, bulk_message_id, recipient, read_ts, ack_ts, product_id)
        });
        drop(pool);
        // Consume only filesystem recovery artifacts: no DB connection or
        // salvage path is supplied to the reader after the real runtime writes.
        let (_, recovered) = records(&root);
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Product(product) if product.id == product_id
                && product.product_uid == "recovery-suite" && product.name == "Recovery Suite")));
        let product_projects = recovered
            .iter()
            .filter_map(|record| match record {
                RecoveryRecord::ProductLink(link) if link.product.id == product_id => {
                    Some(link.project.id)
                }
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(product_projects.len(), 2);
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt)
                if receipt.message_id == message_id && receipt.agent.id == recipient_id
                    && receipt.read_ts == Some(read_ts) && receipt.ack_ts == Some(ack_ts)
        )));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt)
                if receipt.message_id == bulk_message_id && receipt.agent.id == recipient_id
                    && receipt.read_ts.is_some() && receipt.ack_ts.is_none()
        )));
        assert!(recovered.iter().any(|record| matches!(record,
            RecoveryRecord::Contact(link) if link.status == "blocked"
                && link.from.project.id != link.to.project.id
        )));
    }

    #[test]
    fn publication_lock_contention_remains_a_retryable_durability_failure() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        install_pending_state_schema(&conn);
        ensure_checkpoint(&conn, root.path()).unwrap();
        conn.execute_raw("UPDATE message_recipients SET ack_ts=444 WHERE message_id=41")
            .unwrap();
        let before = next_pending_state(&conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .unwrap();
        let held = LockedState::open(root.path(), false).unwrap();
        let refusal = persist_receipts(&conn, root.path(), 29, &[41]).unwrap_err();
        assert!(matches!(&refusal, DbError::ResourceBusy(_)), "{refusal}");
        assert!(
            is_publication_error(&refusal),
            "a retryable publication failure must never become best-effort fetch success"
        );
        let retained = next_pending_state(&conn, PendingStateKind::Receipt, 0)
            .unwrap()
            .unwrap();
        assert_eq!(retained.version, before.version);
        assert_eq!(retained.record.unwrap(), before.record.unwrap());
        assert!(!is_publication_error(&DbError::ResourceBusy(
            "unrelated database contention".into()
        )));
        drop(held);
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        assert_sealed_inventory(root.path());
        assert!(records(root.path()).1.iter().any(|record| matches!(record,
            RecoveryRecord::Receipt(receipt) if receipt.message_id == 41
                && receipt.read_ts == Some(111) && receipt.ack_ts == Some(444))));
    }

    #[test]
    fn corrupted_or_incomplete_metadata_never_becomes_successful_recovery() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        let baseline = root
            .path()
            .join(DIRECTORY)
            .join(generation_directory(&manifest.generation).unwrap())
            .join(BASELINE_FILE);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&baseline)
            .unwrap();
        file.write_all(b"truncated-record").unwrap();
        file.sync_all().unwrap();
        let mut visited = 0;
        let error = visit_records(root.path(), |_| {
            visited += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("checksum"));
        assert!(matches!(&error, DbError::Internal(_)));
        assert!(is_publication_error(&error));
        assert!(!is_publication_error(&DbError::Sqlite(
            "database is locked".to_string()
        )));
        assert_eq!(
            visited, 0,
            "validate completed baseline before yielding state"
        );

        let incomplete = tempfile::tempdir().unwrap();
        let corrupt_db = database();
        // A receipt without its message: no checkpoint may leave that out.
        corrupt_db
            .execute_raw("DELETE FROM messages WHERE id = 41;")
            .unwrap();
        assert!(ensure_checkpoint(&corrupt_db, incomplete.path()).is_err());
        assert!(
            !incomplete
                .path()
                .join(DIRECTORY)
                .join(MANIFEST_FILE)
                .exists()
        );
        assert!(visit_records(incomplete.path(), |_| Ok(())).is_err());
        assert_eq!(read_revision_witness(incomplete.path()).unwrap(), None);
        corrupt_db
            .execute_raw(
                "INSERT INTO messages(id, project_id, created_ts, subject) \
                 VALUES (41, 19, 100, 'Cross-project message')",
            )
            .unwrap();
        ensure_checkpoint(&corrupt_db, incomplete.path()).unwrap();
        assert!(read_revision_witness(incomplete.path()).unwrap().is_some());
    }

    #[test]
    fn new_database_generation_does_not_inherit_prior_receipts_or_contacts() {
        let root = tempfile::tempdir().unwrap();
        let first = database();
        let old = ensure_checkpoint(&first, root.path()).unwrap();
        first
            .execute_raw("UPDATE message_recipients SET ack_ts = 444;")
            .unwrap();
        persist_receipts(&first, root.path(), 29, &[41]).unwrap();
        let replacement = database();
        replacement
            .execute_raw(
                "UPDATE message_recipients SET read_ts = NULL;
                                 DELETE FROM project_mailbox_receipts;
                                 DELETE FROM agent_links;",
            )
            .unwrap();
        let new = ensure_checkpoint(&replacement, root.path()).unwrap();
        let replacement_revision = read_revision_witness(root.path()).unwrap();
        assert_ne!(old.generation, new.generation);
        let (_, restored) = records(root.path());
        assert!(restored.iter().all(|record| matches!(
            record,
            RecoveryRecord::Project(_) | RecoveryRecord::Agent(_)
        )));
        assert!(
            root.path()
                .join(DIRECTORY)
                .join(generation_directory(&old.generation).unwrap())
                .exists()
        );
        assert!(
            ensure_checkpoint(&first, root.path()).is_err(),
            "a stale database cannot silently reactivate superseded state"
        );
        assert_eq!(
            read_revision_witness(root.path()).unwrap(),
            replacement_revision,
            "a superseded writer must not invalidate the active generation"
        );
    }

    #[test]
    fn superseded_baseline_only_generation_is_refused_but_interrupted_baseline_retries() {
        let root = tempfile::tempdir().unwrap();
        let first = database();
        let old = ensure_checkpoint(&first, root.path()).unwrap();
        let replacement = database();
        let new_generation = ensure_generation(&replacement).unwrap();
        let state = LockedState::open(root.path(), true).unwrap();
        let interrupted = state.generation(&new_generation, true).unwrap();
        interrupted
            .atomic_write(BASELINE_FILE, |file| file.write_all(b"unfinished baseline"))
            .unwrap();
        drop(state);
        let new = ensure_checkpoint(&replacement, root.path()).unwrap();
        assert_ne!(old.generation, new.generation);
        let failure = ensure_checkpoint(&first, root.path()).unwrap_err();
        assert!(failure.to_string().contains("superseded"));
        let (active, _) = records(root.path());
        assert_eq!(active, new);
    }

    #[test]
    fn git_publication_always_contains_the_current_generation_baseline() {
        let root = tempfile::tempdir().unwrap();
        let first = database();
        let old = ensure_checkpoint(&first, root.path()).unwrap();
        persist_receipts(&first, root.path(), 29, &[41, 52]).unwrap();
        let replacement = database();
        let new = ensure_checkpoint(&replacement, root.path()).unwrap();
        persist_receipts(&replacement, root.path(), 29, &[41, 52]).unwrap();
        let old_path = format!(
            "{DIRECTORY}/{}/{BASELINE_FILE}",
            generation_directory(&old.generation).unwrap()
        );
        let expected = format!(
            "{DIRECTORY}/{}/{BASELINE_FILE}",
            generation_directory(&new.generation).unwrap()
        );
        with_archive_publication(root.path(), &[old_path], |paths| {
            assert!(paths.contains(&expected));
            assert!(paths.contains(&format!("{DIRECTORY}/{MANIFEST_FILE}")));
            assert!(paths.contains(&format!("{DIRECTORY}/{READ_REVISION_FILE}")));
            for generation in [&old.generation, &new.generation] {
                let prefix = format!(
                    "{DIRECTORY}/{}/receipt-",
                    generation_directory(generation).unwrap()
                );
                assert_eq!(
                    paths
                        .iter()
                        .filter(|path| path.starts_with(&prefix))
                        .count(),
                    2,
                    "both generations retain all of their receipt publication debt"
                );
            }
            assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
            Ok(())
        })
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn git_publication_reader_refuses_replaced_generation_lock_and_leaf_authority() {
        for replacement in ["generation", "lock", "leaf_symlink", "leaf_hardlink"] {
            let root = tempfile::tempdir().unwrap();
            let conn = database();
            let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
            let state = LockedState::open(root.path(), false).unwrap();
            let mut reader = GitPublicationReader::default();
            let generation = Some(manifest.generation.as_str());
            reader
                .directory(&state, generation)
                .unwrap()
                .open_file(BASELINE_FILE, JournalFileMode::Read)
                .unwrap();
            let directory = root
                .path()
                .join(DIRECTORY)
                .join(generation_directory(&manifest.generation).unwrap());
            let baseline = directory.join(BASELINE_FILE);
            let original = std::fs::read(&baseline).unwrap();
            let journal = root.path().join(DIRECTORY).join(GIT_PENDING_FILE);
            let debt = std::fs::read(&journal).unwrap();
            let preserved = root.path().join("preserved-authority");

            match replacement {
                "generation" => {
                    std::fs::rename(&directory, &preserved).unwrap();
                    std::fs::create_dir(&directory).unwrap();
                    std::fs::write(&baseline, &original).unwrap();
                }
                "lock" => {
                    let lock = root.path().join(DIRECTORY).join(LOCK_FILE);
                    std::fs::rename(&lock, &preserved).unwrap();
                    std::fs::write(lock, b"replacement lock").unwrap();
                }
                "leaf_symlink" => {
                    std::fs::rename(&baseline, &preserved).unwrap();
                    std::os::unix::fs::symlink(&preserved, &baseline).unwrap();
                }
                _ => {
                    std::fs::rename(&baseline, &preserved).unwrap();
                    std::fs::hard_link(&preserved, &baseline).unwrap();
                }
            }

            let second_read = reader.directory(&state, generation).and_then(|directory| {
                directory
                    .open_file(BASELINE_FILE, JournalFileMode::Read)
                    .map_err(|error| state_error("Git artifact", error))
            });
            assert!(second_read.is_err(), "{replacement}");
            assert_eq!(std::fs::read(&journal).unwrap(), debt, "{replacement}");
            assert_eq!(std::fs::read(&baseline).unwrap(), original, "{replacement}");
        }
    }

    #[test]
    fn git_publication_uses_durable_debt_and_retains_it_on_failure_or_unwind() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        with_archive_publication(root.path(), &[], |_| Ok(())).unwrap();
        let journal = root.path().join(DIRECTORY).join(GIT_PENDING_FILE);
        assert_eq!(std::fs::read(&journal).unwrap().as_slice(), b"");

        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        persist_receipts(&conn, root.path(), 29, &[41]).unwrap();
        let debt = std::fs::read(&journal).unwrap();
        assert_ne!(debt.as_slice(), b"");
        let mut first_paths = Vec::new();
        let failure = with_archive_publication(root.path(), &[], |paths| {
            first_paths = paths.to_vec();
            Err::<(), _>(DbError::Internal("commit refused".to_string()))
        });
        assert!(failure.is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), debt);
        assert_eq!(
            first_paths
                .iter()
                .filter(|path| path.contains("/receipt-"))
                .count(),
            1
        );

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_archive_publication(root.path(), &[], |_| -> DbResult<()> {
                panic!("publication interrupted after selecting paths")
            })
        }));
        assert!(panic.is_err());
        assert_eq!(std::fs::read(&journal).unwrap(), debt);

        // A second key was published after the failed attempt's hint snapshot.
        // An empty hint list must still publish it with the latest revision.
        conn.execute_raw(
            "UPDATE agent_links SET status = 'blocked', updated_ts = 40 WHERE id = 93",
        )
        .unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        with_archive_publication(root.path(), &[], |paths| {
            assert!(first_paths.iter().all(|path| paths.contains(path)));
            assert_eq!(
                paths
                    .iter()
                    .filter(|path| path.contains("/contact-"))
                    .count(),
                1
            );
            assert!(paths.contains(&format!("{DIRECTORY}/{READ_REVISION_FILE}")));
            assert!(!paths.iter().any(|path| path.ends_with(GIT_PENDING_FILE)));
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&journal).unwrap().as_slice(), b"");

        // Healthy publications do not rescan all prior per-key artifacts.
        conn.execute_raw("UPDATE project_mailbox_receipts SET read_ts = 777 WHERE message_id = 52")
            .unwrap();
        persist_receipts(&conn, root.path(), 29, &[52]).unwrap();
        with_archive_publication(root.path(), &[], |paths| {
            assert_eq!(
                paths
                    .iter()
                    .filter(|path| path.contains("/receipt-"))
                    .count(),
                1
            );
            assert!(!paths.iter().any(|path| path.contains("/contact-")));
            assert!(
                !first_paths
                    .iter()
                    .filter(|path| path.contains("/receipt-"))
                    .any(|path| paths.contains(path))
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn git_publication_distinguishes_abandoned_switch_intent_from_missing_authority() {
        for scenario in [
            "unactivated_baseline",
            "current_superseded",
            "current_receipt",
            "past_superseded",
        ] {
            let root = tempfile::tempdir().unwrap();
            let first = database();
            let original = ensure_checkpoint(&first, root.path()).unwrap();
            with_archive_publication(root.path(), &[], |_| Ok(())).unwrap();
            let generation = generation_directory(&original.generation).unwrap();
            let missing = match scenario {
                "unactivated_baseline" => {
                    let replacement = database();
                    // Fail the real replacement checkpoint after it has logged
                    // write-ahead paths, before it can publish its baseline.
                    replacement.execute_raw("DROP TABLE agents").unwrap();
                    assert!(ensure_checkpoint(&replacement, root.path()).is_err());
                    let replacement_generation = ensure_generation(&replacement).unwrap();
                    ensure_checkpoint(&first, root.path()).unwrap();
                    format!(
                        "{DIRECTORY}/{}/{BASELINE_FILE}",
                        generation_directory(&replacement_generation).unwrap()
                    )
                }
                "current_superseded" => {
                    let state = LockedState::open(root.path(), false).unwrap();
                    let path = format!("{DIRECTORY}/{generation}/{SUPERSEDED_FILE}");
                    append_git_pending_path(&state, &path).unwrap();
                    path
                }
                "current_receipt" => {
                    first
                        .execute_raw(
                            "UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41",
                        )
                        .unwrap();
                    persist_receipts(&first, root.path(), 29, &[41]).unwrap();
                    let (_, recovered) = records(root.path());
                    let updated = recovered
                        .iter()
                        .find(|record| {
                            matches!(
                                record,
                                RecoveryRecord::Receipt(receipt)
                                    if receipt.message_id == 41 && receipt.ack_ts == Some(444)
                            )
                        })
                        .unwrap();
                    let path =
                        format!("{DIRECTORY}/{generation}/{}", record_name(updated).unwrap());
                    std::fs::rename(
                        root.path().join(&path),
                        root.path().join("held-receipt.json"),
                    )
                    .unwrap();
                    path
                }
                _ => {
                    ensure_checkpoint(&database(), root.path()).unwrap();
                    let path = format!("{DIRECTORY}/{generation}/{SUPERSEDED_FILE}");
                    std::fs::rename(
                        root.path().join(&path),
                        root.path().join("held-superseded.json"),
                    )
                    .unwrap();
                    path
                }
            };
            assert!(!root.path().join(&missing).exists(), "{scenario}");
            let journal = root.path().join(DIRECTORY).join(GIT_PENDING_FILE);
            let debt = std::fs::read(&journal).unwrap();
            let mut published = None;
            let result = with_archive_publication(root.path(), &[], |paths| {
                published = Some(paths.to_vec());
                Ok(())
            });
            if matches!(scenario, "unactivated_baseline" | "current_superseded") {
                result.unwrap();
                assert!(!published.unwrap().contains(&missing), "{scenario}");
                assert!(read_revision_witness(root.path()).unwrap().is_some());
            } else {
                assert!(result.is_err(), "{scenario}");
                assert!(published.is_none(), "{scenario}");
                assert_eq!(std::fs::read(&journal).unwrap(), debt, "{scenario}");
            }
        }
    }

    #[test]
    fn archive_flush_snapshots_are_nonblocking_and_keep_deferred_claims_pending() {
        fn observe(mut sample: impl FnMut() -> Option<ArchiveFlushState>) -> ArchiveFlushState {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(state) = sample() {
                    return state;
                }
                assert!(
                    Instant::now() < deadline,
                    "recovery snapshot mutex stayed busy"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let root = tempfile::tempdir().unwrap();
        note_pending_archive_paths(root.path(), ["first".into()]);
        defer_archive_until_repository(root.path());
        assert!(observe(try_archive_flush_state).deferred_roots >= 1);

        let claim = claim_archive_paths(root.path()).unwrap();
        defer_archive_until_repository(root.path());
        {
            let pending = PENDING_ARCHIVE_PATHS.lock().unwrap();
            let entry = pending.get(root.path()).unwrap();
            assert!(entry.claimed);
            assert!(!entry.waiting_for_repository);
            drop(pending);
        }
        assert!(observe(try_archive_flush_state).pending_roots >= 1);
        drop(claim);
        {
            let pending = PENDING_ARCHIVE_PATHS.lock().unwrap();
            let entry = pending.get(root.path()).unwrap();
            assert!(!entry.claimed);
            assert!(!entry.waiting_for_repository);
            assert!(entry.paths.contains("first"));
            drop(pending);
        }

        defer_archive_until_repository(root.path());
        note_pending_archive_paths(root.path(), ["second".into()]);
        assert!(
            !PENDING_ARCHIVE_PATHS
                .lock()
                .unwrap()
                .get(root.path())
                .unwrap()
                .waiting_for_repository
        );
        defer_archive_until_repository(root.path());
        assert!(observe(try_begin_archive_flush).pending_roots >= 1);
        assert!(
            !PENDING_ARCHIVE_PATHS
                .lock()
                .unwrap()
                .get(root.path())
                .unwrap()
                .waiting_for_repository
        );

        let pending = PENDING_ARCHIVE_PATHS.lock().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let observer = std::thread::Builder::new()
            .name("recovery-flush-snapshot".to_string())
            .stack_size(mcp_agent_mail_core::worker_stack_size())
            .spawn(move || {
                sent.send((
                    try_begin_archive_flush().is_none(),
                    try_archive_flush_state().is_none(),
                ))
                .unwrap();
            })
            .unwrap();
        let sample = received.recv_timeout(Duration::from_secs(2));
        drop(pending);
        observer.join().unwrap();
        assert_eq!(sample.unwrap(), (true, true));

        let retry = claim_archive_paths(root.path()).unwrap();
        assert_eq!(retry.paths(), ["first", "second"]);
        retry.complete();
        assert!(
            !pending_archive_roots(true)
                .iter()
                .any(|path| path == root.path())
        );
    }

    #[test]
    fn completed_git_claim_preserves_new_hints_and_unwind_restores_its_paths() {
        let root = tempfile::tempdir().unwrap();
        note_pending_archive_paths(root.path(), ["first".into()]);
        let first = claim_archive_paths(root.path()).unwrap();
        assert!(
            pending_archive_roots(true)
                .iter()
                .any(|path| path == root.path())
        );
        assert!(
            !pending_archive_roots(false)
                .iter()
                .any(|path| path == root.path())
        );
        // A newer write to the very same path still needs publication.
        note_pending_archive_paths(root.path(), ["first".into(), "second".into()]);
        first.complete();
        let interrupted = std::panic::catch_unwind(|| {
            let claim = claim_archive_paths(root.path()).unwrap();
            assert_eq!(claim.paths(), ["first", "second"]);
            panic!("interrupted publisher");
        });
        assert!(interrupted.is_err());
        let retry = claim_archive_paths(root.path()).unwrap();
        assert_eq!(retry.paths(), ["first", "second"]);
        retry.complete();
        assert!(claim_archive_paths(root.path()).is_none());
    }

    #[test]
    fn opportunistic_git_publication_preserves_contended_debt_and_rechecks_on_retry() {
        let root = tempfile::tempdir().unwrap();
        ensure_checkpoint(&database(), root.path()).unwrap();
        let state = LockedState::open(root.path(), false).unwrap();
        let journal = root.path().join(DIRECTORY).join(GIT_PENDING_FILE);
        let before = std::fs::read(&journal).unwrap();
        assert_ne!(before, [] as [u8; 0]);

        let blocked = try_with_archive_publication(root.path(), &[], |_| -> DbResult<()> {
            panic!("contended state cannot authorize a Git publication");
        })
        .unwrap();
        assert_eq!(blocked, None);
        assert_eq!(std::fs::read(&journal).unwrap(), before);
        drop(state);

        let published = try_with_archive_publication(root.path(), &[], |paths| {
            assert!(paths.contains(&format!("{DIRECTORY}/{MANIFEST_FILE}")));
            Ok(paths.len())
        })
        .unwrap();
        assert!(published.is_some_and(|count| count > 0));
        assert_eq!(std::fs::read(journal).unwrap(), [] as [u8; 0]);
    }

    #[test]
    fn git_publication_inventories_a_checkout_without_its_runtime_outbox() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        persist_receipts(&conn, root.path(), 29, &[41, 52]).unwrap();
        persist_contact(&conn, root.path(), 17, 29).unwrap();
        std::fs::rename(
            root.path().join(DIRECTORY).join(GIT_PENDING_FILE),
            root.path().join("preserved-git-pending.jsonl"),
        )
        .unwrap();
        with_archive_publication(root.path(), &[], |paths| {
            assert_eq!(
                paths
                    .iter()
                    .filter(|path| path.contains("/receipt-"))
                    .count(),
                2
            );
            assert_eq!(
                paths
                    .iter()
                    .filter(|path| path.contains("/contact-"))
                    .count(),
                1
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(
            std::fs::read(root.path().join(DIRECTORY).join(GIT_PENDING_FILE))
                .unwrap()
                .as_slice(),
            b""
        );
    }

    #[test]
    fn git_publication_refuses_malformed_oversized_and_runtime_path_debt() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let directory = JournalDirectory::open(root.path(), DIRECTORY, false).unwrap();
        for bytes in [
            b"{\"schema_version\":1,\"path\":null}".to_vec(),
            b"not-json\n".to_vec(),
            b"{\"schema_version\":2,\"path\":null}\n".to_vec(),
            b"{\"schema_version\":1,\"path\":\"recovery-state/.state.lock\"}\n".to_vec(),
            b"{\"schema_version\":1,\"path\":\"recovery-state/gvalid/../../outside\"}\n".to_vec(),
            vec![b' '; usize::try_from(MAX_GIT_PENDING_RECORD_BYTES + 1).unwrap()],
        ] {
            directory
                .atomic_write(GIT_PENDING_FILE, |file| file.write_all(&bytes))
                .unwrap();
            let mut published = false;
            assert!(
                with_archive_publication(root.path(), &[], |_| {
                    published = true;
                    Ok(())
                })
                .is_err()
            );
            assert!(!published);
            assert_eq!(
                std::fs::read(directory.directory_path().join(GIT_PENDING_FILE)).unwrap(),
                bytes
            );
        }
        directory
            .atomic_write(GIT_PENDING_FILE, |file| {
                file.set_len(MAX_GIT_PENDING_BYTES + 1)
            })
            .unwrap();
        assert!(with_archive_publication(root.path(), &[], |_| Ok(())).is_err());
        assert_eq!(
            std::fs::metadata(directory.directory_path().join(GIT_PENDING_FILE))
                .unwrap()
                .len(),
            MAX_GIT_PENDING_BYTES + 1
        );
    }

    #[test]
    fn a_linked_journal_is_refused_by_name_and_a_copy_of_it_is_not() {
        let root = tempfile::tempdir().unwrap();
        refuse_linked_journals(root.path()).expect("a mailbox without journals");
        let conn = database();
        conn.execute_raw(
            "CREATE TABLE inbox_delivery_events (seq INTEGER PRIMARY KEY AUTOINCREMENT);
             CREATE TABLE inbox_delivery_cursor_state (tail_seq INTEGER);",
        )
        .unwrap();
        crate::reconstruct_state::checkpoint_cursor(&conn, root.path()).unwrap();
        ensure_checkpoint(&conn, root.path()).unwrap();
        refuse_linked_journals(root.path()).expect("journals of their own");

        for name in [
            LOCK_FILE,
            MANIFEST_FILE,
            crate::reconstruct_state::CURSOR_FILE,
            crate::reconstruct_state::CURSOR_LOCK,
        ] {
            let journal = root.path().join(DIRECTORY).join(name);
            let bytes = std::fs::read(&journal).unwrap();
            let snapshot = root.path().join("snapshot");
            std::fs::hard_link(&journal, &snapshot).unwrap();
            let refusal = refuse_linked_journals(root.path()).unwrap_err().to_string();
            assert!(refusal.contains(LINKED_JOURNAL), "{refusal}");
            assert!(
                refusal.contains(&journal.display().to_string()),
                "{refusal}"
            );
            assert_eq!(std::fs::read(&journal).unwrap(), bytes, "{name}");

            std::fs::rename(&snapshot, root.path().join(format!("moved-{name}"))).unwrap();
            let own = root.path().join("own");
            std::fs::copy(&journal, &own).unwrap();
            std::fs::rename(&own, &journal).unwrap();
            refuse_linked_journals(root.path()).expect("a copy is a file of its own");
        }
        ensure_checkpoint(&conn, root.path()).expect("the copies serve");
    }

    #[cfg(unix)]
    #[test]
    fn git_publication_outbox_symlink_preserves_foreign_bytes_and_receipts() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let journal = root.path().join(DIRECTORY).join(GIT_PENDING_FILE);
        std::fs::rename(&journal, root.path().join("preserved-git-pending.jsonl")).unwrap();
        let foreign = root.path().join("foreign-evidence");
        std::fs::write(&foreign, b"unchanged foreign state").unwrap();
        std::os::unix::fs::symlink(&foreign, &journal).unwrap();
        let before = records(root.path());
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        assert!(persist_receipts(&conn, root.path(), 29, &[41]).is_err());
        assert!(with_archive_publication(root.path(), &[], |_| Ok(())).is_err());
        assert_eq!(records(root.path()), before);
        assert_eq!(std::fs::read(&foreign).unwrap(), b"unchanged foreign state");
    }

    #[cfg(unix)]
    #[test]
    fn read_revision_symlink_refuses_reads_and_writes_without_touching_target() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        ensure_checkpoint(&conn, root.path()).unwrap();
        let revision = root.path().join(DIRECTORY).join(READ_REVISION_FILE);
        std::fs::rename(&revision, root.path().join("held-read-revision.json")).unwrap();
        let outside = root.path().join("outside-revision-evidence");
        std::fs::write(&outside, b"preserve unrelated evidence").unwrap();
        std::os::unix::fs::symlink(&outside, &revision).unwrap();
        assert!(read_revision_witness(root.path()).is_err());
        let before = records(root.path());
        conn.execute_raw("UPDATE message_recipients SET ack_ts = 444 WHERE message_id = 41")
            .unwrap();
        assert!(persist_receipts(&conn, root.path(), 29, &[41]).is_err());
        assert_eq!(records(root.path()), before);
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"preserve unrelated evidence"
        );
    }

    #[cfg(unix)]
    #[test]
    fn incremental_symlink_is_refused_without_reading_its_target() {
        let root = tempfile::tempdir().unwrap();
        let conn = database();
        let manifest = ensure_checkpoint(&conn, root.path()).unwrap();
        let directory = root
            .path()
            .join(DIRECTORY)
            .join(generation_directory(&manifest.generation).unwrap());
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"must not be read as recovery state").unwrap();
        std::os::unix::fs::symlink(&outside, directory.join("receipt-alias.json")).unwrap();
        assert!(visit_records(root.path(), |_| Ok(())).is_err());
        assert_eq!(
            std::fs::read(outside).unwrap(),
            b"must not be read as recovery state"
        );
    }
}
