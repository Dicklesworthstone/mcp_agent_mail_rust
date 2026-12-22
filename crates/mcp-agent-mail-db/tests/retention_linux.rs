//! GH373: retention admission against real Linux readers and process permissions.
//!
//! All mutations are confined to private fixtures. The public retention guard
//! verifies real SQLite images; no procfs, unlink, or recovery-lock result is
//! substituted. Opaque-process tests run alone under nextest because their
//! nondumpable children deliberately make other same-user reader scans uncertain.

#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mcp_agent_mail_db::CanonicalDbConn;
use mcp_agent_mail_db::recovery_retention::CompletedReclaimDelete;
use mcp_agent_mail_db::snapshot::{
    SnapshotRetentionGuard, record_snapshot_metadata, snapshot_bak_path, snapshot_meta_path,
    verified_snapshot_source_path,
};

const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const WORKER_ROOT: &str = "AM_RETENTION_LINUX_WORKER_ROOT";
const WORKER_ROLE: &str = "AM_RETENTION_LINUX_WORKER_ROLE";
const INCOMPLETE: &[u8] = b"interrupted backup export; retain for investigation";
static READER_FIXTURE: Mutex<()> = Mutex::new(());

fn reader_fixture_guard() -> MutexGuard<'static, ()> {
    READER_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct TestProcess(Option<Child>);

impl TestProcess {
    fn spawn(command: &mut Command) -> Self {
        Self(Some(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn owned retention fixture process"),
        ))
    }

    fn wait_for(&mut self, ready: &Path) {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        while !ready.exists() {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = self.output();
                panic!(
                    "fixture exited before {}: stdout={} stderr={}",
                    ready.display(),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            assert!(Instant::now() < deadline, "fixture readiness timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn output(&mut self) -> Output {
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "fixture termination timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        self.0.take().unwrap().wait_with_output().unwrap()
    }

    fn release(mut self) -> Output {
        writeln!(self.0.as_mut().unwrap().stdin.take().unwrap(), "release").unwrap();
        self.output()
    }

    fn kill(mut self) -> Output {
        self.0.as_mut().unwrap().kill().unwrap();
        self.output()
    }
}

impl Drop for TestProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "fixture failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn spawn_test(test: &str, configure: impl FnOnce(&mut Command)) -> TestProcess {
    // A root-built test executable can have private ancestors. Retain our
    // actual ELF through procfs before changing credentials; this never changes
    // directory permissions or permits selection of another executable.
    let executable = File::open("/proc/self/exe").unwrap();
    let mut command = Command::new(format!("/proc/self/fd/{}", executable.as_raw_fd()));
    command.args([
        "--exact",
        &mcp_agent_mail_test_helpers::libtest_path!(test),
        "--test-threads=1",
        "--nocapture",
    ]);
    configure(&mut command);
    TestProcess::spawn(&mut command)
}

fn rerun_unprivileged_if_root(test: &str) -> bool {
    if fs::metadata("/proc/self").unwrap().uid() != 0 {
        return false;
    }
    // A sandbox can map the caller to UID 0 while dropping every capability.
    // Such a caller cannot setuid, bypass directory permissions, or inspect a
    // nondumpable peer. Exercise the actual restrictions in that environment
    // instead of failing before a test starts while trying to change UIDs.
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let capabilities = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .map(|value| u64::from_str_radix(value.trim(), 16).unwrap())
        .expect("Linux status must include effective capabilities");
    if capabilities == 0 {
        return false;
    }
    let mut process = spawn_test(test, |command| {
        command.uid(65_534).gid(65_534).env("TMPDIR", "/tmp");
    });
    let output = process.output();
    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
        "the unprivileged child must run the exact test"
    );
    true
}

struct Mailbox {
    root: PathBuf,
    primary: PathBuf,
    snapshot: PathBuf,
    bytes: Vec<u8>,
    metadata: Vec<u8>,
}

impl Mailbox {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("am-retention-linux-")
            .tempdir()
            .unwrap()
            .keep()
            .canonicalize()
            .unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let primary = root.join("storage.sqlite3");
        {
            let connection = CanonicalDbConn::open_file(primary.to_str().unwrap()).unwrap();
            connection
                .execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                .unwrap();
            connection
                .execute_raw(
                    "INSERT INTO projects (id, slug, human_key, created_at)
                         VALUES (1, 'retention', '/retention-linux-fixture', 1);
                     INSERT INTO agents
                         (id, project_id, name, program, model, task_description,
                          inception_ts, last_active_ts, attachments_policy, contact_policy,
                          reaper_exempt, registration_token)
                         VALUES (1, 1, 'BlueLake', 'test', 'test', '', 1, 1,
                                 'auto', 'auto', 0, NULL);
                     INSERT INTO messages
                         (id, project_id, sender_id, subject, body_md, importance,
                          ack_required, created_ts, recipients_json, attachments)
                         VALUES (1, 1, 1, 'retained', 'recovery bytes', 'normal',
                                 0, 1, '{}', '[]');",
                )
                .unwrap();
        }
        fs::set_permissions(&primary, fs::Permissions::from_mode(0o600)).unwrap();
        let snapshot = snapshot_bak_path(&primary);
        fs::copy(&primary, &snapshot).unwrap();
        let created = chrono::DateTime::parse_from_rfc3339("2026-11-02T00:00:00Z")
            .unwrap()
            .timestamp_micros();
        record_snapshot_metadata(&primary, created).unwrap();
        let bytes = fs::read(&primary).unwrap();
        let metadata = fs::read(snapshot_meta_path(&primary)).unwrap();
        Self {
            root,
            primary,
            snapshot,
            bytes,
            metadata,
        }
    }

