//! Durable, cross-process admission for automatic backups (GH#326).
//!
//! A synced intent precedes every export and the advisory lock is held until
//! completion. A killed worker therefore leaves a bounded cooldown, rather
//! than forgetting the failed copy on the next startup. Explicit operator
//! backup/recovery commands are not gated here.
//!
//! Two checksummed slots share one permanent inode. Updating the inactive slot
//! never truncates, replaces, or deletes the locked file. Interrupted completion
//! writes retain the preceding admitted intent. Both invalid slots fail closed
//! for automatic backup admission only; this is not evidence of live corruption.
//!
//! Version 2 also retains the verified-refresh anchor (br-kp1in.36). Restarting
//! between quick cycles must not postpone verification metadata forever. The
//! anchor is a scheduling hint, not proof that a backup is healthy. Version 1
//! records remain readable and acquire the new field on ordinary publication;
//! mixed slots retain the same consecutive-generation and checksum checks.
//! Version 3 reserves one verified repair export when historical retention is
//! already over budget (GH#359). The reservation is synced before the exporter
//! runs and remains spent through failure, interruption, and restart. Only a
//! successful ordinary retention admission can clear it. Older binaries refuse
//! version 3 instead of overlooking this bound; version 1 and 2 records remain
//! readable without forgiving any outstanding retry debt.

use super::schedule::{
    BACKUP_RETENTION_DEFERRED_RETRY, BACKUP_RETRY_INITIAL, BACKUP_RETRY_MAX, BackupCompletion,
    BackupKind,
};
use super::{BACKUP_MAX_AGE_SECS, BackupParentAdmission};
use sha2::{Digest as _, Sha256};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use nix::fcntl::{AtFlags, OFlag, open, openat};
use nix::sys::stat::{Mode, SFlag, fstatat};

const SLOT_BYTES: usize = 128;
const PAYLOAD_BYTES: usize = SLOT_BYTES - 32;
const JOURNAL_BYTES: usize = SLOT_BYTES * 2;
const MAGIC: &[u8; 8] = b"AMBACK03";
const REFRESH_MAGIC: &[u8; 8] = b"AMBACK02";
const LEGACY_MAGIC: &[u8; 8] = b"AMBACK01";
const DIRECTORY_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct State {
    sequence: u64,
    failures: u32,
    verified_pending: bool,
    in_flight: bool,
    retention_repair_reserved: bool,
    recorded_at: u64,
    delay_secs: u64,
    // First non-failed proactive completion, then the last verified
    // publication. Zero means no anchor was recorded, including v1 records.
    verification_anchor: u64,
}

impl State {
    fn remaining(self, now: u64) -> u64 {
        // A reversed wall clock is never permission to retry immediately.
        self.delay_secs
            .saturating_sub(now.saturating_sub(self.recorded_at))
    }

    fn verification_due(self, now: u64) -> bool {
        self.verification_anchor != 0
            && (now < self.verification_anchor
                || now.saturating_sub(self.verification_anchor) >= BACKUP_MAX_AGE_SECS)
    }

    fn encode(self) -> [u8; SLOT_BYTES] {
        let mut bytes = [0_u8; SLOT_BYTES];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..16].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.failures.to_le_bytes());
        bytes[20] = u8::from(self.verified_pending)
            | (u8::from(self.in_flight) << 1)
            | (u8::from(self.retention_repair_reserved) << 2);
        bytes[24..32].copy_from_slice(&self.recorded_at.to_le_bytes());
        bytes[32..40].copy_from_slice(&self.delay_secs.to_le_bytes());
        bytes[40..48].copy_from_slice(&self.verification_anchor.to_le_bytes());
        let digest = Sha256::digest(&bytes[..PAYLOAD_BYTES]);
        bytes[PAYLOAD_BYTES..].copy_from_slice(&digest);
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != SLOT_BYTES {
            return None;
        }
        let legacy = &bytes[..8] == LEGACY_MAGIC;
        let refresh = &bytes[..8] == REFRESH_MAGIC;
        let reserved_start = if legacy { 40 } else { 48 };
        let flags = if legacy || refresh { 3 } else { 7 };
        if (!legacy && !refresh && &bytes[..8] != MAGIC)
            || bytes[20] & !flags != 0
            || bytes[21..24].iter().any(|byte| *byte != 0)
            || bytes[reserved_start..PAYLOAD_BYTES]
                .iter()
                .any(|byte| *byte != 0)
            || Sha256::digest(&bytes[..PAYLOAD_BYTES])[..] != bytes[PAYLOAD_BYTES..]
        {
            return None;
        }
        let state = Self {
            sequence: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            failures: u32::from_le_bytes(bytes[16..20].try_into().ok()?),
            verified_pending: bytes[20] & 1 != 0,
            in_flight: bytes[20] & 2 != 0,
            retention_repair_reserved: bytes[20] & 4 != 0,
            recorded_at: u64::from_le_bytes(bytes[24..32].try_into().ok()?),
            delay_secs: u64::from_le_bytes(bytes[32..40].try_into().ok()?),
            verification_anchor: if legacy {
                0
            } else {
                u64::from_le_bytes(bytes[40..48].try_into().ok()?)
            },
        };
        if state.sequence == 0
            || state.delay_secs > BACKUP_RETRY_MAX.as_secs()
            || (state.in_flight
                && (state.failures == 0 || state.delay_secs != BACKUP_RETRY_MAX.as_secs()))
        {
            return None;
        }
        Some(state)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn unix_seconds() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| invalid("automatic backup journal: wall clock predates the Unix epoch"))
}

/// Open every ancestor through its retained parent; never follow a late
/// user-controlled directory or leaf symlink while opening the journal.
fn open_parent(sqlite_path: &Path) -> io::Result<File> {
    if !sqlite_path.is_absolute() {
        return Err(invalid(
            "automatic backup journal requires an absolute mailbox path",
        ));
    }
    let parent = sqlite_path
        .parent()
        .ok_or_else(|| invalid("mailbox has no parent"))?;
    #[cfg(target_os = "macos")]
    let physical_parent = {
        let mut physical = parent.to_path_buf();
        for (alias, target) in [
            ("/var", "/private/var"),
            ("/tmp", "/private/tmp"),
            ("/etc", "/private/etc"),
        ] {
            let alias = Path::new(alias);
            if let Ok(tail) = parent.strip_prefix(alias)
                && mcp_agent_mail_core::disk::is_trusted_system_directory_alias(alias)
            {
                physical = Path::new(target).join(tail);
                break;
            }
        }
        physical
    };
    #[cfg(target_os = "macos")]
    let parent = physical_parent.as_path();

    let mut directory = File::from(open("/", DIRECTORY_FLAGS, Mode::empty())?);
    for component in parent.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => {
                directory = File::from(openat(&directory, name, DIRECTORY_FLAGS, Mode::empty())?);
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(invalid("automatic backup journal refuses parent traversal"));
            }
        }
    }
    let source = fstatat(
        &directory,
        sqlite_path
            .file_name()
            .ok_or_else(|| invalid("mailbox has no filename"))?,
        AtFlags::AT_SYMLINK_NOFOLLOW,
    )?;
    if source.st_mode & SFlag::S_IFMT.bits() != SFlag::S_IFREG.bits() {
        return Err(invalid(
            "automatic backup journal requires a regular mailbox file",
        ));
    }
    Ok(directory)
}

