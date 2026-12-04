//! Publish recovered bytes through retained directory authorities.
//!
//! A pathname check followed by `tempfile_in`/`persist_noclobber` can create or
//! publish into a substituted parent. Walk without following symlinks, retain
//! every ancestor, and create, publish and sync relative to those handles.
//! No failed candidate is removed, and a changed binding never reports success.

use std::ffi::OsStr;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::Dir;

fn refused(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct Parent {
    path: PathBuf,
    directory: Dir,
    // Windows directory handles also pin ancestor names against replacement.
    _ancestors: Vec<Dir>,
}

impl Parent {
    fn open(path: &Path, create: bool) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(refused("archive publication refuses parent traversal"));
        }
        let mut anchor = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => anchor.push(component.as_os_str()),
                _ => break,
            }
        }
        let mut directory = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
        let mut ancestors = Vec::new();
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            let child = match directory.open_dir_nofollow(name) {
                Ok(child) => child,
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match directory.create_dir(name) {
                        Ok(()) => sync_directory(&directory)?,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                    directory.open_dir_nofollow(name)?
                }
                Err(error) => return Err(error),
            };
            ancestors.push(directory);
            directory = child;
        }
        Ok(Self {
            path,
            directory,
            _ancestors: ancestors,
        })
    }

    fn validate(&self) -> io::Result<()> {
        let current = Self::open(&self.path, false)?;
        let retained = same_file::Handle::from_file(self.directory.try_clone()?.into_std_file())?;
        let current = same_file::Handle::from_file(current.directory.into_std_file())?;
        if retained != current {
            return Err(refused("archive publication parent changed identity"));
        }
        Ok(())
    }
}

fn sync_directory(directory: &Dir) -> io::Result<()> {
    // Linux capability handles use O_PATH. Reopen "." relative to the same
    // authority for fsync instead of resolving its ambient pathname again.
    #[cfg(unix)]
    directory.open(".")?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

fn validate_candidate(parent: &Dir, name: &OsStr, file: &std::fs::File) -> io::Result<()> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let named = parent.open_with(name, &options)?.into_std();
    if !file.metadata()?.is_file() || !named.metadata()?.is_file() {
        return Err(refused(
            "archive publication candidate is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if file.metadata()?.nlink() != 1 || named.metadata()?.nlink() != 1 {
            return Err(refused(
                "archive publication candidate has an unexpected hard link",
            ));
        }
    }
    #[cfg(windows)]
    if mcp_agent_mail_core::disk::windows_file_link_count(file)? != 1
        || mcp_agent_mail_core::disk::windows_file_link_count(&named)? != 1
    {
        return Err(refused(
            "archive publication candidate has an unexpected hard link",
        ));
    }
    if same_file::Handle::from_file(file.try_clone()?)? != same_file::Handle::from_file(named)? {
        return Err(refused("archive publication candidate changed identity"));
    }
    Ok(())
}

#[derive(Debug)]
struct RetainedFailure {
    candidate: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for RetainedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "archive publication unconfirmed; artifacts retained at {} or the destination (in the original directory if it moved): {}",
            self.candidate.display(),
            self.source,
        )
    }
}

impl std::error::Error for RetainedFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Captured,
    BeforePublish,
    Published,
}

#[cfg(test)]
type Hook = Box<dyn FnMut(Phase, &Path, &Path)>;

#[cfg(test)]
thread_local! {
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn hook(phase: Phase, path: &Path, candidate: &Path) {
    HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(phase, path, candidate);
        }
    });
}