    fn generation(&self, day: u8) -> PathBuf {
        let path = self
            .root
            .join(format!("storage.sqlite3.bak.200001{day:02}_000000"));
        fs::copy(&self.primary, &path).unwrap();
        path
    }

    fn assert_recovery_unchanged(&self) {
        assert_eq!(fs::read(&self.primary).unwrap(), self.bytes);
        assert_eq!(fs::read(&self.snapshot).unwrap(), self.bytes);
        assert_eq!(
            fs::read(snapshot_meta_path(&self.primary)).unwrap(),
            self.metadata
        );
        assert_eq!(
            verified_snapshot_source_path(&self.primary),
            Some(self.snapshot.clone())
        );
    }
}

const READER: &str = r"
import ctypes
import hashlib
import json
import mmap
import os
import sys
import threading
import time
import traceback

mode, source, ready, opaque, name, remove_alias = sys.argv[1:]
libc = ctypes.CDLL(None, use_errno=True)
libc.prctl.argtypes = [ctypes.c_int] + [ctypes.c_ulong] * 4
dead_leader = mode.startswith('dead-')
live_unshared = mode.startswith('live-')
if dead_leader:
    mode = mode.removeprefix('dead-')
elif live_unshared:
    mode = mode.removeprefix('live-')
acquired = threading.Event()

def hold_reader():
    handle = None
    mapping = None
    identity = None
    expected = None
    if mode != 'idle':
        with open(source, 'rb') as original:
            expected = hashlib.sha256(original.read()).digest()
        flags = os.O_PATH if mode == 'opath' else os.O_RDONLY
        handle = os.open(source, flags | os.O_CLOEXEC)
        identity = os.fstat(handle)
        if mode == 'mmap':
            mapping = mmap.mmap(handle, 0, access=mmap.ACCESS_READ)
            # Python versions before 3.13 retain an extra descriptor. Close
            # every descriptor for a genuinely descriptorless mapping.
            for entry in os.listdir('/proc/thread-self/fd'):
                descriptor = int(entry)
                try:
                    observed = os.fstat(descriptor)
                except OSError:
                    continue
                if (observed.st_dev, observed.st_ino) == (identity.st_dev, identity.st_ino):
                    os.close(descriptor)
            handle = None
        if remove_alias == 'true':
            os.unlink(source)
    comm = ctypes.create_string_buffer(name.encode())
    assert libc.prctl(15, ctypes.addressof(comm), 0, 0, 0) == 0
    if opaque == 'true':
        assert libc.prctl(4, 0, 0, 0, 0) == 0
    acquired.set()
    if dead_leader:
        deadline = time.monotonic() + 10
        while True:
            with open('/proc/self/status', encoding='utf-8') as status:
                state = next(line for line in status if line.startswith('State:'))
            if state.split()[1] == 'Z':
                break
            assert time.monotonic() < deadline, 'leader did not exit'
            time.sleep(0.005)
    # The proc mount can use an outer PID namespace. Report its actual paths
    # instead of assuming subprocess.pid names the directory the scan sees.
    record = {
        'proc_pid': int(os.readlink('/proc/self')),
        'task_path': os.readlink('/proc/thread-self'),
        'reader_descriptor': handle,
    }
    with open(ready + '.tmp', 'w', encoding='utf-8') as output:
        json.dump(record, output)
    os.replace(ready + '.tmp', ready)
    assert sys.stdin.readline().strip() == 'release'
    if mapping is not None:
        assert hashlib.sha256(mapping[:]).digest() == expected
        mapping.close()
    elif handle is not None:
        assert os.fstat(handle).st_ino == identity.st_ino
        if mode == 'opath':
            # An O_PATH holder can reopen its retained inode after unlink. The
            # regression must check the actual bytes, not merely fstat success.
            readable = os.open('/proc/thread-self/fd/' + str(handle), os.O_RDONLY)
        else:
            readable = handle
        assert hashlib.sha256(os.pread(readable, identity.st_size, 0)).digest() == expected
        if readable != handle:
            os.close(readable)
        os.close(handle)

def worker_main():
    try:
        if live_unshared:
            assert libc.unshare(0x400) == 0, ctypes.get_errno()
        hold_reader()
    except BaseException:
        # An unhandled Python thread exception alone does not make the process
        # fail once its main pthread has exited. Preserve failed reader checks.
        traceback.print_exc()
        os._exit(1)

