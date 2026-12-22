//! Last-known-healthy verified snapshots (bead br-bvq1x.11.2 / K2).
//!
//! The integrity guard already produces a transactionally consistent proactive
//! `.bak` through SQLite's online-backup API. K2 layers a *verified* snapshot on
//! top of that: a snapshot is only recorded as "known-healthy" once a **full**
//! `PRAGMA integrity_check` passes, and a JSON metadata sidecar records when it
//! was taken, that it was integrity-verified, the schema version, and per-table
//! row counts. Recovery can then restore from that fast, lossless snapshot
//! before falling back to the slower archive-derived rebuild — and report which
//! source it used (K1 loss-honesty).
//!
//! This module deliberately reuses the existing backup/restore primitives in
//! [`crate::pool`] (`create_proactive_backup`, `sqlite_file_is_healthy`) rather
//! than forking a parallel recovery path, per the K2 revision note.

#![forbid(unsafe_code)]

#[path = "snapshot_authority.rs"]
mod authority;
use authority::SnapshotAuthority;
pub use authority::SnapshotGeneration;
#[cfg(unix)]
pub use authority::SnapshotRetentionDeferred;
#[cfg(any(unix, windows))]
pub use authority::SnapshotRetentionGuard;
#[cfg(windows)]
pub(crate) use authority::pin_windows_parents;

use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::error::{DbError, DbResult};
use crate::integrity::CheckKind;

const SNAPSHOT_METADATA_SCHEMA: u32 = 1;
const MAX_SNAPSHOT_METADATA_BYTES: u64 = 64 * 1024;

/// One admission covers both backup-file publication and its metadata commit.
/// Keeping this boundary in the DB crate also protects explicit operator
/// exports, which do not pass through the automatic exporter's journal lease.
pub(crate) struct SnapshotPublicationGuard {
    primary: PathBuf,
    authority: SnapshotAuthority,
}

impl SnapshotPublicationGuard {
    pub(crate) fn acquire(primary: &Path) -> DbResult<Self> {
        let primary = normalized_snapshot_primary(primary)?;
        let authority =
            SnapshotAuthority::acquire(&primary, true).map_err(snapshot_authority_error)?;
        Ok(Self { primary, authority })
    }

    pub(crate) fn revalidate(&self, primary: &Path) -> DbResult<()> {
        if normalized_snapshot_primary(primary)? != self.primary {
            return Err(DbError::Sqlite(
                "snapshot publication authority belongs to another database".to_string(),
            ));
        }
        self.authority
            .revalidate()
            .map_err(snapshot_authority_error)?;
        Ok(())
    }
}

/// Tables whose row counts are recorded in snapshot metadata. These are the
/// core coordination tables; a missing table is skipped (best-effort) so the
/// snapshot still records what it can on partial schemas.
const SNAPSHOT_ROW_COUNT_TABLES: &[&str] = &[
    "projects",
    "agents",
    "messages",
    "message_recipients",
    "file_reservations",
];

/// Metadata describing a verified-clean database snapshot.
///
/// Persisted as a JSON sidecar next to the `.bak` file so recovery can decide
/// whether the snapshot is trustworthy (integrity-verified) and recent enough
/// to prefer over an archive rebuild, and so operators can see exactly what was
/// captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedSnapshotMetadata {
    /// Metadata contract version. Unknown versions are never authoritative.
    pub schema: u32,
    /// When the snapshot was taken (microseconds since the Unix epoch).
    pub created_us: i64,
    /// Whether a full integrity check passed before recording. Always `true`
    /// for a snapshot this module writes — recorded explicitly so a reader
    /// never has to infer "known-healthy" from the file's mere existence.
    pub integrity_verified: bool,
    /// Which integrity check was run (`"integrity_check"` for the full scan).
    pub integrity_kind: String,
    /// `PRAGMA user_version` of the snapshot at capture time.
    pub schema_version: i64,
    /// Per-table row counts at capture time (best-effort; missing tables omitted).
    pub row_counts: BTreeMap<String, i64>,
    /// Absolute path of the live database the snapshot was taken from.
    pub source_path: String,
    /// Absolute canonical `.bak` publication slot used when these bytes were
    /// captured. Rotation may later move the same hash-bound bytes to a strict
    /// `.bak.<timestamp>` sibling; readers derive that live path from the
    /// recovery-candidate classifier rather than trusting a path from JSON.
    pub snapshot_path: String,
    /// Exact length of the `.bak` bytes described by this record.
    pub snapshot_size_bytes: u64,
    /// Full-file SHA-256 binding the timestamp/count claims to exact `.bak` bytes.
    pub snapshot_sha256: String,
    /// Binary version that produced the snapshot (for path/version-confusion triage).
    pub binary_version: String,
}

/// The exact unversioned record emitted by v0.3.13 through v0.3.30 (GH#355).
/// It is recognized only so a freshly verified snapshot can supersede it
/// without losing the old evidence. These claims never authorize a restore or
/// identify backup bytes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySnapshotMetadata {
    created_us: i64,
    integrity_verified: bool,
    integrity_kind: String,
    schema_version: i64,
    row_counts: BTreeMap<String, i64>,
    source_path: String,
    snapshot_path: String,
    binary_version: String,
}

#[derive(Debug, PartialEq, Eq)]
enum SnapshotMetadataAuthority {
    Missing,
    Current(Vec<u8>),
    Legacy(Vec<u8>),
}

/// v0.3.13 introduced the sidecar and every release through v0.3.30 wrote the
/// same eight-field record; v0.3.31 added `schema`. Accept exactly those
/// release spellings, never a future, prerelease or zero-padded version.
fn is_unversioned_metadata_release(version: &str) -> bool {
    version
        .strip_prefix("0.3.")
        .and_then(|patch| {
            patch
                .parse::<u32>()
                .ok()
                .filter(|parsed| parsed.to_string() == patch)
        })
        .is_some_and(|patch| (13..=30).contains(&patch))
}

fn legacy_metadata_matches_namespace(
    meta: &LegacySnapshotMetadata,
    primary: &Path,
    canonical_bak: &Path,
) -> bool {
    is_unversioned_metadata_release(&meta.binary_version)
        && meta.created_us > 0
        && meta.integrity_verified
        && meta.integrity_kind == CheckKind::Full.to_string()
        && meta.schema_version >= 0
        && meta.row_counts.iter().all(|(table, count)| {
            SNAPSHOT_ROW_COUNT_TABLES.contains(&table.as_str()) && *count >= 0
        })
        && legacy_metadata_names_this_database(meta, primary, canonical_bak)
}

/// Those releases recorded the configured database spelling, not its
/// canonical path: `/tmp/...` rather than `/private/tmp/...` on macOS, or a
/// path with `.` components (GH#355). Accept an absolute record whose `.bak`
/// spelling derives from its own source spelling and whose source normalizes,
/// under the primary's own symlink policy, to this exact database. Relative,
/// foreign and mismatched records stay unrecognized and are never replaced.
fn legacy_metadata_names_this_database(
    meta: &LegacySnapshotMetadata,
    primary: &Path,
    canonical_bak: &Path,
) -> bool {
    if primary
        .to_str()
        .is_some_and(|path| meta.source_path == path)
        && canonical_bak
            .to_str()
            .is_some_and(|path| meta.snapshot_path == path)
    {
        return true;
    }
    let recorded = Path::new(&meta.source_path);
    recorded.is_absolute()
        && snapshot_bak_path(recorded)
            .to_str()
            .is_some_and(|path| meta.snapshot_path == path)
        && normalized_snapshot_primary(recorded).is_ok_and(|resolved| resolved == primary)
}

/// Resolve the `.bak` snapshot path for a primary database path.
#[must_use]
pub fn snapshot_bak_path(primary: &Path) -> PathBuf {
    crate::pool::sqlite_path_with_file_name_suffix(primary, ".bak", "storage.sqlite3.bak")
}

/// Resolve the metadata sidecar path for a primary database path.
#[must_use]
pub fn snapshot_meta_path(primary: &Path) -> PathBuf {
    let bak = snapshot_bak_path(primary);
    let mut name = bak.file_name().map_or_else(
        || std::ffi::OsString::from("storage.sqlite3.bak"),
        std::ffi::OsStr::to_os_string,
    );
    name.push(".meta.json");
    bak.with_file_name(name)
}

fn normalized_snapshot_primary(primary: &Path) -> DbResult<PathBuf> {
    crate::pool::validate_sqlite_target_path(primary, "verified snapshot primary")
        .map_err(|error| DbError::Sqlite(error.to_string()))?;
    let anchored = if primary.is_absolute() {
        primary.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                DbError::Sqlite(format!(
                    "snapshot path: cannot resolve current directory for {}: {error}",
                    primary.display()
                ))
            })?
            .join(primary)
    };
    match std::fs::canonicalize(&anchored) {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let file_name = anchored.file_name().ok_or_else(|| {
                DbError::Sqlite(format!(
                    "snapshot path: {} has no database file name",
                    primary.display()
                ))
            })?;
            let parent = anchored
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let canonical_parent = std::fs::canonicalize(parent).map_err(|parent_error| {
                DbError::Sqlite(format!(
                    "snapshot path: cannot canonicalize parent {}: {parent_error}",
                    parent.display()
                ))
            })?;
            Ok(canonical_parent.join(file_name))
        }
        Err(error) => Err(DbError::Sqlite(format!(
            "snapshot path: cannot canonicalize {}: {error}",
            anchored.display()
        ))),
    }
}

fn metadata_matches_snapshot_namespace(
    meta: &VerifiedSnapshotMetadata,
    primary: &Path,
    canonical_bak: &Path,
) -> bool {
    meta.schema == SNAPSHOT_METADATA_SCHEMA
        && meta.integrity_verified
        && meta.integrity_kind == CheckKind::Full.to_string()
        && primary
            .to_str()
            .is_some_and(|path| meta.source_path == path)
        && canonical_bak
            .to_str()
            .is_some_and(|path| meta.snapshot_path == path)
        && meta.snapshot_sha256.len() == 64
        && meta
            .snapshot_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Count rows in the core coordination tables on an already-open connection.
///
/// Best-effort: a table that does not exist (or whose count errors) is omitted
/// rather than failing the whole snapshot.
#[must_use]
pub fn count_key_table_rows(conn: &crate::DbConn) -> BTreeMap<String, i64> {
    count_key_table_rows_with(|sql| conn.query_sync(sql, &[]).map_err(|error| error.to_string()))
}

fn count_key_table_rows_canonical(conn: &crate::CanonicalDbConn) -> BTreeMap<String, i64> {
    count_key_table_rows_with(|sql| conn.query_sync(sql, &[]).map_err(|error| error.to_string()))
}

fn count_key_table_rows_with<F>(mut query: F) -> BTreeMap<String, i64>
where
    F: FnMut(&str) -> Result<Vec<sqlmodel_core::Row>, String>,
{
    let mut counts = BTreeMap::new();
    for table in SNAPSHOT_ROW_COUNT_TABLES {
        // Table names are a fixed allowlist (never user input), so this format
        // cannot inject SQL.
        let sql = format!("SELECT COUNT(*) AS n FROM {table}");
        if let Ok(rows) = query(&sql)
            && let Some(row) = rows.first()
            && let Ok(n) = row.get_named::<i64>("n")
        {
            counts.insert((*table).to_string(), n);
        }
    }
    counts
}

/// Read the `PRAGMA user_version` for an open connection (0 on any error).
fn read_schema_version_canonical(conn: &crate::CanonicalDbConn) -> i64 {
    conn.query_sync("PRAGMA user_version", &[])
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .and_then(|row| row.get_named::<i64>("user_version").ok())
        .unwrap_or(0)
}

fn snapshot_file_identity(path: &Path) -> DbResult<(u64, String)> {
    let mut file =
        mcp_agent_mail_core::disk::open_regular_file_no_follow(path).map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot identity: cannot open {}: {error}",
                path.display()
            ))
        })?;
    snapshot_file_identity_from_reader(&mut file, path)
}

