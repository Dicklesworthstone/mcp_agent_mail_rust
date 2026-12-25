//! Message-ID floor recovery (mcp_agent_mail#160).
//!
//! When automatic recovery fails to atomically promote a reconstructed
//! candidate database, the live SQLite can keep serving traffic from a
//! state where its `MAX(id)` is below `archive_latest_message_id`. New
//! INSERTs then re-use IDs that the archive already considers canonical,
//! producing the duplicate-canonical-file failure mode reported on the
//! original issue ("raw canonical files=3866 (duplicate files=56 across
//! 30 message id(s))").
//!
//! This module gives the pool warmup a belt-and-suspenders fix: on every
//! connection-pool open, scan the archive for the maximum message id,
//! compare it to the database's `MAX(id)` and `sqlite_sequence` row, and
//! advance `sqlite_sequence['messages'].seq` to the floor if the database
//! is behind. The next INSERT will then receive `floor + 1`, which is
//! guaranteed to be larger than anything in the archive.
//!
//! Safe to call on every startup — when the DB is already at or ahead of
//! the archive it's a no-op.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use asupersync::runtime::JoinError;
use asupersync::sync::{LockError, Mutex as AsyncMutex, OnceCell, OwnedMutexGuard};
use asupersync::{CancelReason, Cx, Outcome, PanicPayload};
use mcp_agent_mail_core::lock_order::{LockLevel, ObservedLock, ObservedLockGuard};
use sqlmodel_core::Value;
use sqlmodel_sqlite::SqliteConnection;

use crate::error::{DbError, DbResult};

/// Maximum prefix read from any canonical message while locating its JSON
/// frontmatter. Message bodies can be arbitrarily large and are irrelevant to
/// id allocation, so a file whose closing frontmatter marker is not within
/// this bound counts as damaged.
const MAX_FRONTMATTER_PREFIX_BYTES: u64 = 256 * 1024;

/// Intact message files this process has read, by device and inode.
///
/// The start, every pool, the integrity guard, the first message and each
/// health check go through the whole archive. Whenever 200,000 small files had
/// left the page cache, reading them again took 40 seconds, longer than a
/// request may last: first messages and health checks timed out (br-h54a3). A
/// file whose inode, length and change time are the same still holds the id it
/// held, so it is not read again.
static KNOWN_MESSAGE_FILES: LazyLock<Mutex<HashMap<(u64, u64), KnownMessageFile>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Bounds [`KNOWN_MESSAGE_FILES`] to about 45 MB. Files beyond it are read by
/// every walk.
const KNOWN_MESSAGE_FILES_KEPT: usize = 900_000;

/// Coarser than the change times of the filesystems an archive may live on. A
/// file changed less than this before it was read can change again without
/// showing it, so it is not remembered.
const UNSETTLED_FILE_US: i64 = 2_000_000;

#[derive(Clone, Copy)]
struct KnownMessageFile {
    len: u64,
    changed_ns: i64,
    id: i64,
}

/// One state of one regular file.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileVersion {
    file: (u64, u64),
    len: u64,
    changed_ns: i64,
}

impl FileVersion {
    #[cfg(unix)]
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let changed_ns = metadata
            .ctime()
            .checked_mul(1_000_000_000)?
            .checked_add(metadata.ctime_nsec())?;
        metadata.is_file().then(|| Self {
            file: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            changed_ns,
        })
    }

    /// Without a change time a rewritten file cannot be told apart.
    #[cfg(not(unix))]
    const fn of(_metadata: &std::fs::Metadata) -> Option<Self> {
        None
    }

    fn known_id(self) -> Option<i64> {
        let known = KNOWN_MESSAGE_FILES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.file)
            .copied()?;
        (known.len == self.len && known.changed_ns == self.changed_ns).then_some(known.id)
    }

    /// `read_at_us` is the time just before the file was read.
    fn remember(self, id: i64, read_at_us: i64) {
        if self.changed_ns / 1_000 + UNSETTLED_FILE_US >= read_at_us {
            return;
        }
        let mut known = KNOWN_MESSAGE_FILES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if known.len() < KNOWN_MESSAGE_FILES_KEPT || known.contains_key(&self.file) {
            known.insert(
                self.file,
                KnownMessageFile {
                    len: self.len,
                    changed_ns: self.changed_ns,
                    id,
                },
            );
        }
    }
}

/// Whether some version of this file, given by device and inode, has been read.
/// Only good for deciding what to load ahead.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn has_read_file(file: (u64, u64)) -> bool {
    KNOWN_MESSAGE_FILES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&file)
}

/// The id in an intact message file of at most `max_len` bytes, without reading
/// a file again that has not changed. `None` proves nothing about the file: the
/// caller has to look at it.
pub(crate) fn intact_message_id(path: &Path, max_len: u64) -> Option<i64> {
    let listed = FileVersion::of(&std::fs::symlink_metadata(path).ok()?)?;
    if listed.len > max_len {
        return None;
    }
    if let Some(id) = listed.known_id() {
        return Some(id);
    }
    let read_at_us = crate::now_micros_raw();
    let file = mcp_agent_mail_core::disk::open_regular_file_no_follow(path).ok()?;
    let id = read_message_id_from_frontmatter(path, &file).ok()?.ok()?;
    if FileVersion::of(&file.metadata().ok()?)? != listed {
        return None;
    }
    listed.remember(id, read_at_us);
    Some(id)
}

/// Scan the archive at `storage_root` for the maximum message id found
/// in any canonical message file. Returns `Ok(None)` when no archive exists
/// or no canonical files are present.
///
/// The walk is bounded by the archive layout: only
/// `projects/*/messages/YYYY/MM/*.md` files are read, and only their
/// JSON frontmatter is parsed (not the body). This is deliberately
/// the same shape `archive_anomaly::collect_project_canonical_messages`
/// uses so the two scanners agree on what counts as "in the archive".
///
/// A file with damaged contents counts with the id in its name, see
/// [`message_id_in_file_name`].
///
/// # Errors
///
/// Returns an error for every directory-walk or file-read failure in the
/// canonical archive layout, and for a damaged file whose name carries no id.
/// An incomplete scan is never safe to publish as an authoritative zero floor.
pub fn max_message_id_in_archive(storage_root: &Path) -> DbResult<Option<i64>> {
    #[cfg(unix)]
    let result = scan_until_settled(storage_root, &mut |_, _| {});
    #[cfg(not(unix))]
    let result = scan_archive_by_path(storage_root);
    remember_scan_refusal(storage_root, &result);
    result
}

/// Read the message files that the next walk of this archive will need, and
/// remember them in [`KNOWN_MESSAGE_FILES`].
///
/// For a start that has something else to do first. This walk answers nothing
/// and records no refusal: the one that counts still visits every entry, and
/// reads each file that has changed or that this one did not reach.
pub fn read_message_files_ahead(storage_root: &Path) {
    #[cfg(unix)]
    let _ = descriptor_scan::scan(storage_root, &mut |_, _| {});
    // Files are only remembered where a rewritten one can be told apart.
    #[cfg(not(unix))]
    let _ = storage_root;
}

/// Why the last scan of an archive was refused, by resolved storage root.
static SCAN_REFUSALS: LazyLock<Mutex<BTreeMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn remember_scan_refusal<T>(storage_root: &Path, result: &DbResult<T>) {
    let root = storage_root
        .canonicalize()
        .unwrap_or_else(|_| storage_root.to_path_buf());
    let mut refusals = SCAN_REFUSALS.lock().unwrap_or_else(PoisonError::into_inner);
    match result {
        Ok(_) => refusals.remove(&root),
        Err(error) => refusals.insert(root, error.to_string()),
    };
}

/// Why this process cannot tell which message ids the archive already holds.
/// Until a later scan succeeds, every new message is refused.
#[must_use]
pub fn archive_scan_refusal(storage_root: &Path) -> Option<String> {
    let refusals = SCAN_REFUSALS.lock().unwrap_or_else(PoisonError::into_inner);
    if refusals.is_empty() {
        return None;
    }
    let root = storage_root
        .canonicalize()
        .unwrap_or_else(|_| storage_root.to_path_buf());
    refusals.get(&root).cloned()
}

/// Complete scans tried before a concurrent append fails the seed.
#[cfg(unix)]
const ARCHIVE_SCAN_ATTEMPTS: u32 = 3;
#[cfg(unix)]
const ARCHIVE_CONTENTS_CHANGED: &str = "archive contents changed during scan";

/// Rescan when an append landed in a directory mid-scan, which happens when
/// the first send after startup races write-behind archive writes. A
/// rejected scan omitted nothing (it failed instead), and a later one that
/// sees a stable archive is complete. Directory swaps and every other error
/// still fail on the first attempt.
#[cfg(unix)]
fn scan_until_settled(
    storage_root: &Path,
    hook: &mut impl FnMut(&Path, descriptor_scan::Phase),
) -> DbResult<Option<i64>> {
    retry_on_archive_append(|| descriptor_scan::scan(storage_root, hook))
}