if dead_leader or live_unshared:
    worker = threading.Thread(target=worker_main)
    worker.start()
    assert acquired.wait(10), 'worker did not acquire its reader'
    # CDLL releases the GIL around this call. The main Linux thread exits while
    # the Python worker remains alive with the real descriptor or mapping.
    if dead_leader:
        libc.pthread_exit.argtypes = [ctypes.c_void_p]
        libc.pthread_exit.restype = None
        libc.pthread_exit(None)
    else:
        worker.join()
else:
    hold_reader()
";

fn reader(
    root: &Path,
    source: &Path,
    mode: &str,
    opaque: bool,
    name: &str,
    remove_alias: bool,
) -> (TestProcess, PathBuf) {
    let ready = root.join("reader-ready.json");
    let mut command = Command::new("python3");
    command
        .args(["-u", "-c", READER, mode])
        .arg(source)
        .arg(&ready)
        .arg(if opaque { "true" } else { "false" })
        .arg(name)
        .arg(if remove_alias { "true" } else { "false" });
    let mut process = TestProcess::spawn(&mut command);
    process.wait_for(&ready);
    let record: serde_json::Value = serde_json::from_slice(&fs::read(ready).unwrap()).unwrap();
    let proc = PathBuf::from(format!("/proc/{}", record["proc_pid"].as_u64().unwrap()));
    (process, proc)
}