/// Owns one mailbox's cross-process backup lock through the entire export.
/// Drop releases only the descriptor/lock. It never removes the durable intent.
pub(super) struct AutomaticBackupLease {
    file: File,
    parent: File,
    leaf: OsString,
    state: State,
    kind: BackupKind,
    previous_failures: u32,
    previous_delay: u64,
}

impl AutomaticBackupLease {
    pub(super) fn try_begin(
        sqlite_path: &Path,
        requested: BackupKind,
        admission: &BackupParentAdmission,
    ) -> io::Result<Option<Self>> {
        Self::try_begin_admitted_at(
            sqlite_path,
            requested,
            admission,
            unix_seconds()?,
            || {},
            || {},
        )
    }

    fn try_begin_admitted_at(
        sqlite_path: &Path,
        requested: BackupKind,
        admission: &BackupParentAdmission,
        now: u64,
        after_token_check: impl FnOnce(),
        after_parent_open: impl FnOnce(),
    ) -> io::Result<Option<Self>> {
        admission.revalidate_for(sqlite_path)?;
        after_token_check();
        // Preserve the journal's no-follow walk and regular-primary check.
        // Another real directory can occupy the pathname after token validation,
        // so bind the captured inode before creating or updating any journal.
        let observed_parent = open_parent(sqlite_path)?;
        after_parent_open();
        let parent = admission.retained_parent().try_clone()?;
        let expected = parent.metadata()?;
        let observed = observed_parent.metadata()?;
        if !expected.is_dir()
            || !observed.is_dir()
            || expected.dev() != observed.dev()
            || expected.ino() != observed.ino()
        {
            return Err(invalid(
                "automatic backup journal parent differs from exporter admission",
            ));
        }
        // All control I/O and both durability syncs use this retained admission
        // directory, even if the configured pathname is replaced again.
        Self::try_begin_in_parent(sqlite_path, requested, now, parent)
    }

    #[cfg(test)]
    pub(super) fn try_begin_at(
        sqlite_path: &Path,
        requested: BackupKind,
        now: u64,
    ) -> io::Result<Option<Self>> {
        let parent = open_parent(sqlite_path)?;
        Self::try_begin_in_parent(sqlite_path, requested, now, parent)
    }

    fn try_begin_in_parent(
        sqlite_path: &Path,
        requested: BackupKind,
        now: u64,
        parent: File,
    ) -> io::Result<Option<Self>> {
        let mut leaf = sqlite_path
            .file_name()
            .ok_or_else(|| invalid("mailbox has no filename"))?
            .to_os_string();
        leaf.push(".automatic-backup-state");
        let file = File::from(openat(
            &parent,
            leaf.as_os_str(),
            OFlag::O_RDWR
                | OFlag::O_CREAT
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK
                | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?);
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        }
        let mut lease = Self {
            file,
            parent,
            leaf,
            state: State::default(),
            kind: requested,
            previous_failures: 0,
            previous_delay: 0,
        };
        lease.validate_entry()?;
        lease.state = lease.read_state()?;
        let verification_requested =
            requested == BackupKind::Verified || lease.state.verification_due(now);
        let pending_changed = verification_requested && !lease.state.verified_pending;
        lease.state.verified_pending |= verification_requested;
        // Retain the entire outstanding delay after a backwards wall-clock
        // step, but anchor it once to the corrected clock. Otherwise a bad
        // future timestamp can block automatic backups for days or years.
        // Subsequent forward-moving polls must not keep sliding this window.
        let clock_rebased = now < lease.state.recorded_at;
        if clock_rebased {
            lease.state.recorded_at = now;
        }
        if lease.state.remaining(now) > 0 {
            if pending_changed || clock_rebased {
                // Neither a due verification nor a clock correction clears
                // failure debt. Persist both before releasing the lease.
                lease.persist()?;
            }
            return Ok(None);
        }
        lease.kind = if lease.state.verified_pending {
            BackupKind::Verified
        } else {
            requested
        };
        lease.previous_failures = lease.state.failures;
        lease.previous_delay = lease.state.delay_secs;
        lease.state.failures = lease.state.failures.saturating_add(1);
        lease.state.in_flight = true;
        lease.state.recorded_at = now;
        // Completion time is unknowable after a kill. Reserve the maximum
        // window before starting; a live worker is additionally protected by
        // its held lock, even if export takes longer than this window.
        lease.state.delay_secs = BACKUP_RETRY_MAX.as_secs();
        lease.persist()?; // No producer is called until both syncs succeed.
        Ok(Some(lease))
    }

    pub(super) const fn kind(&self) -> BackupKind {
        self.kind
    }

    /// The one over-budget export is gone until ordinary admission fits again.
    pub(super) const fn retention_repair_spent(&self) -> bool {
        self.state.retention_repair_reserved
    }

    /// Request a verified repair without yet spending its export allowance.
    /// Snapshot contention or live verification can still defer before any
    /// staging begins; those non-export attempts need no additional disk slot.
    pub(super) fn prepare_retention_repair(&mut self) -> io::Result<()> {
        if self.state.retention_repair_reserved {
            return Err(invalid(
                "automatic backup retention repair was already attempted; existing recovery evidence remains over budget, so no additional export was started",
            ));
        }
        self.kind = BackupKind::Verified;
        if !self.state.verified_pending {
            self.state.verified_pending = true;
            self.persist()?;
        }
        Ok(())
    }

    /// Spend the single over-budget publication slot before entering a real
    /// verified exporter. A completion (including success) never replenishes
    /// this slot: retention must first prove that ordinary admission fits.
    pub(super) fn reserve_retention_repair(&mut self) -> io::Result<()> {
        if self.state.retention_repair_reserved {
            return Err(invalid(
                "automatic backup retention repair was already attempted; existing recovery evidence remains over budget, so no additional export was started",
            ));
        }
        self.state.retention_repair_reserved = true;
        self.state.verified_pending = true;
        self.kind = BackupKind::Verified;
        self.persist()
    }

    /// The caller must have just obtained normal periodic admission while
    /// holding the parent exporter lease. That observed capacity, rather than
    /// elapsed time or a claimed successful export, replenishes the repair slot.
    pub(super) fn clear_retention_repair_after_admission(&mut self) -> io::Result<()> {
        if self.state.retention_repair_reserved {
            self.state.retention_repair_reserved = false;
            self.persist()?;
        }
        Ok(())
    }

    pub(super) fn finish(self, completion: BackupCompletion) -> io::Result<()> {
        self.finish_at(completion, unix_seconds()?)
    }