#[cfg(unix)]
fn retry_on_archive_append<T>(mut scan: impl FnMut() -> DbResult<T>) -> DbResult<T> {
    let mut attempt = 1;
    loop {
        match scan() {
            Err(DbError::Internal(message))
                if attempt < ARCHIVE_SCAN_ATTEMPTS
                    && message.contains(ARCHIVE_CONTENTS_CHANGED) =>
            {
                tracing::debug!(
                    attempt,
                    "message id archive scan saw a concurrent append; rescanning"
                );
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Collect drift evidence during the strict floor walk. The floor always comes
/// from the descriptor scan, never the more permissive drift parser. In
/// particular a file larger than the reconstruction cap still reserves its ID
/// but cannot contribute to a recovery decision.
#[cfg(unix)]
pub(crate) fn scan_startup_archive(
    storage_root: &Path,
) -> DbResult<(crate::reconstruct::ArchiveMessageInventory, Option<i64>)> {
    let result = scan_startup_archive_with_hook(storage_root, &mut |_, _| {});
    remember_scan_refusal(storage_root, &result);
    result
}

#[cfg(unix)]
fn scan_startup_archive_with_hook(
    storage_root: &Path,
    hook: &mut impl FnMut(&Path, descriptor_scan::Phase),
) -> DbResult<(crate::reconstruct::ArchiveMessageInventory, Option<i64>)> {
    use crate::reconstruct::{ArchiveMessageInventory, MAX_ARCHIVE_ARTIFACT_BYTES};
    use descriptor_scan::Phase;

    retry_on_archive_append(|| {
        // An unsuccessful attempt must leave no counts, IDs or project
        // identities behind, even if it failed on the last directory.
        let mut inventory = ArchiveMessageInventory::default();
        let mut seen = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        let floor = descriptor_scan::scan(storage_root, &mut |path, phase| {
            hook(path, phase);
            match phase {
                Phase::Project => inventory.record_project(path),
                Phase::Message { id, bytes } if bytes <= MAX_ARCHIVE_ARTIFACT_BYTES => {
                    inventory.canonical_message_files += 1;
                    inventory.record_message_id(id, &mut seen, &mut duplicates);
                }
                Phase::Message { .. } | Phase::DamagedMessage => {
                    inventory.record_message_file(path, &mut seen, &mut duplicates);
                }
                Phase::Classified | Phase::Opened | Phase::Scanned => {}
            }
        })?;
        Ok((inventory, floor))
    })
}

/// Keep every open relative to a retained directory. Generation checks reject
/// replacement during acquisition and changes while reading each directory or
/// file. This is not a transaction snapshot of concurrent archive appends:
/// completed branches are released. Descriptor use depends on path depth, not
/// the number of archived messages.
/// Only projects below the storage root and messages below each project
/// contribute to the floor. Keep each fixed child bound until its parent
/// completes; SQLite sidecars and reservation/profile/lock traffic do not
/// change canonical history.
#[cfg(unix)]
mod descriptor_scan {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Component;

    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};

    use super::{
        DbResult, FileVersion, Path, PathBuf, archive_scan_error, message_id_in_archive_file,
        note_damaged_message_file,
    };

    const READ_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC);
    // Ancestors and project directories need search permission, not listing
    // permission. Acquire readable handles only for actual enumeration.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const DIRECTORY_FLAGS: OFlags = OFlags::PATH
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const DIRECTORY_FLAGS: OFlags = READ_FLAGS.union(OFlags::DIRECTORY);

    const LOAD_AHEAD_FILES: usize = 64;

    /// A name in an enumerated directory, with its inode if it is a regular file.
    type ListedName = (OsString, Option<u64>);

    /// Have the kernel start loading the message files that are read next.
    /// 200,000 of them took 40 seconds from disk one after the other, and 5
    /// this way. What is read and checked stays the same.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn load_ahead(directory: &Opened, names: &[ListedName]) {
        use std::os::unix::fs::MetadataExt as _;

        const BYTES: Option<std::num::NonZeroU64> = std::num::NonZeroU64::new(64 * 1024);

        let Ok(device) = directory.file.metadata().map(|metadata| metadata.dev()) else {
            return;
        };
        for (name, inode) in names {
            if inode.is_none_or(|inode| super::has_read_file((device, inode))) {
                continue;
            }
            if let Ok(file) = rustix::fs::openat(&directory.file, name, READ_FLAGS, Mode::empty()) {
                // Only a hint: the read below works without it.
                let _ = rustix::fs::fadvise(&file, 0, BYTES, rustix::fs::Advice::WillNeed);
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const fn load_ahead(_directory: &Opened, _names: &[ListedName]) {}

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Phase {
        Classified,
        Opened,
        Scanned,
        Project,
        Message { id: i64, bytes: u64 },
        DamagedMessage,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Level {
        Root,
        Projects,
        Project,
        Messages,
        Year,
        Month,
    }

    struct Opened {
        file: File,
        path: PathBuf,
        stat: Stat,
    }

    fn same_object(left: &Stat, right: &Stat) -> bool {
        left.st_dev == right.st_dev
            && left.st_ino == right.st_ino
            && FileType::from_raw_mode(left.st_mode) == FileType::from_raw_mode(right.st_mode)
    }

    fn same_generation(left: &Stat, right: &Stat) -> bool {
        same_object(left, right)
            && left.st_size == right.st_size
            && left.st_mtime == right.st_mtime
            && left.st_mtime_nsec == right.st_mtime_nsec
            && left.st_ctime == right.st_ctime
            && left.st_ctime_nsec == right.st_ctime_nsec
    }

    /// What a classified entry must still match once it is opened.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OpenCheck {
        /// Enumerated archive directories and canonical files:
        /// changes to their contents refuse the scan.
        Generation,
        /// Unlisted ancestors, storage root or a project whose fixed child is
        /// independently retained: unrelated siblings cannot change the floor.
        /// Swaps still refuse; this is never used for enumerated directories.
        Identity,
    }

    fn stat_opened(file: &File, path: &Path) -> DbResult<Stat> {
        rustix::fs::fstat(file)
            .map_err(|error| archive_scan_error(path, "inspect retained archive authority", error))
    }

    fn validate_entry(parent: &Opened, name: &OsStr, child: &Opened) -> DbResult<()> {
        let current = rustix::fs::statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| archive_scan_error(&child.path, "revalidate archive entry", error))?;
        if !same_object(&child.stat, &current) {
            return Err(archive_scan_error(
                &child.path,
                "revalidate archive entry",
                "archive identity changed during scan",
            ));
        }
        Ok(())
    }

    fn validate_generation(opened: &Opened) -> DbResult<()> {
        if !same_generation(&opened.stat, &stat_opened(&opened.file, &opened.path)?) {
            return Err(archive_scan_error(
                &opened.path,
                "revalidate archive generation",
                "archive contents changed during scan; retry with a stable archive",
            ));
        }
        Ok(())
    }

    fn open_child(
        parent: &Opened,
        name: &OsStr,
        kind: FileType,
        optional: bool,
        skip_non_directory: bool,
        check: OpenCheck,
        hook: &mut impl FnMut(&Path, Phase),
    ) -> DbResult<Option<Opened>> {
        let path = parent.path.join(name);
        let before = match rustix::fs::statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(error) if optional && error == rustix::io::Errno::NOENT => {
                hook(&path, Phase::Classified);
                // A missing root/projects/messages is ordinary, but a newly
                // appeared directory cannot be cached as an empty archive.
                if !matches!(
                    rustix::fs::statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW),
                    Err(error) if error == rustix::io::Errno::NOENT
                ) {
                    return Err(archive_scan_error(
                        &path,
                        "revalidate absent archive directory",
                        "archive entry appeared during scan",
                    ));
                }
                return Ok(None);
            }
            Err(error) => return Err(archive_scan_error(&path, "classify archive entry", error)),
        };
        let actual_kind = FileType::from_raw_mode(before.st_mode);
        if actual_kind == FileType::Symlink {
            return Err(archive_scan_error(
                &path,
                "classify canonical archive entry",
                "symlinks are not authoritative archive entries",
            ));
        }
        if actual_kind != kind {
            if skip_non_directory {
                return Ok(None);
            }
            return Err(archive_scan_error(
                &path,
                "classify canonical archive entry",
                if kind == FileType::Directory {
                    "expected a directory"
                } else {
                    "expected a regular file"
                },
            ));
        }
        hook(&path, Phase::Classified);
        let flags = if kind == FileType::Directory {
            DIRECTORY_FLAGS
        } else {
            READ_FLAGS
        };
        let file = File::from(
            rustix::fs::openat(&parent.file, name, flags, Mode::empty()).map_err(|error| {
                archive_scan_error(&path, "open archive entry without following", error)
            })?,
        );
        let stat = stat_opened(&file, &path)?;
        let unchanged = match check {
            OpenCheck::Generation => same_generation(&before, &stat),
            OpenCheck::Identity => same_object(&before, &stat),
        };
        if !unchanged {
            return Err(archive_scan_error(
                &path,
                "acquire archive authority",
                "archive entry changed between classification and open",
            ));
        }
        hook(&path, Phase::Opened);
        Ok(Some(Opened { file, path, stat }))
    }

    fn scan_child(
        parent: &Opened,
        name: &OsStr,
        level: Level,
        hook: &mut impl FnMut(&Path, Phase),
    ) -> DbResult<Option<i64>> {
        let is_message = level == Level::Month;
        let Some(child) = open_child(
            parent,
            name,
            if is_message {
                FileType::RegularFile
            } else {
                FileType::Directory
            },
            matches!(level, Level::Root | Level::Project),
            level == Level::Projects,
            if level == Level::Projects {
                OpenCheck::Identity
            } else {
                OpenCheck::Generation
            },
            hook,
        )?
        else {
            return Ok(None);
        };
        let result = if is_message {
            let version = child
                .file
                .metadata()
                .ok()
                .and_then(|metadata| FileVersion::of(&metadata));
            let read_at_us = crate::now_micros_raw();
            let (id, damage) = match version.and_then(FileVersion::known_id) {
                Some(id) => (id, None),
                None => message_id_in_archive_file(&child.path, &child.file)?,
            };
            hook(&child.path, Phase::Scanned);
            validate_generation(&child)?;
            if let Some(damage) = damage {
                note_damaged_message_file(&child.path, &damage);
                hook(&child.path, Phase::DamagedMessage);
            } else {
                if let Some(version) = version {
                    version.remember(id, read_at_us);
                }
                let bytes = u64::try_from(child.stat.st_size).unwrap_or(u64::MAX);
                hook(&child.path, Phase::Message { id, bytes });
            }
            Some(id)
        } else {
            if level == Level::Projects {
                hook(&child.path, Phase::Project);
            }
            let next = match level {
                Level::Root => Level::Projects,
                Level::Projects => Level::Project,
                Level::Project => Level::Messages,
                Level::Messages => Level::Year,
                Level::Year | Level::Month => Level::Month,
            };
            scan_directory(&child, next, hook)?
        };
        validate_entry(parent, name, &child)?;
        Ok(result)
    }

    // Membership here is one fixed child, not the set of directory entries.
    // Keep its descriptor (or proven absence) through the parent's final seam,
    // including a fresh generation check after traversal. A sidecar or lock
    // rename is irrelevant; a replaced/created canonical child is never ignored.
    fn scan_fixed_child(
        parent: &Opened,
        name: &OsStr,
        child_level: Level,
        hook: &mut impl FnMut(&Path, Phase),
    ) -> DbResult<Option<i64>> {
        let child = open_child(
            parent,
            name,
            FileType::Directory,
            true,
            false,
            OpenCheck::Generation,
            hook,
        )?;
        let result = match &child {
            Some(directory) => scan_directory(directory, child_level, hook)?,
            None => None,
        };
        hook(&parent.path, Phase::Scanned);
        match child {
            Some(directory) => {
                validate_entry(parent, name, &directory)?;
                validate_generation(&directory)?;
            }
            None => {
                if !matches!(
                    rustix::fs::statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW),
                    Err(error) if error == rustix::io::Errno::NOENT
                ) {
                    return Err(archive_scan_error(
                        &parent.path.join(name),
                        "revalidate absent archive directory",
                        "archive entry appeared during scan",
                    ));
                }
            }
        }
        Ok(result)
    }

    fn scan_directory(
        directory: &Opened,
        level: Level,
        hook: &mut impl FnMut(&Path, Phase),
    ) -> DbResult<Option<i64>> {
        let result = match level {
            Level::Root => {
                return scan_fixed_child(directory, OsStr::new("projects"), Level::Projects, hook);
            }
            Level::Project => {
                return scan_fixed_child(directory, OsStr::new("messages"), Level::Messages, hook);
            }
            _ => {
                let readable = rustix::fs::openat(
                    &directory.file,
                    ".",
                    READ_FLAGS | OFlags::DIRECTORY,
                    Mode::empty(),
                )
                .map_err(|error| {
                    archive_scan_error(
                        &directory.path,
                        "open retained directory for reading",
                        error,
                    )
                })?;
                let entries = Dir::new(readable).map_err(|error| {
                    archive_scan_error(&directory.path, "read retained directory", error)
                })?;
                let mut names = Vec::<ListedName>::new();
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        archive_scan_error(&directory.path, "walk retained directory", error)
                    })?;
                    let name = OsStr::from_bytes(entry.file_name().to_bytes());
                    if name == "." || name == ".." {
                        continue;
                    }
                    let valid = match level {
                        Level::Messages => {
                            name.as_bytes().len() == 4
                                && name.as_bytes().iter().all(u8::is_ascii_digit)
                        }
                        Level::Year => {
                            name.as_bytes().len() == 2
                                && name.as_bytes().iter().all(u8::is_ascii_digit)
                        }
                        Level::Month => Path::new(name).extension() == Some(OsStr::new("md")),
                        _ => true,
                    };
                    if valid {
                        let regular = entry.file_type() == FileType::RegularFile;
                        names.push((name.to_os_string(), regular.then(|| entry.ino())));
                    }
                }
                let mut max_id = None;
                for batch in names.chunks(LOAD_AHEAD_FILES) {
                    if level == Level::Month {
                        load_ahead(directory, batch);
                    }
                    for (name, _) in batch {
                        max_id = max_id.max(scan_child(directory, name, level, hook)?);
                    }
                }
                max_id
            }
        };
        hook(&directory.path, Phase::Scanned);
        validate_generation(directory)?;
        Ok(result)
    }

    pub(super) fn scan(
        storage_root: &Path,
        hook: &mut impl FnMut(&Path, Phase),
    ) -> DbResult<Option<i64>> {
        let absolute = if storage_root.is_absolute() {
            storage_root.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| {
                    archive_scan_error(storage_root, "resolve archive location", error)
                })?
                .join(storage_root)
        };
        // Preserve the narrowly trusted macOS system aliases without following
        // any caller-controlled ancestor during the descriptor walk itself.
        #[cfg(target_os = "macos")]
        let absolute = {
            let mut checked = absolute.clone();
            for (alias, target) in [
                ("/var", "/private/var"),
                ("/tmp", "/private/tmp"),
                ("/etc", "/private/etc"),
            ] {
                let alias = Path::new(alias);
                if let Ok(tail) = absolute.strip_prefix(alias)
                    && mcp_agent_mail_core::disk::is_trusted_system_directory_alias(alias)
                {
                    checked = Path::new(target).join(tail);
                    break;
                }
            }
            checked
        };
        let file = File::from(
            rustix::fs::open("/", DIRECTORY_FLAGS, Mode::empty()).map_err(|error| {
                archive_scan_error(Path::new("/"), "open filesystem root", error)
            })?,
        );
        let stat = stat_opened(&file, Path::new("/"))?;
        let mut ancestors = vec![Opened {
            file,
            path: PathBuf::from("/"),
            stat,
        }];
        let mut missing = false;
        for component in absolute.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => name,
                Component::ParentDir => OsStr::new(".."),
                Component::Prefix(_) => unreachable!("Unix paths have no prefix components"),
            };
            // These directories are searched, never enumerated. The storage
            // root's fixed projects child has its own retained generation.
            let parent = &ancestors[ancestors.len() - 1];
            let Some(child) = open_child(
                parent,
                name,
                FileType::Directory,
                true,
                false,
                OpenCheck::Identity,
                hook,
            )?
            else {
                validate_generation(parent)?;
                missing = true;
                break;
            };
            ancestors.push(child);
        }
        let result = if missing {
            None
        } else {
            scan_directory(&ancestors[ancestors.len() - 1], Level::Root, hook)?
        };
        // Revalidate against the retained parents, never a freshly resolved
        // pathname. Changes outside the archive need identity checks only:
        // unrelated activity in /tmp must not invalidate an otherwise stable scan.
        for pair in ancestors.windows(2) {
            let name = pair[1].path.strip_prefix(&pair[0].path).map_err(|error| {
                archive_scan_error(&pair[1].path, "revalidate archive ancestor", error)
            })?;
            validate_entry(&pair[0], name.as_os_str(), &pair[1])?;
        }
        Ok(result)
    }
}

#[cfg(not(unix))]
fn scan_archive_by_path(storage_root: &Path) -> DbResult<Option<i64>> {
    let projects_dir = storage_root.join("projects");
    let Some(entries) = read_optional_dir(&projects_dir)? else {
        return Ok(None);
    };
    let mut max_id: Option<i64> = None;
    for entry in entries {
        let entry = entry.map_err(|error| archive_scan_error(&projects_dir, "walk", error))?;
        let ft = entry
            .file_type()
            .map_err(|error| archive_scan_error(&entry.path(), "read file type", error))?;
        if ft.is_symlink() {
            return Err(archive_scan_error(
                &entry.path(),
                "walk canonical project",
                "symlinks are not authoritative archive directories",
            ));
        }
        if !ft.is_dir() {
            continue;
        }
        let messages = entry.path().join("messages");
        if let Some(candidate) = scan_messages_dir_max_id(&messages)? {
            max_id = Some(match max_id {
                Some(current) => current.max(candidate),
                None => candidate,
            });
        }
    }
    Ok(max_id)
}

#[cfg(not(unix))]
fn read_optional_dir(path: &Path) -> DbResult<Option<std::fs::ReadDir>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(archive_scan_error(path, "read metadata", error)),
    };
    if metadata.file_type().is_symlink() {
        return Err(archive_scan_error(
            path,
            "walk canonical archive directory",
            "symlinks are not authoritative archive directories",
        ));
    }
    if !metadata.is_dir() {
        return Err(archive_scan_error(
            path,
            "walk canonical archive directory",
            "expected a directory",
        ));
    }
    std::fs::read_dir(path)
        .map(Some)
        .map_err(|error| archive_scan_error(path, "read directory", error))
}

fn archive_scan_error(path: &Path, operation: &str, error: impl std::fmt::Display) -> DbError {
    DbError::Internal(format!(
        "message id archive scan: {operation} {}: {error}",
        path.display()
    ))
}