fn assert_real_procfs_denial(proc: &Path) {
    match fs::read_dir(proc.join("fd")) {
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        Ok(mut descriptors) => {
            // A zero-capability UID-0 observer still owns the kernel's
            // root-owned fd directory, but ptrace access to its entries is
            // denied. Nonroot observers hit the reported directory denial.
            assert_eq!(fs::metadata("/proc/self").unwrap().uid(), 0);
            assert!(descriptors.any(|descriptor| {
                fs::metadata(descriptor.unwrap().path())
                    .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
            }));
        }
    }
    assert_eq!(
        fs::read(proc.join("maps")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let status = fs::read_to_string(proc.join("status")).unwrap();
    let own_status = fs::read_to_string("/proc/self/status").unwrap();
    assert_eq!(
        status.lines().find(|line| line.starts_with("Uid:")),
        own_status.lines().find(|line| line.starts_with("Uid:"))
    );
    assert_eq!(fs::metadata(proc.join("fd")).unwrap().uid(), 0);
}

fn assert_posix_reader_lock(path: &Path, held: bool) {
    let mut probe = TestProcess::spawn(
        Command::new("python3")
            .arg("-c")
            .arg(concat!(
                "import errno,fcntl,os,sys\n",
                "fd=os.open(sys.argv[1],os.O_RDWR)\n",
                "blocked=False\n",
                "try:\n",
                " fcntl.lockf(fd,fcntl.LOCK_EX|fcntl.LOCK_NB,1,0,os.SEEK_SET)\n",
                "except OSError as error:\n",
                " assert error.errno in (errno.EACCES,errno.EAGAIN),error\n",
                " blocked=True\n",
                "assert blocked == (sys.argv[2]=='held'), 'unexpected POSIX lock state'\n",
                "os.close(fd)\n",
            ))
            .arg(path)
            .arg(if held { "held" } else { "free" }),
    );
    assert_success(&probe.output());
}

#[test]
fn retention_selection_preserves_posix_locks_on_pins_and_rejected_candidates() {
    use nix::fcntl::{FcntlArg, fcntl};

    let _serial = reader_fixture_guard();
    for locked_candidate_is_pin in [true, false] {
        let mailbox = Mailbox::new();
        let fallback = mailbox.root.join("storage.sqlite3.bak.20261101_000000");
        if !locked_candidate_is_pin {
            // Selection tries canonical .bak first, even when metadata names
            // the exact bytes now preserved in a dated generation. Opening
            // and rejecting this earlier file used to release its POSIX lock.
            fs::rename(&mailbox.snapshot, &fallback).unwrap();
            fs::write(&mailbox.snapshot, INCOMPLETE).unwrap();
        }
        let original = fs::read(&mailbox.snapshot).unwrap();
        // The pool retains this concrete identity-handle type after publish.
        // Its unlocked descriptor must not hide a lock acquired through the
        // independent descriptor below or prevent later read-only selection.
        let identity =
            same_file::Handle::from_file(File::open(&mailbox.snapshot).unwrap()).unwrap();
        let reader = File::open(&mailbox.snapshot).unwrap();
        let lock = nix::libc::flock {
            l_type: i16::try_from(nix::libc::F_RDLCK).unwrap(),
            l_whence: i16::try_from(nix::libc::SEEK_SET).unwrap(),
            l_start: 0,
            l_len: 1,
            l_pid: 0,
        };
        fcntl(&reader, FcntlArg::F_SETLK(&lock)).unwrap();
        assert_posix_reader_lock(&mailbox.snapshot, true);

        let selection = SnapshotRetentionGuard::acquire(&mailbox.primary);
        if locked_candidate_is_pin {
            let error = selection.err().expect("a reader must refuse pin admission");
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        } else {
            let guard = selection.unwrap();
            assert!(guard.metadata_occupied());
            assert_eq!(guard.verified_source_path(), Some(fallback.as_path()));
            drop(guard);
        }
        // Never open/close the locked inode in this process just to inspect
        // its contents: the independent lock probe is the decisive assertion.
        assert_posix_reader_lock(&mailbox.snapshot, true);
        drop(reader);
        assert_posix_reader_lock(&mailbox.snapshot, false);

        let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
        assert_eq!(
            guard.verified_source_path(),
            Some(if locked_candidate_is_pin {
                mailbox.snapshot.as_path()
            } else {
                fallback.as_path()
            })
        );
        drop(guard);
        assert_eq!(
            identity.as_file().metadata().unwrap().ino(),
            fs::metadata(&mailbox.snapshot).unwrap().ino(),
        );
        assert_eq!(fs::read(&mailbox.snapshot).unwrap(), original);
        assert_eq!(fs::read(&mailbox.primary).unwrap(), mailbox.bytes);
        assert_eq!(
            fs::read(snapshot_meta_path(&mailbox.primary)).unwrap(),
            mailbox.metadata
        );
        if !locked_candidate_is_pin {
            assert_eq!(fs::read(fallback).unwrap(), mailbox.bytes);
        }
    }
}

#[test]
fn external_descriptors_and_mappings_preserve_backups_until_reader_exit() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root(
        "external_descriptors_and_mappings_preserve_backups_until_reader_exit",
    ) {
        return;
    }
    for mode in ["fd", "opath", "mmap"] {
        let mailbox = Mailbox::new();
        let generation = mailbox.generation(1);
        let alias = mailbox.root.join("removed-reader-alias");
        let reader_path = if mode == "mmap" {
            fs::hard_link(&generation, &alias).unwrap();
            &alias
        } else {
            &generation
        };
        let (process, proc) = reader(
            &mailbox.root,
            reader_path,
            mode,
            false,
            "retention-read",
            mode == "mmap",
        );
        let inventoried = fs::metadata(&generation).unwrap();
        if mode == "mmap" {
            assert!(!alias.exists());
            assert_eq!(inventoried.nlink(), 1);
            for descriptor in fs::read_dir(proc.join("fd")).unwrap() {
                let observed = fs::metadata(descriptor.unwrap().path()).unwrap();
                assert_ne!(
                    (observed.dev(), observed.ino()),
                    (inventoried.dev(), inventoried.ino()),
                    "mmap fixture must retain no descriptor for the backup"
                );
            }
        }
        let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
        let error = guard
            .delete_superseded_generation(&mailbox.primary, &generation, &inventoried)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{mode}: {error}");
        assert!(error.to_string().contains(if mode == "mmap" {
            "memory mapping"
        } else {
            "file reader"
        }));
        assert!(CompletedReclaimDelete::from_io_error(&error).is_none());
        assert_eq!(fs::read(&generation).unwrap(), mailbox.bytes);
        assert_success(&process.release());
        let removed = guard
            .delete_superseded_generation(&mailbox.primary, &generation, &inventoried)
            .unwrap();
        assert_eq!(removed.logical_bytes, inventoried.len());
        assert!(!generation.exists());
        drop(guard);
        mailbox.assert_recovery_unchanged();
    }
}

#[test]
fn nondumpable_readers_keep_exact_bytes_after_admitted_unlink() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root("nondumpable_readers_keep_exact_bytes_after_admitted_unlink") {
        return;
    }
    for name in [
        "retention-read",
        "(sd-pam)",
        "sshd-session",
        "sshd",
        "ssh-agent",
        "gpg-agent",
    ] {
        for mode in ["idle", "fd", "opath", "mmap"] {
            let mailbox = Mailbox::new();
            let generation = mailbox.generation(1);
            let (process, proc) = reader(&mailbox.root, &generation, mode, true, name, false);
            // Real nondumpability, not a synthetic PermissionDenied error.
            assert_real_procfs_denial(&proc);
            let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
            if name == "retention-read" && mode == "fd" {
                // Incomplete visibility is never sufficient for a shared
                // generation, even with a fully verified replacement.
                fs::set_permissions(&generation, fs::Permissions::from_mode(0o660)).unwrap();
                let error = guard
                    .delete_superseded_generation(
                        &mailbox.primary,
                        &generation,
                        &fs::metadata(&generation).unwrap(),
                    )
                    .unwrap_err();
                assert!(
                    error.to_string().contains("unobservable readers"),
                    "{error}"
                );
                assert_eq!(fs::read(&generation).unwrap(), mailbox.bytes);
                fs::set_permissions(&generation, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let inventoried = fs::metadata(&generation).unwrap();
            let result =
                guard.delete_superseded_generation(&mailbox.primary, &generation, &inventoried);
            // No process name grants an exemption. The fully verified,
            // superseded regular file may lose its name under snapshot
            // authority, while every hidden reader must retain the exact bytes.
            let removed = result.unwrap_or_else(|error| panic!("{name}/{mode}: {error}"));
            assert_eq!(removed.logical_bytes, inventoried.len());
            assert!(removed.reader_inventory_incomplete);
            assert_eq!(removed.allocated_bytes, None);
            assert!(!generation.exists());
            // The live child hashes its descriptor, descriptorless mapping, or
            // reopened O_PATH inode only after the unlink has completed.
            assert_success(&process.release());
            drop(guard);
            mailbox.assert_recovery_unchanged();
        }
    }
}

#[test]
fn inaccessible_same_user_process_does_not_block_eight_backups() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root("inaccessible_same_user_process_does_not_block_eight_backups") {
        return;
    }
    let mailbox = Mailbox::new();
    let generations: Vec<_> = (1..=8).map(|day| mailbox.generation(day)).collect();
    let (process, proc) = reader(
        &mailbox.root,
        &mailbox.primary,
        "idle",
        true,
        "ssh-agent",
        false,
    );
    assert_real_procfs_denial(&proc);
    // SqliteFileWitness keeps a same_file::Handle alive after ordinary pool
    // publication. Pin verification only reads this inode: its unlocked
    // identity handle must not strand all eight superseded generations.
    let mut identity =
        same_file::Handle::from_file(File::open(&mailbox.snapshot).unwrap()).unwrap();
    let pinned = identity.as_file().metadata().unwrap();
    let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
    assert_eq!(
        guard.verified_source_path(),
        Some(mailbox.snapshot.as_path())
    );
    for generation in &generations {
        let inventoried = fs::metadata(generation).unwrap();
        let removed = guard
            .delete_superseded_generation(&mailbox.primary, generation, &inventoried)
            .unwrap();
        assert_eq!(removed.logical_bytes, inventoried.len());
        assert!(removed.reader_inventory_incomplete);
        assert_eq!(removed.allocated_bytes, None);
        assert!(!generation.exists());
    }
    assert_success(&process.release());
    drop(guard);
    let mut retained_bytes = Vec::new();
    identity
        .as_file_mut()
        .read_to_end(&mut retained_bytes)
        .unwrap();
    assert_eq!(retained_bytes, mailbox.bytes);
    let still_pinned = fs::metadata(&mailbox.snapshot).unwrap();
    assert_eq!(
        (still_pinned.dev(), still_pinned.ino()),
        (pinned.dev(), pinned.ino()),
    );
    mailbox.assert_recovery_unchanged();
}

#[test]
fn visible_reader_still_refuses_deletion_amid_inaccessible_processes() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root(
        "visible_reader_still_refuses_deletion_amid_inaccessible_processes",
    ) {
        return;
    }
    for mode in ["fd", "opath", "mmap", "live-fd", "live-opath"] {
        let mailbox = Mailbox::new();
        let generation = mailbox.generation(1);
        let opaque_root = mailbox.root.join("opaque");
        let visible_root = mailbox.root.join("visible");
        fs::create_dir(&opaque_root).unwrap();
        fs::create_dir(&visible_root).unwrap();
        // Start the opaque process first so its smaller PID normally precedes
        // the reader. The scan must continue after an inaccessible inventory.
        let (opaque, proc) = reader(
            &opaque_root,
            &mailbox.primary,
            "idle",
            true,
            "ssh-agent",
            false,
        );
        assert_real_procfs_denial(&proc);
        let (visible, visible_proc) = reader(
            &visible_root,
            &generation,
            mode,
            false,
            "retention-read",
            false,
        );
        let inventoried = fs::metadata(&generation).unwrap();
        if mode.starts_with("live-") {
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(visible_root.join("reader-ready.json")).unwrap())
                    .unwrap();
            let descriptor = record["reader_descriptor"].as_i64().unwrap().to_string();
            let task = Path::new("/proc").join(record["task_path"].as_str().unwrap());
            assert_ne!(
                task.file_name().unwrap(),
                visible_proc.file_name().unwrap(),
                "the reader must be a worker, with its leader still alive"
            );
            assert!(
                fs::read_to_string(visible_proc.join("status"))
                    .unwrap()
                    .lines()
                    .any(|line| line.starts_with("VmSize:"))
            );
            let worker_reader = fs::metadata(task.join("fd").join(&descriptor)).unwrap();
            let identity = (inventoried.dev(), inventoried.ino());
            assert_eq!((worker_reader.dev(), worker_reader.ino()), identity);
            match fs::metadata(visible_proc.join("fd").join(descriptor)) {
                Ok(leader_entry) => {
                    assert_ne!((leader_entry.dev(), leader_entry.ino()), identity);
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}"),
            }
        }
        let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
        let error = guard
            .delete_superseded_generation(&mailbox.primary, &generation, &inventoried)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{mode}: {error}");
        assert!(CompletedReclaimDelete::from_io_error(&error).is_none());
        assert_eq!(fs::read(&generation).unwrap(), mailbox.bytes);
        assert_success(&visible.release());
        let removed = guard
            .delete_superseded_generation(&mailbox.primary, &generation, &inventoried)
            .unwrap();
        assert!(removed.reader_inventory_incomplete);
        assert_eq!(removed.allocated_bytes, None);
        assert!(!generation.exists());
        assert_success(&opaque.release());
        drop(guard);
        mailbox.assert_recovery_unchanged();
    }
}

