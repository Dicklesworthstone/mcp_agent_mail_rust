//! Handle-bound access to the private degraded-intent journal directory.
//!
//! The configured storage root is trusted and may itself be an operator-selected
//! symlink. Below that root, directory and file opens are relative to retained
//! handles and refuse symlinks. Writable files must be regular and have exactly
//! one link before permissions or contents change. Unix opens are nonblocking so
//! a substituted FIFO cannot wedge the fallback before its lock deadline.
//!
//! Binding checks detect observed directory/lock/log replacement; they do not
//! make a pathname immutable against a hostile process with the same filesystem
//! authority. Callers must serialize appenders, sync the file, sync the directory,
//! and recheck bindings before issuing a durable receipt. Nothing is deleted.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Mutex, PoisonError};

/// Part of every refusal of a journal that has a second hard link. Only a
/// person can end that state, so no caller should advise to try again.
pub const LINKED_JOURNAL: &str = "is also linked under another name";

/// Access to one journal entry. No mode truncates existing contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalFileMode {
    Read,
    Lock,
    Append,
    /// Create a new file, refusing to reuse any occupied name.
    CreateNew,
}

/// Retains both the selected root and its no-follow journal subdirectory.
#[derive(Debug)]
pub struct JournalDirectory {
    root_path: PathBuf,
    directory_name: String,
    root: File,
    directory: File,
}

/// Files that [`sync_together`] syncs at a time. Eight end in about a quarter
/// of the time they take one after another, and 16 or 32 are hardly faster.
const SYNCED_TOGETHER: usize = 8;