#[cfg(not(unix))]
fn scan_messages_dir_max_id(dir: &Path) -> DbResult<Option<i64>> {
    let mut max_id: Option<i64> = None;
    let Some(years) = read_optional_dir(dir)? else {
        return Ok(None);
    };
    for year in years {
        let year = year.map_err(|error| archive_scan_error(dir, "walk", error))?;
        let Some(year_name) = year
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if year_name.len() != 4 || !year_name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let ft = year
            .file_type()
            .map_err(|error| archive_scan_error(&year.path(), "read file type", error))?;
        if ft.is_symlink() {
            return Err(archive_scan_error(
                &year.path(),
                "walk canonical message year",
                "symlinks are not authoritative archive directories",
            ));
        }
        if !ft.is_dir() {
            return Err(archive_scan_error(
                &year.path(),
                "walk canonical message year",
                "expected a directory",
            ));
        }
        let year_path = year.path();
        let months = std::fs::read_dir(&year_path)
            .map_err(|error| archive_scan_error(&year_path, "read directory", error))?;
        for month in months {
            let month = month.map_err(|error| archive_scan_error(&year_path, "walk", error))?;
            let Some(month_name) = month
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if month_name.len() != 2 || !month_name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let mft = month
                .file_type()
                .map_err(|error| archive_scan_error(&month.path(), "read file type", error))?;
            if mft.is_symlink() {
                return Err(archive_scan_error(
                    &month.path(),
                    "walk canonical message month",
                    "symlinks are not authoritative archive directories",
                ));
            }
            if !mft.is_dir() {
                return Err(archive_scan_error(
                    &month.path(),
                    "walk canonical message month",
                    "expected a directory",
                ));
            }
            let month_path = month.path();
            let files = std::fs::read_dir(&month_path)
                .map_err(|error| archive_scan_error(&month_path, "read directory", error))?;
            for file in files {
                let file = file.map_err(|error| archive_scan_error(&month_path, "walk", error))?;
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                let fft = file
                    .file_type()
                    .map_err(|error| archive_scan_error(&path, "read file type", error))?;
                if fft.is_symlink() {
                    return Err(archive_scan_error(
                        &path,
                        "walk canonical message file",
                        "symlinks are not authoritative archive files",
                    ));
                }
                if !fft.is_file() {
                    return Err(archive_scan_error(
                        &path,
                        "walk canonical message file",
                        "expected a regular file",
                    ));
                }
                let opened = mcp_agent_mail_core::disk::open_regular_file_no_follow(&path)
                    .map_err(|error| {
                        archive_scan_error(&path, "open canonical message without following", error)
                    })?;
                let (id, damage) = message_id_in_archive_file(&path, &opened)?;
                if let Some(damage) = damage {
                    note_damaged_message_file(&path, &damage);
                }
                max_id = Some(match max_id {
                    Some(current) => current.max(id),
                    None => id,
                });
            }
        }
    }
    Ok(max_id)
}

/// The id in a canonical message file name, `{created}__{subject}__{id}.md`.
///
/// Every writer puts the envelope's id there, so the name still tells which id
/// the archive holds when the contents are cut short. Any other name says
/// nothing about the id.
#[must_use]
pub fn message_id_in_file_name(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let (rest, id) = name.strip_suffix(".md")?.rsplit_once("__")?;
    let (created, subject) = rest.split_once("__")?;
    chrono::NaiveDateTime::parse_from_str(created, "%Y-%m-%dT%H-%M-%SZ").ok()?;
    if subject.is_empty() || id.starts_with('0') || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// Paths kept in [`DAMAGED_MESSAGE_FILES`]. One is enough to turn the health
/// report yellow; the rest only make its count exact.
const DAMAGED_MESSAGE_FILES_KEPT: usize = 256;

/// Damaged message files met by this process.
static DAMAGED_MESSAGE_FILES: LazyLock<Mutex<BTreeSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

/// Remember, for the health report, a canonical message file whose contents
/// cannot be parsed and which counts with the id in its name.
pub fn note_damaged_message_file(path: &Path, damage: &impl std::fmt::Display) {
    let first = {
        let mut files = DAMAGED_MESSAGE_FILES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        files.len() < DAMAGED_MESSAGE_FILES_KEPT && files.insert(path.to_path_buf())
    };
    if first {
        tracing::warn!(
            path = %path.display(),
            damage = %damage,
            "a message file in the archive is damaged; its id stays reserved and mail continues"
        );
    }
}

/// The noted files below `storage_root` that are still damaged. A file that
/// was put back or removed is forgotten here.
#[must_use]
pub fn damaged_message_files(storage_root: &Path) -> Vec<PathBuf> {
    let noted = DAMAGED_MESSAGE_FILES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if noted.is_empty() {
        return Vec::new();
    }
    let resolved = storage_root.canonicalize();
    let (damaged, healed): (Vec<_>, Vec<_>) = noted
        .into_iter()
        .filter(|path| {
            path.starts_with(storage_root)
                || resolved.as_ref().is_ok_and(|root| path.starts_with(root))
        })
        .partition(|path| {
            std::fs::symlink_metadata(path).is_ok()
                && extract_message_id_from_frontmatter(path).is_err()
        });
    if !healed.is_empty() {
        let mut files = DAMAGED_MESSAGE_FILES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for path in healed {
            files.remove(&path);
        }
    }
    damaged
}

fn extract_message_id_from_frontmatter(path: &Path) -> DbResult<i64> {
    let file = mcp_agent_mail_core::disk::open_regular_file_no_follow(path).map_err(|error| {
        archive_scan_error(path, "open canonical message without following", error)
    })?;
    read_message_id_from_frontmatter(path, &file)?
}

/// The id a canonical message file holds, plus the damage when only its name
/// still tells. Refusing the scan instead would stop mail in every project
/// because of one file.
fn message_id_in_archive_file(
    path: &Path,
    file: &std::fs::File,
) -> DbResult<(i64, Option<DbError>)> {
    let damage = match read_message_id_from_frontmatter(path, file)? {
        Ok(id) => return Ok((id, None)),
        Err(damage) => damage,
    };
    match message_id_in_file_name(path) {
        Some(id) => Ok((id, Some(damage))),
        None => Err(damage),
    }
}

#[cfg(test)]
std::thread_local! {
    static MESSAGE_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The outer error means the file could not be read, the inner one that it was
/// read and holds no usable envelope.
fn read_message_id_from_frontmatter(path: &Path, file: &std::fs::File) -> DbResult<DbResult<i64>> {
    #[cfg(test)]
    MESSAGE_FILE_READS.with(|reads| reads.set(reads.get() + 1));
    let mut prefix = Vec::with_capacity(8 * 1024);
    let mut reader = BufReader::new(file).take(MAX_FRONTMATTER_PREFIX_BYTES + 1);
    let frontmatter_end = loop {
        let bytes_before_line = prefix.len();
        let bytes_read = reader
            .read_until(b'\n', &mut prefix)
            .map_err(|error| archive_scan_error(path, "read canonical frontmatter", error))?;
        if prefix.len() as u64 > MAX_FRONTMATTER_PREFIX_BYTES {
            return Ok(Err(archive_scan_error(
                path,
                "parse canonical message",
                format!("frontmatter exceeds the {MAX_FRONTMATTER_PREFIX_BYTES}-byte scan bound"),
            )));
        }
        if bytes_read == 0 {
            return Ok(Err(archive_scan_error(
                path,
                "parse canonical message",
                "missing canonical ---json frontmatter or closing marker",
            )));
        }
        let line = &prefix[bytes_before_line..];
        if bytes_before_line == 0 && line != b"---json\n" && line != b"---json\r\n" {
            return Ok(Err(archive_scan_error(
                path,
                "parse canonical message",
                "missing canonical ---json frontmatter header",
            )));
        }
        if bytes_before_line > 0 && (line == b"---\n" || line == b"---\r\n" || line == b"---") {
            break prefix.len();
        }
    };
    Ok(message_id_in_frontmatter(path, &prefix[..frontmatter_end]))
}

fn message_id_in_frontmatter(path: &Path, frontmatter: &[u8]) -> DbResult<i64> {
    let content = std::str::from_utf8(frontmatter).map_err(|error| {
        archive_scan_error(path, "decode canonical frontmatter as UTF-8", error)
    })?;

    // The canonical archive frontmatter format is `---json\n{...}\n---\n`
    // (NOT a markdown ```json``` fence). Reuse the same extractor the
    // archive_anomaly walker uses so the two scanners always agree on
    // which files are "in the archive" and what id they carry.
    let json_body = crate::archive_anomaly::extract_json_frontmatter(content)
        .ok_or_else(|| archive_scan_error(path, "parse canonical message", "missing frontmatter"))?
        .trim();
    let parsed: serde_json::Value = serde_json::from_str(json_body)
        .map_err(|error| archive_scan_error(path, "parse canonical frontmatter JSON", error))?;
    parsed
        .get("id")
        .and_then(serde_json::Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            archive_scan_error(
                path,
                "parse canonical message id",
                "id must be a positive i64",
            )
        })
}

/// Compare the database's current `messages` allocator floor (the larger
/// of `MAX(id) FROM messages` and `sqlite_sequence.seq` for the messages
/// table) against `archive_max_id`.
///
/// If the archive is ahead, advance `sqlite_sequence['messages'].seq` so
/// the next INSERT receives `archive_max_id + 1`.
///
/// Returns the resulting persisted floor when the allocator row was advanced
/// or repaired, or `None` when the database was already at or ahead of the
/// archive with exactly one authoritative sequence row.
///
/// # Errors
///
/// Returns `DbError::Sqlite` when the underlying queries fail. Missing
/// `sqlite_sequence` row for `messages` is treated as `seq = 0` and is
/// inserted as part of the advance (not an error).
pub fn advance_messages_id_floor(
    conn: &SqliteConnection,
    archive_max_id: Option<i64>,
) -> DbResult<Option<i64>> {
    advance_id_floor_with(
        "messages",
        archive_max_id,
        |sql, params| {
            conn.query_sync(sql, params)
                .map_err(|error| error.to_string())
        },
        |sql| conn.execute_raw(sql).map_err(|error| error.to_string()),
    )
}

/// Advance the live FrankenSQLite allocator without opening the mailbox main
/// inode through canonical SQLite.
pub(crate) fn advance_messages_id_floor_franken(
    conn: &crate::DbConn,
    archive_max_id: Option<i64>,
) -> DbResult<Option<i64>> {
    advance_id_floor_with(
        "messages",
        archive_max_id,
        |sql, params| {
            conn.query_sync(sql, params)
                .map_err(|error| error.to_string())
        },
        |sql| conn.execute_raw(sql).map_err(|error| error.to_string()),
    )
}

/// Highest reservation id that the archive holds for database `generation`.
///
/// A database that lost its newest commits, or an older copy put back under a
/// newer archive, keeps its generation and would issue these ids again. The
/// archive then refuses each one, because it holds that id for another
/// reservation (GH#441). Artifacts of other generations have other names and
/// cannot collide. The name carries both numbers, so no file is opened.
///
/// Only real directories count: publication refuses symlinked ones.
///
/// # Errors
///
/// Returns an error when an existing directory cannot be listed.
pub fn max_reservation_id_in_archive(
    storage_root: &Path,
    generation: &str,
) -> DbResult<Option<i64>> {
    fn failed(path: &Path, error: &std::io::Error) -> DbError {
        DbError::Internal(format!(
            "reservation id archive scan: {}: {error}",
            path.display()
        ))
    }
    fn list(path: &Path) -> DbResult<Option<std::fs::ReadDir>> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => std::fs::read_dir(path).map(Some),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
        .map_err(|error| failed(path, &error))
    }

    let mut highest: Option<i64> = None;
    let projects = storage_root.join("projects");
    for project in list(&projects)?.into_iter().flatten() {
        let project = project.map_err(|error| failed(&projects, &error))?.path();
        // A stray file or symlink beside the projects holds no reservations.
        if !std::fs::symlink_metadata(&project).is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let reservations = project.join("file_reservations");
        for artifact in list(&reservations)?.into_iter().flatten() {
            let id = artifact
                .map_err(|error| failed(&reservations, &error))?
                .file_name()
                .to_str()
                .and_then(
                    mcp_agent_mail_core::reservation_artifact::parse_reservation_artifact_filename,
                )
                .filter(|parsed| parsed.generation.as_deref() == Some(generation))
                .map(|parsed| parsed.id);
            highest = highest.max(id);
        }
    }
    Ok(highest)
}

/// Advance the live `file_reservations` allocator, as
/// [`advance_messages_id_floor_franken`] does for messages.
pub(crate) fn advance_reservations_id_floor_franken(
    conn: &crate::DbConn,
    archive_max_id: Option<i64>,
) -> DbResult<Option<i64>> {
    advance_id_floor_with(
        "file_reservations",
        archive_max_id,
        |sql, params| {
            conn.query_sync(sql, params)
                .map_err(|error| error.to_string())
        },
        |sql| conn.execute_raw(sql).map_err(|error| error.to_string()),
    )
}