#[test]
fn exited_thread_group_leader_does_not_hide_a_live_backup_reader() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root("exited_thread_group_leader_does_not_hide_a_live_backup_reader") {
        return;
    }
    for opaque in [false, true] {
        for mode in ["dead-idle", "dead-fd", "dead-opath", "dead-mmap"] {
            let mailbox = Mailbox::new();
            let generation = mailbox.generation(1);
            let (process, proc) =
                reader(&mailbox.root, &generation, mode, opaque, "ssh-agent", false);
            match fs::read_dir(proc.join("fd")) {
                Ok(descriptors) => assert_eq!(descriptors.count(), 0),
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
            }
            assert_eq!(fs::read(proc.join("maps")).unwrap(), [] as [u8; 0]);
            let leader_status = fs::read_to_string(proc.join("status")).unwrap();
            assert!(leader_status.lines().any(|line| {
                line.strip_prefix("State:")
                    .is_some_and(|state| state.trim_start().starts_with('Z'))
            }));
            assert!(
                !leader_status
                    .lines()
                    .any(|line| line.starts_with("VmSize:"))
            );
            assert!(leader_status.lines().any(|line| {
                line.strip_prefix("FDSize:")
                    .is_some_and(|size| size.trim() == "0")
            }));
            let readiness: serde_json::Value =
                serde_json::from_slice(&fs::read(mailbox.root.join("reader-ready.json")).unwrap())
                    .unwrap();
            let task = Path::new("/proc").join(readiness["task_path"].as_str().unwrap());
            assert!(task.starts_with(&proc));
            if opaque {
                assert_real_procfs_denial(&task);
            } else {
                assert_ne!(fs::read(task.join("maps")).unwrap(), [] as [u8; 0]);
            }
            let inventoried = fs::metadata(&generation).unwrap();
            let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
            let result =
                guard.delete_superseded_generation(&mailbox.primary, &generation, &inventoried);
            assert_success(&process.release());
            if mode == "dead-idle" || opaque {
                // Inspectable idle workers are clear. Opaque workers retain
                // their bytes after the admitted unlink, as the child checks.
                let removed = result.unwrap();
                assert_eq!(removed.logical_bytes, inventoried.len());
                if opaque {
                    assert!(removed.reader_inventory_incomplete);
                    assert_eq!(removed.allocated_bytes, None);
                }
            } else {
                let error = result.expect_err("a dead leader does not release its worker's reader");
                assert_eq!(
                    error.kind(),
                    io::ErrorKind::WouldBlock,
                    "{mode}/{opaque}: {error}"
                );
                assert!(CompletedReclaimDelete::from_io_error(&error).is_none());
                assert_eq!(fs::read(&generation).unwrap(), mailbox.bytes);
                guard
                    .delete_superseded_generation(&mailbox.primary, &generation, &inventoried)
                    .unwrap();
            }
            assert!(!generation.exists());
            drop(guard);
            mailbox.assert_recovery_unchanged();
        }
    }
}