pub(super) fn publish_missing_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| refused("archive artifact has no file name"))?;
    let parent_path = path
        .parent()
        .ok_or_else(|| refused("archive artifact has no parent"))?;
    let parent = Parent::open(parent_path, true)?;
    parent.validate()?;
    let staged = tempfile::Builder::new()
        .prefix(".message-reconcile-")
        .rand_bytes(16)
        .disable_cleanup(true)
        .make_in(&parent.path, |candidate| {
            let name = candidate
                .file_name()
                .ok_or_else(|| refused("archive candidate has no file name"))?;
            let mut options = cap_std::fs::OpenOptions::new();
            options
                .read(true)
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            parent
                .directory
                .open_with(name, &options)
                .map(cap_std::fs::File::into_std)
        })?;
    let (mut file, candidate) = staged.into_parts();
    let candidate = candidate.to_path_buf();
    let candidate_name = candidate
        .file_name()
        .ok_or_else(|| refused("archive candidate has no file name"))?;
    let mut publish = || -> io::Result<()> {
        #[cfg(test)]
        hook(Phase::Captured, &path, &candidate);
        parent.validate()?;
        validate_candidate(&parent.directory, candidate_name, &file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        parent.validate()?;
        validate_candidate(&parent.directory, candidate_name, &file)?;
        #[cfg(test)]
        hook(Phase::BeforePublish, &path, &candidate);
        publish_noclobber(&parent, candidate_name, name, &candidate, &path)?;
        #[cfg(test)]
        hook(Phase::Published, &path, &candidate);
        file.sync_all()?;
        sync_directory(&parent.directory)?;
        parent.validate()?;
        validate_candidate(&parent.directory, name, &file)
    };
    publish().map_err(|source| io::Error::new(source.kind(), RetainedFailure { candidate, source }))
}