fn advance_id_floor_with<Q, E>(
    table: &'static str,
    archive_max_id: Option<i64>,
    query: Q,
    execute_raw: E,
) -> DbResult<Option<i64>>
where
    Q: Fn(&str, &[Value]) -> Result<Vec<sqlmodel_core::Row>, String>,
    E: Fn(&str) -> Result<(), String>,
{
    let Some(archive_max) = archive_max_id else {
        return Ok(None);
    };
    if archive_max <= 0 {
        return Ok(None);
    }

    // Take the writer reservation before observing either durable floor. A
    // pre-transaction read can become stale before the repair starts: if a
    // concurrent explicit-id INSERT commits while a degraded engine fails to
    // advance sqlite_sequence, repairing from the earlier snapshot can leave
    // the sequence below a row that is already durable.
    execute_raw("BEGIN IMMEDIATE;")
        .map_err(|e| DbError::Sqlite(format!("id_floor: begin allocator repair: {e}")))?;

    let repair_result = (|| -> DbResult<Option<(i64, i64, i64, i64)>> {
        let db_rows = query(
            &format!("SELECT COALESCE(MAX(id), 0) AS max_id FROM {table}"),
            &[],
        )
        .map_err(|e| DbError::Sqlite(format!("id_floor: read MAX(id): {e}")))?;
        let db_max_id = db_rows
            .first()
            .ok_or_else(|| DbError::Sqlite("id_floor: MAX(id) returned no row".to_string()))?
            .get_named::<i64>("max_id")
            .map_err(|e| DbError::Sqlite(format!("id_floor: decode MAX(id): {e}")))?;

        let seq_rows = query(
            &format!(
                "SELECT COUNT(*) AS row_count, COALESCE(MAX(seq), 0) AS seq \
                 FROM sqlite_sequence WHERE name = '{table}'"
            ),
            &[],
        )
        .map_err(|e| DbError::Sqlite(format!("id_floor: read sqlite_sequence: {e}")))?;
        let seq_row = seq_rows.first().ok_or_else(|| {
            DbError::Sqlite("id_floor: sqlite_sequence aggregate returned no row".to_string())
        })?;
        let seq_row_count = seq_row
            .get_named::<i64>("row_count")
            .map_err(|e| DbError::Sqlite(format!("id_floor: decode sequence row count: {e}")))?;
        let seq_value = seq_row
            .get_named::<i64>("seq")
            .map_err(|e| DbError::Sqlite(format!("id_floor: decode sequence value: {e}")))?;

        let current_floor = db_max_id.max(seq_value);
        let desired_floor = current_floor.max(archive_max);
        if seq_row_count == 1 && seq_value >= desired_floor {
            // DB is already at or ahead of the archive; nothing to do.
            return Ok(None);
        }

        // sqlite_sequence does not declare `name` UNIQUE, so INSERT OR IGNORE can
        // create duplicate allocator rows. Repair cardinality and advance the
        // floor under the writer transaction acquired above.
        let repair_sql = format!(
            "UPDATE sqlite_sequence \
                SET seq = (SELECT MAX(CASE WHEN seq > {desired_floor} \
                                           THEN seq ELSE {desired_floor} END) \
                             FROM sqlite_sequence WHERE name = '{table}') \
              WHERE name = '{table}'; \
             DELETE FROM sqlite_sequence \
              WHERE name = '{table}' \
                AND rowid <> (SELECT MIN(rowid) FROM sqlite_sequence \
                               WHERE name = '{table}'); \
             INSERT INTO sqlite_sequence (name, seq) \
                  SELECT '{table}', {desired_floor} \
                   WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence \
                                      WHERE name = '{table}'); \
             UPDATE sqlite_sequence \
                SET seq = CASE WHEN seq < {desired_floor} \
                               THEN {desired_floor} ELSE seq END \
              WHERE name = '{table}';"
        );
        execute_raw(&repair_sql).map_err(|error| {
            DbError::Sqlite(format!("id_floor: repair/advance sqlite_sequence: {error}"))
        })?;

        let persisted_rows = query(
            &format!(
                "SELECT COUNT(*) AS row_count, COALESCE(MAX(seq), 0) AS seq \
                 FROM sqlite_sequence WHERE name = '{table}'"
            ),
            &[],
        )
        .map_err(|e| DbError::Sqlite(format!("id_floor: verify sqlite_sequence repair: {e}")))?;
        let persisted_row = persisted_rows.first().ok_or_else(|| {
            DbError::Sqlite("id_floor: repaired sqlite_sequence returned no row".to_string())
        })?;
        let persisted_count = persisted_row
            .get_named::<i64>("row_count")
            .map_err(|e| DbError::Sqlite(format!("id_floor: decode repaired row count: {e}")))?;
        let persisted_floor = persisted_row
            .get_named::<i64>("seq")
            .map_err(|e| DbError::Sqlite(format!("id_floor: decode repaired sequence: {e}")))?;
        if persisted_count != 1 || persisted_floor < desired_floor {
            return Err(DbError::Sqlite(format!(
                "id_floor: allocator repair verification failed: row_count={persisted_count}, seq={persisted_floor}, required_floor={desired_floor}"
            )));
        }

        Ok(Some((persisted_floor, db_max_id, seq_value, seq_row_count)))
    })();

    let repaired = match repair_result {
        Ok(repaired) => repaired,
        Err(error) => {
            let rollback_detail = execute_raw("ROLLBACK;")
                .err()
                .map_or_else(String::new, |rollback_error| {
                    format!("; rollback also failed: {rollback_error}")
                });
            if rollback_detail.is_empty() {
                return Err(error);
            }
            return Err(DbError::Sqlite(format!("{error}{rollback_detail}")));
        }
    };
    if let Err(error) = execute_raw("COMMIT;") {
        let rollback_detail = execute_raw("ROLLBACK;")
            .err()
            .map_or_else(String::new, |rollback_error| {
                format!("; rollback also failed: {rollback_error}")
            });
        return Err(DbError::Sqlite(format!(
            "id_floor: commit allocator repair: {error}{rollback_detail}"
        )));
    }

    let Some((persisted_floor, db_max_id, seq_value, seq_row_count)) = repaired else {
        return Ok(None);
    };
    tracing::warn!(
        table,
        archive_max,
        db_max_id,
        previous_seq = seq_value,
        previous_sequence_rows = seq_row_count,
        new_seq = persisted_floor,
        "repaired or advanced an id allocator; subsequent INSERTs will remain strictly above the durable database/archive floor (mcp_agent_mail#160, GH#441)"
    );
    Ok(Some(persisted_floor))
}

/// Process-wide, per-database canonical archive seed for message-id election
/// (mcp_agent_mail#176, br-sa58k).
///
/// # Why this exists
///
/// Message ids are normally allocated by SQLite's `AUTOINCREMENT` and read
/// back from the inserted row. That is correct only while the live SQLite's
/// durable allocator state (`MAX(id)` / `sqlite_sequence`) reliably advances
/// across consecutive INSERTs. Issue #176 documented a state where it does
/// **not**: after a corruption recovery the live database is held *suspect*
/// by the `idx_agents_project_name_nocase` integrity false-positive (the #151
/// family) and falls back to the canonical engine, and in that mode the
/// durable high-water mark advances at startup but not per-write. The result
/// is that message `N+1` is handed the **same** id as message `N`, the
/// canonical-archive writer (correctly, per #130) rejects the duplicate
/// `__<id>.md` file, and the sticky durability latch refuses all further
/// writes — a *non-terminating* recovery.
///
/// Ids are therefore elected by advancing the durable
/// `sqlite_sequence['messages']` allocator **inside the message-insert
/// transaction** (see `elect_message_id_in_tx` in `queries.rs`): the
/// transaction's writer reservation makes the read-modify-write atomic across
/// independent OS processes, and the elected value commits or rolls back with
/// the message row itself. The durable row is additionally re-based on the
/// live `MAX(id)` at every election, so the degraded-engine mode stays
/// reuse-proof without per-process memory.
///
/// This struct supplies the one input the database cannot know on its own:
/// the canonical archive's high-water mark. The scan is deduplicated
/// per process with a cancel-aware `OnceCell` (concurrent first callers wait
/// without spinning; a failed, cancelled, or panicked scan stays retryable)
/// and is consumed only while the durable election floor would otherwise
/// start below what the archive already considers canonical.
///
/// File-backed allocators are keyed by normalized SQLite identity (see
/// [`DbPool::message_id_allocator`](crate::DbPool::message_id_allocator)), so
/// independent pools for the same live database share one scan and one
/// cancel-aware message-write admission lock and WAL reset gate. Unrelated
/// databases must not queue behind each other's message transactions,
/// stalled writers, or checkpoint drain attempts.
/// In-memory databases remain scoped to their underlying pool `Arc`.
pub struct MessageIdAllocator {
    /// Terminal invalidation published before recovery exposes a replacement
    /// allocator. Surviving wrappers of an independently constructed old pool
    /// retain this allocator, so they must fail closed instead of electing
    /// ids into or beside the replacement generation.
    retired: AtomicBool,
    /// The authoritative archive floor. `OnceCell::get_or_try_init` gives
    /// concurrent async callers a non-spinning wait, and resets to uninitialized
    /// after an error, cancellation, panic outcome, or dropped initializer.
    archive_floor: OnceCell<i64>,
    /// Cancel-aware admission for the first archive scan. `OnceCell` provides
    /// publication/retry semantics; the mutex makes competing callers wait on
    /// their own `Cx` so cancellation does not depend on the elected scanner
    /// finishing first.
    archive_init_lock: Arc<AsyncMutex<()>>,
    /// Serialize message id election and insertion only within this database
    /// generation. All aliases share this allocator; recovery retires it.
    message_write_lock: Arc<AsyncMutex<()>>,
    /// Observe this particular mutex, preserving distinct holders and waiters
    /// when several independent mailboxes write at the same time.
    message_write_activity: ObservedLock,
    /// Checkout admission and failed-reset cooldown belong to this database
    /// generation. Retained connections must not coordinate their cleanup
    /// with a replacement generation after recovery retires this allocator.
    wal_reset_gate: crate::pool::WalResetGate,
    /// Connections that only ever look for committed rows. A look takes about
    /// a millisecond, so more than a few at once are rare.
    visibility_checkers: KeptConnections,
    /// Connections that record inbox reads. Whoever holds the publication
    /// turn records them for everybody, so one is enough.
    receipt_writers: KeptConnections,
}

impl std::fmt::Debug for MessageIdAllocator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MessageIdAllocator")
            .field("retired", &self.is_retired())
            .field("archive_floor", &self.archive_floor.get().copied())
            .finish_non_exhaustive()
    }
}

/// Connections that stay open between two uses of the same kind.
///
/// Opening one reads and parses the whole schema, about 50 ms of processor
/// time. One opening per message and one per inbox read kept two processor
/// cores busy under 60 agents (br-v0ucm).
pub(crate) struct KeptConnections {
    /// `None` once a recovery may replace the file they have open.
    idle: Mutex<Option<Vec<crate::DbConn>>>,
    most: usize,
}

impl KeptConnections {
    const fn new(most: usize) -> Self {
        Self {
            idle: Mutex::new(Some(Vec::new())),
            most,
        }
    }

    fn idle(&self) -> MutexGuard<'_, Option<Vec<crate::DbConn>>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn take(&self) -> Option<crate::DbConn> {
        self.idle().as_mut().and_then(Vec::pop)
    }

    /// Keep `conn` for the next use. It is closed instead if enough are idle,
    /// or if its database was retired while it was in use.
    pub(crate) fn keep(&self, conn: crate::DbConn) {
        let mut idle = self.idle();
        if let Some(kept) = idle.as_mut().filter(|kept| kept.len() < self.most) {
            kept.push(conn);
            return;
        }
        drop(idle);
        Self::close(conn);
    }

    /// Close them all, now or when they come back.
    fn retire(&self) {
        let idle = self.idle().take();
        idle.into_iter().flatten().for_each(Self::close);
    }

    fn close(conn: crate::DbConn) {
        if let Err(error) = conn.close_without_checkpoint_sync() {
            tracing::warn!(error = %error, "failed to close a kept database connection");
        }
    }

    #[cfg(test)]
    pub(crate) fn idle_count(&self) -> usize {
        self.idle().as_ref().map_or(0, Vec::len)
    }
}

impl Drop for KeptConnections {
    fn drop(&mut self) {
        self.retire();
    }
}

enum ArchiveFloorInitError {
    Db(Box<DbError>),
    Cancelled(CancelReason),
    Panicked(PanicPayload),
}

fn cancellation_reason(cx: &Cx, context: &'static str) -> Option<CancelReason> {
    // `checkpoint` observes budgets and respects an active cancellation mask;
    // reading the raw flag would incorrectly abort masked cleanup work.
    if cx.checkpoint().is_ok() {
        return None;
    }
    Some(
        cx.cancel_reason()
            .unwrap_or_else(|| CancelReason::user(context)),
    )
}

pub(crate) async fn scan_archive_floor(cx: &Cx, storage_root: PathBuf) -> Outcome<i64, DbError> {
    if let Some(reason) = cancellation_reason(cx, "message id archive scan cancelled") {
        return Outcome::Cancelled(reason);
    }

    let blocking_root = storage_root.clone();
    let scan_result = match cx
        .spawn_blocking(move |_child_cx| max_message_id_in_archive(&blocking_root))
    {
        Ok(mut handle) => match handle.join(cx).await {
            Ok(result) => result,
            Err(JoinError::Cancelled(reason)) => return Outcome::Cancelled(reason),
            Err(JoinError::Panicked(payload)) => return Outcome::Panicked(payload),
            Err(JoinError::PolledAfterCompletion) => {
                return Outcome::Err(DbError::Internal(
                    "message id archive scan task handle was polled after completion".to_string(),
                ));
            }
        },
        Err(error) => {
            if let Some(reason) = cancellation_reason(cx, "message id archive scan cancelled") {
                return Outcome::Cancelled(reason);
            }
            // Blocking-task admission fails when no live runtime backs this
            // `Cx` ([ASUP-E001]: `Cx::for_testing`, embedders that dispatch
            // tools without an asupersync runtime, late teardown windows).
            // The scan is a bounded read-only directory walk, so degrade to
            // running it inline on the current thread — the pre-offload
            // behavior that shipped through v0.3.30 — instead of failing
            // message-id allocation closed. Failing closed here turned every
            // runtime-less dispatch that creates a message (request_contact,
            // send_message) into a hard error and broke the conformance
            // harness while a real mailbox would have been fine.
            tracing::debug!(
                error = %error,
                "message id archive scan blocking admission unavailable; scanning inline"
            );
            max_message_id_in_archive(&storage_root)
        }
    };

    if let Some(reason) = cancellation_reason(cx, "message id archive scan cancelled") {
        return Outcome::Cancelled(reason);
    }
    match scan_result {
        Ok(max_id) => Outcome::Ok(max_id.unwrap_or(0)),
        Err(error) => Outcome::Err(error),
    }
}