#[test]
fn real_unlink_permission_refusal_preserves_bytes_and_accounting() {
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root("real_unlink_permission_refusal_preserves_bytes_and_accounting") {
        return;
    }
    let mailbox = Mailbox::new();
    let parked = mailbox.root.join("doctor/reclaimable/rotation-permission");
    fs::create_dir_all(&parked).unwrap();
    let generation = parked.join("storage.sqlite3.bak.20000101_000000");
    fs::copy(&mailbox.primary, &generation).unwrap();
    let inventoried = fs::metadata(&generation).unwrap();
    let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
    fs::set_permissions(&parked, fs::Permissions::from_mode(0o500)).unwrap();
    let result =
        guard.delete_superseded_historical_generation(&mailbox.primary, &generation, &inventoried);
    fs::set_permissions(&parked, fs::Permissions::from_mode(0o700)).unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    assert!(CompletedReclaimDelete::from_io_error(&error).is_none());
    assert_eq!(fs::read(&generation).unwrap(), mailbox.bytes);
    let removed = guard
        .delete_superseded_historical_generation(&mailbox.primary, &generation, &inventoried)
        .unwrap();
    assert_eq!(removed.logical_bytes, inventoried.len());
    assert!(!generation.exists());
    drop(guard);
    mailbox.assert_recovery_unchanged();
}

fn cleanup_worker(root: &Path, role: &str) {
    let primary = root.join("storage.sqlite3");
    let first = root.join("storage.sqlite3.bak.20000101_000000");
    let second = root.join("storage.sqlite3.bak.20000102_000000");
    let partial = root.join("storage.sqlite3.bak.20000103_000000");
    let guard = SnapshotRetentionGuard::acquire(&primary).unwrap();
    assert_eq!(
        guard.verified_source_path(),
        Some(snapshot_bak_path(&primary).as_path())
    );
    match role {
        "interrupt" => {
            guard
                .delete_superseded_generation(&primary, &first, &fs::metadata(&first).unwrap())
                .unwrap();
            fs::write(root.join("first-deleted"), b"admission still held").unwrap();
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).unwrap();
            panic!("interrupted cleaner unexpectedly released: {input}");
        }
        "resume" => {
            assert!(!first.exists(), "completed deletion must not be replayed");
            guard
                .delete_superseded_generation(&primary, &second, &fs::metadata(&second).unwrap())
                .unwrap();
            let error = guard
                .delete_superseded_generation(&primary, &partial, &fs::metadata(&partial).unwrap())
                .unwrap_err();
            assert!(
                error.to_string().contains("failed full verification"),
                "{error}"
            );
            assert!(CompletedReclaimDelete::from_io_error(&error).is_none());
            assert_eq!(fs::read(partial).unwrap(), INCOMPLETE);
        }
        _ => panic!("unknown cleanup fixture role: {role}"),
    }
}