#[cfg(all(unix, any(target_os = "linux", target_vendor = "apple")))]
fn publish_noclobber(
    parent: &Parent,
    candidate: &OsStr,
    name: &OsStr,
    _candidate_path: &Path,
    _path: &Path,
) -> io::Result<()> {
    rustix::fs::renameat_with(
        &parent.directory,
        candidate,
        &parent.directory,
        name,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(io::Error::from)
}

#[cfg(windows)]
fn publish_noclobber(
    _parent: &Parent,
    _candidate: &OsStr,
    _name: &OsStr,
    candidate_path: &Path,
    path: &Path,
) -> io::Result<()> {
    // Every ancestor is retained without FILE_SHARE_DELETE on Windows, so
    // these pathnames cannot be redirected during the native no-replace move.
    mcp_agent_mail_core::disk::windows_rename_noreplace(candidate_path, path)
}

#[cfg(not(any(windows, all(unix, any(target_os = "linux", target_vendor = "apple")))))]
fn publish_noclobber(
    _parent: &Parent,
    _candidate: &OsStr,
    _name: &OsStr,
    _candidate_path: &Path,
    _path: &Path,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "handle-bound no-replace archive publication is unavailable on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ClearHook;

    impl Drop for ClearHook {
        fn drop(&mut self) {
            HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    fn install_hook(hook: Hook) -> ClearHook {
        HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        ClearHook
    }

    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn candidates(parent: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".message-reconcile-")
            })
            .collect()
    }

    #[test]
    fn publication_creates_private_complete_file_and_persists_new_parents() {
        let (_dir, root) = root();
        let path = root.join("messages/2026/12/recovered.md");
        publish_missing_file(&path, b"complete recovered bytes").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"complete recovered bytes");
        assert_eq!(candidates(path.parent().unwrap()), Vec::<PathBuf>::new());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            assert_eq!(metadata.nlink(), 1);
        }
    }

    #[test]
    fn publication_collision_preserves_destination_candidate_and_native_error() {
        let (_dir, root) = root();
        let path = root.join("recovered.md");
        std::fs::write(&path, b"existing evidence").unwrap();
        let error = publish_missing_file(&path, b"new candidate").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        let cause = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<io::Error>())
            .expect("the native filesystem failure must survive contextual reporting");
        assert!(cause.raw_os_error().is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing evidence");
        let candidates = candidates(&root);
        assert_eq!(candidates.len(), 1);
        assert_eq!(std::fs::read(&candidates[0]).unwrap(), b"new candidate");
    }

    #[test]
    fn publication_refuses_destination_created_after_preflight() {
        let (_dir, root) = root();
        let path = root.join("recovered.md");
        let _hook = install_hook(Box::new(|phase, path, _candidate| {
            if phase == Phase::BeforePublish {
                std::fs::write(path, b"racing writer").unwrap();
            }
        }));
        assert_eq!(
            publish_missing_file(&path, b"candidate")
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists,
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"racing writer");
        assert_eq!(std::fs::read(&candidates(&root)[0]).unwrap(), b"candidate");
    }

    #[cfg(unix)]
    #[test]
    fn publication_rejects_symlinked_ancestors_before_creating_children() {
        let (_dir, root) = root();
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("messages")).unwrap();
        assert!(publish_missing_file(&root.join("messages/new/recovered.md"), b"bytes").is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn publication_detects_parent_replacement_before_writing_candidate() {
        for symlink in [false, true] {
            let (_dir, root) = root();
            let parent = root.join("messages");
            let moved = root.join("retained");
            let outside = root.join("outside");
            std::fs::create_dir(&parent).unwrap();
            std::fs::create_dir(&outside).unwrap();
            let expected_moved = moved.clone();
            let expected_outside = outside.clone();
            let _hook = install_hook(Box::new(move |phase, path, candidate| {
                if phase == Phase::Captured {
                    let parent = path.parent().unwrap();
                    std::fs::rename(parent, &moved).unwrap();
                    if symlink {
                        std::os::unix::fs::symlink(&outside, parent).unwrap();
                    } else {
                        std::fs::create_dir(parent).unwrap();
                    }
                    // A path-based staging/publication API would now reach this
                    // replacement. It must not overwrite, move or remove it.
                    std::fs::write(parent.join(candidate.file_name().unwrap()), b"foreign")
                        .unwrap();
                }
            }));
            let path = parent.join("recovered.md");
            assert!(publish_missing_file(&path, b"private message").is_err());
            assert!(!path.exists());
            assert_eq!(std::fs::read(&candidates(&parent)[0]).unwrap(), b"foreign");
            assert_eq!(std::fs::read(&candidates(&expected_moved)[0]).unwrap(), b"");
            if symlink {
                assert_eq!(std::fs::read_dir(expected_outside).unwrap().count(), 1);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_cannot_be_redirected_after_its_final_parent_check() {
        for phase_to_swap in [Phase::BeforePublish, Phase::Published] {
            let (_dir, root) = root();
            let parent = root.join("messages");
            let moved = root.join("retained");
            let outside = root.join("outside");
            std::fs::create_dir(&parent).unwrap();
            std::fs::create_dir(&outside).unwrap();
            let expected_moved = moved.clone();
            let expected_outside = outside.clone();
            let _hook = install_hook(Box::new(move |phase, path, candidate| {
                if phase == phase_to_swap {
                    let parent = path.parent().unwrap();
                    std::fs::rename(parent, &moved).unwrap();
                    std::os::unix::fs::symlink(&outside, parent).unwrap();
                    std::fs::write(outside.join(candidate.file_name().unwrap()), b"foreign")
                        .unwrap();
                }
            }));
            assert!(
                publish_missing_file(&parent.join("recovered.md"), b"private message").is_err()
            );
            assert_eq!(
                std::fs::read(expected_moved.join("recovered.md")).unwrap(),
                b"private message",
            );
            assert!(!expected_outside.join("recovered.md").exists());
            assert_eq!(
                std::fs::read(&candidates(&expected_outside)[0]).unwrap(),
                b"foreign"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn publication_preserves_raced_dangling_link() {
        let (_dir, root) = root();
        let outside = root.join("outside-missing");
        let expected_outside = outside.clone();
        let _hook = install_hook(Box::new(move |phase, path, _candidate| {
            if phase == Phase::BeforePublish {
                std::os::unix::fs::symlink(&outside, path).unwrap();
            }
        }));
        let path = root.join("recovered.md");
        assert_eq!(
            publish_missing_file(&path, b"private").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_link(path).unwrap(), expected_outside);
        assert!(!expected_outside.exists());
        assert_eq!(std::fs::read(&candidates(&root)[0]).unwrap(), b"private");
    }
}