impl MessageIdAllocator {
    /// Create a fresh allocator with no archive seed yet. Callers should
    /// resolve a *shared* allocator per database via
    /// [`DbPool::message_id_allocator`](crate::DbPool::message_id_allocator)
    /// rather than constructing one directly.
    #[must_use]
    pub fn new() -> Self {
        Self {
            retired: AtomicBool::new(false),
            archive_floor: OnceCell::new(),
            archive_init_lock: Arc::new(AsyncMutex::new(())),
            message_write_lock: Arc::new(AsyncMutex::new(())),
            message_write_activity: ObservedLock::new(LockLevel::DbMessageWriteSerializer),
            wal_reset_gate: crate::pool::WalResetGate::new(),
            visibility_checkers: KeptConnections::new(4),
            receipt_writers: KeptConnections::new(1),
        }
    }

    pub(crate) const fn wal_reset_gate(&self) -> &crate::pool::WalResetGate {
        &self.wal_reset_gate
    }

    pub(crate) const fn visibility_checkers(&self) -> &KeptConnections {
        &self.visibility_checkers
    }

    pub(crate) const fn receipt_writers(&self) -> &KeptConnections {
        &self.receipt_writers
    }

    /// Serialize id election and the message insert transaction (br-5e8ew).
    /// The owned guard remains Send across async database I/O. Callers retain
    /// this allocator through the operation so cleanup cannot silently switch
    /// to a replacement database generation's admission lock.
    #[track_caller]
    pub(crate) fn lock_message_write<'a>(
        &'a self,
        cx: &'a Cx,
    ) -> impl Future<Output = Result<ObservedLockGuard<OwnedMutexGuard<()>>, LockError>> + 'a {
        self.message_write_activity
            .observe_acquisition(OwnedMutexGuard::lock(
                Arc::clone(&self.message_write_lock),
                cx,
            ))
    }

    #[cfg(test)]
    pub(crate) fn message_write_is_locked(&self) -> bool {
        self.message_write_lock.is_locked()
    }

    /// Whether the canonical archive still needs to be scanned to seed the
    /// durable election row. This is exposed for diagnostics; callers should
    /// let [`MessageIdAllocator::archive_seed`] decide whether to invoke the
    /// scanner so scan completion cannot be published prematurely.
    #[must_use]
    pub fn needs_archive_seed(&self) -> bool {
        !self.is_retired() && !self.archive_floor.is_initialized()
    }

    /// Read an already-published seed without validating or scanning the
    /// archive. Retired generations must never lend their cached floor.
    pub(crate) fn cached_archive_seed(&self) -> Result<Option<i64>, DbError> {
        if self.is_retired() {
            return Err(Self::retired_error());
        }
        let seed = self.archive_floor.get().copied();
        if self.is_retired() {
            return Err(Self::retired_error());
        }
        Ok(seed)
    }

    fn retired_error() -> DbError {
        DbError::Internal("message id allocator was retired after database recovery".to_string())
    }

    /// Permanently revoke this allocator before a replacement database
    /// generation publishes a new allocator for the same file identity.
    ///
    /// The registry intentionally leaves old per-pool handles pointing here:
    /// every surviving wrapper then observes the terminal state rather than
    /// silently joining the replacement generation.
    pub(crate) fn retire(&self) -> bool {
        let first = !self.retired.swap(true, Ordering::AcqRel);
        self.visibility_checkers.retire();
        self.receipt_writers.retire();
        first
    }

    #[must_use]
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// Produce the once-per-process canonical archive seed used to start the
    /// durable election row (see `elect_message_id_in_tx` in `queries.rs`).
    ///
    /// The scan runs at most once successfully; concurrent first callers wait
    /// without spinning, and a failed, cancelled, or panicked scan remains
    /// retryable. Recovery can retire the allocator while a scan is awaited —
    /// a retired allocator never publishes a seed.
    ///
    /// # Errors
    ///
    /// Returns the archive scan error without publishing a floor. Cancellation
    /// and panic retain their exact [`Outcome`] variants.
    pub async fn archive_seed(&self, cx: &Cx, storage_root: &Path) -> Outcome<i64, DbError> {
        let storage_root = storage_root.to_path_buf();
        self.archive_seed_with(
            cx,
            || async move { scan_archive_floor(cx, storage_root).await },
        )
        .await
    }

    pub(crate) async fn archive_seed_with<F, Fut>(
        &self,
        cx: &Cx,
        archive_scan: F,
    ) -> Outcome<i64, DbError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Outcome<i64, DbError>>,
    {
        if self.is_retired() {
            return Outcome::Err(Self::retired_error());
        }
        if let Some(reason) = cancellation_reason(cx, "message id archive scan cancelled") {
            return Outcome::Cancelled(reason);
        }
        if let Some(floor) = self.archive_floor.get() {
            return Outcome::Ok(*floor);
        }
        let _init_guard = match OwnedMutexGuard::lock(Arc::clone(&self.archive_init_lock), cx).await
        {
            Ok(guard) => guard,
            Err(LockError::Cancelled) => {
                return Outcome::Cancelled(cx.cancel_reason().unwrap_or_else(|| {
                    CancelReason::user("message id archive initialization cancelled")
                }));
            }
            Err(LockError::TimedOut(_)) => {
                return Outcome::Cancelled(
                    cx.cancel_reason().unwrap_or_else(CancelReason::deadline),
                );
            }
            Err(error) => {
                return Outcome::Err(DbError::Internal(format!(
                    "message id archive initialization lock failed: {error}"
                )));
            }
        };
        if self.is_retired() {
            return Outcome::Err(Self::retired_error());
        }
        if let Some(reason) = cancellation_reason(cx, "message id archive scan cancelled") {
            return Outcome::Cancelled(reason);
        }
        match self
            .archive_floor
            .get_or_try_init(|| async {
                match archive_scan().await {
                    Outcome::Ok(floor) => Ok(floor.max(0)),
                    Outcome::Err(error) => Err(ArchiveFloorInitError::Db(Box::new(error))),
                    Outcome::Cancelled(reason) => Err(ArchiveFloorInitError::Cancelled(reason)),
                    Outcome::Panicked(payload) => Err(ArchiveFloorInitError::Panicked(payload)),
                }
            })
            .await
        {
            Ok(floor) => {
                // Recovery can retire the allocator while its one-time archive
                // scan is awaited. Never publish a seed from a retired
                // allocator: the replacement generation rescans for itself.
                if self.is_retired() {
                    return Outcome::Err(Self::retired_error());
                }
                Outcome::Ok(*floor)
            }
            Err(ArchiveFloorInitError::Db(error)) => Outcome::Err(*error),
            Err(ArchiveFloorInitError::Cancelled(reason)) => Outcome::Cancelled(reason),
            Err(ArchiveFloorInitError::Panicked(payload)) => Outcome::Panicked(payload),
        }
    }
}