#[test]
fn concurrent_cleanup_and_process_restart_preserve_recovery_evidence() {
    if let Some(root) = std::env::var_os(WORKER_ROOT) {
        cleanup_worker(Path::new(&root), &std::env::var(WORKER_ROLE).unwrap());
        return;
    }
    let _serial = reader_fixture_guard();
    if rerun_unprivileged_if_root(
        "concurrent_cleanup_and_process_restart_preserve_recovery_evidence",
    ) {
        return;
    }
    let mailbox = Mailbox::new();
    let first = mailbox.generation(1);
    let second = mailbox.generation(2);
    let (opaque_reader, proc) = reader(&mailbox.root, &first, "fd", true, "retention-read", false);
    assert_real_procfs_denial(&proc);
    let partial = mailbox.root.join("storage.sqlite3.bak.20000103_000000");
    fs::write(&partial, INCOMPLETE).unwrap();
    fs::set_permissions(&partial, fs::Permissions::from_mode(0o600)).unwrap();
    let test = "concurrent_cleanup_and_process_restart_preserve_recovery_evidence";
    let mut cleaner = spawn_test(test, |command| {
        command
            .env(WORKER_ROOT, &mailbox.root)
            .env(WORKER_ROLE, "interrupt");
    });
    cleaner.wait_for(&mailbox.root.join("first-deleted"));
    assert!(!first.exists());
    assert_eq!(fs::read(&second).unwrap(), mailbox.bytes);
    let error = SnapshotRetentionGuard::acquire(&mailbox.primary)
        .err()
        .expect("a second cleaner must not acquire the live election");
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
    assert_eq!(fs::read(&partial).unwrap(), INCOMPLETE);
    let killed = cleaner.kill();
    assert_eq!(killed.status.signal(), Some(9));
    // Killing the cleanup process after unlink cannot revoke an opaque
    // reader's existing descriptor. It still verifies all the original bytes.
    assert_success(&opaque_reader.release());

    // A distinct process must rediscover durable metadata and acquire the
    // released kernel election after SIGKILL; no in-process cache survives.
    let mut resumed = spawn_test(test, |command| {
        command
            .env(WORKER_ROOT, &mailbox.root)
            .env(WORKER_ROLE, "resume");
    });
    let output = resumed.output();
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
    assert!(!first.exists());
    assert!(!second.exists());
    assert_eq!(fs::read(&partial).unwrap(), INCOMPLETE);
    mailbox.assert_recovery_unchanged();
}

const SHARED_TABLE_WORKLOAD: &str = r"
import ctypes, hashlib, json, mmap, os, sys, threading

mode, source, ready, thread_count, fd_count = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), int(sys.argv[5])
libc = ctypes.CDLL(None, use_errno=True)
fds = [os.open('/dev/null', os.O_RDONLY | os.O_CLOEXEC) for _ in range(fd_count)]
pipe_r, pipe_w = os.pipe()
fds.extend([pipe_r, pipe_w])

stop = threading.Event()
private_table = threading.Event()
ready_barrier = threading.Barrier(thread_count)
mapping = None
expected = None
if mode == 'unshared':
    inherited = os.open(source, os.O_RDONLY | os.O_CLOEXEC)
    original = os.fstat(inherited)
    expected = hashlib.sha256(os.pread(inherited, original.st_size, 0)).digest()

def idle_worker():
    ready_barrier.wait()
    stop.wait()

def unshared_reader_worker():
    try:
        assert libc.unshare(0x400) == 0, ctypes.get_errno()
        private_table.set()
        ready_barrier.wait()
        stop.wait()
        assert os.path.samestat(os.fstat(inherited), original)
        assert hashlib.sha256(os.pread(inherited, original.st_size, 0)).digest() == expected
        os.close(inherited)
    except BaseException:
        import traceback
        traceback.print_exc()
        os._exit(1)

if mode == 'mmap':
    with open(source, 'rb') as fh:
        expected = hashlib.sha256(fh.read()).digest()
    fh = os.open(source, os.O_RDONLY | os.O_CLOEXEC)
    ident = os.fstat(fh)
    mapping = mmap.mmap(fh, 0, access=mmap.ACCESS_READ)
    for entry in os.listdir('/proc/thread-self/fd'):
        num = int(entry)
        try:
            st = os.fstat(num)
        except OSError:
            continue
        if (st.st_dev, st.st_ino) == (ident.st_dev, ident.st_ino):
            os.close(num)