/// Sync every staged file, several at a time. `Ok` means all of them.
fn sync_together(staged: &[(&str, String, File)]) -> io::Result<()> {
    let next = AtomicUsize::new(0);
    let sync_rest = || -> io::Result<()> {
        while let Some((_, _, file)) = staged.get(next.fetch_add(1, Ordering::Relaxed)) {
            file.sync_all()?;
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        // This thread syncs too, so a helper that cannot start costs only time.
        let helpers: Vec<_> = (1..staged.len().min(SYNCED_TOGETHER))
            .map_while(|_| {
                std::thread::Builder::new()
                    .name("journal-sync".to_string())
                    .spawn_scoped(scope, sync_rest)
                    .ok()
            })
            .collect();
        let mut synced = sync_rest();
        for helper in helpers {
            let helped = helper
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            synced = synced.and(helped);
        }
        synced
    })
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Accept only a single portable component, never traversal, an alternate data
/// stream, or a Windows device name. Journal names are application constants.
pub fn validate_entry_name(name: &str) -> io::Result<()> {
    let mut components = Path::new(name).components();
    let normal =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if !normal || name.contains(['/', '\\', ':', '\0']) || name.ends_with(['.', ' ']) || device {
        return Err(invalid(
            "journal entry must be a non-device single path component",
        ));
    }
    Ok(())
}

impl JournalDirectory {
    /// Open the journal directory under a trusted configured root. Read-only
    /// callers pass `create = false`; they never create or chmod any entry.
    pub fn open(root_path: &Path, directory_name: &str, create: bool) -> io::Result<Self> {
        validate_entry_name(directory_name)?;
        let root_path = std::path::absolute(root_path)?;
        if create {
            std::fs::create_dir_all(&root_path)?;
        }
        let root = open_root(&root_path)?;
        let directory = open_directory_at(&root, directory_name, create)?;
        let journal = Self {
            root_path,
            directory_name: directory_name.to_string(),
            root,
            directory,
        };
        journal.validate_binding()?;
        #[cfg(unix)]
        if create {
            use std::os::unix::fs::PermissionsExt as _;
            journal
                .directory
                .set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(journal)
    }

    /// Open one entry without following the leaf or re-resolving its parent.
    /// Existing contents are preserved. Rejected aliases are never chmodded.
    pub fn open_file(&self, name: &str, mode: JournalFileMode) -> io::Result<File> {
        validate_entry_name(name)?;
        self.validate_binding()?;
        let file = match open_file_at(&self.directory, name, mode) {
            Ok(file) => file,
            Err(error) => {
                // A missing leaf in a displaced directory is not an empty
                // current journal. Preserve NotFound only for a current parent.
                self.validate_binding()?;
                return Err(error);
            }
        };
        self.check_own_file(name, &file)?;
        self.validate_file(name, &file)?;
        if mode != JournalFileMode::Read {
            crate::disk::set_private_writable_file_permissions(&file)?;
        }
        Ok(file)
    }

    /// Check that a retained handle is still the unique named journal file.
    /// A changed lock name means its advisory lock no longer serializes peers.
    pub fn validate_file(&self, name: &str, file: &File) -> io::Result<()> {
        validate_entry_name(name)?;
        self.validate_binding()?;
        self.check_own_file(name, file)?;
        let named = open_file_at(&self.directory, name, JournalFileMode::Read)
            .map_err(|error| binding_error(&error))?;
        self.check_own_file(name, &named)?;
        require_same_file(file, &named)
    }

    /// A journal must be a regular file with no second name: a write or a
    /// changed permission would reach whatever the other name belongs to.
    fn check_own_file(&self, name: &str, file: &File) -> io::Result<()> {
        match links_of_regular_file(file)? {
            1 => Ok(()),
            0 => Err(invalid(
                "journal entry does not have exactly one filesystem link",
            )),
            _ => {
                let folder = self.root_path.join(&self.directory_name);
                Err(invalid(&format!(
                    "{} {LINKED_JOURNAL}, so writing it would change that file as well. \
                     Stop the server, copy the folder {} so that every file in it is one of \
                     its own (`cp -a` does that), and put the copy in its place",
                    folder.join(name).display(),
                    folder.display()
                )))
            }
        }
    }

    /// Sync the retained Unix directory handles, not a freshly resolved path.
    /// Windows retains its existing file-flush durability contract; directory
    /// flushing is not emulated by claiming that a pathname reopen is a sync.
    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.directory.sync_all()?;
            self.sync_name()?;
        }
        self.validate_binding()
    }

    /// Flush this directory's own name in its parent, once per process.
    ///
    /// Until then a crash can lose a new directory with everything in it. No
    /// write inside the directory undoes that flush, and callers hold a lock
    /// that every receipt of the mailbox waits for (br-kp1in.13).
    #[cfg(unix)]
    fn sync_name(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        static SYNCED: Mutex<BTreeSet<([u64; 4], std::time::SystemTime)>> =
            Mutex::new(BTreeSet::new());
        let synced = || SYNCED.lock().unwrap_or_else(PoisonError::into_inner);

        let (root, directory) = (self.root.metadata()?, self.directory.metadata()?);
        // A recreated directory can get the inode of the one before it, but
        // not its creation time. Without one, flush every time.
        let name = directory.created().ok().map(|created| {
            let inodes = [root.dev(), root.ino(), directory.dev(), directory.ino()];
            (inodes, created)
        });
        if name.as_ref().is_some_and(|name| synced().contains(name)) {
            return Ok(());
        }
        #[cfg(test)]
        NAME_SYNCS.with(|count| count.set(count.get() + 1));
        self.root.sync_all()?;
        if let Some(name) = name {
            synced().insert(name);
        }
        Ok(())
    }

    /// Durably publish immutable bytes for a caller-owned record ID. The caller
    /// serializes publications for each name and reserves its ".pending" sibling.
    /// Reuse the verified prefix of an interrupted write so repeated storage
    /// failures leave at most one staging file for this record. A conflicting
    /// stage or final record is preserved for inspection.
    pub fn publish_immutable(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        use std::io::{Read as _, Write as _};

        validate_entry_name(name)?;
        let verify_final = || -> io::Result<bool> {
            let file = match self.open_file(name, JournalFileMode::Read) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            let mut prior = Vec::new();
            (&file)
                .take(bytes.len() as u64 + 1)
                .read_to_end(&mut prior)?;
            if prior != bytes {
                return Err(invalid("conflicting immutable journal record"));
            }
            self.sync()?;
            self.validate_file(name, &file)?;
            Ok(true)
        };
        if verify_final()? {
            return Ok(());
        }

        let stage = format!(".{name}.pending");
        let mut file = self.open_file(&stage, JournalFileMode::Lock)?;
        let mut prefix = Vec::new();
        (&mut file)
            .take(bytes.len() as u64 + 1)
            .read_to_end(&mut prefix)?;
        if !bytes.starts_with(&prefix) {
            return Err(invalid("conflicting immutable journal staging file"));
        }
        // The read cursor is at EOF. Append only the missing bytes.
        file.write_all(&bytes[prefix.len()..])?;
        file.sync_all()?;
        self.validate_file(&stage, &file)?;
        if !verify_final()? {
            rename_file_at(&self.directory, &stage, name)?;
            self.sync()?;
            self.validate_file(name, &file)?;
        }
        Ok(())
    }

    /// Publish a complete replacement through retained directory handles.
    ///
    /// The writer may stream a large checkpoint into the private temporary
    /// file. Its bytes are synced before the atomic rename; the directory is
    /// synced and its binding rechecked before success. Failed temporary files
    /// are retained for diagnosis, and existing destination aliases are refused.
    pub fn atomic_write(
        &self,
        name: &str,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let (temporary_name, mut file) = self.create_temporary(name)?;
        write(&mut file)?;
        file.sync_all()?;
        self.replace_with(name, &temporary_name, &file)?;
        self.sync()?;
        self.validate_file(name, &file)
    }

    /// [`Self::atomic_write`] for several complete entries with one directory
    /// sync. Every file is synced before the first rename. A failure or crash
    /// leaves each entry either old or new, so the caller must already have
    /// recorded which contents are allowed.
    pub fn atomic_write_all(&self, entries: &[(&str, &[u8])]) -> io::Result<()> {
        use std::io::Write as _;

        let mut staged = Vec::with_capacity(entries.len());
        for (name, bytes) in entries {
            let (temporary_name, mut file) = self.create_temporary(name)?;
            file.write_all(bytes)?;
            staged.push((*name, temporary_name, file));
        }
        sync_together(&staged)?;
        for (name, temporary_name, file) in &staged {
            self.replace_with(name, temporary_name, file)?;
        }
        self.sync()?;
        for (name, _, file) in &staged {
            self.validate_file(name, file)?;
        }
        Ok(())
    }

    /// Claim a new private temporary file for a replacement of `name`.
    fn create_temporary(&self, name: &str) -> io::Result<(String, File)> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        validate_entry_name(name)?;
        self.validate_binding()?;
        self.check_replaceable(name)?;
        for _ in 0..128 {
            let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary_name = format!(".{name}.{}.{nonce}.pending", std::process::id());
            match self.open_file(&temporary_name, JournalFileMode::CreateNew) {
                Ok(file) => return Ok((temporary_name, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not claim a new recovery checkpoint temporary file",
        ))
    }

    /// Rename a synced temporary file over `name`. The caller syncs the directory.
    fn replace_with(&self, name: &str, temporary_name: &str, file: &File) -> io::Result<()> {
        self.validate_file(temporary_name, file)?;
        // Recheck a previously absent destination too. A rename replaces a
        // symlink rather than following it, but authority loss is still an
        // error, not permission to discard another actor's replacement.
        self.check_replaceable(name)?;
        rename_file_at(&self.directory, temporary_name, name)
    }

    fn check_replaceable(&self, name: &str) -> io::Result<()> {
        match self.open_file(name, JournalFileMode::Read) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// The absolute spelling frozen when this directory was opened.
    #[must_use]
    pub fn directory_path(&self) -> PathBuf {
        self.root_path.join(&self.directory_name)
    }

    fn validate_binding(&self) -> io::Result<()> {
        let root = open_root(&self.root_path).map_err(|error| binding_error(&error))?;
        require_same_file(&self.root, &root)?;
        let directory = open_directory_at(&self.root, &self.directory_name, false)
            .map_err(|error| binding_error(&error))?;
        require_same_file(&self.directory, &directory)
    }
}

#[cfg(all(test, unix))]
thread_local! {
    static NAME_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn binding_error(error: &io::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("journal authority could not be revalidated: {error}"),
    )
}

fn require_same_file(left: &File, right: &File) -> io::Result<()> {
    let left = same_file::Handle::from_file(left.try_clone()?)?;
    let right = same_file::Handle::from_file(right.try_clone()?)?;
    if left == right {
        Ok(())
    } else {
        Err(invalid(
            "journal directory or entry was replaced; no receipt may be issued",
        ))
    }
}

/// Create missing mailbox directories relative to retained parent handles.
/// Existing entries are never chmodded. The caller checks each component's
/// ownership policy before the walk can create anything beneath it.
pub(crate) fn prepare_mailbox_tree(
    path: &Path,
    validate: impl Fn(&Path, &std::fs::Metadata) -> io::Result<()>,
) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(
            "mailbox path must be absolute without parent traversal",
        ));
    }
    let mut current = PathBuf::new();
    let mut parent = None;
    for part in path.components() {
        current.push(part);
        let Component::Normal(name) = part else {
            continue;
        };
        let next = if crate::disk::is_trusted_system_directory_alias(&current) {
            open_root(&current)?
        } else {
            let directory = match parent {
                Some(handle) => handle,
                None => open_root(
                    current
                        .parent()
                        .ok_or_else(|| invalid("missing volume root"))?,
                )?,
            };
            let name = name
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 mailbox path"))?;
            open_directory_at(&directory, name, true)?
        };
        validate(&current, &next.metadata()?)?;
        parent = Some(next);
    }
    let leaf = parent.ok_or_else(|| invalid("mailbox cannot be a volume root"))?;
    require_same_file(&leaf, &open_root(path)?)
}