impl Default for MessageIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_canonical_message(
        root: &Path,
        project: &str,
        year: &str,
        month: &str,
        filename: &str,
        id: i64,
    ) {
        let dir = root
            .join("projects")
            .join(project)
            .join("messages")
            .join(year)
            .join(month);
        fs::create_dir_all(&dir).unwrap();
        // Use the canonical archive frontmatter format (---json ... ---),
        // matching what archive_anomaly and reconstruct read.
        let body =
            format!("---json\n{{\"id\": {id}, \"subject\": \"x\"}}\n---\n\n# subject\n\nbody");
        fs::write(dir.join(filename), body).unwrap();
    }

    #[test]
    fn max_message_id_in_archive_finds_max_across_projects_years_months() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_canonical_message(root, "proj-a", "2026", "01", "01__1.md", 1);
        write_canonical_message(root, "proj-a", "2026", "02", "15__3823.md", 3823);
        write_canonical_message(root, "proj-b", "2026", "05", "16__3846.md", 3846);
        write_canonical_message(root, "proj-b", "2026", "05", "16__400.md", 400);

        let max = max_message_id_in_archive(root).expect("scan canonical archive");
        assert_eq!(max, Some(3846));
    }

    #[cfg(unix)]
    #[test]
    fn startup_archive_reads_each_uncommitted_file_once_and_matches_drift_inventory() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let agents = root.join("projects/empty/agents/RedFox");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("profile.json"), "{}").unwrap();
        fs::write(
            root.join("projects/empty/project.json"),
            r#"{"slug":"empty","human_key":"/data/projects/empty"}"#,
        )
        .unwrap();
        for (project, name, id) in [("a", "one", 7), ("b", "two", 7), ("b", "three", 97)] {
            write_canonical_message(root, project, "2026", "12", &format!("{name}.md"), id);
        }
        let mut reads = 0;
        let (inventory, floor) = scan_startup_archive_with_hook(root, &mut |path, phase| {
            if phase == descriptor_scan::Phase::Opened
                && path.extension().is_some_and(|e| e == "md")
            {
                reads += 1;
            }
        })
        .unwrap();
        assert_eq!(reads, 3);
        assert_eq!(floor, Some(97));
        assert_eq!(inventory.projects, 3);
        assert_eq!(inventory.agents, 1);
        assert_eq!(inventory.unique_message_ids, 2);
        assert_eq!(inventory.duplicate_canonical_message_ids, 1);
        assert_eq!(
            inventory,
            crate::reconstruct::scan_archive_message_inventory(root)
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_archive_discards_inventory_on_directory_retry() {
        let dir = tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let root = canonical.as_path();
        write_canonical_message(root, "a", "2026", "12", "one.md", 7);
        let month = root.join("projects/a/messages/2026/12");
        let mut passes = 0;
        let (inventory, floor) = scan_startup_archive_with_hook(root, &mut |path, phase| {
            if path == month && phase == descriptor_scan::Phase::Scanned {
                passes += 1;
                if passes == 1 {
                    write_canonical_message(root, "a", "2026", "12", "late.md", 101);
                }
            }
        })
        .unwrap();
        assert_eq!(passes, 2);
        assert_eq!(floor, Some(101));
        assert_eq!(inventory.canonical_message_files, 2);
        assert_eq!(inventory.duplicate_canonical_message_files, 0);
        assert_eq!(
            inventory,
            crate::reconstruct::scan_archive_message_inventory(root)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unchanged_message_file_is_read_once_for_all_walks() {
        use crate::reconstruct::scan_archive_message_inventory;

        let reads = || MESSAGE_FILE_READS.with(std::cell::Cell::take);
        let dir = tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let root = canonical.as_path();
        for id in 1..=3 {
            write_canonical_message(root, "a", "2026", "12", &format!("{id}.md"), id);
        }
        let month = root.join("projects/a/messages/2026/12");

        // Written a moment ago, so every walk looks into them.
        reads();
        assert_eq!(max_message_id_in_archive(root).unwrap(), Some(3));
        assert_eq!(scan_archive_message_inventory(root).unique_message_ids, 3);
        assert_eq!(reads(), 6);

        std::thread::sleep(std::time::Duration::from_micros(
            UNSETTLED_FILE_US.unsigned_abs() + 100_000,
        ));
        let (inventory, floor) = scan_startup_archive(root).unwrap();
        assert_eq!((floor, reads()), (Some(3), 3));
        assert_eq!(max_message_id_in_archive(root).unwrap(), Some(3));
        assert_eq!(scan_archive_message_inventory(root), inventory);
        assert_eq!(scan_startup_archive(root).unwrap(), (inventory, floor));
        assert_eq!(reads(), 0);

        // A new id in place, with the old length and modification time.
        let path = month.join("1.md");
        let before = fs::metadata(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace("\"id\": 1", "\"id\": 9")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(max_message_id_in_archive(root).unwrap(), Some(9));
        assert_eq!(
            scan_archive_message_inventory(root).latest_message_id,
            Some(9)
        );
        assert_eq!(reads(), 2);

        // Damage is noticed, whatever the file held before. The inventory
        // counts a header without an end as a file without an id.
        fs::write(month.join("2.md"), "---json\n{\"id\": 2").unwrap();
        assert!(max_message_id_in_archive(root).is_err());
        assert_eq!(scan_archive_message_inventory(root).unique_message_ids, 2);
        fs::write(month.join("2.md"), "---json\n{\"id\": 2\n---\n").unwrap();
        assert!(max_message_id_in_archive(root).is_err());
        assert_eq!(scan_archive_message_inventory(root).parse_errors, 1);

        // Another file under a known name is read as well.
        fs::rename(month.join("3.md"), month.join("2.md")).unwrap();
        write_canonical_message(root, "a", "2026", "12", "3.md", 4);
        let inventory = scan_archive_message_inventory(root);
        assert_eq!(inventory.unique_message_ids, 3);
        assert_eq!(inventory.latest_message_id, Some(9));
        assert_eq!(inventory.parse_errors, 0);
    }

    /// A start reads the archive in the background while it checks the
    /// database, and then only looks for what has changed.
    #[cfg(unix)]
    #[test]
    fn files_read_ahead_are_not_read_again_by_a_start() {
        // Counted for each thread, so only what this one reads.
        let reads = || MESSAGE_FILE_READS.with(std::cell::Cell::take);
        let dir = tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let root = canonical.as_path();
        for id in 1..=3 {
            write_canonical_message(root, "a", "2026", "12", &format!("{id}.md"), id);
        }
        std::thread::sleep(std::time::Duration::from_micros(
            UNSETTLED_FILE_US.unsigned_abs() + 100_000,
        ));
        let ahead = |root: PathBuf| std::thread::spawn(move || read_message_files_ahead(&root));
        ahead(root.to_path_buf()).join().unwrap();
        write_canonical_message(root, "a", "2026", "12", "4.md", 4);
        reads();
        assert_eq!(scan_startup_archive(root).unwrap().1, Some(4));
        assert_eq!(reads(), 1, "only the message that arrived since");

        // It decides nothing, not even about an archive that has to be refused.
        let month = root.join("projects/a/messages/2026/12");
        fs::write(month.join("nameless.md"), "damaged").unwrap();
        ahead(root.to_path_buf()).join().unwrap();
        assert_eq!(archive_scan_refusal(root), None);
        assert!(scan_startup_archive(root).is_err());
        assert!(archive_scan_refusal(root).is_some());
        ahead(root.join("missing")).join().unwrap();
    }

    /// The first message after a start may give up before the walk is through.
    /// If the next one had to start over, none would ever finish on a large
    /// archive.
    #[cfg(unix)]
    #[test]
    fn a_walk_that_ends_early_leaves_what_it_has_read() {
        let reads = || MESSAGE_FILE_READS.with(std::cell::Cell::take);
        let dir = tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let root = canonical.as_path();
        for id in 1..=5 {
            write_canonical_message(root, "a", "2026", "12", &format!("{id}.md"), id);
        }
        std::thread::sleep(std::time::Duration::from_micros(
            UNSETTLED_FILE_US.unsigned_abs() + 100_000,
        ));

        reads();
        let mut opened = 0;
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan_startup_archive_with_hook(root, &mut |path, phase| {
                if phase == descriptor_scan::Phase::Opened
                    && path.extension().is_some_and(|e| e == "md")
                {
                    opened += 1;
                    assert!(opened < 4, "the walk ends at the fourth file");
                }
            })
        }));
        assert!(ended.is_err());
        assert_eq!(reads(), 3);

        // The next walk still visits every file and answers for all of them.
        assert_eq!(max_message_id_in_archive(root).unwrap(), Some(5));
        assert_eq!(reads(), 2, "only the files the first walk did not reach");
    }

    #[cfg(unix)]
    #[test]
    fn startup_archive_keeps_reconstruction_cap_separate_from_allocator_authority() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_canonical_message(root, "a", "2026", "12", "large.md", 110);
        let path = root.join("projects/a/messages/2026/12/large.md");
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(crate::reconstruct::MAX_ARCHIVE_ARTIFACT_BYTES + 1)
            .unwrap();
        let (inventory, floor) = scan_startup_archive(root).unwrap();
        assert_eq!(floor, Some(110));
        assert_eq!(inventory.parse_errors, 1);
        assert_eq!(inventory.latest_message_id, None);
        assert_eq!(
            inventory,
            crate::reconstruct::scan_archive_message_inventory(root)
        );

        fs::write(path, "legacy\n---json\n{\"id\":120}\n---\n").unwrap();
        assert!(scan_startup_archive(root).is_err());
        let legacy = crate::reconstruct::scan_archive_message_inventory(root);
        assert_eq!(legacy.latest_message_id, Some(120));
    }

    #[test]
    fn max_message_id_in_archive_returns_none_for_empty_root() {
        let dir = tempdir().unwrap();
        assert_eq!(max_message_id_in_archive(dir.path()).unwrap(), None);
    }

    #[test]
    fn max_message_id_in_archive_skips_non_year_dirs() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let bogus = root
            .join("projects")
            .join("proj")
            .join("messages")
            .join("notayear");
        fs::create_dir_all(&bogus).unwrap();
        fs::write(bogus.join("01__99.md"), "---json\n{\"id\":99}\n---\n").unwrap();
        // The malformed year dir should be skipped — nothing else is in the
        // archive — so the scanner returns None.
        assert_eq!(max_message_id_in_archive(root).unwrap(), None);
    }

    #[test]
    fn max_message_id_in_archive_rejects_files_without_canonical_frontmatter() {
        let dir = tempdir().unwrap();
        let path = dir
            .path()
            .join("projects/proj/messages/2026/05/body-only.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Body has a JSON-shaped code block but it isn't the canonical
        // `---json ... ---` frontmatter, so the parser must not pick it up.
        fs::write(
            &path,
            "# subject\n\n```json\n{\"id\": 999, \"subject\": \"not frontmatter\"}\n```\n",
        )
        .unwrap();

        let error = max_message_id_in_archive(dir.path())
            .expect_err("an incomplete canonical scan must fail closed");
        assert!(
            error.to_string().contains("frontmatter header"),
            "unexpected malformed-frontmatter error: {error}"
        );
    }

    #[test]
    fn max_message_id_in_archive_stops_before_large_non_utf8_body() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects/proj/messages/2026/05/01__77.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = b"---json\n{\"id\":77}\n---\n".to_vec();
        bytes.extend(std::iter::repeat_n(0xff, 1024 * 1024));
        fs::write(&path, bytes).unwrap();

        assert_eq!(
            max_message_id_in_archive(dir.path()).unwrap(),
            Some(77),
            "the bounded scanner must neither read nor UTF-8 decode the message body"
        );
    }

    #[cfg(unix)]
    #[test]
    fn max_message_id_in_archive_rejects_canonical_message_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target = dir.path().join("target.md");
        fs::write(&target, "---json\n{\"id\":88}\n---\n").unwrap();
        let link = dir.path().join("projects/proj/messages/2026/05/01__88.md");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        let error = max_message_id_in_archive(dir.path())
            .expect_err("a canonical-position symlink makes the scan incomplete");
        assert!(
            error.to_string().contains("symlinks are not authoritative"),
            "unexpected symlink error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn frontmatter_opener_itself_refuses_leaf_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let target = dir.path().join("target.md");
        let link = dir.path().join("swapped-leaf.md");
        fs::write(&target, "---json\n{\"id\":91}\n---\n").unwrap();
        symlink(&target, &link).unwrap();

        let error = extract_message_id_from_frontmatter(&link)
            .expect_err("the leaf opener must not follow a post-classification symlink");
        assert!(
            error.to_string().contains("without following"),
            "unexpected no-follow error: {error}"
        );
    }

    #[cfg(unix)]
    fn assert_archive_swaps_are_refused(phase: descriptor_scan::Phase) {
        use std::os::unix::fs::symlink;

        const MESSAGE: &str = "ancestor/storage/projects/proj/messages/2026/05/01__97.md";
        for seam in [
            "ancestor",
            "ancestor/storage",
            "ancestor/storage/projects",
            "ancestor/storage/projects/proj",
            "ancestor/storage/projects/proj/messages",
            "ancestor/storage/projects/proj/messages/2026",
            "ancestor/storage/projects/proj/messages/2026/05",
            MESSAGE,
        ] {
            for replace_with_symlink in [false, true] {
                let dir = tempdir().unwrap();
                let base = dir.path().canonicalize().unwrap();
                let root = base.join("ancestor/storage");
                let foreign = base.join("foreign");
                write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
                write_canonical_message(
                    &foreign.join("ancestor/storage"),
                    "proj",
                    "2026",
                    "05",
                    "01__97.md",
                    7,
                );
                let original_bytes = fs::read(base.join(MESSAGE)).unwrap();
                let foreign_bytes = fs::read(foreign.join(MESSAGE)).unwrap();
                let target = base.join(seam);
                let replacement = foreign.join(seam);
                let displaced = base.join("displaced");
                // External ancestors are revalidated after the complete
                // archive walk. Replace one at that final boundary as well.
                let hook_path = if seam == "ancestor" && phase == descriptor_scan::Phase::Scanned {
                    &root
                } else {
                    &target
                };
                let mut injected = false;
                let result = descriptor_scan::scan(&root, &mut |path, observed_phase| {
                    if !injected && path == hook_path && observed_phase == phase {
                        injected = true;
                        fs::rename(&target, &displaced).unwrap();
                        if replace_with_symlink {
                            symlink(&replacement, &target).unwrap();
                        } else {
                            fs::rename(&replacement, &target).unwrap();
                        }
                    }
                });
                assert!(injected, "swap seam was not reached: {seam}, {phase:?}");
                assert!(
                    result.is_err(),
                    "a replaced archive must never publish a floor: {seam}, {phase:?}, symlink={replace_with_symlink}: {result:?}"
                );
                let tail = Path::new(MESSAGE).strip_prefix(seam).unwrap();
                let original_message = if tail.as_os_str().is_empty() {
                    displaced.clone()
                } else {
                    displaced.join(tail)
                };
                let replacement_message = if tail.as_os_str().is_empty() {
                    target.clone()
                } else {
                    target.join(tail)
                };
                assert_eq!(fs::read(original_message).unwrap(), original_bytes);
                assert_eq!(fs::read(replacement_message).unwrap(), foreign_bytes);
                // Restore by rename, retaining both versions. A later stable
                // retry must still discover the original high ID.
                fs::rename(&target, base.join("retained-replacement")).unwrap();
                fs::rename(&displaced, &target).unwrap();
                assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(97));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_refuses_swaps_between_classification_and_open() {
        assert_archive_swaps_are_refused(descriptor_scan::Phase::Classified);
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_refuses_swaps_after_descriptor_acquisition() {
        assert_archive_swaps_are_refused(descriptor_scan::Phase::Opened);
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_refuses_swaps_before_scan_publication() {
        assert_archive_swaps_are_refused(descriptor_scan::Phase::Scanned);
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_ignores_project_lock_churn_without_retrying_the_history() {
        for phase in [
            descriptor_scan::Phase::Classified,
            descriptor_scan::Phase::Opened,
            descriptor_scan::Phase::Scanned,
        ] {
            let temp = tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("storage");
            write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
            let project = root.join("projects/proj");
            let mut churns = 0;
            let result = scan_until_settled(&root, &mut |path, observed| {
                if path == project && observed == phase {
                    churns += 1;
                    for name in [".archive.lock", ".archive.lock.owner.json"] {
                        let lock = project.join(name);
                        fs::write(&lock, b"ordinary publisher lock metadata").unwrap();
                        fs::rename(&lock, base.join(format!("retained-{churns}-{name}"))).unwrap();
                    }
                }
            });
            assert!(
                churns > 0,
                "project boundary was never exercised: {phase:?}"
            );
            assert_eq!(result.unwrap(), Some(97), "{phase:?}");
            assert_eq!(
                churns, 1,
                "benign lock traffic must not rescan canonical history"
            );
        }
    }

    #[cfg(unix)]
    fn assert_storage_sidecar_churn_preserves_floor(phase: descriptor_scan::Phase) {
        let temp = tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("storage");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        let message = root.join("projects/proj/messages/2026/05/01__97.md");
        let original = fs::read(&message).unwrap();
        let mut churns = 0;
        let result = scan_until_settled(&root, &mut |path, observed| {
            if path == root && observed == phase {
                churns += 1;
                let sidecar = root.join("storage.sqlite3-wal-cert-head.tmp");
                fs::write(&sidecar, b"ordinary SQLite sidecar publication").unwrap();
                fs::rename(&sidecar, base.join(format!("retained-sidecar-{churns}"))).unwrap();
            }
        });
        assert!(
            churns > 0,
            "storage boundary was never exercised: {phase:?}"
        );
        assert_eq!(fs::read(message).unwrap(), original);
        assert_eq!(result.unwrap(), Some(97), "{phase:?}");
        assert_eq!(churns, 1, "sidecars must not rescan canonical history");
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_ignores_storage_sidecars_before_root_open() {
        assert_storage_sidecar_churn_preserves_floor(descriptor_scan::Phase::Classified);
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_ignores_storage_sidecars_after_root_open() {
        assert_storage_sidecar_churn_preserves_floor(descriptor_scan::Phase::Opened);
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_ignores_storage_sidecars_before_floor_publication() {
        assert_storage_sidecar_churn_preserves_floor(descriptor_scan::Phase::Scanned);
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_rechecks_projects_entry_at_storage_completion() {
        for replacement in ["directory", "symlink", "missing", "new-project"] {
            let temp = tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("storage");
            write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
            let projects = root.join("projects");
            let original = fs::read(projects.join("proj/messages/2026/05/01__97.md")).unwrap();
            let foreign = base.join("foreign");
            write_canonical_message(&foreign, "late", "2027", "01", "01__997.md", 997);
            let mut injected = false;
            let result = descriptor_scan::scan(&root, &mut |path, phase| {
                if path == root && phase == descriptor_scan::Phase::Scanned && !injected {
                    injected = true;
                    if replacement == "new-project" {
                        write_canonical_message(&root, "late", "2027", "01", "01__997.md", 997);
                    } else {
                        fs::rename(&projects, base.join("retained-projects")).unwrap();
                        if replacement == "directory" {
                            fs::rename(foreign.join("projects"), &projects).unwrap();
                        } else if replacement == "symlink" {
                            std::os::unix::fs::symlink(foreign.join("projects"), &projects)
                                .unwrap();
                        }
                    }
                }
            });
            assert!(injected, "storage completion boundary was not reached");
            assert!(
                result.is_err(),
                "changed projects authority cannot publish a floor: {replacement}: {result:?}"
            );
            let retained = if replacement == "new-project" {
                projects
            } else {
                base.join("retained-projects")
            };
            assert_eq!(
                fs::read(retained.join("proj/messages/2026/05/01__97.md")).unwrap(),
                original
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_rechecks_absent_projects_at_storage_completion() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("storage");
        fs::create_dir(&root).unwrap();
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == root && phase == descriptor_scan::Phase::Scanned && !injected {
                injected = true;
                write_canonical_message(&root, "proj", "2026", "05", "01__997.md", 997);
            }
        });
        assert!(injected);
        assert!(
            result.is_err(),
            "new projects must not become an empty floor"
        );
        assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(997));
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_rechecks_messages_entry_at_project_completion() {
        for replacement in ["directory", "symlink", "missing", "new-year"] {
            let temp = tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("storage");
            write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
            let project = root.join("projects/proj");
            let messages = project.join("messages");
            let original = fs::read(messages.join("2026/05/01__97.md")).unwrap();
            let foreign = base.join("foreign");
            write_canonical_message(&foreign, "proj", "2027", "01", "01__997.md", 997);
            let mut injected = false;
            let result = descriptor_scan::scan(&root, &mut |path, phase| {
                if path == project && phase == descriptor_scan::Phase::Scanned && !injected {
                    injected = true;
                    if replacement == "new-year" {
                        write_canonical_message(&root, "proj", "2027", "01", "01__997.md", 997);
                    } else {
                        fs::rename(&messages, base.join("retained-messages")).unwrap();
                        if replacement == "directory" {
                            fs::rename(foreign.join("projects/proj/messages"), &messages).unwrap();
                        } else if replacement == "symlink" {
                            std::os::unix::fs::symlink(
                                foreign.join("projects/proj/messages"),
                                &messages,
                            )
                            .unwrap();
                        }
                    }
                }
            });
            assert!(injected, "project completion boundary was not reached");
            assert!(
                result.is_err(),
                "changed messages authority cannot publish a floor: {replacement}: {result:?}"
            );
            let retained = if replacement == "new-year" {
                messages
            } else {
                base.join("retained-messages")
            };
            assert_eq!(
                fs::read(retained.join("2026/05/01__97.md")).unwrap(),
                original
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_floor_rechecks_absent_messages_at_project_completion() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("storage");
        let project = root.join("projects/proj");
        fs::create_dir_all(&project).unwrap();
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == project && phase == descriptor_scan::Phase::Scanned && !injected {
                injected = true;
                write_canonical_message(&root, "proj", "2026", "05", "01__997.md", 997);
            }
        });
        assert!(injected);
        assert!(
            result.is_err(),
            "new messages at project completion must not become an empty floor"
        );
        assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(997));
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_rejects_directory_enumeration_drift() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_canonical_message(&root, "proj", "2026", "05", "01__7.md", 7);
        let month = root.join("projects/proj/messages/2026/05");
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == month && phase == descriptor_scan::Phase::Scanned && !injected {
                injected = true;
                write_canonical_message(&root, "proj", "2026", "05", "02__97.md", 97);
            }
        });
        assert!(injected);
        let error = result.expect_err("an ID added during enumeration must not be omitted");
        assert!(error.to_string().contains("contents changed during scan"));
        assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(97));
    }

    #[cfg(unix)]
    #[test]
    fn archive_seed_scan_rescans_after_a_concurrent_append_but_not_forever() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_canonical_message(&root, "proj", "2026", "05", "01__7.md", 7);
        let month = root.join("projects/proj/messages/2026/05");
        // One append mid-scan (write-behind finishing an earlier send): the
        // seed rescans and includes it instead of failing the caller.
        let mut appended = 0;
        let settled = scan_until_settled(&root, &mut |path, phase| {
            if path == month && phase == descriptor_scan::Phase::Scanned && appended == 0 {
                appended += 1;
                write_canonical_message(&root, "proj", "2026", "05", "02__97.md", 97);
            }
        });
        assert_eq!(appended, 1);
        assert_eq!(settled.unwrap(), Some(97));
        // An archive that never stops changing still fails closed.
        let mut next = 100;
        let churning = scan_until_settled(&root, &mut |path, phase| {
            if path == month && phase == descriptor_scan::Phase::Scanned {
                next += 1;
                write_canonical_message(
                    &root,
                    "proj",
                    "2026",
                    "05",
                    &format!("{next}__{next}.md"),
                    next,
                );
            }
        });
        assert_eq!(next, 100 + i64::from(ARCHIVE_SCAN_ATTEMPTS));
        let error = churning.expect_err("persistent churn must not publish a floor");
        assert!(error.to_string().contains("contents changed during scan"));
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_rejects_in_place_frontmatter_change() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_canonical_message(&root, "proj", "2026", "05", "01__7.md", 7);
        let message = root.join("projects/proj/messages/2026/05/01__7.md");
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == message && phase == descriptor_scan::Phase::Scanned && !injected {
                injected = true;
                fs::write(path, "---json\n{\"id\":97}\n---\n").unwrap();
            }
        });
        assert!(injected);
        assert!(
            result.is_err(),
            "changed frontmatter cannot publish a stale floor"
        );
        assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(97));
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_rejects_creation_at_an_absent_directory_seam() {
        for absent in ["", "projects", "projects/proj/messages"] {
            let dir = tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let root = base.join("storage");
            if !absent.is_empty() {
                fs::create_dir_all(root.join(absent).parent().unwrap()).unwrap();
            }
            assert_eq!(max_message_id_in_archive(&root).unwrap(), None);
            let target = root.join(absent);
            let mut injected = false;
            let result = descriptor_scan::scan(&root, &mut |path, phase| {
                if path == target && phase == descriptor_scan::Phase::Classified && !injected {
                    injected = true;
                    write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
                }
            });
            assert!(injected, "absent seam must be reached: {absent}");
            assert!(
                result.is_err(),
                "a newly created archive cannot publish an empty floor"
            );
            assert_eq!(max_message_id_in_archive(&root).unwrap(), Some(97));
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_scan_allows_unrelated_ancestor_directory_activity() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("storage");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == root && phase == descriptor_scan::Phase::Scanned && !injected {
                injected = true;
                fs::write(
                    base.join("unrelated-sibling"),
                    b"unrelated ancestor activity",
                )
                .unwrap();
            }
        });
        assert!(injected);
        assert_eq!(result.unwrap(), Some(97));
    }

    /// Activity in a directory above the storage root between its
    /// classification and open is not an archive change (br-7kk8y).
    #[cfg(unix)]
    #[test]
    fn archive_scan_allows_ancestor_activity_between_classification_and_open() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ancestor = base.join("ancestor");
        let root = ancestor.join("storage");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == ancestor && phase == descriptor_scan::Phase::Classified && !injected {
                injected = true;
                fs::write(ancestor.join("unrelated-sibling"), b"unrelated").unwrap();
            }
        });
        assert!(injected);
        assert_eq!(result.unwrap(), Some(97));
    }

    /// The projects directory is enumerated: adding a project between
    /// classification and open must still refuse the scan.
    #[cfg(unix)]
    #[test]
    fn archive_scan_refuses_projects_activity_between_classification_and_open() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("storage");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        let mut injected = false;
        let result = descriptor_scan::scan(&root, &mut |path, phase| {
            if path == root.join("projects")
                && phase == descriptor_scan::Phase::Classified
                && !injected
            {
                injected = true;
                write_canonical_message(&root, "late", "2027", "01", "01__997.md", 997);
            }
        });
        assert!(injected);
        let error = result.expect_err("a projects directory changed before open must not publish");
        assert!(
            error
                .to_string()
                .contains("changed between classification and open"),
            "{error}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn archive_scan_only_requires_search_permission_on_unlisted_ancestors() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let root = dir.path().join("ancestor/storage");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        let unlisted = [
            dir.path().join("ancestor"),
            root.clone(),
            root.join("projects/proj"),
        ];
        for path in &unlisted {
            fs::set_permissions(path, fs::Permissions::from_mode(0o111)).unwrap();
        }
        let result = max_message_id_in_archive(&root);
        for path in &unlisted {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(result.unwrap(), Some(97));
    }

    #[test]
    fn archive_scan_rejects_oversized_frontmatter_and_invalid_ids() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects/proj/messages/2026/05/01__97.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut prefix = b"---json\n".to_vec();
        prefix.extend(std::iter::repeat_n(
            b' ',
            usize::try_from(MAX_FRONTMATTER_PREFIX_BYTES).unwrap(),
        ));
        prefix.extend_from_slice(b"{\"id\":97}\n---\n");
        fs::write(&path, prefix).unwrap();
        let error = max_message_id_in_archive(dir.path())
            .expect_err("oversized frontmatter must fail closed");
        assert!(error.to_string().contains("scan bound"));

        for json in [
            "{}",
            "{\"id\":0}",
            "{\"id\":-1}",
            "{\"id\":1.5}",
            "{\"id\":\"97\"}",
            "{",
        ] {
            fs::write(&path, format!("---json\n{json}\n---\n")).unwrap();
            assert!(
                max_message_id_in_archive(dir.path()).is_err(),
                "invalid ID: {json}"
            );
        }
        fs::write(&path, "---json\r\n{\"id\":97}\r\n---\r\n").unwrap();
        assert_eq!(max_message_id_in_archive(dir.path()).unwrap(), Some(97));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn archive_scan_accepts_trusted_macos_temporary_directory_aliases() {
        for alias in ["/tmp", "/var/tmp"] {
            let dir = tempfile::tempdir_in(alias).unwrap();
            write_canonical_message(dir.path(), "proj", "2026", "05", "01__97.md", 97);
            assert_eq!(max_message_id_in_archive(dir.path()).unwrap(), Some(97));
        }
    }

    #[test]
    fn advance_messages_id_floor_bumps_sequence_and_next_insert() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("floor.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                subject TEXT NOT NULL
            )",
        )
        .unwrap();
        conn.execute_sync(
            "INSERT INTO messages (id, subject) VALUES (?, ?)",
            &[Value::BigInt(10), Value::Text("existing".to_string())],
        )
        .unwrap();

        assert_eq!(
            advance_messages_id_floor(&conn, Some(25)).unwrap(),
            Some(25)
        );

        let rows = conn
            .query_sync(
                "SELECT seq AS seq FROM sqlite_sequence WHERE name = 'messages'",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1, "messages must have one allocator row");
        let seq = rows[0].get_named::<i64>("seq").unwrap();
        assert_eq!(seq, 25);

        conn.execute_sync(
            "INSERT INTO messages (subject) VALUES (?)",
            &[Value::Text("next".to_string())],
        )
        .unwrap();
        let rows = conn
            .query_sync("SELECT MAX(id) AS max_id FROM messages", &[])
            .unwrap();
        let max_id = rows[0].get_named::<i64>("max_id").unwrap();
        assert_eq!(max_id, 26);
    }

    #[test]
    fn advance_messages_id_floor_consolidates_duplicate_sequence_rows() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("duplicate-floor.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 subject TEXT NOT NULL
             );
             INSERT INTO messages (id, subject) VALUES (10, 'existing');
             INSERT INTO sqlite_sequence (name, seq) VALUES ('messages', 7);",
        )
        .unwrap();

        assert_eq!(
            advance_messages_id_floor(&conn, Some(25)).unwrap(),
            Some(25)
        );
        let rows = conn
            .query_sync(
                "SELECT seq FROM sqlite_sequence WHERE name = 'messages'",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1, "duplicate allocator rows must be removed");
        assert_eq!(rows[0].get_named::<i64>("seq").unwrap(), 25);

        conn.execute_raw("INSERT INTO messages (subject) VALUES ('next');")
            .unwrap();
        let rows = conn
            .query_sync("SELECT MAX(id) AS max_id FROM messages", &[])
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("max_id").unwrap(), 26);
    }

    #[test]
    fn stale_id_floor_advance_preserves_newer_committed_sequence() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("stale-floor.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 subject TEXT NOT NULL
             );
             INSERT INTO messages (id, subject) VALUES (10, 'existing');",
        )
        .unwrap();
        let newer = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        let injected = std::cell::Cell::new(false);

        let result = advance_id_floor_with(
            "messages",
            Some(25),
            |sql, params| {
                conn.query_sync(sql, params)
                    .map_err(|error| error.to_string())
            },
            |sql| {
                if !injected.replace(true) {
                    newer
                        .execute_raw(
                            "UPDATE sqlite_sequence SET seq = 100 WHERE name = 'messages';",
                        )
                        .map_err(|error| error.to_string())?;
                }
                conn.execute_raw(sql).map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(
            result, None,
            "the transaction must observe the newer allocator floor and leave it unchanged"
        );
        let rows = conn
            .query_sync(
                "SELECT seq FROM sqlite_sequence WHERE name = 'messages'",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_named::<i64>("seq").unwrap(), 100);
    }

    #[test]
    fn id_floor_transaction_observes_newer_row_with_regressed_sequence() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("stale-row-floor.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 subject TEXT NOT NULL
             );
             INSERT INTO messages (id, subject) VALUES (10, 'existing');",
        )
        .unwrap();
        let newer = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        let injected = std::cell::Cell::new(false);

        let result = advance_id_floor_with(
            "messages",
            Some(25),
            |sql, params| {
                conn.query_sync(sql, params)
                    .map_err(|error| error.to_string())
            },
            |sql| {
                // Deterministically commit a newer explicit-id row at the
                // transaction-admission seam, then model the degraded engine
                // that failed to retain its corresponding sequence advance.
                // Moving BEGIN below the floor reads makes this test repair to
                // 25 and exposes the stale-read bug.
                if sql == "BEGIN IMMEDIATE;" && !injected.replace(true) {
                    newer
                        .execute_raw(
                            "INSERT INTO messages (id, subject) VALUES (100, 'newer');
                             UPDATE sqlite_sequence SET seq = 10 WHERE name = 'messages';",
                        )
                        .map_err(|error| error.to_string())?;
                }
                conn.execute_raw(sql).map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(result, Some(100));
        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS row_count, MAX(seq) AS seq FROM sqlite_sequence \
                 WHERE name = 'messages'",
                &[],
            )
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("row_count").unwrap(), 1);
        assert_eq!(rows[0].get_named::<i64>("seq").unwrap(), 100);
    }

    #[test]
    fn id_floor_admission_failure_preserves_caller_transaction() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("caller-owned-transaction.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 subject TEXT NOT NULL
             );
             CREATE TABLE caller_sentinel (value TEXT NOT NULL);
             INSERT INTO messages (id, subject) VALUES (10, 'existing');
             BEGIN IMMEDIATE;
             INSERT INTO caller_sentinel (value) VALUES ('must-survive');",
        )
        .unwrap();

        let error = advance_messages_id_floor(&conn, Some(25))
            .expect_err("repair must not nest inside a caller-owned transaction");
        assert!(
            error.to_string().contains("begin allocator repair"),
            "unexpected admission error: {error}"
        );
        conn.execute_raw("COMMIT;")
            .expect("the caller must retain ownership of its transaction");

        let observer = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        let rows = observer
            .query_sync("SELECT value FROM caller_sentinel", &[])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get_named::<String>("value").unwrap(),
            "must-survive"
        );
    }

    #[test]
    fn id_floor_mid_repair_failure_rolls_back_owned_transaction() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("mid-repair-rollback.db");
        let conn = SqliteConnection::open_file(db.to_string_lossy().as_ref()).unwrap();
        conn.execute_raw(
            "CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 subject TEXT NOT NULL
             );
             INSERT INTO messages (id, subject) VALUES (10, 'existing');",
        )
        .unwrap();

        let error = advance_id_floor_with(
            "messages",
            Some(25),
            |sql, params| {
                conn.query_sync(sql, params)
                    .map_err(|error| error.to_string())
            },
            |sql| {
                if sql.starts_with("UPDATE sqlite_sequence") {
                    return conn
                        .execute_raw(&format!(
                            "{sql} INSERT INTO missing_repair_failure_table VALUES (1);"
                        ))
                        .map_err(|error| error.to_string());
                }
                conn.execute_raw(sql).map_err(|error| error.to_string())
            },
        )
        .expect_err("injected mid-repair error must propagate");
        assert!(
            error.to_string().contains("repair/advance sqlite_sequence"),
            "unexpected repair error: {error}"
        );

        let rows = conn
            .query_sync(
                "SELECT COUNT(*) AS row_count, MAX(seq) AS seq FROM sqlite_sequence \
                 WHERE name = 'messages'",
                &[],
            )
            .unwrap();
        assert_eq!(rows[0].get_named::<i64>("row_count").unwrap(), 1);
        assert_eq!(rows[0].get_named::<i64>("seq").unwrap(), 10);
        conn.execute_raw("BEGIN IMMEDIATE; ROLLBACK;")
            .expect("repair rollback must leave no transaction open");
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("build allocator test runtime")
            .block_on(future)
    }

    fn seed_from_archive(
        allocator: &MessageIdAllocator,
        storage_root: &Path,
    ) -> Outcome<i64, DbError> {
        block_on(async {
            let cx = Cx::current().expect("runtime installs allocator context");
            allocator.archive_seed(&cx, storage_root).await
        })
    }

    fn expect_seeded(outcome: Outcome<i64, DbError>) -> i64 {
        match outcome {
            Outcome::Ok(floor) => floor,
            other => panic!("expected successful archive seed, got {other:?}"),
        }
    }

    #[test]
    fn archive_seed_scans_once_and_retains_floor() {
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();
        let scans = std::cell::Cell::new(0_u32);
        assert_eq!(alloc.cached_archive_seed().unwrap(), None);
        assert!(alloc.needs_archive_seed());
        let first = expect_seeded(block_on(alloc.archive_seed_with(&cx, || async {
            scans.set(scans.get() + 1);
            Outcome::Ok(50)
        })));
        let second = expect_seeded(block_on(alloc.archive_seed_with(&cx, || async {
            panic!("published archive floor must be reused")
        })));

        assert_eq!(first, 50);
        assert_eq!(second, 50);
        assert_eq!(scans.get(), 1, "the archive scan must run exactly once");
        assert!(!alloc.needs_archive_seed());
        assert_eq!(alloc.cached_archive_seed().unwrap(), Some(50));
        assert!(alloc.retire());
        assert!(alloc.cached_archive_seed().is_err());

        let cold = MessageIdAllocator::new();
        assert!(cold.retire());
        assert!(cold.cached_archive_seed().is_err());
    }

    #[test]
    fn a_retired_allocator_keeps_no_connection() {
        let alloc = MessageIdAllocator::new();
        for (kept, most) in [
            (alloc.visibility_checkers(), 4),
            (alloc.receipt_writers(), 1),
        ] {
            assert!(kept.take().is_none());
            for _ in 0..=most {
                kept.keep(crate::DbConn::open_memory().expect("open memory database"));
            }
            assert_eq!(kept.idle_count(), most);
        }

        // One is in use while a recovery retires the database.
        let in_use = alloc.visibility_checkers().take().expect("an idle checker");
        assert!(alloc.retire());
        alloc.visibility_checkers().keep(in_use);
        for kept in [alloc.visibility_checkers(), alloc.receipt_writers()] {
            assert_eq!(kept.idle_count(), 0);
            assert!(kept.take().is_none());
        }
    }

    #[test]
    fn archive_seed_clamps_negative_scan_results_to_zero() {
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();
        assert_eq!(
            expect_seeded(block_on(
                alloc.archive_seed_with(&cx, || async { Outcome::Ok(-7) })
            )),
            0,
            "a scan can never publish a negative floor"
        );
        assert!(!alloc.needs_archive_seed());
    }

    #[test]
    fn archive_seed_retries_real_scan_after_frontmatter_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects/proj/messages/2026/05/01__40.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not canonical frontmatter").unwrap();
        let alloc = MessageIdAllocator::new();
        let first = seed_from_archive(&alloc, dir.path());
        let Outcome::Err(error) = first else {
            panic!("malformed archive must fail the seed")
        };
        assert!(error.to_string().contains("frontmatter"));
        assert!(alloc.needs_archive_seed());
        let refusal = archive_scan_refusal(dir.path()).expect("the refusal is remembered");
        assert!(refusal.contains("01__40.md"), "{refusal}");

        fs::write(&path, "---json\n{\"id\":40}\n---\n").unwrap();
        assert_eq!(expect_seeded(seed_from_archive(&alloc, dir.path())), 40);
        assert!(!alloc.needs_archive_seed());
        assert_eq!(archive_scan_refusal(dir.path()), None);
    }

    #[test]
    fn a_damaged_message_file_still_reserves_the_id_in_its_name() {
        const FIRST: &str = "2026-12-01T10-00-00Z__first__40.md";
        const LAST: &str = "2026-12-01T10-00-01Z__last__97.md";
        for contents in [
            "",
            "---json\n{\"id\": 97, \"subj",
            "---json\n{broken\n---\n",
            "---json\n{\"subject\": \"no id\"}\n---\n",
            "no envelope at all",
        ] {
            let dir = tempdir().unwrap();
            let root = dir.path();
            write_canonical_message(root, "a", "2026", "12", FIRST, 40);
            write_canonical_message(root, "b", "2026", "12", LAST, 97);
            let damaged = root.join("projects/b/messages/2026/12").join(LAST);
            let intact = fs::read(&damaged).unwrap();
            fs::write(&damaged, contents).unwrap();

            let alloc = MessageIdAllocator::new();
            let seed = expect_seeded(seed_from_archive(&alloc, root));
            assert_eq!(seed, 97, "{contents:?}");
            assert_eq!(
                damaged_message_files(root),
                std::slice::from_ref(&damaged),
                "{contents:?}"
            );
            #[cfg(unix)]
            {
                // Recovery decisions keep reading contents only.
                let (inventory, floor) = scan_startup_archive(root).unwrap();
                assert_eq!(floor, Some(97), "{contents:?}");
                assert_eq!(inventory.latest_message_id, Some(40), "{contents:?}");
                assert_eq!(
                    inventory,
                    crate::reconstruct::scan_archive_message_inventory(root),
                    "{contents:?}"
                );
            }

            fs::write(&damaged, &intact).unwrap();
            assert!(damaged_message_files(root).is_empty(), "{contents:?}");
        }
    }

    #[test]
    fn only_a_complete_message_file_name_carries_an_id() {
        let id = |name: &str| message_id_in_file_name(Path::new(name));
        assert_eq!(id("2026-12-01T10-00-00Z__hello__40.md"), Some(40));
        assert_eq!(id("2026-12-01T10-00-00Z__a__b__40.md"), Some(40));
        for name in [
            "40.md",
            "01__40.md",
            // A message without an id whose subject is a number.
            "2026-12-01T10-00-00Z__40.md",
            "2026-13-01T10-00-00Z__hello__40.md",
            "2026-12-01T10-00-00Z____40.md",
            "2026-12-01T10-00-00Z__hello__.md",
            "2026-12-01T10-00-00Z__hello__0.md",
            "2026-12-01T10-00-00Z__hello__040.md",
            "2026-12-01T10-00-00Z__hello__-4.md",
            "2026-12-01T10-00-00Z__hello__9223372036854775808.md",
            "2026-12-01T10-00-00Z__hello__40.txt",
        ] {
            assert_eq!(id(name), None, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn archive_seed_retries_after_canonical_symlink_scan_error() {
        use std::os::unix::fs::symlink;

        let bad = tempdir().unwrap();
        let target = bad.path().join("target.md");
        fs::write(&target, "---json\n{\"id\":88}\n---\n").unwrap();
        let link = bad.path().join("projects/proj/messages/2026/05/01__88.md");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        let good = tempdir().unwrap();
        write_canonical_message(good.path(), "proj", "2026", "05", "01__88.md", 88);
        let alloc = MessageIdAllocator::new();
        let first = seed_from_archive(&alloc, bad.path());
        assert!(matches!(
            first,
            Outcome::Err(error) if error.to_string().contains("symlinks are not authoritative")
        ));
        assert!(alloc.needs_archive_seed());

        assert_eq!(expect_seeded(seed_from_archive(&alloc, good.path())), 88);
        assert!(!alloc.needs_archive_seed());
    }

    #[cfg(unix)]
    #[test]
    fn archive_seed_does_not_publish_a_floor_from_a_replaced_year() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("storage");
        let foreign = base.join("foreign");
        write_canonical_message(&root, "proj", "2026", "05", "01__97.md", 97);
        write_canonical_message(&foreign, "proj", "2026", "05", "01__7.md", 7);
        let year = root.join("projects/proj/messages/2026");
        let displaced = base.join("retained-year");
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();
        let injected = std::cell::Cell::new(false);

        let first = block_on(alloc.archive_seed_with(&cx, || async {
            match descriptor_scan::scan(&root, &mut |path, phase| {
                if path == year
                    && phase == descriptor_scan::Phase::Classified
                    && !injected.replace(true)
                {
                    fs::rename(&year, &displaced).unwrap();
                    std::os::unix::fs::symlink(foreign.join("projects/proj/messages/2026"), &year)
                        .unwrap();
                }
            }) {
                Ok(floor) => Outcome::Ok(floor.unwrap_or(0)),
                Err(error) => Outcome::Err(error),
            }
        }));

        assert!(injected.get());
        assert!(matches!(first, Outcome::Err(_)));
        assert!(alloc.needs_archive_seed());
        assert_eq!(alloc.cached_archive_seed().unwrap(), None);
        fs::rename(&year, base.join("retained-year-link")).unwrap();
        fs::rename(&displaced, &year).unwrap();
        assert_eq!(expect_seeded(seed_from_archive(&alloc, &root)), 97);
        assert_eq!(alloc.cached_archive_seed().unwrap(), Some(97));
    }

    #[test]
    fn runtime_unavailable_archive_scan_falls_back_to_inline_scan() {
        // A `Cx` without a live runtime (`Cx::for_testing`, runtime-less
        // embedders) cannot admit blocking tasks. The archive scan must then
        // run inline and still seed the floor correctly — failing closed here
        // broke every message-creating tool call in the conformance harness.
        let dir = tempdir().unwrap();
        write_canonical_message(dir.path(), "proj", "2026", "05", "01__88.md", 88);
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();

        let seeded = block_on(alloc.archive_seed(&cx, dir.path()));
        assert_eq!(
            expect_seeded(seeded),
            88,
            "inline scan must seed the archive floor"
        );
        assert!(!alloc.needs_archive_seed());
    }

    #[test]
    fn retirement_during_awaited_archive_seed_prevents_publication() {
        let alloc = Arc::new(MessageIdAllocator::new());
        let worker_alloc = Arc::clone(&alloc);
        let scan_started = Arc::new(std::sync::Barrier::new(2));
        let scan_release = Arc::new(std::sync::Barrier::new(2));
        let worker_started = Arc::clone(&scan_started);
        let worker_release = Arc::clone(&scan_release);
        let handle = std::thread::spawn(move || {
            let cx = Cx::for_testing();
            block_on(worker_alloc.archive_seed_with(&cx, || async move {
                worker_started.wait();
                worker_release.wait();
                Outcome::Ok(90)
            }))
        });

        scan_started.wait();
        assert!(
            alloc.retire(),
            "first retirement must publish terminal state"
        );
        scan_release.wait();
        assert!(matches!(
            handle.join().expect("join allocator worker"),
            Outcome::Err(error) if error.to_string().contains("retired after database recovery")
        ));
        assert!(!alloc.needs_archive_seed());
    }

    #[test]
    fn archive_seed_preserves_cancelled_outcome_and_retries() {
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();
        let expected = CancelReason::user("injected archive cancellation");
        let first = block_on(alloc.archive_seed_with(&cx, || {
            let expected = expected.clone();
            async move { Outcome::Cancelled(expected) }
        }));
        let Outcome::Cancelled(observed) = first else {
            panic!("cancellation must retain its Outcome variant")
        };
        assert_eq!(observed, expected);
        assert!(alloc.needs_archive_seed());
        assert_eq!(
            expect_seeded(block_on(
                alloc.archive_seed_with(&cx, || async { Outcome::Ok(40) })
            )),
            40
        );
    }

    #[test]
    fn archive_seed_preserves_panicked_outcome_and_retries() {
        let alloc = MessageIdAllocator::new();
        let cx = Cx::for_testing();
        let expected = PanicPayload::new("injected archive panic");
        let first = block_on(alloc.archive_seed_with(&cx, || {
            let expected = expected.clone();
            async move { Outcome::Panicked(expected) }
        }));
        let Outcome::Panicked(observed) = first else {
            panic!("panic must retain its Outcome variant")
        };
        assert_eq!(observed, expected);
        assert!(alloc.needs_archive_seed());
        assert_eq!(
            expect_seeded(block_on(
                alloc.archive_seed_with(&cx, || async { Outcome::Ok(40) })
            )),
            40
        );
    }
}