fn snapshot_file_identity_from_reader(
    file: &mut std::fs::File,
    path: &Path,
) -> DbResult<(u64, String)> {
    transfer_stable_snapshot(file, path, None, &mut std::io::sink()).map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot identity: cannot verify {}: {error}",
            path.display()
        ))
    })
}

/// Hash and optionally copy one observed snapshot generation. Snapshot locks
/// serialize cooperating publishers, but do not make an externally modified
/// file immutable. Bound every read to its captured length and refuse changed
/// bytes/identity witnesses instead of hashing a mixed generation or following
/// an ever-growing file while holding publication admission.
fn transfer_stable_snapshot(
    file: &mut std::fs::File,
    path: &Path,
    expected_size: Option<u64>,
    destination: &mut impl std::io::Write,
) -> std::io::Result<(u64, String)> {
    transfer_stable_snapshot_with(file, path, expected_size, destination, |_| {})
}

fn transfer_stable_snapshot_with(
    file: &mut std::fs::File,
    path: &Path,
    expected_size: Option<u64>,
    destination: &mut impl std::io::Write,
    mut observed: impl FnMut(u64),
) -> std::io::Result<(u64, String)> {
    let before = file.metadata()?;
    if !before.is_file() || expected_size.is_some_and(|expected| expected != before.len()) {
        return Err(std::io::Error::other(
            "snapshot source is not a regular file of the expected length",
        ));
    }
    // Keep the inode alive across all lookups; a recycled pathname or matching
    // creation timestamp is not a substitute for the opened file's identity.
    let identity = same_file::Handle::from_file(file.try_clone()?)?;
    verify_snapshot_read_source(file, path, &before, &identity)?;
    file.rewind()?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    observed(0);
    while size < before.len() {
        let remaining = usize::try_from(before.len() - size).unwrap_or(usize::MAX);
        let capacity = remaining.min(buffer.len());
        let read = match file.read(&mut buffer[..capacity]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "snapshot source was truncated while streaming",
            ));
        }
        destination.write_all(&buffer[..read])?;
        size += u64::try_from(read).map_err(std::io::Error::other)?;
        hasher.update(&buffer[..read]);
        observed(size);
    }
    verify_snapshot_read_source(file, path, &before, &identity)?;
    Ok((size, hex::encode(hasher.finalize())))
}

fn verify_snapshot_read_source(
    file: &std::fs::File,
    path: &Path,
    before: &std::fs::Metadata,
    identity: &same_file::Handle,
) -> std::io::Result<()> {
    let current = mcp_agent_mail_core::disk::open_regular_file_no_follow(path)?;
    if !snapshot_read_metadata_matches(before, &file.metadata()?)?
        || !snapshot_read_metadata_matches(before, &current.metadata()?)?
        || same_file::Handle::from_file(current)? != *identity
    {
        return Err(std::io::Error::other(
            "snapshot source changed while streaming; evidence was preserved",
        ));
    }
    Ok(())
}

fn snapshot_read_metadata_matches(
    before: &std::fs::Metadata,
    after: &std::fs::Metadata,
) -> std::io::Result<bool> {
    if !after.is_file() || before.len() != after.len() || before.modified()? != after.modified()? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // ctime catches in-place rewrites even when mtime is restored. Access
        // time deliberately does not participate: reading can update it.
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Ok(false);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if before.file_attributes() != after.file_attributes()
            || before.creation_time() != after.creation_time()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn existing_snapshot_metadata_authority(
    meta_path: &Path,
    primary: &Path,
    canonical_bak: &Path,
) -> DbResult<SnapshotMetadataAuthority> {
    match std::fs::symlink_metadata(meta_path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
                meta_path,
                MAX_SNAPSHOT_METADATA_BYTES,
            )
            .map_err(|error| {
                DbError::Sqlite(format!(
                    "snapshot metadata cannot read existing authority {}: {error}",
                    meta_path.display()
                ))
            })?;
            match serde_json::from_slice::<VerifiedSnapshotMetadata>(&bytes) {
                Ok(existing) => {
                    if !metadata_matches_snapshot_namespace(&existing, primary, canonical_bak) {
                        return Err(DbError::Sqlite(format!(
                            "snapshot metadata refuses to replace foreign or future authority {}",
                            meta_path.display()
                        )));
                    }
                    Ok(SnapshotMetadataAuthority::Current(bytes))
                }
                Err(error) => {
                    // Unknown versions, partially written current records and
                    // operator evidence must not be mistaken for legacy output.
                    if serde_json::from_slice::<LegacySnapshotMetadata>(&bytes).is_ok_and(|meta| {
                        legacy_metadata_matches_namespace(&meta, primary, canonical_bak)
                    }) {
                        Ok(SnapshotMetadataAuthority::Legacy(bytes))
                    } else {
                        Err(DbError::Sqlite(format!(
                            "snapshot metadata refuses to replace unrecognized regular file {}: {error}",
                            meta_path.display()
                        )))
                    }
                }
            }
        }
        Ok(_) => Err(DbError::Sqlite(format!(
            "snapshot metadata destination {} is not a regular non-symlink file",
            meta_path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(SnapshotMetadataAuthority::Missing)
        }
        Err(error) => Err(DbError::Sqlite(format!(
            "snapshot metadata cannot inspect destination {}: {error}",
            meta_path.display()
        ))),
    }
}

/// Preserve the old record before publishing new authority. The content-derived
/// name makes crash retries idempotent; an occupied name is accepted only when
/// it already contains these exact bytes in a regular, non-symlink file.
fn preserve_legacy_snapshot_metadata(meta_path: &Path, bytes: &[u8]) -> DbResult<PathBuf> {
    use std::io::Write as _;

    let parent = meta_path.parent().ok_or_else(|| {
        DbError::Sqlite("snapshot metadata has no evidence directory".to_string())
    })?;
    let mut name = meta_path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".legacy-{}.json",
        hex::encode(Sha256::digest(bytes))
    ));
    let preserved = parent.join(name);
    let verify_existing = || -> DbResult<()> {
        let existing = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
            &preserved,
            MAX_SNAPSHOT_METADATA_BYTES,
        )
        .map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata cannot inspect preserved legacy evidence {}: {error}",
                preserved.display()
            ))
        })?;
        if existing != bytes {
            return Err(DbError::Sqlite(format!(
                "snapshot metadata legacy evidence {} is occupied by different bytes",
                preserved.display()
            )));
        }
        Ok(())
    };
    match std::fs::symlink_metadata(&preserved) {
        Ok(_) => verify_existing()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut stage = tempfile::Builder::new()
                .prefix(".snapshot-legacy-")
                .tempfile_in(parent)
                .map_err(|error| {
                    DbError::Sqlite(format!(
                        "snapshot metadata cannot stage legacy evidence: {error}"
                    ))
                })?;
            mcp_agent_mail_core::disk::set_private_writable_file_permissions(stage.as_file())
                .and_then(|()| stage.write_all(bytes))
                .and_then(|()| stage.as_file().sync_all())
                .map_err(|error| {
                    DbError::Sqlite(format!(
                        "snapshot metadata cannot preserve legacy evidence: {error}"
                    ))
                })?;
            match stage.persist_noclobber(&preserved) {
                Ok(file) => file.sync_all().map_err(|error| {
                    DbError::Sqlite(format!(
                        "snapshot metadata cannot sync legacy evidence: {error}"
                    ))
                })?,
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    verify_existing()?;
                }
                Err(error) => {
                    return Err(DbError::Sqlite(format!(
                        "snapshot metadata cannot publish legacy evidence {}: {}",
                        preserved.display(),
                        error.error
                    )));
                }
            }
        }
        Err(error) => {
            return Err(DbError::Sqlite(format!(
                "snapshot metadata cannot inspect legacy evidence {}: {error}",
                preserved.display()
            )));
        }
    }
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata cannot sync legacy evidence directory: {error}"
            ))
        })?;
    Ok(preserved)
}

/// Write the metadata sidecar atomically (tmp file + rename).
fn write_snapshot_metadata(primary: &Path, meta: &VerifiedSnapshotMetadata) -> DbResult<()> {
    use std::io::Write as _;

    let primary = normalized_snapshot_primary(primary)?;
    let canonical_bak = snapshot_bak_path(&primary);
    if !metadata_matches_snapshot_namespace(meta, &primary, &canonical_bak) {
        return Err(DbError::Sqlite(
            "snapshot metadata refuses to publish a foreign or unsupported authority record"
                .to_string(),
        ));
    }
    let meta_path = snapshot_meta_path(&primary);
    let json = serde_json::to_vec_pretty(meta)
        .map_err(|e| DbError::Sqlite(format!("snapshot metadata serialize: {e}")))?;
    if u64::try_from(json.len()).unwrap_or(u64::MAX) > MAX_SNAPSHOT_METADATA_BYTES {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata exceeds the {MAX_SNAPSHOT_METADATA_BYTES}-byte contract limit"
        )));
    }
    let parent = meta_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !std::fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata parent {} is not a real directory",
            parent.display()
        )));
    }
    let replacing_authority =
        existing_snapshot_metadata_authority(&meta_path, &primary, &canonical_bak)?;

    let mut staged = tempfile::Builder::new()
        .prefix(".snapshot-meta-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata cannot create a unique stage in {}: {error}",
                parent.display()
            ))
        })?;
    mcp_agent_mail_core::disk::set_private_writable_file_permissions(staged.as_file()).map_err(
        |error| {
            DbError::Sqlite(format!(
                "snapshot metadata cannot secure stage {}: {error}",
                staged.path().display()
            ))
        },
    )?;
    staged.write_all(&json).map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata cannot write stage {}: {error}",
            staged.path().display()
        ))
    })?;
    staged.as_file().sync_all().map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata cannot sync stage {}: {error}",
            staged.path().display()
        ))
    })?;

    // Revalidate the destination immediately before the atomic replace so an
    // occupied symlink/non-file can never redirect or absorb the write.
    if let SnapshotMetadataAuthority::Legacy(bytes) = &replacing_authority {
        let preserved = preserve_legacy_snapshot_metadata(&meta_path, bytes)?;
        tracing::info!(
            metadata = %meta_path.display(),
            evidence = %preserved.display(),
            "preserved legacy (v0.3.13-v0.3.30) snapshot metadata before publishing a freshly verified snapshot"
        );
    }
    let still_owned = existing_snapshot_metadata_authority(&meta_path, &primary, &canonical_bak)?;
    if still_owned != replacing_authority {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata destination {} changed during publication",
            meta_path.display()
        )));
    }
    let persisted = if replacing_authority == SnapshotMetadataAuthority::Missing {
        staged.persist_noclobber(&meta_path)
    } else {
        staged.persist(&meta_path)
    }
    .map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata atomic publish {}: {}",
            meta_path.display(),
            error.error
        ))
    })?;
    persisted.sync_all().map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata cannot sync published file {}: {error}",
            meta_path.display()
        ))
    })?;
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata cannot sync parent {}: {error}",
                parent.display()
            ))
        })?;
    Ok(())
}

/// How the next verified backup will treat the metadata sidecar (GH#355).
///
/// This is a read-only health classification. It neither hashes a backup nor
/// takes snapshot authority, so `Current` means only that the record belongs
/// to this database in the current format, not that its exact bytes still
/// exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotMetadataState {
    /// No sidecar: no verified snapshot has been recorded yet.
    Absent,
    /// A current-format record for this database.
    Current,
    /// An unversioned v0.3.13-v0.3.30 record. It authorizes nothing; the next
    /// verified backup preserves it as evidence and replaces it.
    Legacy,
    /// Malformed, foreign, future-format, unreadable or not a regular file.
    /// Verified backups refuse to replace it, and while it is present backup
    /// rotation keeps every backup generation.
    Unrecognized(String),
}