    fn finish_at(mut self, completion: BackupCompletion, now: u64) -> io::Result<()> {
        match completion {
            BackupCompletion::Published => {
                self.state.failures = 0;
                self.state.delay_secs = 0;
                if self.kind == BackupKind::Verified {
                    self.state.verified_pending = false;
                    self.state.verification_anchor = now;
                } else if self.state.verification_anchor == 0 {
                    self.state.verification_anchor = now;
                }
            }
            BackupCompletion::Failed => {
                let exponent = self.state.failures.saturating_sub(1).min(31);
                self.state.delay_secs = BACKUP_RETRY_INITIAL
                    .saturating_mul(1_u32 << exponent)
                    .min(BACKUP_RETRY_MAX)
                    .as_secs();
            }
            BackupCompletion::RetentionDeferred => {
                // Ordinary bounded retention deferral happened before any
                // export started. Preserve prior failure debt/backoff and any
                // pending verified obligation without escalating fresh
                // deferrals into multi-hour export-failure backoff.
                self.state.failures = self.previous_failures;
                self.state.delay_secs = self
                    .previous_delay
                    .max(BACKUP_RETENTION_DEFERRED_RETRY.as_secs());
            }
            BackupCompletion::Skipped => {
                self.state.failures = self.previous_failures;
                self.state.delay_secs =
                    if self.kind == BackupKind::Verified || self.previous_failures > 0 {
                        self.previous_delay.max(BACKUP_RETRY_INITIAL.as_secs())
                    } else {
                        0
                    };
                if self.kind == BackupKind::Proactive && self.state.verification_anchor == 0 {
                    self.state.verification_anchor = now;
                }
            }
        }
        self.state.in_flight = false;
        self.state.recorded_at = now;
        self.persist()
    }

    // stat field widths differ across Unix targets (macOS st_dev is i32); std's
    // dev() widens with the same `as u64`, so both sides compare alike.
    #[allow(clippy::unnecessary_cast, clippy::cast_sign_loss)]
    fn validate_entry(&self) -> io::Result<()> {
        let opened = self.file.metadata()?;
        let named = fstatat(
            &self.parent,
            self.leaf.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )?;
        if !opened.is_file()
            || opened.nlink() != 1
            || opened.mode() & 0o077 != 0
            || opened.len() > JOURNAL_BYTES as u64
            || named.st_nlink != 1
            || named.st_mode & 0o077 != 0
            || named.st_mode & SFlag::S_IFMT.bits() != SFlag::S_IFREG.bits()
            || opened.dev() != named.st_dev as u64
            || opened.ino() != named.st_ino as u64
        {
            return Err(invalid(
                "automatic backup journal is not a private, exclusive, unchanged regular file",
            ));
        }
        Ok(())
    }

    fn read_state(&mut self) -> io::Result<State> {
        let length = usize::try_from(self.file.metadata()?.len())
            .map_err(|_| invalid("automatic backup journal is oversized"))?;
        if length > JOURNAL_BYTES {
            return Err(invalid("automatic backup journal is oversized"));
        }
        if length == 0 {
            return Ok(State::default());
        }
        let mut bytes = [0_u8; JOURNAL_BYTES];
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_exact(&mut bytes[..length])?;
        let (slots, _) = bytes.as_chunks::<SLOT_BYTES>();
        for slot in slots {
            if slot.starts_with(b"AMBACK")
                && &slot[..8] != MAGIC
                && &slot[..8] != REFRESH_MAGIC
                && &slot[..8] != LEGACY_MAGIC
            {
                return Err(invalid(
                    "automatic backup journal uses an unsupported version",
                ));
            }
        }
        let first = State::decode(&bytes[..SLOT_BYTES]);
        let second = State::decode(&bytes[SLOT_BYTES..]);
        if first.is_some_and(|state| state.sequence % 2 != 0)
            || second.is_some_and(|state| state.sequence % 2 != 1)
        {
            return Err(invalid(
                "automatic backup journal has misplaced generations",
            ));
        }
        match (first, second) {
            (Some(a), Some(b)) => {
                if a.sequence.abs_diff(b.sequence) != 1 {
                    return Err(invalid(
                        "automatic backup journal has ambiguous generations",
                    ));
                }
                Ok(if a.sequence > b.sequence { a } else { b })
            }
            (Some(state), None) | (None, Some(state)) => Ok(state),
            (None, None) => Err(invalid(
                "automatic backup journal has no intact supported record; inspect it before retrying automatic exports",
            )),
        }
    }