threads = []
for idx in range(thread_count - 1):
    target = unshared_reader_worker if (mode == 'unshared' and idx == 0) else idle_worker
    t = threading.Thread(target=target, daemon=True)
    t.start()
    threads.append(t)

if mode == 'unshared':
    assert private_table.wait(10)
    # Close the leader's copy and reuse its number. Only the worker still
    # has the original open file description.
    os.dup2(fds[0], inherited)
    assert not os.path.samestat(os.fstat(inherited), original)
ready_barrier.wait()
assert len(os.listdir('/proc/self/task')) == thread_count
assert len(os.listdir('/proc/self/fd')) >= fd_count
record = {'proc_pid': int(os.readlink('/proc/self')), 'threads': thread_count, 'fds': len(fds)}
with open(ready + '.tmp', 'w', encoding='utf-8') as out:
    json.dump(record, out)
os.replace(ready + '.tmp', ready)
assert sys.stdin.readline().strip() == 'release'
if mapping is not None:
    assert hashlib.sha256(mapping[:]).digest() == expected
    mapping.close()
stop.set()
for t in threads:
    t.join()
for fd in fds:
    try:
        os.close(fd)
    except OSError:
        pass
";

#[test]
fn gh425_large_shared_table_allows_reclamation_and_protects_private_and_mapped_readers() {
    let _serial = reader_fixture_guard();
    let mailbox = Mailbox::new();

    // 1. Large shared-table workload (256 threads x 552 FDs > 131,072) must
    // not exhaust the bounded reader inventory and must allow reclaiming a
    // verified superseded backup generation.
    let reclaimable = mailbox.generation(1);
    let ready = mailbox.root.join("shared-ready.json");
    // ubs:ignore -- Fixed test-only Python workload; arguments passed via argv.
    let mut shared_cmd = Command::new("python3");
    shared_cmd
        .args(["-u", "-c", SHARED_TABLE_WORKLOAD, "shared"])
        .arg(&reclaimable)
        .arg(&ready)
        .args(["256", "550"]);
    let mut shared_proc = TestProcess::spawn(&mut shared_cmd);
    shared_proc.wait_for(&ready);
    let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
    let meta = fs::metadata(&reclaimable).unwrap();
    let deleted = guard
        .delete_superseded_generation(&mailbox.primary, &reclaimable, &meta)
        .expect("256-thread x 550-FD shared-table process must not exhaust reader scan budget");
    assert_eq!(deleted.logical_bytes, meta.len());
    assert!(!reclaimable.exists());
    drop(guard);
    assert_success(&shared_proc.release());

    // 2. A private unshare(CLONE_FILES) worker holding the candidate on a
    // reused FD number inside a multi-threaded process must still refuse
    // reclamation with WouldBlock.
    let unshared_target = mailbox.generation(2);
    let ready_unshared = mailbox.root.join("unshared-ready.json");
    // ubs:ignore -- Fixed test-only Python workload; arguments passed via argv.
    let mut unshared_cmd = Command::new("python3");
    unshared_cmd
        .args(["-u", "-c", SHARED_TABLE_WORKLOAD, "unshared"])
        .arg(&unshared_target)
        .arg(&ready_unshared)
        .args(["64", "550"]);
    let mut unshared_proc = TestProcess::spawn(&mut unshared_cmd);
    unshared_proc.wait_for(&ready_unshared);
    let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
    let meta = fs::metadata(&unshared_target).unwrap();
    let err = guard
        .delete_superseded_generation(&mailbox.primary, &unshared_target, &meta)
        .expect_err("private unshare(CLONE_FILES) worker holding candidate must refuse cleanup");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert!(err.to_string().contains("active file reader"), "{err}");
    assert_eq!(fs::read(&unshared_target).unwrap(), mailbox.bytes);
    drop(guard);
    assert_success(&unshared_proc.release());

    // 3. A descriptorless mapping-only (mmap + close) reader inside a large
    // multi-threaded process must still refuse reclamation with WouldBlock.
    let mmap_target = mailbox.generation(3);
    let ready_mmap = mailbox.root.join("mmap-ready.json");
    // ubs:ignore -- Fixed test-only Python workload; arguments passed via argv.
    let mut mmap_cmd = Command::new("python3");
    mmap_cmd
        .args(["-u", "-c", SHARED_TABLE_WORKLOAD, "mmap"])
        .arg(&mmap_target)
        .arg(&ready_mmap)
        .args(["64", "550"]);
    let mut mmap_proc = TestProcess::spawn(&mut mmap_cmd);
    mmap_proc.wait_for(&ready_mmap);
    let guard = SnapshotRetentionGuard::acquire(&mailbox.primary).unwrap();
    let meta = fs::metadata(&mmap_target).unwrap();
    let err = guard
        .delete_superseded_generation(&mailbox.primary, &mmap_target, &meta)
        .expect_err("mapping-only reader must refuse cleanup");
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    assert!(err.to_string().contains("active memory mapping"), "{err}");
    assert_eq!(fs::read(&mmap_target).unwrap(), mailbox.bytes);
    drop(guard);
    assert_success(&mmap_proc.release());

    mailbox.assert_recovery_unchanged();
}