/// Classify the metadata sidecar exactly as verified publication would.
///
/// # Errors
/// Returns an error only when the database path itself cannot be resolved.
pub fn snapshot_metadata_state(primary: &Path) -> DbResult<SnapshotMetadataState> {
    let primary = normalized_snapshot_primary(primary)?;
    let canonical_bak = snapshot_bak_path(&primary);
    let meta_path = snapshot_meta_path(&primary);
    Ok(
        match existing_snapshot_metadata_authority(&meta_path, &primary, &canonical_bak) {
            Ok(SnapshotMetadataAuthority::Missing) => SnapshotMetadataState::Absent,
            Ok(SnapshotMetadataAuthority::Current(_)) => SnapshotMetadataState::Current,
            Ok(SnapshotMetadataAuthority::Legacy(_)) => SnapshotMetadataState::Legacy,
            Err(DbError::Sqlite(reason)) => SnapshotMetadataState::Unrecognized(reason),
            Err(error) => SnapshotMetadataState::Unrecognized(error.to_string()),
        },
    )
}

/// Read the metadata sidecar for a primary database path, if present and parseable.
#[must_use]
pub fn read_snapshot_metadata(primary: &Path) -> Option<VerifiedSnapshotMetadata> {
    let primary = normalized_snapshot_primary(primary).ok()?;
    let meta_path = snapshot_meta_path(&primary);
    let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        &meta_path,
        MAX_SNAPSHOT_METADATA_BYTES,
    )
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Record a verified snapshot's metadata after the `.bak` has been produced.
///
/// Opens the freshly-written `.bak` to capture row counts + schema version,
/// then writes the JSON sidecar. Returns the recorded metadata.
/// Publishers on Unix and Windows share one persistent per-primary authority
/// with verified readers. Contention refuses before creating an inspection stage.
pub fn record_snapshot_metadata(
    primary: &Path,
    created_us: i64,
) -> DbResult<VerifiedSnapshotMetadata> {
    let authority = SnapshotPublicationGuard::acquire(primary)?;
    record_snapshot_metadata_admitted(primary, created_us, &authority)
}

pub(crate) fn record_snapshot_metadata_admitted(
    primary: &Path,
    created_us: i64,
    authority: &SnapshotPublicationGuard,
) -> DbResult<VerifiedSnapshotMetadata> {
    let primary = normalized_snapshot_primary(primary)?;
    authority.revalidate(&primary)?;
    let bak = snapshot_bak_path(&primary);
    if !crate::pool::sqlite_recovery_candidate_is_standalone(&bak) {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata: {} has companion SQLite or FrankenSQLite state",
            bak.display()
        )));
    }
    let parent = bak
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let source = mcp_agent_mail_core::disk::open_regular_file_no_follow(&bak).map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata: cannot open {}: {error}",
            bak.display()
        ))
    })?;
    with_snapshot_inspection_stage(parent, |staged_path| {
        inspect_and_record_snapshot_metadata(
            &primary,
            &bak,
            source,
            staged_path,
            created_us,
            authority,
        )
    })
}

fn with_snapshot_inspection_stage<T>(
    parent: &Path,
    inspect: impl FnOnce(&Path) -> DbResult<T>,
) -> DbResult<T> {
    // Inspection writes another complete database image. Use the same parent-
    // scoped staging namespace that automatic admission inventories, so a
    // process killed during copying or verification cannot hide its footprint.
    let staged_directory =
        crate::pool::CanonicalSnapshotTempDir::new_in(".mcp-agent-mail-proactive-backup-", parent)
            .map_err(|error| {
                DbError::Sqlite(format!(
                    "snapshot metadata: cannot create private inspection stage in {}: {error}",
                    parent.display()
                ))
            })?;
    let directory_path = staged_directory.path().to_path_buf();
    let staged_path = directory_path.join("metadata-inspect.sqlite3");
    let mut stage = SnapshotInspectionStage(Some(staged_directory));
    match inspect(&staged_path) {
        Ok(result) => {
            // Only successful metadata publication permits ordinary TempDir
            // cleanup. Errors and panic unwinds retain the inspection bytes.
            drop(stage.0.take());
            Ok(result)
        }
        Err(error) => Err(DbError::Sqlite(format!(
            "{error}; snapshot metadata inspection stage {} was preserved for recovery",
            directory_path.display()
        ))),
    }
}

struct SnapshotInspectionStage(Option<crate::pool::CanonicalSnapshotTempDir>);

impl Drop for SnapshotInspectionStage {
    fn drop(&mut self) {
        if let Some(directory) = self.0.take() {
            let _ = directory.preserve();
        }
    }
}

fn inspect_and_record_snapshot_metadata(
    primary: &Path,
    bak: &Path,
    mut source: std::fs::File,
    staged_path: &Path,
    created_us: i64,
    authority: &SnapshotPublicationGuard,
) -> DbResult<VerifiedSnapshotMetadata> {
    // A plain File keeps partial or failed verification bytes available when
    // the caller preserves the directory after an inspection or publication
    // error. NamedTempFile would erase the evidence before that handoff.
    let mut staged = mcp_agent_mail_core::disk::create_new_private_file_no_follow(staged_path)
        .map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata: cannot create inspection file {}: {error}",
                staged_path.display()
            ))
        })?;
    let identity_before =
        transfer_stable_snapshot(&mut source, bak, None, &mut staged).map_err(|error| {
            DbError::Sqlite(format!(
                "snapshot metadata: cannot stage {} for immutable inspection: {error}",
                bak.display()
            ))
        })?;
    staged.sync_all().map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata: cannot sync private inspection stage for {}: {error}",
            bak.display()
        ))
    })?;
    drop(source);
    drop(staged);

    if !crate::pool::sqlite_recovery_candidate_passes_full_integrity_check(staged_path).map_err(
        |error| {
            DbError::Sqlite(format!(
                "snapshot metadata: cannot verify immutable stage for {}: {error}",
                bak.display()
            ))
        },
    )? {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata: {} is not a fully valid Agent Mail database",
            bak.display()
        )));
    }
    let source_path = primary.to_str().ok_or_else(|| {
        DbError::Sqlite(format!(
            "snapshot metadata: path {} is not valid UTF-8",
            primary.display()
        ))
    })?;
    let bak_path = bak.to_str().ok_or_else(|| {
        DbError::Sqlite(format!(
            "snapshot metadata: path {} is not valid UTF-8",
            bak.display()
        ))
    })?;
    let conn = crate::pool::open_immutable_canonical_sqlite(staged_path).map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot metadata: cannot inspect immutable stage for {}: {error}",
            bak.display()
        ))
    })?;
    let row_counts = count_key_table_rows_canonical(&conn);
    let schema_version = read_schema_version_canonical(&conn);
    drop(conn);
    if !crate::pool::sqlite_recovery_candidate_is_standalone(staged_path) {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata: private inspection stage for {} gained companion state",
            bak.display()
        )));
    }
    let identity_after = snapshot_file_identity(staged_path)?;
    if identity_after != identity_before {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata: immutable inspection stage for {} changed while it was being verified",
            bak.display()
        )));
    }
    if !crate::pool::sqlite_recovery_candidate_is_standalone(bak)
        || snapshot_file_identity(bak)? != identity_after
    {
        return Err(DbError::Sqlite(format!(
            "snapshot metadata: {} changed while its immutable generation was being verified",
            bak.display()
        )));
    }
    let (snapshot_size_bytes, snapshot_sha256) = identity_after;
    let meta = VerifiedSnapshotMetadata {
        schema: SNAPSHOT_METADATA_SCHEMA,
        created_us,
        integrity_verified: true,
        integrity_kind: CheckKind::Full.to_string(),
        schema_version,
        row_counts,
        source_path: source_path.to_string(),
        snapshot_path: bak_path.to_string(),
        snapshot_size_bytes,
        snapshot_sha256,
        binary_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    authority.revalidate(primary)?;
    write_snapshot_metadata(primary, &meta)?;
    Ok(meta)
}

fn snapshot_authority_error(error: std::io::Error) -> DbError {
    DbError::Sqlite(format!(
        "snapshot authority unavailable; retry without replacing evidence: {error}"
    ))
}

struct SelectedVerifiedSnapshot {
    metadata: VerifiedSnapshotMetadata,
    actual_path: PathBuf,
    source: std::fs::File,
    // Retain publication admission through staging, never through promotion.
    authority: Option<SnapshotAuthority>,
}

fn select_verified_snapshot(primary: &Path) -> Option<SelectedVerifiedSnapshot> {
    match select_verified_snapshot_checked(primary) {
        Ok(selected) => selected,
        Err(error) => {
            tracing::debug!(%error, "verified snapshot selection is temporarily unavailable");
            None
        }
    }
}

fn select_verified_snapshot_checked(primary: &Path) -> DbResult<Option<SelectedVerifiedSnapshot>> {
    let primary = normalized_snapshot_primary(primary)?;
    // Do not create a lock just because a read probed a fresh mailbox.
    if read_snapshot_metadata(&primary).is_none() {
        return Ok(None);
    }
    let authority =
        SnapshotAuthority::acquire(&primary, false).map_err(snapshot_authority_error)?;
    let selected = select_verified_snapshot_inner(&primary, |_, _| Ok(()));
    authority.revalidate().map_err(snapshot_authority_error)?;
    Ok(selected.map(|mut selected| {
        selected.authority = Some(authority);
        selected
    }))
}

fn select_verified_snapshot_inner(
    primary: &Path,
    before_open: impl FnMut(&Path, &std::fs::Metadata) -> std::io::Result<()>,
) -> Option<SelectedVerifiedSnapshot> {
    select_verified_snapshot_with_work_admission(
        primary,
        |_| Ok(()),
        before_open,
        |_, _| Ok(()),
        mcp_agent_mail_core::disk::open_regular_file_no_follow,
    )
    .ok()
    .flatten()
}

/// Work admission can stop a retention search without converting an unfinished
/// search into evidence that no verified replacement exists. Ordering is only
/// a hint: every selected source still passes all byte and integrity checks.
fn select_verified_snapshot_with_work_admission(
    primary: &Path,
    order: impl FnOnce(&mut Vec<PathBuf>) -> std::io::Result<()>,
    mut before_open: impl FnMut(&Path, &std::fs::Metadata) -> std::io::Result<()>,
    mut admit: impl FnMut(&Path, &std::fs::Metadata) -> std::io::Result<()>,
    open_source: impl Fn(&Path) -> std::io::Result<std::fs::File>,
) -> std::io::Result<Option<SelectedVerifiedSnapshot>> {
    let Ok(primary) = normalized_snapshot_primary(primary) else {
        return Ok(None);
    };
    let Some(meta) = read_snapshot_metadata(&primary) else {
        return Ok(None);
    };
    let canonical_bak = snapshot_bak_path(&primary);
    if !metadata_matches_snapshot_namespace(&meta, &primary, &canonical_bak) {
        return Ok(None);
    }

    let mut candidates = crate::pool::sqlite_backup_candidates(&primary);
    if let Some(pos) = candidates
        .iter()
        .position(|candidate| candidate == &canonical_bak)
    {
        let bak = candidates.remove(pos);
        candidates.insert(0, bak);
    }
    order(&mut candidates)?;

    for candidate in candidates {
        if !crate::pool::sqlite_recovery_candidate_is_standalone(&candidate) {
            continue;
        }
        // Retention must protect an existing same-process reader before even
        // a rejected candidate is opened and closed: closing any descriptor
        // for that inode can release its POSIX locks. Shared restore readers
        // keep their existing authority protocol and use a neutral callback.
        let inventoried = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        // A different length cannot match the recorded hash. Avoid opening
        // unrelated generations (and disturbing their POSIX locks) at all.
        if inventoried.len() != meta.snapshot_size_bytes {
            continue;
        }
        admit(&candidate, &inventoried)?;
        if before_open(&candidate, &inventoried).is_err() {
            continue;
        }
        let mut source = match open_source(&candidate) {
            Ok(source) => source,
            Err(_) => continue,
        };
        if !source
            .metadata()
            .is_ok_and(|metadata| metadata.len() == meta.snapshot_size_bytes)
        {
            continue;
        }
        let identity = match snapshot_file_identity_from_reader(&mut source, &candidate) {
            Ok(identity) => identity,
            Err(_) => continue,
        };
        if identity.0 != meta.snapshot_size_bytes || identity.1 != meta.snapshot_sha256 {
            continue;
        }
        if !matches!(
            crate::pool::sqlite_recovery_candidate_passes_full_integrity_check(&candidate),
            Ok(true)
        ) || !crate::pool::sqlite_recovery_candidate_is_standalone(&candidate)
        {
            continue;
        }
        let current = match mcp_agent_mail_core::disk::open_regular_file_no_follow(&candidate) {
            Ok(current) => current,
            Err(_) => continue,
        };
        let retained_identity = match source.try_clone().and_then(same_file::Handle::from_file) {
            Ok(identity) => identity,
            Err(_) => continue,
        };
        let current_identity = match same_file::Handle::from_file(current) {
            Ok(identity) => identity,
            Err(_) => continue,
        };
        if retained_identity != current_identity || source.rewind().is_err() {
            continue;
        }
        return Ok(Some(SelectedVerifiedSnapshot {
            metadata: meta,
            actual_path: candidate,
            source,
            authority: None,
        }));
    }
    Ok(None)
}