    fn persist(&mut self) -> io::Result<()> {
        self.validate_entry()?;
        self.state.sequence = self
            .state
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("automatic backup journal generation exhausted"))?;
        let offset = (self.state.sequence % 2) * SLOT_BYTES as u64;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&self.state.encode())?;
        self.file.sync_all()?;
        self.parent.sync_all()?;
        self.validate_entry()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;
    use std::process::Command;

    const NOW: u64 = 1_800_000_000;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("private fixture");
        let database = directory.path().join("storage.sqlite3");
        fs::write(&database, b"untouched mailbox sentinel").expect("seed mailbox");
        (directory, database)
    }

    fn journal_path(database: &Path) -> PathBuf {
        let mut path = database.as_os_str().to_os_string();
        path.push(".automatic-backup-state");
        PathBuf::from(path)
    }

    fn begin(database: &Path, kind: BackupKind, now: u64) -> AutomaticBackupLease {
        AutomaticBackupLease::try_begin_at(database, kind, now)
            .expect("admission IO")
            .expect("eligible admission")
    }

    struct JournalParents {
        _root: tempfile::TempDir,
        active: PathBuf,
        original: PathBuf,
        replacement: PathBuf,
        primary: PathBuf,
    }

    impl JournalParents {
        fn new(existing_foreign_journal: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let physical_root = root.path().canonicalize().unwrap();
            let active = physical_root.join("active");
            let replacement = physical_root.join("replacement");
            fs::create_dir(&active).unwrap();
            fs::create_dir(&replacement).unwrap();
            let primary = active.join("storage.sqlite3");
            let foreign = replacement.join("storage.sqlite3");
            fs::write(&primary, b"admitted mailbox").unwrap();
            fs::write(&foreign, b"foreign mailbox").unwrap();
            if existing_foreign_journal {
                begin(&foreign, BackupKind::Verified, NOW)
                    .finish_at(BackupCompletion::Published, NOW)
                    .unwrap();
            }
            Self {
                _root: root,
                active,
                original: physical_root.join("original"),
                replacement,
                primary,
            }
        }

        fn replace(&self) {
            fs::rename(&self.active, &self.original).unwrap();
            fs::rename(&self.replacement, &self.active).unwrap();
        }

        fn restore(&self) {
            fs::rename(&self.active, &self.replacement).unwrap();
            fs::rename(&self.original, &self.active).unwrap();
        }
    }

    fn journal_namespace_bytes(root: &Path) -> std::collections::BTreeMap<OsString, Vec<u8>> {
        fs::read_dir(root)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    #[test]
    fn admitted_journal_refuses_replaced_and_restored_captured_parents() {
        for existing_foreign_journal in [false, true] {
            for restore_before_compare in [false, true] {
                let parents = JournalParents::new(existing_foreign_journal);
                let foreign = journal_namespace_bytes(&parents.replacement);
                super::super::backup_budget::with_admission(&parents.primary, |admission| {
                    let admission = admission.unwrap();
                    let error = AutomaticBackupLease::try_begin_admitted_at(
                        &parents.primary,
                        BackupKind::Verified,
                        admission,
                        NOW + 1,
                        || parents.replace(),
                        || {
                            if restore_before_compare {
                                parents.restore();
                                // The spelling is valid again, but the journal
                                // walk captured the foreign directory in between.
                                admission.revalidate_for(&parents.primary).unwrap();
                            }
                        },
                    )
                    .err()
                    .expect("journal acquisition must compare the captured parent inode");
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    assert!(
                        error
                            .to_string()
                            .contains("parent differs from exporter admission")
                    );
                    if !restore_before_compare {
                        assert_eq!(journal_namespace_bytes(&parents.active), foreign);
                        parents.restore();
                    }
                    assert_eq!(journal_namespace_bytes(&parents.replacement), foreign);
                    assert_eq!(fs::read_dir(&parents.active).unwrap().count(), 1);
                    assert!(!journal_path(&parents.primary).exists());

                    // A restored, genuinely admitted directory can still reserve
                    // one durable repair; reopening it must retain that debt.
                    let mut lease = AutomaticBackupLease::try_begin(
                        &parents.primary,
                        BackupKind::Verified,
                        admission,
                    )
                    .unwrap()
                    .unwrap();
                    lease.reserve_retention_repair().unwrap();
                    lease.finish(BackupCompletion::Published).unwrap();
                    let mut restarted = AutomaticBackupLease::try_begin(
                        &parents.primary,
                        BackupKind::Verified,
                        admission,
                    )
                    .unwrap()
                    .unwrap();
                    assert!(restarted.retention_repair_spent());
                    assert!(restarted.reserve_retention_repair().is_err());
                    assert_eq!(journal_namespace_bytes(&parents.replacement), foreign);
                    assert_eq!(fs::read(&parents.primary).unwrap(), b"admitted mailbox");
                    Ok(())
                })
                .unwrap();
            }
        }
    }

    #[test]
    fn admitted_journal_completion_keeps_repair_state_in_original_parent() {
        let parents = JournalParents::new(true);
        let foreign = journal_namespace_bytes(&parents.replacement);
        super::super::backup_budget::with_admission(&parents.primary, |admission| {
            let admission = admission.unwrap();
            let mut lease =
                AutomaticBackupLease::try_begin(&parents.primary, BackupKind::Verified, admission)
                    .unwrap()
                    .unwrap();
            lease.reserve_retention_repair().unwrap();
            parents.replace();
            assert!(admission.revalidate_for(&parents.primary).is_err());
            lease.finish(BackupCompletion::Published).unwrap();
            assert_eq!(journal_namespace_bytes(&parents.active), foreign);
            parents.restore();
            let mut restarted =
                AutomaticBackupLease::try_begin(&parents.primary, BackupKind::Verified, admission)
                    .unwrap()
                    .unwrap();
            assert!(restarted.retention_repair_spent());
            assert!(restarted.reserve_retention_repair().is_err());
            assert_eq!(journal_namespace_bytes(&parents.replacement), foreign);
            assert_eq!(fs::read(&parents.primary).unwrap(), b"admitted mailbox");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn admitted_journal_preserves_no_follow_ancestor_validation() {
        let root = tempfile::tempdir().unwrap();
        let physical_root = root.path().canonicalize().unwrap();
        let real = physical_root.join("real");
        let parent = real.join("mailbox");
        fs::create_dir_all(&parent).unwrap();
        let primary = parent.join("storage.sqlite3");
        fs::write(&primary, b"mailbox behind a real directory").unwrap();
        let alias = physical_root.join("alias");
        symlink(&real, &alias).unwrap();
        let aliased_primary = alias.join("mailbox/storage.sqlite3");
        super::super::backup_budget::with_admission(&aliased_primary, |admission| {
            let admission = admission.unwrap();
            admission.revalidate_for(&aliased_primary).unwrap();
            assert!(
                AutomaticBackupLease::try_begin(&aliased_primary, BackupKind::Verified, admission,)
                    .is_err()
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        assert!(!journal_path(&primary).exists());
        super::super::backup_budget::with_admission(&primary, |admission| {
            AutomaticBackupLease::try_begin(&primary, BackupKind::Verified, admission.unwrap())
                .unwrap()
                .unwrap()
                .finish(BackupCompletion::Published)
                .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read(&primary).unwrap(),
            b"mailbox behind a real directory"
        );
    }

    fn legacy_record(state: State) -> [u8; SLOT_BYTES] {
        let mut bytes = state.encode();
        bytes[..8].copy_from_slice(LEGACY_MAGIC);
        bytes[40..48].fill(0);
        let digest = Sha256::digest(&bytes[..PAYLOAD_BYTES]);
        bytes[PAYLOAD_BYTES..].copy_from_slice(&digest);
        bytes
    }

    #[test]
    fn one_retention_repair_survives_every_completion_and_restart() {
        for completion in [
            None,
            Some(BackupCompletion::Published),
            Some(BackupCompletion::Skipped),
            Some(BackupCompletion::Failed),
        ] {
            let (_directory, database) = fixture();
            let mut lease = begin(&database, BackupKind::Proactive, NOW);
            lease.reserve_retention_repair().unwrap();
            assert_eq!(lease.kind(), BackupKind::Verified);
            assert!(lease.state.retention_repair_reserved);
            assert!(lease.state.verified_pending);
            assert_eq!(lease.state.sequence, 2);
            match completion {
                Some(completion) => lease.finish_at(completion, NOW).unwrap(),
                None => drop(lease),
            }

            let retry_at = NOW + BACKUP_RETRY_MAX.as_secs();
            let mut retry = begin(&database, BackupKind::Proactive, retry_at);
            assert!(
                retry.reserve_retention_repair().is_err(),
                "{completion:?} cannot replenish the over-budget repair slot"
            );
            assert!(retry.state.retention_repair_reserved);
            retry.finish_at(BackupCompletion::Failed, retry_at).unwrap();
            let mut next = begin(
                &database,
                BackupKind::Verified,
                retry_at + BACKUP_RETRY_MAX.as_secs(),
            );
            assert!(next.reserve_retention_repair().is_err());
            // Production calls this only after observed normal quota admission.
            next.clear_retention_repair_after_admission().unwrap();
            next.reserve_retention_repair().unwrap();
            assert_eq!(next.kind(), BackupKind::Verified);
            assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
        }
    }

    #[test]
    fn pre_export_deferral_keeps_the_repair_allowance_unused_after_restart() {
        for completion in [
            None,
            Some(BackupCompletion::Skipped),
            Some(BackupCompletion::Failed),
        ] {
            let (_directory, database) = fixture();
            let mut lease = begin(&database, BackupKind::Proactive, NOW);
            lease.prepare_retention_repair().unwrap();
            assert_eq!(lease.kind(), BackupKind::Verified);
            assert!(lease.state.verified_pending);
            assert!(!lease.state.retention_repair_reserved);
            match completion {
                Some(completion) => lease.finish_at(completion, NOW).unwrap(),
                None => drop(lease),
            }
            let mut retry = begin(
                &database,
                BackupKind::Proactive,
                NOW + BACKUP_RETRY_MAX.as_secs(),
            );
            assert_eq!(retry.kind(), BackupKind::Verified);
            retry.prepare_retention_repair().unwrap();
            retry.reserve_retention_repair().unwrap();
            assert!(retry.state.retention_repair_reserved);
            assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
        }
    }

    #[test]
    fn interrupted_repair_completion_cannot_replenish_the_synced_reservation() {
        let (_directory, database) = fixture();
        let mut lease = begin(&database, BackupKind::Proactive, NOW);
        lease.reserve_retention_repair().unwrap();
        assert_eq!(lease.state.sequence, 2);
        drop(lease);
        let mut file = OpenOptions::new()
            .write(true)
            .open(journal_path(&database))
            .unwrap();
        // Completion would use slot one; slot zero retains the spent token.
        file.seek(SeekFrom::Start(SLOT_BYTES as u64)).unwrap();
        file.write_all(b"interrupted repair completion").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut retry = begin(
            &database,
            BackupKind::Verified,
            NOW + BACKUP_RETRY_MAX.as_secs(),
        );
        assert!(retry.reserve_retention_repair().is_err());
        assert!(retry.state.retention_repair_reserved);
        assert_eq!(retry.previous_failures, 1);
    }

    #[test]
    fn retention_repair_requires_a_successfully_persisted_reservation() {
        let (directory, database) = fixture();
        let mut lease = begin(&database, BackupKind::Proactive, NOW);
        fs::rename(
            journal_path(&database),
            directory.path().join("retained-repair-intent"),
        )
        .unwrap();
        fs::write(journal_path(&database), b"replacement journal evidence").unwrap();
        assert!(lease.reserve_retention_repair().is_err());
        assert_eq!(
            fs::read(journal_path(&database)).unwrap(),
            b"replacement journal evidence"
        );
        assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
    }

    #[test]
    fn version_two_upgrade_preserves_refresh_anchor_and_failure_debt() {
        let (_directory, database) = fixture();
        let state = State {
            sequence: 1,
            failures: 3,
            in_flight: true,
            verified_pending: true,
            recorded_at: NOW,
            delay_secs: BACKUP_RETRY_MAX.as_secs(),
            verification_anchor: NOW - BACKUP_MAX_AGE_SECS,
            ..State::default()
        };
        let mut record = state.encode();
        record[..8].copy_from_slice(REFRESH_MAGIC);
        let digest = Sha256::digest(&record[..PAYLOAD_BYTES]);
        record[PAYLOAD_BYTES..].copy_from_slice(&digest);
        let mut bytes = [0_u8; JOURNAL_BYTES];
        bytes[SLOT_BYTES..].copy_from_slice(&record);
        fs::write(journal_path(&database), bytes).unwrap();
        fs::set_permissions(journal_path(&database), fs::Permissions::from_mode(0o600)).unwrap();
        let mut lease = begin(
            &database,
            BackupKind::Proactive,
            NOW + BACKUP_RETRY_MAX.as_secs(),
        );
        assert_eq!(lease.kind(), BackupKind::Verified);
        assert_eq!(lease.previous_failures, 3);
        assert_eq!(lease.state.verification_anchor, state.verification_anchor);
        assert!(!lease.state.retention_repair_reserved);
        lease.reserve_retention_repair().unwrap();
        let upgraded = fs::read(journal_path(&database)).unwrap();
        assert_eq!(&upgraded[..8], MAGIC);
        assert_eq!(&upgraded[SLOT_BYTES..SLOT_BYTES + 8], MAGIC);
    }

    #[test]
    fn verified_refresh_survives_reopens_and_proactive_publications_or_skips() {
        let (_directory, database) = fixture();
        for minute in (0_u64..60).step_by(5) {
            let lease = begin(&database, BackupKind::Proactive, NOW + minute * 60);
            assert_eq!(lease.kind(), BackupKind::Proactive);
            let completion = if minute % 10 == 0 {
                BackupCompletion::Published
            } else {
                BackupCompletion::Skipped
            };
            lease.finish_at(completion, NOW + minute * 60).unwrap();
        }
        let due = NOW + BACKUP_MAX_AGE_SECS;
        let verified = begin(&database, BackupKind::Proactive, due);
        assert_eq!(verified.kind(), BackupKind::Verified);
        assert_eq!(verified.state.verification_anchor, NOW);
        verified
            .finish_at(BackupCompletion::Published, due)
            .unwrap();
        let next = begin(&database, BackupKind::Proactive, due + 1);
        assert_eq!(next.kind(), BackupKind::Proactive);
        assert_eq!(next.state.verification_anchor, due);
        next.finish_at(BackupCompletion::Skipped, due + 1).unwrap();
        assert_eq!(
            begin(&database, BackupKind::Proactive, due + BACKUP_MAX_AGE_SECS).kind(),
            BackupKind::Verified
        );
    }

    #[test]
    fn due_refresh_does_not_override_persisted_failure_backoff() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Proactive, NOW)
            .finish_at(BackupCompletion::Published, NOW)
            .unwrap();
        let failed_at = NOW + BACKUP_MAX_AGE_SECS - 1;
        begin(&database, BackupKind::Proactive, failed_at)
            .finish_at(BackupCompletion::Failed, failed_at)
            .unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Proactive,
                NOW + BACKUP_MAX_AGE_SECS,
            )
            .unwrap()
            .is_none()
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            failed_at + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(retry.kind(), BackupKind::Verified);
        assert_eq!(retry.previous_failures, 1);
        assert_eq!(retry.state.verification_anchor, NOW);
    }

    #[test]
    fn failed_and_skipped_refreshes_cannot_renew_verification_freshness() {
        for completion in [BackupCompletion::Failed, BackupCompletion::Skipped] {
            let (_directory, database) = fixture();
            begin(&database, BackupKind::Proactive, NOW)
                .finish_at(BackupCompletion::Skipped, NOW)
                .unwrap();
            let due = NOW + BACKUP_MAX_AGE_SECS;
            let lease = begin(&database, BackupKind::Proactive, due);
            assert_eq!(lease.kind(), BackupKind::Verified);
            lease.finish_at(completion, due).unwrap();
            assert!(
                AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, due)
                    .unwrap()
                    .is_none()
            );
            let retry = begin(
                &database,
                BackupKind::Proactive,
                due + BACKUP_RETRY_INITIAL.as_secs(),
            );
            assert_eq!(retry.kind(), BackupKind::Verified);
            assert_eq!(retry.state.verification_anchor, NOW);
            assert!(retry.state.verified_pending);
        }
    }

    #[test]
    fn clock_rollback_rebases_once_without_forgiving_or_sliding_cooldown() {
        let (_directory, database) = fixture();
        drop(begin(&database, BackupKind::Proactive, NOW));
        let corrected = NOW - 24 * 3600;
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, corrected)
                .unwrap()
                .is_none()
        );
        let rebased = fs::read(journal_path(&database)).unwrap();
        for elapsed in [1, 300, BACKUP_RETRY_MAX.as_secs() - 1] {
            assert!(
                AutomaticBackupLease::try_begin_at(
                    &database,
                    BackupKind::Proactive,
                    corrected + elapsed,
                )
                .unwrap()
                .is_none()
            );
            assert_eq!(fs::read(journal_path(&database)).unwrap(), rebased);
        }
        let retry = begin(
            &database,
            BackupKind::Proactive,
            corrected + BACKUP_RETRY_MAX.as_secs(),
        );
        assert_eq!(retry.previous_failures, 1);
        assert_eq!(retry.state.failures, 2);
    }

    #[test]
    fn future_verification_anchor_requests_fresh_evidence_without_bypassing_backoff() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Verified, NOW)
            .finish_at(BackupCompletion::Published, NOW)
            .unwrap();
        begin(&database, BackupKind::Proactive, NOW + 1)
            .finish_at(BackupCompletion::Failed, NOW + 1)
            .unwrap();
        let corrected = NOW - 3600;
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, corrected)
                .unwrap()
                .is_none()
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            corrected + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(retry.kind(), BackupKind::Verified);
        assert_eq!(retry.state.verification_anchor, NOW);
        assert_eq!(retry.previous_failures, 1);
    }

    #[test]
    fn legacy_journal_upgrade_preserves_failure_debt_and_mixed_slot_authority() {
        let (_directory, database) = fixture();
        let completed = State {
            sequence: 2,
            failures: 1,
            recorded_at: NOW,
            delay_secs: BACKUP_RETRY_INITIAL.as_secs(),
            ..State::default()
        };
        let intent = State {
            sequence: 1,
            in_flight: true,
            delay_secs: BACKUP_RETRY_MAX.as_secs(),
            ..completed
        };
        let mut bytes = [0_u8; JOURNAL_BYTES];
        bytes[..SLOT_BYTES].copy_from_slice(&legacy_record(completed));
        bytes[SLOT_BYTES..].copy_from_slice(&legacy_record(intent));
        fs::write(journal_path(&database), bytes).unwrap();
        fs::set_permissions(journal_path(&database), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW + 1)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(journal_path(&database)).unwrap(), bytes);
        let due = NOW + BACKUP_RETRY_INITIAL.as_secs();
        let lease = begin(&database, BackupKind::Proactive, due);
        assert_eq!(lease.previous_failures, 1);
        assert_eq!(lease.state.sequence, 3);
        let mixed = fs::read(journal_path(&database)).unwrap();
        assert_eq!(&mixed[..8], LEGACY_MAGIC);
        assert_eq!(&mixed[SLOT_BYTES..SLOT_BYTES + 8], MAGIC);
        drop(lease);
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, due + 1)
                .unwrap()
                .is_none(),
            "the newer admitted intent wins over the older v1 completion"
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            due + BACKUP_RETRY_MAX.as_secs(),
        );
        assert_eq!(retry.previous_failures, 2);
    }

    #[test]
    fn legacy_padding_and_future_versions_never_supply_verification_authority() {
        let state = State {
            sequence: 2,
            recorded_at: NOW,
            verification_anchor: NOW,
            ..State::default()
        };
        let legacy = legacy_record(state);
        assert_eq!(
            State::decode(&legacy).unwrap().verification_anchor,
            0,
            "old reserved bytes carry no scheduling claim"
        );
        let mut invalid_legacy = legacy;
        invalid_legacy[40..48].copy_from_slice(&NOW.to_le_bytes());
        let digest = Sha256::digest(&invalid_legacy[..PAYLOAD_BYTES]);
        invalid_legacy[PAYLOAD_BYTES..].copy_from_slice(&digest);
        assert!(State::decode(&invalid_legacy).is_none());

        let (_directory, database) = fixture();
        let mut future = State {
            sequence: 3,
            ..state
        }
        .encode();
        future[..8].copy_from_slice(b"AMBACK99");
        let digest = Sha256::digest(&future[..PAYLOAD_BYTES]);
        future[PAYLOAD_BYTES..].copy_from_slice(&digest);
        let mut bytes = [0_u8; JOURNAL_BYTES];
        bytes[..SLOT_BYTES].copy_from_slice(&state.encode());
        bytes[SLOT_BYTES..].copy_from_slice(&future);
        fs::write(journal_path(&database), bytes).unwrap();
        fs::set_permissions(journal_path(&database), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW).is_err());
        assert_eq!(fs::read(journal_path(&database)).unwrap(), bytes);
    }

    #[test]
    fn interrupted_verified_completion_does_not_renew_the_durable_anchor() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Proactive, NOW)
            .finish_at(BackupCompletion::Published, NOW)
            .unwrap();
        let due = NOW + BACKUP_MAX_AGE_SECS;
        let lease = begin(&database, BackupKind::Proactive, due);
        assert_eq!(lease.kind(), BackupKind::Verified);
        assert_eq!(lease.state.sequence, 3);
        drop(lease);
        let mut file = OpenOptions::new()
            .write(true)
            .open(journal_path(&database))
            .unwrap();
        file.write_all(b"interrupted verified completion").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, due + 1)
                .unwrap()
                .is_none()
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            due + BACKUP_RETRY_MAX.as_secs(),
        );
        assert_eq!(retry.kind(), BackupKind::Verified);
        assert_eq!(retry.state.verification_anchor, NOW);
    }

    #[test]
    fn lock_is_held_past_cooldown_until_the_export_finishes() {
        let (_directory, database) = fixture();
        let lease = begin(&database, BackupKind::Proactive, NOW);
        assert!(
            AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Verified,
                NOW + BACKUP_RETRY_MAX.as_secs() * 2,
            )
            .unwrap()
            .is_none()
        );
        lease.finish_at(BackupCompletion::Published, NOW).unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn killed_export_leaves_a_durable_bounded_intent() {
        let (_directory, database) = fixture();
        drop(begin(&database, BackupKind::Proactive, NOW));
        for elapsed in [0, 1, 300, BACKUP_RETRY_MAX.as_secs() - 1] {
            assert!(AutomaticBackupLease::try_begin_at(
                &database, BackupKind::Proactive, NOW + elapsed,
            ).unwrap().is_none(), "restart at {elapsed}s bypassed admission");
        }
        let lease = begin(
            &database,
            BackupKind::Proactive,
            NOW + BACKUP_RETRY_MAX.as_secs(),
        );
        assert_eq!(lease.state.failures, 2);
        assert_eq!(
            fs::metadata(journal_path(&database)).unwrap().len(),
            JOURNAL_BYTES as u64
        );
        assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
    }

    #[test]
    fn completed_failure_delay_starts_at_completion_and_survives_reopen() {
        let (_directory, database) = fixture();
        let completed = NOW + 3600;
        begin(&database, BackupKind::Proactive, NOW)
            .finish_at(BackupCompletion::Failed, completed)
            .unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Proactive,
                completed + BACKUP_RETRY_INITIAL.as_secs() - 1,
            )
            .unwrap()
            .is_none()
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            completed + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(retry.state.failures, 2);
    }

    #[test]
    fn verified_request_during_backoff_is_retained_without_sliding_deadline() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Proactive, NOW)
            .finish_at(BackupCompletion::Failed, NOW)
            .unwrap();
        for elapsed in [100, 300, 600] {
            assert!(
                AutomaticBackupLease::try_begin_at(&database, BackupKind::Verified, NOW + elapsed,)
                    .unwrap()
                    .is_none()
            );
        }
        let retry = begin(
            &database,
            BackupKind::Proactive,
            NOW + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(retry.kind(), BackupKind::Verified);
        retry
            .finish_at(
                BackupCompletion::Published,
                NOW + BACKUP_RETRY_INITIAL.as_secs(),
            )
            .unwrap();
        let next = begin(
            &database,
            BackupKind::Proactive,
            NOW + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(next.kind(), BackupKind::Proactive);
        assert_eq!(next.previous_failures, 0);
    }

    #[test]
    fn verified_skip_preserves_request_and_previous_failure_count() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Verified, NOW)
            .finish_at(BackupCompletion::Skipped, NOW)
            .unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW)
                .unwrap()
                .is_none()
        );
        let retry = begin(
            &database,
            BackupKind::Proactive,
            NOW + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(retry.kind(), BackupKind::Verified);
        assert_eq!(retry.previous_failures, 0);
    }

    #[test]
    fn normal_proactive_skip_is_not_a_failure() {
        let (_directory, database) = fixture();
        begin(&database, BackupKind::Proactive, NOW)
            .finish_at(BackupCompletion::Skipped, NOW)
            .unwrap();
        let next = begin(&database, BackupKind::Proactive, NOW);
        assert_eq!(next.previous_failures, 0);
    }

    #[test]
    fn restart_every_quick_cycle_cannot_reset_exponential_failure_pacing() {
        let (_directory, database) = fixture();
        let mut attempts = Vec::new();
        for minute in (0_u64..24 * 60).step_by(5) {
            if let Some(lease) = AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Verified,
                NOW + minute * 60,
            )
            .unwrap()
            {
                attempts.push(minute);
                lease
                    .finish_at(BackupCompletion::Failed, NOW + minute * 60)
                    .unwrap();
            }
        }
        assert_eq!(attempts, [0, 15, 45, 105, 225, 465, 825, 1185]);
        assert_eq!(
            fs::metadata(journal_path(&database)).unwrap().len(),
            JOURNAL_BYTES as u64
        );
    }

    #[test]
    fn crash_after_each_admission_is_also_bounded_across_restarts() {
        let (_directory, database) = fixture();
        let mut attempts = Vec::new();
        for minute in (0_u64..24 * 60).step_by(5) {
            if let Some(lease) = AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Proactive,
                NOW + minute * 60,
            )
            .unwrap()
            {
                attempts.push(minute);
                drop(lease); // No completion record: same durable state as a kill.
            }
        }
        assert_eq!(attempts, [0, 360, 720, 1080]);
    }

    #[test]
    fn backwards_clock_cannot_clear_admission() {
        let (_directory, database) = fixture();
        drop(begin(&database, BackupKind::Proactive, NOW));
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW - 3600)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn interrupted_completion_retains_prior_synced_intent() {
        let (_directory, database) = fixture();
        let lease = begin(&database, BackupKind::Proactive, NOW);
        assert_eq!(lease.state.sequence, 1);
        drop(lease);
        let mut file = OpenOptions::new()
            .write(true)
            .open(journal_path(&database))
            .unwrap();
        // Slot zero is the NEXT completion slot, not the admitted intent slot.
        file.write_all(b"interrupted completion").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(
            AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW + 300)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn corrupt_or_oversized_journal_is_not_rewritten_or_treated_as_healthy() {
        let (_directory, database) = fixture();
        for bytes in [b"not a journal".to_vec(), vec![0_u8; JOURNAL_BYTES + 1]] {
            fs::write(journal_path(&database), &bytes).unwrap();
            fs::set_permissions(journal_path(&database), fs::Permissions::from_mode(0o600))
                .unwrap();
            assert!(
                AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW).is_err()
            );
            assert_eq!(fs::read(journal_path(&database)).unwrap(), bytes);
        }
        assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
    }

    #[test]
    fn symlink_and_hardlink_journals_never_modify_their_target() {
        let (directory, database) = fixture();
        let target = directory.path().join("evidence");
        fs::write(&target, b"preserve evidence").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, journal_path(&database)).unwrap();
        assert!(AutomaticBackupLease::try_begin_at(&database, BackupKind::Proactive, NOW).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"preserve evidence");

        let other = directory.path().join("other.sqlite3");
        fs::write(&other, b"other mailbox").unwrap();
        fs::hard_link(&target, journal_path(&other)).unwrap();
        assert!(AutomaticBackupLease::try_begin_at(&other, BackupKind::Proactive, NOW).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"preserve evidence");
    }

    #[test]
    fn symlinked_ancestor_is_refused_without_creating_a_journal() {
        let (directory, database) = fixture();
        let alias = directory.path().join("alias");
        symlink(directory.path(), &alias).unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(
                &alias.join("storage.sqlite3"),
                BackupKind::Proactive,
                NOW,
            )
            .is_err()
        );
        assert!(!journal_path(&database).exists());
    }

    #[test]
    fn replacement_entry_is_never_overwritten_on_completion() {
        let (directory, database) = fixture();
        let lease = begin(&database, BackupKind::Proactive, NOW);
        fs::rename(
            journal_path(&database),
            directory.path().join("retained-intent"),
        )
        .unwrap();
        fs::write(journal_path(&database), b"replacement evidence").unwrap();
        assert!(lease.finish_at(BackupCompletion::Published, NOW).is_err());
        assert_eq!(
            fs::read(journal_path(&database)).unwrap(),
            b"replacement evidence"
        );
    }

    #[test]
    fn mailbox_admission_state_is_isolated_and_private() {
        let (directory, database) = fixture();
        drop(begin(&database, BackupKind::Proactive, NOW));
        let other = directory.path().join("other.sqlite3");
        fs::write(&other, b"other mailbox").unwrap();
        let lease = begin(&other, BackupKind::Proactive, NOW);
        assert_eq!(lease.previous_failures, 0);
        assert_eq!(
            fs::metadata(journal_path(&other)).unwrap().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn records_check_version_checksum_and_bounded_delay() {
        let state = State {
            sequence: 1,
            failures: 1,
            in_flight: true,
            delay_secs: BACKUP_RETRY_MAX.as_secs(),
            recorded_at: NOW,
            verification_anchor: NOW - 1,
            ..State::default()
        };
        assert_eq!(State::decode(&state.encode()), Some(state));
        let mut damaged = state.encode();
        damaged[24] ^= 1;
        assert!(State::decode(&damaged).is_none());
        let mut damaged_anchor = state.encode();
        damaged_anchor[40] ^= 1;
        assert!(State::decode(&damaged_anchor).is_none());
        let future = State {
            delay_secs: BACKUP_RETRY_MAX.as_secs() + 1,
            ..state
        };
        assert!(State::decode(&future.encode()).is_none());
        let mut unknown = state.encode();
        unknown[..8].copy_from_slice(b"AMBACK99");
        let digest = Sha256::digest(&unknown[..PAYLOAD_BYTES]);
        unknown[PAYLOAD_BYTES..].copy_from_slice(&digest);
        assert!(State::decode(&unknown).is_none());
    }

    #[test]
    fn actual_separate_processes_share_failure_admission() {
        let (_directory, database) = fixture();
        for expected in ["admitted", "deferred"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "integrity_guard::backup_journal::tests::durable_backup_child_process_probe",
                    "--nocapture",
                ])
                .env("AM_BACKUP_JOURNAL_TEST_PATH", &database)
                .env("AM_BACKUP_JOURNAL_TEST_EXPECTED", expected)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("GH326_CHILD_PROBE_EXECUTED"),
                "child test filter matched no test"
            );
        }
    }

    #[test]
    fn separate_processes_cannot_postpone_verified_refresh_by_restarting() {
        let (_directory, database) = fixture();
        for expected in ["seed-refresh", "before-refresh", "refresh", "after-refresh"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "integrity_guard::backup_journal::tests::durable_backup_child_process_probe",
                    "--nocapture",
                ])
                .env("AM_BACKUP_JOURNAL_TEST_PATH", &database)
                .env("AM_BACKUP_JOURNAL_TEST_EXPECTED", expected)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child {expected}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("GH326_CHILD_PROBE_EXECUTED"),
                "child test filter matched no test"
            );
        }
        assert_eq!(fs::read(&database).unwrap(), b"untouched mailbox sentinel");
    }

    #[test]
    fn durable_backup_child_process_probe() {
        let Some(path) = std::env::var_os("AM_BACKUP_JOURNAL_TEST_PATH") else {
            return;
        };
        let expected = std::env::var("AM_BACKUP_JOURNAL_TEST_EXPECTED").unwrap();
        let now = match expected.as_str() {
            "before-refresh" => NOW + BACKUP_MAX_AGE_SECS - 1,
            "refresh" => NOW + BACKUP_MAX_AGE_SECS,
            "after-refresh" => NOW + BACKUP_MAX_AGE_SECS + 1,
            _ => NOW,
        };
        let lease =
            AutomaticBackupLease::try_begin_at(Path::new(&path), BackupKind::Proactive, now)
                .unwrap();
        match expected.as_str() {
            "admitted" => lease
                .expect("first process admitted")
                .finish_at(BackupCompletion::Failed, now)
                .unwrap(),
            "deferred" => assert!(lease.is_none(), "fresh process bypassed durable failure"),
            "seed-refresh" | "before-refresh" | "after-refresh" => {
                let lease = lease.expect("eligible proactive attempt");
                assert_eq!(lease.kind(), BackupKind::Proactive);
                let completion = if expected == "seed-refresh" {
                    BackupCompletion::Published
                } else {
                    BackupCompletion::Skipped
                };
                lease.finish_at(completion, now).unwrap();
            }
            "refresh" => {
                let lease = lease.expect("eligible verified refresh");
                assert_eq!(lease.kind(), BackupKind::Verified);
                assert_eq!(lease.state.verification_anchor, NOW);
                lease.finish_at(BackupCompletion::Published, now).unwrap();
            }
            _ => panic!("invalid fixture expectation"),
        }
        eprintln!("GH326_CHILD_PROBE_EXECUTED");
    }

    #[test]
    fn retention_deferred_journal_stays_bounded_and_preserves_prior_failure_debt() {
        let (_directory, database) = fixture();
        let mut now = NOW;
        for _ in 0..8 {
            let lease = begin(&database, BackupKind::Proactive, now);
            assert_eq!(lease.kind(), BackupKind::Proactive);
            assert!(!lease.retention_repair_spent());
            lease
                .finish_at(BackupCompletion::RetentionDeferred, now)
                .unwrap();
            assert!(
                AutomaticBackupLease::try_begin_at(
                    &database,
                    BackupKind::Proactive,
                    now + BACKUP_RETENTION_DEFERRED_RETRY.as_secs() - 1,
                )
                .unwrap()
                .is_none()
            );
            now += BACKUP_RETENTION_DEFERRED_RETRY.as_secs();
        }
        let verified = begin(&database, BackupKind::Verified, now);
        assert_eq!(verified.previous_failures, 0);
        assert_eq!(verified.state.verification_anchor, 0);
        verified
            .finish_at(BackupCompletion::RetentionDeferred, now)
            .unwrap();
        now += BACKUP_RETENTION_DEFERRED_RETRY.as_secs();
        let after_verified_defer = begin(&database, BackupKind::Proactive, now);
        assert_eq!(after_verified_defer.kind(), BackupKind::Verified);
        assert_eq!(after_verified_defer.previous_failures, 0);

        // A genuine failure followed by retention deferral keeps prior backoff.
        after_verified_defer
            .finish_at(BackupCompletion::Failed, now)
            .unwrap();
        now += BACKUP_RETRY_INITIAL.as_secs();
        let after_fail = begin(&database, BackupKind::Proactive, now);
        assert_eq!(after_fail.previous_failures, 1);
        after_fail
            .finish_at(BackupCompletion::RetentionDeferred, now)
            .unwrap();
        assert!(
            AutomaticBackupLease::try_begin_at(
                &database,
                BackupKind::Proactive,
                now + BACKUP_RETRY_INITIAL.as_secs() - 1,
            )
            .unwrap()
            .is_none()
        );
        let recovered = begin(
            &database,
            BackupKind::Proactive,
            now + BACKUP_RETRY_INITIAL.as_secs(),
        );
        assert_eq!(recovered.previous_failures, 1);
        assert_eq!(recovered.kind(), BackupKind::Verified);
    }
}