/// How many names `file` has. It must be a regular one.
fn links_of_regular_file(file: &File) -> io::Result<u64> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid("journal entry is not a regular file"));
    }
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt as _;
        metadata.nlink()
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & 0x0000_0400 != 0 {
            return Err(invalid("journal entry is a reparse point"));
        }
        crate::disk::windows_file_link_count(file)?
    };
    #[cfg(not(any(unix, windows)))]
    let links: u64 = 0;
    Ok(links)
}

#[cfg(unix)]
fn open_root(path: &Path) -> io::Result<File> {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
}

#[cfg(unix)]
fn open_directory_at(parent: &File, name: &str, create: bool) -> io::Result<File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, mkdirat};
    if create {
        match mkdirat(parent, name, Mode::S_IRWXU) {
            Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    openat(
        parent,
        name,
        OFlag::O_RDONLY
            | OFlag::O_DIRECTORY
            | OFlag::O_CLOEXEC
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
}

#[cfg(unix)]
fn open_file_at(parent: &File, name: &str, mode: JournalFileMode) -> io::Result<File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    let access = match mode {
        JournalFileMode::Read => OFlag::O_RDONLY,
        JournalFileMode::Lock => OFlag::O_RDWR | OFlag::O_CREAT,
        JournalFileMode::Append => OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_APPEND,
        JournalFileMode::CreateNew => OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
    };
    openat(
        parent,
        name,
        access | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .map(File::from)
    .map_err(io::Error::from)
}

#[cfg(unix)]
fn rename_file_at(parent: &File, source: &str, destination: &str) -> io::Result<()> {
    rustix::fs::renameat(parent, source, parent, destination).map_err(io::Error::from)
}

#[cfg(windows)]
fn open_root(path: &Path) -> io::Result<File> {
    cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
        .map(cap_std::fs::Dir::into_std_file)
}

#[cfg(windows)]
fn open_directory_at(parent: &File, name: &str, create: bool) -> io::Result<File> {
    use cap_fs_ext::DirExt as _;
    use std::os::windows::fs::MetadataExt as _;
    let parent = cap_std::fs::Dir::from_std_file(parent.try_clone()?);
    if create {
        match parent.create_dir(name) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let directory = parent.open_dir_nofollow(name)?.into_std_file();
    if directory.metadata()?.file_attributes() & 0x0000_0400 != 0 {
        return Err(invalid("journal directory is a reparse point"));
    }
    Ok(directory)
}

#[cfg(windows)]
fn open_file_at(parent: &File, name: &str, mode: JournalFileMode) -> io::Result<File> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
    let parent = cap_std::fs::Dir::from_std_file(parent.try_clone()?);
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    match mode {
        JournalFileMode::Read => {}
        JournalFileMode::Lock => {
            options.write(true).create(true);
        }
        JournalFileMode::Append => {
            options.append(true).create(true);
        }
        JournalFileMode::CreateNew => {
            options.write(true).create_new(true);
        }
    }
    parent
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
}

#[cfg(windows)]
fn rename_file_at(parent: &File, source: &str, destination: &str) -> io::Result<()> {
    let directory = cap_std::fs::Dir::from_std_file(parent.try_clone()?);
    directory.rename(source, &directory, destination)
}

#[cfg(not(any(unix, windows)))]
fn open_root(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "handle-bound journals are unsupported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn open_directory_at(_parent: &File, _name: &str, _create: bool) -> io::Result<File> {
    open_root(Path::new(""))
}

#[cfg(not(any(unix, windows)))]
fn open_file_at(_parent: &File, _name: &str, _mode: JournalFileMode) -> io::Result<File> {
    open_root(Path::new(""))
}

#[cfg(not(any(unix, windows)))]
fn rename_file_at(_parent: &File, _source: &str, _destination: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "handle-bound atomic journal publication is unsupported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    const DIRECTORY: &str = "degraded_intents";

    #[test]
    fn immutable_publication_resumes_one_stage_and_preserves_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let dir = journal.directory_path();
        let stage = dir.join(".record.json.pending");
        let destination = dir.join("record.json");
        std::fs::write(&stage, b"partial ").unwrap();
        for _ in 0..3 {
            assert!(journal.publish_immutable("record.json", b"other").is_err());
            assert_eq!(std::fs::read(&stage).unwrap(), b"partial ");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            assert!(!destination.exists());
        }
        let bytes = b"partial record\n";
        journal.publish_immutable("record.json", bytes).unwrap();
        journal.publish_immutable("record.json", bytes).unwrap();
        assert!(!stage.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert!(
            journal
                .publish_immutable("record.json", b"changed")
                .is_err()
        );
        assert_eq!(std::fs::read(destination).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn read_only_open_does_not_create_missing_authority() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            JournalDirectory::open(root.path(), DIRECTORY, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_name_is_flushed_once_until_the_directory_is_recreated() {
        let root = tempfile::tempdir().unwrap();
        let flushes_for_a_write = |create: bool| {
            NAME_SYNCS.with(|count| count.set(0));
            JournalDirectory::open(root.path(), DIRECTORY, create)
                .unwrap()
                .atomic_write("entry", |file| file.write_all(b"x"))
                .unwrap();
            NAME_SYNCS.with(std::cell::Cell::get)
        };
        assert_eq!(flushes_for_a_write(true), 1);
        assert_eq!(flushes_for_a_write(true), 0);
        assert_eq!(flushes_for_a_write(false), 0);

        std::fs::rename(root.path().join(DIRECTORY), root.path().join("moved")).unwrap();
        assert_eq!(flushes_for_a_write(true), 1);
        assert_eq!(flushes_for_a_write(true), 0);
    }

    #[test]
    fn real_append_and_read_preserve_existing_bytes_and_names() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        for bytes in [b"first\n".as_slice(), b"second\n".as_slice()] {
            let mut file = journal
                .open_file("ack.jsonl", JournalFileMode::Append)
                .unwrap();
            file.write_all(bytes).unwrap();
            file.sync_all().unwrap();
            journal.sync().unwrap();
            journal.validate_file("ack.jsonl", &file).unwrap();
        }
        let mut file = journal
            .open_file("ack.jsonl", JournalFileMode::Read)
            .unwrap();
        let mut actual = String::new();
        file.read_to_string(&mut actual).unwrap();
        assert_eq!(actual, "first\nsecond\n");
    }

    #[test]
    fn atomic_publication_retains_previous_file_when_streaming_fails() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        journal
            .atomic_write("checkpoint.jsonl", |file| file.write_all(b"complete\n"))
            .unwrap();
        let error = journal.atomic_write("checkpoint.jsonl", |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("injected writer failure"))
        });
        assert!(error.is_err());
        assert_eq!(
            std::fs::read(journal.directory_path().join("checkpoint.jsonl")).unwrap(),
            b"complete\n"
        );
        journal
            .atomic_write("checkpoint.jsonl", |file| file.write_all(b"replacement\n"))
            .unwrap();
        assert_eq!(
            std::fs::read(journal.directory_path().join("checkpoint.jsonl")).unwrap(),
            b"replacement\n"
        );
    }

    #[test]
    fn entries_written_together_are_all_replaced_or_all_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let read = |name: &str| std::fs::read(journal.directory_path().join(name)).unwrap();
        journal
            .atomic_write("a.json", |file| file.write_all(b"old a"))
            .unwrap();
        journal
            .atomic_write_all(&[("a.json", b"new a"), ("b.json", b"new b")])
            .unwrap();
        assert_eq!(
            (read("a.json"), read("b.json")),
            (b"new a".to_vec(), b"new b".to_vec())
        );

        // A second link makes b.json somebody else's file too.
        std::fs::hard_link(
            journal.directory_path().join("b.json"),
            root.path().join("other-link"),
        )
        .unwrap();
        journal
            .atomic_write_all(&[("a.json", b"newer a"), ("b.json", b"newer b")])
            .unwrap_err();
        assert_eq!(
            (read("a.json"), read("b.json")),
            (b"new a".to_vec(), b"new b".to_vec())
        );
    }

    #[test]
    fn a_batch_larger_than_one_round_of_syncs_is_written_completely() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let names: Vec<_> = (0..2 * SYNCED_TOGETHER + 3)
            .map(|entry| format!("{entry}.json"))
            .collect();
        let entries: Vec<_> = names
            .iter()
            .map(|name| (&**name, name.as_bytes()))
            .collect();
        journal.atomic_write_all(&entries).unwrap();
        for (name, bytes) in entries {
            assert_eq!(
                std::fs::read(journal.directory_path().join(name)).unwrap(),
                bytes
            );
        }
        journal.atomic_write_all(&[]).unwrap();
    }

    #[test]
    fn names_cannot_escape_or_select_alternate_streams_or_devices() {
        for name in [
            "",
            ".",
            "..",
            "../outside",
            "/outside",
            "a/b",
            "a\\b",
            "a:stream",
            "NUL",
            "con.txt",
            "COM1",
            "LPT9.txt",
            "trailing.",
            "trailing ",
            "a\0b",
        ] {
            assert!(validate_entry_name(name).is_err(), "{name:?}");
        }
        for name in [
            DIRECTORY,
            "acknowledge_message.jsonl",
            ".acknowledge_message.jsonl.lock",
            "unicode-猫.jsonl",
        ] {
            validate_entry_name(name).unwrap();
        }
    }

    #[test]
    fn hard_link_alias_is_rejected_without_changing_source_bytes() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let outside = root.path().join("source");
        std::fs::write(&outside, b"must remain unchanged").unwrap();
        std::fs::hard_link(&outside, root.path().join(DIRECTORY).join("alias")).unwrap();
        for mode in [
            JournalFileMode::Read,
            JournalFileMode::Lock,
            JournalFileMode::Append,
        ] {
            let refusal = journal.open_file("alias", mode).unwrap_err().to_string();
            let alias = root.path().join(DIRECTORY).join("alias");
            assert!(refusal.contains(LINKED_JOURNAL), "{refusal}");
            assert!(
                refusal.starts_with(&alias.display().to_string()),
                "{refusal}"
            );
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"must remain unchanged");
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_rejection_precedes_permission_changes() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let source = root.path().join("source");
        std::fs::write(&source, b"evidence").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&source, root.path().join(DIRECTORY).join("alias")).unwrap();
        assert!(journal.open_file("alias", JournalFileMode::Append).is_err());
        assert_eq!(
            std::fs::metadata(source).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_leaf_and_directory_are_refused_without_touching_targets() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let source = outside.path().join("source");
        std::fs::write(&source, b"original").unwrap();
        symlink(&source, root.path().join(DIRECTORY).join("alias")).unwrap();
        for mode in [
            JournalFileMode::Read,
            JournalFileMode::Lock,
            JournalFileMode::Append,
        ] {
            assert!(journal.open_file("alias", mode).is_err());
        }
        std::fs::rename(root.path().join(DIRECTORY), root.path().join("preserved")).unwrap();
        symlink(outside.path(), root.path().join(DIRECTORY)).unwrap();
        assert!(JournalDirectory::open(root.path(), DIRECTORY, true).is_err());
        assert!(
            journal
                .open_file("new-entry", JournalFileMode::Append)
                .is_err()
        );
        assert_eq!(std::fs::read(source).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_directory_entries_are_not_read_or_chmodded() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let fifo = root.path().join(DIRECTORY).join("fifo");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        std::fs::create_dir(root.path().join(DIRECTORY).join("directory")).unwrap();
        let started = std::time::Instant::now();
        for name in ["fifo", "directory"] {
            for mode in [
                JournalFileMode::Read,
                JournalFileMode::Lock,
                JournalFileMode::Append,
            ] {
                assert!(journal.open_file(name, mode).is_err());
            }
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn replaced_lock_or_log_cannot_validate_a_durable_receipt() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        for name in ["ack.jsonl", ".ack.lock"] {
            let file = journal.open_file(name, JournalFileMode::Append).unwrap();
            let path = root.path().join(DIRECTORY).join(name);
            std::fs::rename(&path, path.with_extension("preserved")).unwrap();
            std::fs::write(&path, b"replacement").unwrap();
            assert!(journal.validate_file(name, &file).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn retained_directory_never_redirects_an_open_to_its_replacement() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        std::fs::rename(root.path().join(DIRECTORY), root.path().join("preserved")).unwrap();
        std::fs::create_dir(root.path().join(DIRECTORY)).unwrap();
        assert!(
            journal
                .open_file("ack.jsonl", JournalFileMode::Append)
                .is_err()
        );
        assert!(journal.sync().is_err());
        assert_eq!(
            std::fs::read_dir(root.path().join(DIRECTORY))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("preserved"))
                .unwrap()
                .count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn newly_added_hard_link_invalidates_a_previously_open_file() {
        let root = tempfile::tempdir().unwrap();
        let journal = JournalDirectory::open(root.path(), DIRECTORY, true).unwrap();
        let file = journal
            .open_file("ack.jsonl", JournalFileMode::Append)
            .unwrap();
        std::fs::hard_link(
            root.path().join(DIRECTORY).join("ack.jsonl"),
            root.path().join("alias"),
        )
        .unwrap();
        assert!(journal.validate_file("ack.jsonl", &file).is_err());
    }
}