/// Return the latest verified snapshot's metadata for a primary path. The
/// metadata remains authoritative when its exact bytes have been durably
/// rotated from `.bak` to a strict `.bak.<timestamp>` generation.
#[must_use]
pub fn latest_verified_snapshot(primary: &Path) -> Option<VerifiedSnapshotMetadata> {
    select_verified_snapshot(primary).map(|selected| selected.metadata)
}

/// Resolve the strict backup path currently carrying the verified bytes.
/// Consumers such as retention use this to pin the one authoritative rotated
/// generation without ever trusting a path read from JSON.
#[must_use]
pub fn verified_snapshot_source_path(primary: &Path) -> Option<PathBuf> {
    select_verified_snapshot(primary).map(|selected| selected.actual_path)
}

/// Restore the primary database from the latest verified snapshot, if one
/// exists and still passes a full integrity check.
///
/// This is the fast, lossless recovery path: it copies the verified `.bak` into
/// a staging file beside the primary, re-verifies it, then publishes it through
/// the unified receipt-backed recovery boundary. Returns
/// the metadata of the snapshot used, or `Ok(None)` when there is no trustworthy
/// snapshot to restore from (caller should fall back to the archive-derived
/// rebuild).
pub fn restore_from_verified_snapshot(
    primary: &Path,
    storage_root: &Path,
) -> DbResult<Option<VerifiedSnapshotMetadata>> {
    let primary = normalized_snapshot_primary(primary)?;
    let Some(mut selected) = select_verified_snapshot_checked(&primary)? else {
        return Ok(None);
    };
    let meta = selected.metadata;
    let actual_snapshot_path = selected.actual_path;

    // Stage the snapshot beside the primary, then validate the staged copy.
    let staged = (0_u32..10_000)
        .find_map(|suffix| {
            let mut name = primary.file_name().map_or_else(
                || std::ffi::OsString::from("storage.sqlite3"),
                std::ffi::OsStr::to_os_string,
            );
            if suffix == 0 {
                name.push(".snapshot-restore.tmp");
            } else {
                name.push(format!(".snapshot-restore-{suffix:04}.tmp"));
            }
            let candidate = primary.with_file_name(name);
            let main_is_free = matches!(
                std::fs::symlink_metadata(&candidate),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
            let family_is_free =
                main_is_free && crate::pool::sqlite_recovery_candidate_is_standalone(&candidate);
            family_is_free.then_some(candidate)
        })
        .ok_or_else(|| {
            DbError::Sqlite(format!(
                "snapshot restore: exhausted candidate names beside {}",
                primary.display()
            ))
        })?;
    let mut destination = mcp_agent_mail_core::disk::create_new_private_file_no_follow(&staged)
        .map_err(|e| {
            DbError::Sqlite(format!(
                "snapshot restore: create stage {}: {e}",
                staged.display()
            ))
        })?;
    mcp_agent_mail_core::disk::set_private_writable_file_permissions(&destination).map_err(
        |error| {
            DbError::Sqlite(format!(
                "snapshot restore: protect stage {}: {error}",
                staged.display()
            ))
        },
    )?;
    let copied_identity = transfer_stable_snapshot(
        &mut selected.source,
        &actual_snapshot_path,
        Some(meta.snapshot_size_bytes),
        &mut destination,
    )
    .map_err(|e| {
        DbError::Sqlite(format!(
            "snapshot restore: copy {} -> {}: {e}",
            actual_snapshot_path.display(),
            staged.display()
        ))
    })?;
    if copied_identity.0 != meta.snapshot_size_bytes || copied_identity.1 != meta.snapshot_sha256 {
        return Err(DbError::Sqlite(format!(
            "snapshot restore: source {} no longer matches recorded snapshot identity; stage {} was preserved for inspection",
            actual_snapshot_path.display(),
            staged.display()
        )));
    }
    destination.sync_all().map_err(|e| {
        DbError::Sqlite(format!(
            "snapshot restore: sync staged copy {}: {e}",
            staged.display()
        ))
    })?;
    drop(destination);
    drop(selected.source);
    if !crate::pool::sqlite_recovery_candidate_is_standalone(&staged) {
        return Err(DbError::Sqlite(format!(
            "snapshot restore: staged copy {} has companion state and was preserved for inspection",
            staged.display()
        )));
    }
    let (staged_size, staged_sha256) = snapshot_file_identity(&staged)?;
    if staged_size != meta.snapshot_size_bytes || staged_sha256 != meta.snapshot_sha256 {
        return Err(DbError::Sqlite(format!(
            "snapshot restore: staged copy {} does not match recorded snapshot identity and was preserved for inspection",
            staged.display()
        )));
    }
    if !matches!(
        crate::pool::sqlite_recovery_candidate_passes_full_integrity_check(&staged),
        Ok(true)
    ) {
        return Err(DbError::Sqlite(format!(
            "snapshot restore: staged copy {} failed full integrity check and was preserved for inspection",
            staged.display()
        )));
    }

    // The staged bytes are independently hash-bound and fully verified. Never
    // retain snapshot admission while promotion drains database borrowers.
    if let Some(authority) = selected.authority {
        authority.revalidate().map_err(snapshot_authority_error)?;
        drop(authority);
    }

    crate::pool::promote_recovery_candidate(&primary, &staged, storage_root).map_err(|error| {
        DbError::Sqlite(format!(
            "snapshot restore: promote {} -> {}: {error}",
            staged.display(),
            primary.display()
        ))
    })?;

    mcp_agent_mail_core::global_metrics()
        .db
        .snapshot_restored_total
        .inc();
    tracing::info!(
        source = %actual_snapshot_path.display(),
        recorded_origin = %meta.snapshot_path,
        created_us = meta.created_us,
        "recovered database from last-known-healthy verified snapshot"
    );
    Ok(Some(meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn private_retention_dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt as _;

        // With an unreadable process, retention requires a non-shared parent.
        // The runner's creation mask can otherwise turn a TempDir into mode 0775.
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("create private retention fixture")
    }

    fn make_db(path: &Path) {
        let conn = crate::DbConn::open_file(path.display().to_string()).expect("open db");
        conn.execute_raw("PRAGMA journal_mode = WAL;").expect("wal");
        conn.execute_raw(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, body TEXT);
             CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT);",
        )
        .expect("schema");
        conn.execute_raw("INSERT INTO messages (body) VALUES ('a'), ('b'), ('c');")
            .expect("seed messages");
        conn.execute_raw("INSERT INTO agents (name) VALUES ('BlueLake');")
            .expect("seed agents");
        // Flush the WAL into the main file so the plain file-copies these tests
        // use to stand in for the production online backup capture all rows.
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE);", &[])
            .expect("checkpoint");
    }

    fn make_restorable_mailbox_db(path: &Path) {
        let conn = crate::CanonicalDbConn::open_file(path.display().to_string()).expect("open db");
        conn.execute_raw("PRAGMA journal_mode = WAL;").expect("wal");
        conn.execute_raw(&crate::schema::init_schema_sql_base())
            .expect("mailbox schema");
        conn.execute_raw(
            "INSERT INTO projects (id, slug, human_key, created_at)
                 VALUES (1, 'snapshot-project', '/snapshot-project', 1);
             INSERT INTO agents
                 (id, project_id, name, program, model, task_description,
                  inception_ts, last_active_ts, attachments_policy, contact_policy,
                  reaper_exempt, registration_token)
                 VALUES
                 (1, 1, 'BlueLake', 'codex-cli', 'test', '', 1, 1,
                  'auto', 'auto', 0, NULL);
             INSERT INTO messages
                 (id, project_id, sender_id, subject, body_md, importance,
                  ack_required, created_ts, recipients_json, attachments)
                 VALUES
                 (1, 1, 1, 'a', 'a', 'normal', 0, 1, '{}', '[]'),
                 (2, 1, 1, 'b', 'b', 'normal', 0, 2, '{}', '[]'),
                 (3, 1, 1, 'c', 'c', 'normal', 0, 3, '{}', '[]');",
        )
        .expect("seed mailbox");
        conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE);", &[])
            .expect("checkpoint");
    }

    fn inspection_stages(parent: &Path) -> Vec<PathBuf> {
        let mut stages: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b".mcp-agent-mail-proactive-backup-")
            })
            .collect();
        stages.sort();
        stages
    }

    #[test]
    fn stable_snapshot_transfer_hashes_and_copies_exact_bytes_from_the_start() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        for bytes in [Vec::new(), b"abc".to_vec(), vec![b'x'; 131_073]] {
            std::fs::write(&path, &bytes).unwrap();
            let mut source = std::fs::File::open(&path).unwrap();
            source.seek(std::io::SeekFrom::End(0)).unwrap();
            let mut destination = Vec::new();
            let identity = transfer_stable_snapshot(
                &mut source,
                &path,
                Some(u64::try_from(bytes.len()).unwrap()),
                &mut destination,
            )
            .unwrap();
            assert_eq!(destination, bytes);
            assert_eq!(identity.0, u64::try_from(bytes.len()).unwrap());
            assert_eq!(identity.1, hex::encode(Sha256::digest(&bytes)));
            assert_eq!(snapshot_file_identity(&path).unwrap(), identity);
        }

        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = Vec::new();
        destination.write_all(b"prior evidence").unwrap();
        assert!(transfer_stable_snapshot(&mut source, &path, Some(1), &mut destination).is_err());
        assert_eq!(destination, b"prior evidence");
    }

    #[test]
    fn stable_snapshot_transfer_bounds_a_continuously_growing_source() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        let stage = dir.path().join("restore.tmp");
        let original = vec![b'a'; 2 * 64 * 1024];
        std::fs::write(&path, &original).unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = std::fs::File::create_new(&stage).unwrap();
        let mut turns = 0;
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read > 0 {
                    turns += 1;
                    let mut writer = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap();
                    writer.write_all(&vec![b'b'; 64 * 1024]).unwrap();
                }
            });
        assert!(result.is_err(), "growth cannot become verified authority");
        assert_eq!(turns, 2, "the original length, not EOF, bounds the work");
        assert_eq!(std::fs::read(&stage).unwrap(), original);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4 * 64 * 1024);
    }

    #[test]
    fn stable_snapshot_transfer_refuses_truncation_and_preserves_partial_stage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        let stage = dir.path().join("restore.tmp");
        std::fs::write(&path, vec![b'a'; 2 * 64 * 1024]).unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = std::fs::File::create_new(&stage).unwrap();
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read == 64 * 1024 {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_len(64 * 1024 + 7)
                        .unwrap();
                }
            });
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_eq!(std::fs::read(&stage).unwrap(), vec![b'a'; 64 * 1024 + 7]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 64 * 1024 + 7);
    }

    #[test]
    fn stable_snapshot_transfer_refuses_a_same_length_rewrite() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        std::fs::write(&path, vec![b'a'; 2 * 64 * 1024]).unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = Vec::new();
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read == 64 * 1024 {
                    let mut writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                    writer.write_all(&vec![b'b'; 2 * 64 * 1024]).unwrap();
                    writer
                        .set_times(std::fs::FileTimes::new().set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
                        ))
                        .unwrap();
                }
            });
        assert!(result.is_err(), "a mixed generation cannot acquire a hash");
        assert_eq!(&destination[..64 * 1024], vec![b'a'; 64 * 1024]);
        assert_eq!(&destination[64 * 1024..], vec![b'b'; 64 * 1024]);
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'b'; 2 * 64 * 1024]);
    }

    #[cfg(unix)]
    #[test]
    fn stable_snapshot_transfer_refuses_a_rewrite_with_restored_mtime() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        std::fs::write(&path, vec![b'a'; 2 * 64 * 1024]).unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let modified = source.metadata().unwrap().modified().unwrap();
        let mut destination = Vec::new();
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read == 64 * 1024 {
                    let mut writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                    writer.write_all(&vec![b'b'; 2 * 64 * 1024]).unwrap();
                    writer
                        .set_times(std::fs::FileTimes::new().set_modified(modified))
                        .unwrap();
                }
            });
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
        assert!(
            result.is_err(),
            "ctime must detect an mtime-preserving rewrite"
        );
    }

    #[test]
    fn stable_snapshot_transfer_refuses_path_replacement_without_touching_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        let retained = dir.path().join("snapshot.retained");
        let original = vec![b'a'; 2 * 64 * 1024];
        let replacement = vec![b'b'; 2 * 64 * 1024];
        std::fs::write(&path, &original).unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = Vec::new();
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read == 64 * 1024 {
                    std::fs::rename(&path, &retained).unwrap();
                    std::fs::write(&path, &replacement).unwrap();
                }
            });
        assert!(
            result.is_err(),
            "a reused path cannot inherit old authority"
        );
        assert_eq!(destination, original);
        assert_eq!(std::fs::read(&retained).unwrap(), original);
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
    }

    #[cfg(unix)]
    #[test]
    fn stable_snapshot_transfer_refuses_symlink_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bak");
        let retained = dir.path().join("snapshot.retained");
        let foreign = dir.path().join("foreign.db");
        let original = vec![b'a'; 2 * 64 * 1024];
        std::fs::write(&path, &original).unwrap();
        std::fs::write(&foreign, b"foreign evidence").unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let mut destination = Vec::new();
        let result =
            transfer_stable_snapshot_with(&mut source, &path, None, &mut destination, |read| {
                if read == 64 * 1024 {
                    std::fs::rename(&path, &retained).unwrap();
                    std::os::unix::fs::symlink(&foreign, &path).unwrap();
                }
            });
        assert!(result.is_err());
        assert_eq!(std::fs::read_link(&path).unwrap(), foreign);
        assert_eq!(std::fs::read(&foreign).unwrap(), b"foreign evidence");
        assert_eq!(std::fs::read(&retained).unwrap(), original);
    }

    #[test]
    fn snapshot_paths_are_siblings_of_primary() {
        let primary = Path::new("/tmp/mailbox/storage.sqlite3");
        assert_eq!(
            snapshot_bak_path(primary),
            Path::new("/tmp/mailbox/storage.sqlite3.bak")
        );
        assert_eq!(
            snapshot_meta_path(primary),
            Path::new("/tmp/mailbox/storage.sqlite3.bak.meta.json")
        );
    }

    #[test]
    fn count_key_table_rows_skips_missing_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("count.sqlite3");
        make_db(&path);
        let conn = crate::DbConn::open_file(path.display().to_string()).unwrap();
        let counts = count_key_table_rows(&conn);
        assert_eq!(counts.get("messages"), Some(&3));
        assert_eq!(counts.get("agents"), Some(&1));
        // `projects` table was never created -> omitted, not zero/error.
        assert!(!counts.contains_key("projects"));
    }

    #[test]
    fn record_and_read_metadata_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        // Stand in for the .bak by copying the primary.
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();

        let meta = record_snapshot_metadata(&primary, 1_700_000_000_000_000).expect("record");
        assert!(meta.integrity_verified);
        assert_eq!(meta.integrity_kind, "integrity_check");
        assert_eq!(meta.row_counts.get("messages"), Some(&3));
        assert_eq!(meta.created_us, 1_700_000_000_000_000);

        let read = read_snapshot_metadata(&primary).expect("read back");
        assert_eq!(read, meta);
        assert_eq!(
            latest_verified_snapshot(&primary).as_ref(),
            Some(&meta),
            "a recorded + present snapshot is the latest verified one"
        );
    }

    #[test]
    fn metadata_inspection_success_cleans_only_its_own_stage() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let primary_before = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let prior_stage = dir.path().join(".mcp-agent-mail-proactive-backup-retained");
        std::fs::create_dir(&prior_stage).unwrap();
        let partial = prior_stage.join("metadata-inspect.sqlite3");
        std::fs::write(&partial, b"interrupted inspection evidence").unwrap();
        let legacy = dir.path().join(".snapshot-inspect-retained.sqlite3");
        std::fs::write(&legacy, b"legacy inspection evidence").unwrap();

        let metadata = record_snapshot_metadata(&primary, 42).unwrap();

        assert_eq!(read_snapshot_metadata(&primary), Some(metadata));
        assert_eq!(inspection_stages(dir.path()), vec![prior_stage]);
        assert_eq!(
            std::fs::read(partial).unwrap(),
            b"interrupted inspection evidence"
        );
        assert_eq!(
            std::fs::read(legacy).unwrap(),
            b"legacy inspection evidence"
        );
        assert_eq!(std::fs::read(primary).unwrap(), primary_before);
        assert_eq!(std::fs::read(backup).unwrap(), primary_before);
    }

    #[test]
    fn metadata_inspection_failure_preserves_copy_and_last_verified_generation() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let primary_before = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let metadata = record_snapshot_metadata(&primary, 42).unwrap();
        let metadata_before = std::fs::read(snapshot_meta_path(&primary)).unwrap();
        let last_valid = primary.with_file_name("storage.sqlite3.bak.20261018_010000");
        std::fs::rename(&backup, &last_valid).unwrap();
        std::fs::write(&backup, b"incomplete backup generation").unwrap();

        let error = record_snapshot_metadata(&primary, 43).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("not a fully valid Agent Mail database")
        );
        let stages = inspection_stages(dir.path());
        assert_eq!(stages.len(), 1);
        let preserved_path = stages[0].canonicalize().unwrap();
        assert!(
            error
                .to_string()
                .contains(&*preserved_path.to_string_lossy())
        );
        assert_eq!(
            std::fs::read(stages[0].join("metadata-inspect.sqlite3")).unwrap(),
            b"incomplete backup generation"
        );
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            b"incomplete backup generation"
        );
        assert_eq!(std::fs::read(&primary).unwrap(), primary_before);
        assert_eq!(std::fs::read(&last_valid).unwrap(), primary_before);
        assert_eq!(
            std::fs::read(snapshot_meta_path(&primary)).unwrap(),
            metadata_before
        );
        assert_eq!(latest_verified_snapshot(&primary), Some(metadata));
        assert_eq!(verified_snapshot_source_path(&primary), Some(last_valid));
    }

    #[test]
    fn metadata_inspection_publication_failure_preserves_verified_copy() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let primary_before = std::fs::read(&primary).unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let metadata = snapshot_meta_path(&primary);
        std::fs::write(&metadata, b"unresolved metadata evidence").unwrap();

        let error = record_snapshot_metadata(&primary, 42).unwrap_err();

        assert!(error.to_string().contains("unrecognized regular file"));
        let stages = inspection_stages(dir.path());
        assert_eq!(stages.len(), 1);
        let inspected = stages[0].join("metadata-inspect.sqlite3");
        assert_eq!(std::fs::read(&inspected).unwrap(), primary_before);
        assert!(
            crate::pool::sqlite_recovery_candidate_passes_full_integrity_check(&inspected).unwrap()
        );
        assert_eq!(std::fs::read(primary).unwrap(), primary_before);
        assert_eq!(std::fs::read(backup).unwrap(), primary_before);
        assert_eq!(
            std::fs::read(metadata).unwrap(),
            b"unresolved metadata evidence"
        );
    }

    #[test]
    fn snapshot_inspection_stage_survives_process_exit() {
        use std::io::Write as _;

        const CHILD_PARENT: &str = "MCP_AGENT_MAIL_SNAPSHOT_INSPECTION_CRASH_PARENT";
        const PARTIAL: &[u8] = b"inspection copy interrupted before verification";
        if let Some(parent) = std::env::var_os(CHILD_PARENT) {
            let _ = with_snapshot_inspection_stage::<()>(Path::new(&parent), |path| {
                let mut file =
                    mcp_agent_mail_core::disk::create_new_private_file_no_follow(path).unwrap();
                file.write_all(PARTIAL).unwrap();
                file.sync_all().unwrap();
                // A real abrupt exit bypasses both file and directory guards.
                std::process::exit(91);
            });
            panic!("child should exit from the inspection stage");
        }

        let dir = tempfile::tempdir().unwrap();
        let full_name = concat!(
            module_path!(),
            "::snapshot_inspection_stage_survives_process_exit"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", full_name.split_once("::").unwrap().1])
            .env(CHILD_PARENT, dir.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(91), "{output:?}");
        let stages = inspection_stages(dir.path());
        assert_eq!(stages.len(), 1);
        assert_eq!(
            std::fs::read(stages[0].join("metadata-inspect.sqlite3")).unwrap(),
            PARTIAL
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn snapshot_inspection_stage_survives_panic_unwind() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let result = std::panic::catch_unwind(|| {
            let _ = with_snapshot_inspection_stage::<()>(dir.path(), |path| {
                let mut file =
                    mcp_agent_mail_core::disk::create_new_private_file_no_follow(path).unwrap();
                file.write_all(b"inspection evidence before panic").unwrap();
                file.sync_all().unwrap();
                panic!("inspection failed before metadata publication");
            });
        });
        assert!(result.is_err());
        let stages = inspection_stages(dir.path());
        assert_eq!(stages.len(), 1);
        assert_eq!(
            std::fs::read(stages[0].join("metadata-inspect.sqlite3")).unwrap(),
            b"inspection evidence before panic"
        );
    }

    #[test]
    fn recording_metadata_refreshes_the_existing_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();

        let first = record_snapshot_metadata(&primary, 1).expect("first record");
        let second = record_snapshot_metadata(&primary, 2).expect("refresh record");

        assert_eq!(first.snapshot_sha256, second.snapshot_sha256);
        assert_eq!(second.created_us, 2);
        assert_eq!(read_snapshot_metadata(&primary), Some(second));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn snapshot_publication_respects_a_live_authority_owner_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let before = record_snapshot_metadata(&primary, 41).unwrap();
        let held = authority::SnapshotAuthority::acquire(&primary, true).unwrap();
        let before_names = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let result = record_snapshot_metadata(&primary, 42);
        assert!(
            result.is_err(),
            "another publisher must not publish while authority is held"
        );
        assert_eq!(read_snapshot_metadata(&primary), Some(before));
        let after_names = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            before_names, after_names,
            "refusal precedes inspection staging"
        );
        drop(held);
        assert_eq!(
            record_snapshot_metadata(&primary, 43).unwrap().created_us,
            43
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn snapshot_selection_holds_shared_authority_and_restore_refuses_busy_publication() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta = record_snapshot_metadata(&primary, 41).unwrap();
        let first = select_verified_snapshot(&primary).unwrap();
        let mut second = select_verified_snapshot(&primary).unwrap();
        let before = std::fs::read(snapshot_meta_path(&primary)).unwrap();
        assert!(record_snapshot_metadata(&primary, 42).is_err());
        assert_eq!(std::fs::read(snapshot_meta_path(&primary)).unwrap(), before);
        drop(first);
        assert!(record_snapshot_metadata(&primary, 42).is_err());
        let copied =
            snapshot_file_identity_from_reader(&mut second.source, &second.actual_path).unwrap();
        assert_eq!(copied, (meta.snapshot_size_bytes, meta.snapshot_sha256));
        drop(second);
        let newer = record_snapshot_metadata(&primary, 43).unwrap();
        let held = SnapshotAuthority::acquire(&primary, true).unwrap();
        assert!(
            select_verified_snapshot(&primary).is_none(),
            "a selector cannot ignore the active publisher"
        );
        let primary_before = std::fs::read(&primary).unwrap();
        let names = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before_names = names();
        let error = restore_from_verified_snapshot(&primary, dir.path()).unwrap_err();
        assert!(error.to_string().contains("snapshot authority unavailable"));
        assert_eq!(
            names(),
            before_names,
            "a busy restore must not stage or promote"
        );
        assert_eq!(std::fs::read(&primary).unwrap(), primary_before);
        assert_eq!(read_snapshot_metadata(&primary), Some(newer));
        drop(held);
        assert!(latest_verified_snapshot(&primary).is_some());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn proactive_pool_publication_refuses_a_verified_snapshot_reader_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let pool = crate::DbPool::new(&crate::DbPoolConfig {
            database_url: format!("sqlite:///{}", primary.display()),
            ..Default::default()
        })
        .unwrap();
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let metadata = record_snapshot_metadata(&primary, 42).unwrap();
        let reader = select_verified_snapshot(&primary).unwrap();
        let names = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before_names = names();
        let before_backup = std::fs::read(&backup).unwrap();
        let error = pool
            .create_proactive_backup(std::time::Duration::ZERO)
            .unwrap_err();
        assert!(error.to_string().contains("snapshot authority unavailable"));
        assert_eq!(
            names(),
            before_names,
            "busy publication must not create a stage"
        );
        assert_eq!(std::fs::read(&backup).unwrap(), before_backup);
        assert_eq!(read_snapshot_metadata(&primary), Some(metadata));
        drop(reader);
        SnapshotPublicationGuard::acquire(&primary).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_retention_holds_the_election_and_verified_bytes_until_release() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let metadata = record_snapshot_metadata(&primary, 41).unwrap();
        let rotated = primary.with_file_name("storage.sqlite3.bak.20261001_000000");
        std::fs::rename(&backup, &rotated).unwrap();
        let bytes = std::fs::read(&rotated).unwrap();

        let reader = select_verified_snapshot(&primary).unwrap();
        assert!(SnapshotRetentionGuard::acquire(&primary).is_err());
        drop(reader);
        let guard = SnapshotRetentionGuard::acquire(&primary).unwrap();
        assert_eq!(guard.verified_source_path(), Some(rotated.as_path()));
        assert!(crate::recovery_breaker::try_acquire_file_lock(&primary).is_err());
        assert!(SnapshotPublicationGuard::acquire(&primary).is_err());
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(&rotated)
                .is_err()
        );
        assert!(std::fs::rename(&rotated, &backup).is_err());
        assert_eq!(std::fs::read(&rotated).unwrap(), bytes);
        guard.revalidate().unwrap();
        drop(guard);
        std::fs::rename(&rotated, &backup).unwrap();
        assert_eq!(latest_verified_snapshot(&primary), Some(metadata));
        drop(crate::recovery_breaker::try_acquire_file_lock(&primary).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn retention_preserves_failed_verification_and_the_last_valid_generation() {
        use std::io::Write as _;

        let dir = private_retention_dir();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let created_us = chrono::DateTime::parse_from_rfc3339("2026-10-18T12:00:00Z")
            .unwrap()
            .timestamp_micros();
        let metadata = record_snapshot_metadata(&primary, created_us).unwrap();
        let last_valid = primary.with_file_name("storage.sqlite3.bak.20261001_000000");
        std::fs::rename(&backup, &last_valid).unwrap();
        std::fs::write(&backup, b"interrupted newer backup").unwrap();
        let invalid = primary.with_file_name("storage.sqlite3.bak.20260901_000000");
        mcp_agent_mail_core::disk::create_new_private_file_no_follow(&invalid)
            .unwrap()
            .write_all(b"unresolved old forensic evidence")
            .unwrap();
        assert!(record_snapshot_metadata(&primary, created_us + 1).is_err());
        assert_eq!(read_snapshot_metadata(&primary), Some(metadata));

        let guard = SnapshotRetentionGuard::acquire(&primary).unwrap();
        assert_eq!(guard.verified_source_path(), Some(last_valid.as_path()));
        let pin_error = guard
            .delete_superseded_generation(
                &primary,
                &last_valid,
                &std::fs::metadata(&last_valid).unwrap(),
            )
            .unwrap_err();
        assert!(pin_error.to_string().contains("verified snapshot"));
        let verification_error = guard
            .delete_superseded_generation(&primary, &invalid, &std::fs::metadata(&invalid).unwrap())
            .unwrap_err();
        assert!(
            verification_error
                .to_string()
                .contains("failed full verification")
        );
        assert_eq!(
            std::fs::read(&last_valid).unwrap(),
            std::fs::read(&primary).unwrap()
        );
        assert_eq!(
            std::fs::read(&invalid).unwrap(),
            b"unresolved old forensic evidence"
        );
        assert_eq!(std::fs::read(&backup).unwrap(), b"interrupted newer backup");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retention_reclaims_a_verified_superseded_generation_after_its_reader_closes() {
        let dir = private_retention_dir();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        {
            let conn = crate::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
            conn.execute_raw("INSERT INTO db_identity VALUES (0, 'reader-test-generation')")
                .unwrap();
            conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                .unwrap();
        }
        let backup = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &backup).unwrap();
        let old = primary.with_file_name("storage.sqlite3.bak.20261001_000000");
        std::fs::copy(&primary, &old).unwrap();
        {
            let conn = crate::CanonicalDbConn::open_file(old.to_str().unwrap()).unwrap();
            conn.execute_raw("UPDATE messages SET subject = 'previous subject' WHERE id = 1")
                .unwrap();
            conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                .unwrap();
        }
        let created_us = chrono::DateTime::parse_from_rfc3339("2026-10-18T12:00:00Z")
            .unwrap()
            .timestamp_micros();
        record_snapshot_metadata(&primary, created_us).unwrap();
        let guard = SnapshotRetentionGuard::acquire(&primary).unwrap();
        assert_eq!(guard.verified_source_path(), Some(backup.as_path()));
        let inventoried = std::fs::metadata(&old).unwrap();
        let reader = std::fs::File::open(&old).unwrap();
        let error = guard
            .delete_superseded_generation(&primary, &old, &inventoried)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert!(old.exists());
        drop(reader);
        let equivalent_primary = primary.parent().unwrap().join(".").join("storage.sqlite3");
        let deleted = guard
            .delete_superseded_generation(&equivalent_primary, &old, &inventoried)
            .unwrap();
        assert_eq!(deleted.logical_bytes, inventoried.len());
        assert!(!old.exists());
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            std::fs::read(&primary).unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reclamation_requires_matching_lineage_or_exact_duplicate_bytes() {
        use std::os::unix::fs::DirBuilderExt as _;

        for scenario in [
            "matching_lineage",
            "foreign_lineage",
            "nul_suffix",
            "lossy_text",
            "unseeded_duplicate",
            "unseeded_changed",
        ] {
            let dir = private_retention_dir();
            let root = dir.path().canonicalize().unwrap();
            let primary = root.join("storage.sqlite3");
            make_restorable_mailbox_db(&primary);
            if !scenario.starts_with("unseeded_") {
                let conn = crate::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
                conn.execute_raw(if scenario == "lossy_text" {
                    "INSERT INTO db_identity VALUES (0, char(65533))"
                } else {
                    "INSERT INTO db_identity VALUES (0, 'original-mailbox-generation')"
                })
                .unwrap();
                conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                    .unwrap();
            }
            let history = root.join("doctor/reclaimable/rotation-20261001T000000Z");
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&history)
                .unwrap();
            let old = history.join("storage.sqlite3.bak.20261001_000000");
            std::fs::copy(&primary, &old).unwrap();
            let change_generation = match scenario {
                "foreign_lineage" => {
                    Some("UPDATE db_identity SET generation_id = 'another-mailbox-generation'")
                }
                "nul_suffix" => Some(
                    "UPDATE db_identity SET generation_id = generation_id || char(0) || 'other'",
                ),
                "lossy_text" => Some("UPDATE db_identity SET generation_id = CAST(x'ff' AS TEXT)"),
                _ => None,
            };
            if let Some(sql) = change_generation {
                let conn = crate::CanonicalDbConn::open_file(old.to_str().unwrap()).unwrap();
                conn.execute_raw(sql).unwrap();
                conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                    .unwrap();
            }
            let resident = root.join("storage.sqlite3.bak.20261001_000000");
            std::fs::copy(&old, &resident).unwrap();
            if scenario != "unseeded_duplicate" {
                let conn = crate::CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
                conn.execute_raw(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md,
                         importance, ack_required, created_ts, recipients_json, attachments)
                     VALUES (4, 1, 1, 'new message', hex(zeroblob(32768)), 'normal', 0, 4, '{}', '[]')",
                )
                .unwrap();
                conn.query_sync("PRAGMA wal_checkpoint(TRUNCATE)", &[])
                    .unwrap();
            }
            let backup = snapshot_bak_path(&primary);
            std::fs::copy(&primary, &backup).unwrap();
            if scenario != "unseeded_duplicate" {
                assert!(
                    std::fs::metadata(&backup).unwrap().len()
                        > std::fs::metadata(&old).unwrap().len(),
                    "growing recovery generations must occupy additional database pages"
                );
            }
            let created_us = chrono::DateTime::parse_from_rfc3339("2026-10-18T12:00:00Z")
                .unwrap()
                .timestamp_micros();
            record_snapshot_metadata(&primary, created_us).unwrap();
            let guard = SnapshotRetentionGuard::acquire(&primary).unwrap();
            for path in [&old, &resident] {
                let inventoried = std::fs::metadata(path).unwrap();
                let before = std::fs::read(path).unwrap();
                // An identity that can't be read is not a different one.
                assert_eq!(
                    SnapshotGeneration::read(&backup).differs_from(path),
                    scenario == "foreign_lineage",
                    "{scenario}"
                );
                let result = if path == &old {
                    guard.delete_superseded_historical_generation(&primary, path, &inventoried)
                } else {
                    guard.delete_superseded_generation(&primary, path, &inventoried)
                };
                if change_generation.is_some() || scenario == "unseeded_changed" {
                    assert!(result.unwrap_err().to_string().contains("lineage"));
                    assert_eq!(std::fs::read(path).unwrap(), before);
                } else {
                    assert_eq!(result.unwrap().logical_bytes, inventoried.len());
                    assert!(!path.exists(), "{scenario} must be safely reclaimable");
                }
            }
            assert_eq!(
                std::fs::read(&backup).unwrap(),
                std::fs::read(&primary).unwrap()
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn snapshot_admission_is_released_after_verification_error_and_empty_reads_are_neutral() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let names = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = names();
        assert!(latest_verified_snapshot(&primary).is_none());
        assert!(verified_snapshot_source_path(&primary).is_none());
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .unwrap()
                .is_none()
        );
        assert_eq!(names(), before);
        let bak = snapshot_bak_path(&primary);
        std::fs::write(&bak, b"invalid retained backup").unwrap();
        assert!(record_snapshot_metadata(&primary, 41).is_err());
        let held = SnapshotAuthority::acquire(&primary, true).unwrap();
        drop(held);
        std::fs::rename(&bak, dir.path().join("retained-invalid-backup")).unwrap();
        std::fs::copy(&primary, &bak).unwrap();
        assert!(record_snapshot_metadata(&primary, 42).is_ok());
        assert_eq!(
            std::fs::read(dir.path().join("retained-invalid-backup")).unwrap(),
            b"invalid retained backup"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn snapshot_publication_excludes_another_process_and_recovers_after_owner_death() {
        use std::io::Read as _;
        const CHILD: &str = "AM_TEST_SNAPSHOT_AUTHORITY_OWNER";
        if let Some(primary) = std::env::var_os(CHILD) {
            let primary = PathBuf::from(primary);
            let _authority = SnapshotAuthority::acquire(&primary, true).unwrap();
            std::fs::write(primary.with_extension("owner-ready"), b"ready").unwrap();
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta = record_snapshot_metadata(&primary, 41).unwrap();
        let lock_path = primary.with_file_name("storage.sqlite3.bak.authority.lock");
        let identity = same_file::Handle::from_path(&lock_path).unwrap();
        let name = std::thread::current().name().unwrap().to_string();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, &primary)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let ready = primary.with_extension("owner-ready");
        while !ready.exists() && std::time::Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !ready.exists() {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "snapshot lock owner failed to start: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        // Observe all outcomes before terminating the owner so a regression
        // cannot strand the child behind an assertion's unwinding.
        let refused_record = record_snapshot_metadata(&primary, 42).is_err();
        let refused_select = select_verified_snapshot(&primary).is_none();
        let during = read_snapshot_metadata(&primary);
        let still_running = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(refused_record && refused_select && still_running);
        assert_eq!(during, Some(meta));
        assert_eq!(
            record_snapshot_metadata(&primary, 43).unwrap().created_us,
            43
        );
        assert_eq!(
            same_file::Handle::from_path(&lock_path).unwrap(),
            identity,
            "owner death releases admission without stale-lock deletion"
        );
    }

    #[test]
    fn recording_metadata_requires_a_real_backup() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);

        let error = record_snapshot_metadata(&primary, 1).expect_err("missing backup must fail");
        assert!(error.to_string().contains("cannot open"));
        assert!(
            std::fs::symlink_metadata(snapshot_meta_path(&primary)).is_err(),
            "a failed record must not mint authoritative metadata"
        );
    }

    #[test]
    fn changed_snapshot_bytes_invalidate_metadata_without_touching_primary() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let primary_before = std::fs::read(&primary).unwrap();
        let bak = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &bak).unwrap();
        record_snapshot_metadata(&primary, 42).unwrap();

        let original_len = std::fs::metadata(&bak).unwrap().len();
        let mut changed = std::fs::read(&bak).unwrap();
        let tail = changed.last_mut().expect("snapshot is not empty");
        *tail ^= 0x01;
        std::fs::write(&bak, &changed).unwrap();
        assert_eq!(
            std::fs::metadata(&bak).unwrap().len(),
            original_len,
            "the regression must isolate SHA binding rather than size mismatch"
        );

        assert!(latest_verified_snapshot(&primary).is_none());
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .expect("tamper rejection is not an operational error")
                .is_none()
        );
        assert_eq!(
            std::fs::read(&primary).unwrap(),
            primary_before,
            "rejected snapshot bytes must not disturb the live primary"
        );
    }

    #[test]
    fn metadata_from_a_different_path_is_not_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let mut meta = record_snapshot_metadata(&primary, 42).unwrap();
        meta.snapshot_path = dir
            .path()
            .join("some-other.sqlite3.bak")
            .to_string_lossy()
            .into_owned();
        std::fs::write(
            snapshot_meta_path(&primary),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();

        assert!(
            latest_verified_snapshot(&primary).is_none(),
            "metadata replayed from another path must not authorize this backup"
        );
    }

    #[test]
    fn unknown_metadata_schema_is_not_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let mut meta = record_snapshot_metadata(&primary, 42).unwrap();
        meta.schema = SNAPSHOT_METADATA_SCHEMA + 1;
        let meta_path = snapshot_meta_path(&primary);
        std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
        let before = std::fs::read(&meta_path).unwrap();

        assert!(latest_verified_snapshot(&primary).is_none());
        let error = record_snapshot_metadata(&primary, 43)
            .expect_err("future metadata authority must never be overwritten");
        assert!(error.to_string().contains("future authority"));
        assert_eq!(std::fs::read(&meta_path).unwrap(), before);
    }

    #[test]
    fn malformed_snapshot_hash_is_not_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let mut meta = record_snapshot_metadata(&primary, 42).unwrap();
        meta.snapshot_sha256 = "g".repeat(64);
        std::fs::write(
            snapshot_meta_path(&primary),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();

        assert!(
            latest_verified_snapshot(&primary).is_none(),
            "non-hex metadata must be rejected before it can authorize backup bytes"
        );
    }

    #[test]
    fn regular_metadata_sentinel_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        let sentinel = b"operator evidence, not snapshot metadata";
        std::fs::write(&meta_path, sentinel).unwrap();

        let error = record_snapshot_metadata(&primary, 42)
            .expect_err("unrecognized regular metadata must fail closed");

        assert!(error.to_string().contains("unrecognized regular file"));
        assert_eq!(std::fs::read(&meta_path).unwrap(), sentinel);
    }

    fn legacy_metadata_bytes(primary: &Path) -> Vec<u8> {
        let primary = normalized_snapshot_primary(primary).unwrap();
        serde_json::to_vec_pretty(&serde_json::json!({
            "created_us": 1_789_546_475_731_049_i64,
            "integrity_verified": true,
            "integrity_kind": "integrity_check",
            "schema_version": 1,
            "row_counts": {"agents": 21, "messages": 5257},
            "source_path": primary.to_str().unwrap(),
            "snapshot_path": snapshot_bak_path(&primary).to_str().unwrap(),
            "binary_version": "0.3.30"
        }))
        .unwrap()
    }

    fn preserved_legacy_paths(parent: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains(".meta.json.legacy-")
            })
            .collect()
    }

    #[test]
    fn legacy_metadata_is_preserved_before_fresh_verification_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let primary_before = std::fs::read(&primary).unwrap();
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        let legacy = legacy_metadata_bytes(&primary);
        std::fs::write(&meta_path, &legacy).unwrap();

        assert!(read_snapshot_metadata(&primary).is_none());
        assert!(latest_verified_snapshot(&primary).is_none());
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .unwrap()
                .is_none(),
            "legacy claims must never grant restore authority"
        );

        let fresh = record_snapshot_metadata(&primary, 42).expect("upgrade old metadata");
        assert_eq!(fresh.schema, SNAPSHOT_METADATA_SCHEMA);
        assert_eq!(fresh.created_us, 42);
        assert_eq!(fresh.row_counts.get("messages"), Some(&3));
        assert_eq!(fresh.row_counts.get("agents"), Some(&1));
        assert_eq!(fresh.snapshot_size_bytes, primary_before.len() as u64);
        assert_eq!(
            fresh.snapshot_sha256,
            hex::encode(Sha256::digest(&primary_before))
        );
        assert_eq!(latest_verified_snapshot(&primary), Some(fresh));
        assert_eq!(std::fs::read(&primary).unwrap(), primary_before);

        let preserved = preserved_legacy_paths(dir.path());
        assert_eq!(preserved.len(), 1);
        assert_eq!(std::fs::read(&preserved[0]).unwrap(), legacy);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&preserved[0])
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        record_snapshot_metadata(&primary, 43).expect("normal refresh after upgrade");
        assert_eq!(preserved_legacy_paths(dir.path()), preserved);
        assert_eq!(std::fs::read(&preserved[0]).unwrap(), legacy);
        assert_eq!(latest_verified_snapshot(&primary).unwrap().created_us, 43);
    }

    #[test]
    fn legacy_metadata_is_not_replaced_when_backup_verification_fails() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let meta_path = snapshot_meta_path(&primary);
        let legacy = legacy_metadata_bytes(&primary);
        std::fs::write(&meta_path, &legacy).unwrap();
        std::fs::write(snapshot_bak_path(&primary), b"not a SQLite database").unwrap();

        record_snapshot_metadata(&primary, 42).expect_err("invalid backup must fail");

        assert_eq!(std::fs::read(&meta_path).unwrap(), legacy);
        assert_eq!(preserved_legacy_paths(dir.path()).len(), 0);
        assert!(latest_verified_snapshot(&primary).is_none());
    }

    #[test]
    fn legacy_metadata_recognition_rejects_foreign_future_and_partial_records() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        let original: serde_json::Value =
            serde_json::from_slice(&legacy_metadata_bytes(&primary)).unwrap();
        let invalid_fields = [
            ("source_path", serde_json::json!("/foreign/storage.sqlite3")),
            (
                "snapshot_path",
                serde_json::json!("/foreign/storage.sqlite3.bak"),
            ),
            ("binary_version", serde_json::json!("999.0.0")),
            ("integrity_verified", serde_json::json!(false)),
            ("integrity_kind", serde_json::json!("quick_check")),
            ("schema_version", serde_json::json!(-1)),
            ("row_counts", serde_json::json!({"messages": -1})),
            ("created_us", serde_json::json!(0)),
            ("schema", serde_json::json!(SNAPSHOT_METADATA_SCHEMA)),
            ("snapshot_sha256", serde_json::json!("a".repeat(64))),
            ("operator_note", serde_json::json!("keep this evidence")),
        ];

        for (field, value) in invalid_fields {
            let mut invalid = original.clone();
            invalid[field] = value;
            let bytes = serde_json::to_vec_pretty(&invalid).unwrap();
            std::fs::write(&meta_path, &bytes).unwrap();

            let error = record_snapshot_metadata(&primary, 42).expect_err(field);

            assert!(
                error.to_string().contains("unrecognized regular file"),
                "{field}: {error}"
            );
            assert_eq!(std::fs::read(&meta_path).unwrap(), bytes, "{field}");
            assert!(preserved_legacy_paths(dir.path()).is_empty(), "{field}");
        }
    }

    #[test]
    fn legacy_metadata_from_every_unversioned_release_is_superseded() {
        // v0.3.13 through v0.3.30 wrote the same record. An upgrade from any of
        // them must not leave the sidecar blocking verified backups (GH#355).
        let versions = [
            ("0.3.13", true),
            ("0.3.29", true),
            ("0.3.30", true),
            ("0.3.12", false),
            ("0.3.31", false),
            ("0.3.013", false),
            ("0.3.29-rc.1", false),
            ("1.3.20", false),
        ];
        for (version, recognized) in versions {
            let dir = tempfile::tempdir().unwrap();
            let primary = dir.path().join("storage.sqlite3");
            make_restorable_mailbox_db(&primary);
            std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
            let meta_path = snapshot_meta_path(&primary);
            let mut record: serde_json::Value =
                serde_json::from_slice(&legacy_metadata_bytes(&primary)).unwrap();
            record["binary_version"] = serde_json::json!(version);
            let legacy = serde_json::to_vec_pretty(&record).unwrap();
            std::fs::write(&meta_path, &legacy).unwrap();

            let result = record_snapshot_metadata(&primary, 42);
            let preserved = preserved_legacy_paths(dir.path());
            if recognized {
                let fresh = result.unwrap_or_else(|error| panic!("{version}: {error}"));
                assert_eq!(fresh.schema, SNAPSHOT_METADATA_SCHEMA, "{version}");
                assert_eq!(preserved.len(), 1, "{version}");
                assert_eq!(std::fs::read(&preserved[0]).unwrap(), legacy, "{version}");
            } else {
                let error = result.expect_err(version);
                assert!(
                    error.to_string().contains("unrecognized regular file"),
                    "{version}: {error}"
                );
                assert_eq!(std::fs::read(&meta_path).unwrap(), legacy, "{version}");
                assert!(preserved.is_empty(), "{version}");
            }
        }
    }

    #[test]
    fn legacy_metadata_recorded_through_another_spelling_of_this_database_is_superseded() {
        // GH#355: v0.3.13-v0.3.30 recorded the configured database spelling,
        // not its canonical path. A record that names this same database
        // through an unnormalized absolute spelling must not block verified
        // backups forever; relative, foreign and inconsistent ones still must.
        let dir = tempfile::tempdir().unwrap();
        let canonical_dir = dir.path().canonicalize().unwrap();
        let primary = canonical_dir.join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_primary = other.path().canonicalize().unwrap().join("storage.sqlite3");
        make_restorable_mailbox_db(&other_primary);
        let meta_path = snapshot_meta_path(&primary);
        // Keep the `.` inside the parent: `Path::parent` trims a trailing one,
        // so this spelling survives into the record's own `.bak` spelling.
        // `Path` equality ignores `.` components, so compare the strings.
        // A Windows verbatim path does not interpret slash or dot components
        // like an ordinary configured path.
        let parent =
            mcp_agent_mail_core::disk::simplify_verbatim_path(canonical_dir.parent().unwrap());
        let spelled = PathBuf::from(format!(
            "{}/./{}/storage.sqlite3",
            parent.display(),
            canonical_dir.file_name().unwrap().to_str().unwrap()
        ));
        assert_ne!(spelled.to_str(), primary.to_str());
        assert_ne!(
            snapshot_bak_path(&spelled).to_str(),
            snapshot_bak_path(&primary).to_str()
        );
        let record = |source: &Path, snapshot: &Path| {
            let mut record: serde_json::Value =
                serde_json::from_slice(&legacy_metadata_bytes(&primary)).unwrap();
            record["source_path"] = serde_json::json!(source.to_str().unwrap());
            record["snapshot_path"] = serde_json::json!(snapshot.to_str().unwrap());
            serde_json::to_vec_pretty(&record).unwrap()
        };

        let unrecognized = [
            record(
                Path::new("./storage.sqlite3"),
                &snapshot_bak_path(Path::new("./storage.sqlite3")),
            ),
            record(&other_primary, &snapshot_bak_path(&other_primary)),
            record(&spelled, &snapshot_bak_path(&primary)),
            record(&spelled, &snapshot_bak_path(&other_primary)),
        ];
        for bytes in unrecognized {
            std::fs::write(&meta_path, &bytes).unwrap();
            assert!(matches!(
                snapshot_metadata_state(&primary).unwrap(),
                SnapshotMetadataState::Unrecognized(_)
            ));
            let error = record_snapshot_metadata(&primary, 42)
                .expect_err("a record for another or ambiguous path must fail closed");
            assert!(error.to_string().contains("unrecognized regular file"));
            assert_eq!(std::fs::read(&meta_path).unwrap(), bytes);
            assert_eq!(
                preserved_legacy_paths(&canonical_dir),
                Vec::<PathBuf>::new()
            );
        }

        let legacy = record(&spelled, &snapshot_bak_path(&spelled));
        std::fs::write(&meta_path, &legacy).unwrap();
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Legacy
        );
        let fresh = record_snapshot_metadata(&primary, 42).expect("supersede the old spelling");
        assert_eq!(fresh.source_path, primary.to_str().unwrap());
        assert_eq!(latest_verified_snapshot(&primary), Some(fresh));
        let preserved = preserved_legacy_paths(&canonical_dir);
        assert_eq!(preserved.len(), 1);
        assert_eq!(std::fs::read(&preserved[0]).unwrap(), legacy);
    }

    #[test]
    fn snapshot_metadata_state_matches_what_verified_publication_will_do() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Absent
        );

        std::fs::write(&meta_path, legacy_metadata_bytes(&primary)).unwrap();
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Legacy
        );

        record_snapshot_metadata(&primary, 42).unwrap();
        assert_eq!(
            snapshot_metadata_state(&primary).unwrap(),
            SnapshotMetadataState::Current
        );

        let mut foreign: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        foreign["source_path"] = serde_json::json!("/foreign/storage.sqlite3");
        std::fs::write(&meta_path, serde_json::to_vec(&foreign).unwrap()).unwrap();
        let SnapshotMetadataState::Unrecognized(reason) =
            snapshot_metadata_state(&primary).unwrap()
        else {
            panic!("a record for another database is not replaceable");
        };
        assert!(reason.contains("foreign or future authority"), "{reason}");
        assert!(!reason.starts_with("SQLite error"), "{reason}");

        let sentinel = b"operator evidence, not snapshot metadata";
        std::fs::write(&meta_path, sentinel).unwrap();
        let SnapshotMetadataState::Unrecognized(reason) =
            snapshot_metadata_state(&primary).unwrap()
        else {
            panic!("malformed metadata is not replaceable");
        };
        assert!(reason.contains("unrecognized regular file"), "{reason}");
        assert_eq!(std::fs::read(&meta_path).unwrap(), sentinel);
    }

    #[test]
    fn legacy_metadata_preservation_is_restart_safe_and_refuses_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        let legacy = legacy_metadata_bytes(&primary);
        std::fs::write(&meta_path, &legacy).unwrap();

        // Stand in for a crash after durable preservation but before publish.
        let preserved = preserve_legacy_snapshot_metadata(&meta_path, &legacy).unwrap();
        record_snapshot_metadata(&primary, 42).expect("retry after evidence preservation");
        assert_eq!(preserved_legacy_paths(dir.path()), vec![preserved.clone()]);
        assert_eq!(std::fs::read(&preserved).unwrap(), legacy);

        std::fs::write(&meta_path, &legacy).unwrap();
        let sentinel = b"operator evidence occupying the preserved name";
        std::fs::write(&preserved, sentinel).unwrap();
        let error = record_snapshot_metadata(&primary, 43)
            .expect_err("occupied evidence must not be overwritten");

        assert!(error.to_string().contains("occupied by different bytes"));
        assert_eq!(std::fs::read(&preserved).unwrap(), sentinel);
        assert_eq!(std::fs::read(&meta_path).unwrap(), legacy);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_metadata_evidence_symlink_is_not_followed() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta_path = snapshot_meta_path(&primary);
        let legacy = legacy_metadata_bytes(&primary);
        std::fs::write(&meta_path, &legacy).unwrap();
        let preserved = preserve_legacy_snapshot_metadata(&meta_path, &legacy).unwrap();
        let moved = dir.path().join("preserved-original-legacy.json");
        std::fs::rename(&preserved, &moved).unwrap();
        symlink(&moved, &preserved).unwrap();

        record_snapshot_metadata(&primary, 42).expect_err("symlink witness must fail closed");

        assert_eq!(std::fs::read(&meta_path).unwrap(), legacy);
        assert_eq!(std::fs::read(&moved).unwrap(), legacy);
        assert!(
            std::fs::symlink_metadata(&preserved)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn oversized_metadata_is_rejected_before_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        std::fs::write(
            snapshot_meta_path(&primary),
            vec![b' '; usize::try_from(MAX_SNAPSHOT_METADATA_BYTES + 1).unwrap()],
        )
        .unwrap();

        assert!(read_snapshot_metadata(&primary).is_none());
    }

    #[test]
    fn latest_verified_snapshot_none_when_unverified_or_missing_bak() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);

        // No metadata at all.
        assert!(latest_verified_snapshot(&primary).is_none());

        // Metadata present but bak file missing -> not a valid snapshot.
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta = record_snapshot_metadata(&primary, 1).unwrap();
        let relocated = dir.path().join("preserved-former-snapshot.sqlite3");
        std::fs::rename(snapshot_bak_path(&primary), &relocated).unwrap();
        assert!(
            latest_verified_snapshot(&primary).is_none(),
            "missing .bak means no restorable snapshot even with metadata: {meta:?}"
        );
        assert!(
            relocated.exists(),
            "the former snapshot remains inspectable"
        );
    }

    #[test]
    fn restore_from_verified_snapshot_recovers_corrupt_primary() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);

        // Capture a verified snapshot (copy primary -> .bak, record metadata).
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let meta = record_snapshot_metadata(&primary, 42).unwrap();
        assert_eq!(meta.row_counts.get("messages"), Some(&3));

        // Corrupt the primary: overwrite with garbage so it is no longer a DB.
        std::fs::write(&primary, b"this is not a sqlite database at all").unwrap();
        // Deliberately leave any SQLite sidecars in place. The unified
        // promotion boundary must quarantine the complete old generation;
        // the snapshot caller must not need to pre-clean live artifacts.

        // Restore from the verified snapshot.
        let used = restore_from_verified_snapshot(&primary, dir.path())
            .expect("restore should succeed")
            .expect("a verified snapshot should have been used");
        assert_eq!(used.created_us, 42);

        // The restored primary is healthy and has the snapshot's rows.
        let conn = crate::DbConn::open_file(primary.display().to_string()).unwrap();
        let rows = conn
            .query_sync("SELECT COUNT(*) AS n FROM messages", &[])
            .expect("query restored db");
        assert_eq!(rows[0].get_named::<i64>("n").unwrap(), 3);
    }

    #[test]
    fn restore_returns_none_without_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_db(&primary);
        // No snapshot recorded -> nothing to restore, caller falls back to archive.
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .expect("ok")
                .is_none(),
            "no verified snapshot => Ok(None), not an error"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_snapshot_is_neither_latest_nor_restorable() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let bak = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &bak).unwrap();
        let meta = record_snapshot_metadata(&primary, 42).unwrap();
        let relocated = dir.path().join("relocated-snapshot.sqlite3");
        std::fs::rename(&bak, &relocated).unwrap();
        symlink(&relocated, &bak).unwrap();

        assert!(
            latest_verified_snapshot(&primary).is_none(),
            "a symlink must not be labeled as the latest verified snapshot: {meta:?}"
        );
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .expect("symlink rejection is not an operational error")
                .is_none(),
            "a symlinked snapshot must never authorize restore"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_metadata_destination_is_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        std::fs::copy(&primary, snapshot_bak_path(&primary)).unwrap();
        let sentinel = dir.path().join("metadata-sentinel.json");
        std::fs::write(&sentinel, b"operator evidence").unwrap();
        symlink(&sentinel, snapshot_meta_path(&primary)).unwrap();

        let error = record_snapshot_metadata(&primary, 42)
            .expect_err("metadata publish must reject a symlink destination");
        assert!(error.to_string().contains("non-symlink"));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"operator evidence");
    }

    #[test]
    fn snapshot_with_committed_wal_state_is_not_restored_as_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("storage.sqlite3");
        make_restorable_mailbox_db(&primary);
        let bak = snapshot_bak_path(&primary);
        std::fs::copy(&primary, &bak).unwrap();
        record_snapshot_metadata(&primary, 42).unwrap();

        let snapshot_writer = crate::CanonicalDbConn::open_file(
            bak.to_str().expect("temporary path should be valid UTF-8"),
        )
        .unwrap();
        snapshot_writer
            .execute_raw("PRAGMA journal_mode = WAL")
            .unwrap();
        snapshot_writer
            .execute_raw(
                "INSERT INTO messages
                    (id, project_id, sender_id, subject, body_md, importance,
                     ack_required, created_ts, recipients_json, attachments)
                 VALUES
                    (99, 1, 1, 'wal-only', 'wal-only', 'normal', 0, 99, '{}', '[]')",
            )
            .unwrap();
        let wal = crate::pool::sqlite_path_with_suffix(&bak, "-wal");
        assert!(
            std::fs::metadata(&wal).is_ok_and(|metadata| metadata.len() > 32),
            "fixture must keep committed state in an adjacent WAL"
        );
        assert!(
            latest_verified_snapshot(&primary).is_none(),
            "metadata must stop labeling a multi-file snapshot generation as verified and restorable"
        );

        std::fs::write(&primary, b"corrupt live generation").unwrap();
        assert!(
            restore_from_verified_snapshot(&primary, dir.path())
                .expect("family rejection is not an operational error")
                .is_none(),
            "a snapshot family must not be truncated to its main file"
        );
        assert_eq!(
            std::fs::read(&primary).unwrap(),
            b"corrupt live generation",
            "rejected snapshot family must not disturb the live primary"
        );
        drop(snapshot_writer);
    }
}
