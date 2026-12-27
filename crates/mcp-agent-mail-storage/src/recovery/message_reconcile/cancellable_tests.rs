//! Exercise the production bounded entrypoint with real archive ownership.

use super::tests::{entry, fixture};
use super::*;
use std::fs;
use std::sync::{TryLockError, mpsc};
use std::time::Duration;

pub(super) fn isolated() -> bool {
    const CHILD: &str = "AM_TEST_CANCELLABLE_MESSAGE_CHILD";
    let thread = std::thread::current();
    let name = thread.name().expect("named libtest thread");
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .output()
        .expect("run isolated message admission test");
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
        "isolated {name} failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    true
}

fn bundle_paths(
    archive: &ProjectArchive,
    message: &serde_json::Value,
    recipients: &[String],
) -> Vec<PathBuf> {
    let paths = crate::message_paths_for_bundle(archive, message, "BlueLake", recipients)
        .unwrap()
        .0;
    let mut all = vec![paths.canonical, paths.outbox];
    all.extend(paths.inbox);
    all
}

fn assert_committed(archive: &ProjectArchive, paths: &[PathBuf]) {
    let repo = Repository::open(&archive.repo_root).unwrap();
    let tree = repo.head().unwrap().peel_to_tree().unwrap();
    for path in paths {
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, path).unwrap();
        let entry = tree.get_path(Path::new(&relative)).unwrap();
        assert_eq!(entry.kind(), Some(ObjectType::Blob));
        let blob = repo.find_blob(entry.id()).unwrap();
        assert_eq!(blob.content(), fs::read(path).unwrap().as_slice());
    }
}

#[test]
fn bounded_repair_preserves_exact_bundle_metadata_privacy_and_idempotence() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, mut message, recipients) = fixture();
    message["future_metadata"] = serde_json::json!({"keep": [true, "λ"]});
    let first = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(first.files_created, 4);
    assert!(first.git_commit_needed);
    let paths = bundle_paths(&archive, &message, &recipients);
    for (index, path) in paths.iter().enumerate() {
        let (actual, body) = read_surviving_message(path).unwrap().unwrap();
        let expected = if index < 2 {
            message.clone()
        } else {
            crate::redact_message_bcc_for_inbox(&message)
        };
        assert_eq!(actual, expected);
        assert_eq!(body, entry(&message, &recipients).body_md);
    }
    assert_committed(&archive, &paths);
    let repo = Repository::open(&archive.repo_root).unwrap();
    let head = repo.head().unwrap().target();
    assert_eq!(
        reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap(),
        ReconcileResult::default(),
    );
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap(),
        ReconcileResult::default(),
    );
    assert_eq!(repo.head().unwrap().target(), head);
}

#[test]
fn busy_global_fence_defers_before_changing_any_archive_evidence() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let paths = bundle_paths(&archive, &message, &recipients);
    let repo = Repository::open(&archive.repo_root).unwrap();
    let head = repo.head().unwrap().target();
    let token_path = repo.path().join(crate::ARCHIVE_EPOCH_FILE_NAME);
    let token = fs::read(&token_path).unwrap();
    let epoch = crate::archive_mutation_epoch();
    let active = crate::archive_mutations_active();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let owner = std::thread::spawn(move || {
        crate::with_archive_snapshot_publication_fence(|| {
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(20))
        })
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    );
    let held_during_return = crate::archive_publication_fence_holder().is_some();
    let observed = (
        crate::archive_mutation_epoch(),
        crate::archive_mutations_active(),
    );
    let observed_token = fs::read(&token_path).unwrap();
    let observed_head = repo.head().unwrap().target();
    let untouched = paths.iter().all(|path| !path.exists());
    let _ = release_tx.send(());
    assert!(
        owner.join().unwrap().is_ok(),
        "waited for the fence owner's timeout"
    );
    assert!(held_during_return);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("publication fence busy")
    );
    assert_eq!(observed, (epoch, active));
    assert_eq!(observed_token, token);
    assert_eq!(observed_head, head);
    assert!(untouched);
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap()
        .files_created,
        4,
    );
    assert_committed(&archive, &paths);
}

#[test]
fn a_busy_project_does_not_prevent_another_message_bundle_from_recovering() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let other = crate::ensure_archive(&config, "other-project").unwrap();
    let mut other_message = message.clone();
    other_message["project_slug"] = serde_json::json!(other.slug);
    other_message["project"] = serde_json::json!("/test/other-project");
    let paths = bundle_paths(&archive, &message, &recipients);
    let process = crate::archive_process_lock(&archive).unwrap();
    let owner = process.lock().unwrap();
    let refused = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    );
    assert!(
        matches!(refused, Err(StorageError::LockContention { ref message })
        if message.contains("project lock busy"))
    );
    assert!(paths.iter().all(|path| !path.exists()));
    let progressed = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &other,
        &config,
        entry(&other_message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(progressed.files_created, 4);
    assert_committed(&other, &bundle_paths(&other, &other_message, &recipients));
    assert!(matches!(process.try_lock(), Err(TryLockError::WouldBlock)));
    assert!(paths.iter().all(|path| !path.exists()));
    drop(owner);
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap()
        .files_created,
        4,
    );
    assert_committed(&archive, &paths);
}

#[test]
fn a_held_flock_keeps_its_owner_evidence_and_all_message_destinations() {
    if isolated() {
        return;
    }
    use fs2::FileExt;
    use std::io::Read;
    let (_temp, config, archive, message, recipients) = fixture();
    let paths = bundle_paths(&archive, &message, &recipients);
    let lock_path = archive.root.join(".archive.lock");
    let owner_path = archive.root.join(".archive.lock.owner.json");
    fs::write(&lock_path, b"foreign lock evidence").unwrap();
    fs::write(&owner_path, b"foreign owner evidence").unwrap();
    let mut owner = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    owner.try_lock_exclusive().unwrap();
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    );
    assert!(
        matches!(result, Err(StorageError::LockContention { ref message })
        if message.contains("project lock busy"))
    );
    // Read through the still-locked owner: Windows refuses a second handle's
    // access to this exclusively locked range, including in the same process.
    let mut evidence = Vec::new();
    owner.read_to_end(&mut evidence).unwrap();
    assert_eq!(evidence, b"foreign lock evidence");
    assert_eq!(fs::read(&owner_path).unwrap(), b"foreign owner evidence");
    assert!(paths.iter().all(|path| !path.exists()));
    let contender = fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
    assert!(contender.try_lock_exclusive().is_err());
    drop(contender);
    fs2::FileExt::unlock(&owner).unwrap();
    drop(owner);
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap()
        .files_created,
        4,
    );
    assert_committed(&archive, &paths);
}

#[test]
fn stop_refuses_publication_and_nested_admission_retains_its_native_owner() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let cx = Cx::for_testing();
    let stop = AtomicBool::new(true);
    let epoch = crate::archive_mutation_epoch();
    let result = reconcile_message_bundle_cancellable(
        &cx,
        &archive,
        &config,
        entry(&message, &recipients),
        &stop,
    );
    assert!(matches!(result, Err(StorageError::Io(ref error))
        if error.kind() == std::io::ErrorKind::Interrupted));
    assert_eq!(crate::archive_mutation_epoch(), epoch);
    assert!(
        bundle_paths(&archive, &message, &recipients)
            .iter()
            .all(|path| !path.exists())
    );
    stop.store(false, Ordering::Release);
    let outer = crate::ArchiveMutationGuard::begin_at(&archive.repo_root);
    let holder = crate::archive_publication_fence_holder().unwrap();
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &cx,
            &archive,
            &config,
            entry(&message, &recipients),
            &stop,
        )
        .unwrap()
        .files_created,
        4,
    );
    assert_eq!(crate::ARCHIVE_MUTATION_DEPTH.with(std::cell::Cell::get), 1);
    assert_eq!(crate::archive_mutations_active(), 1);
    assert_eq!(
        crate::archive_publication_fence_holder().unwrap().site,
        holder.site
    );
    drop(outer);
    assert_eq!(crate::ARCHIVE_MUTATION_DEPTH.with(std::cell::Cell::get), 0);
    assert_eq!(crate::archive_mutations_active(), 0);
    assert!(crate::archive_publication_fence_holder().is_none());
}

#[test]
fn bounded_admission_does_not_relax_committed_identity_checks() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, mut message, recipients) = fixture();
    reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
    let paths = bundle_paths(&archive, &message, &recipients);
    let original = paths
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect::<Vec<_>>();
    let mut evidence = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let saved = config
            .storage_root
            .join(format!("identity-evidence-{index}.md"));
        fs::rename(path, &saved).unwrap();
        evidence.push(saved);
    }
    let repo = Repository::open(&archive.repo_root).unwrap();
    let head = repo.head().unwrap().target();
    message["reply_to"] = serde_json::json!(9);
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("committed archive artifact")
    );
    assert_eq!(repo.head().unwrap().target(), head);
    assert!(paths.iter().all(|path| !path.exists()));
    for (path, bytes) in evidence.iter().zip(original) {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn attachment_authority_is_required_before_any_cancellable_message_publication() {
    if isolated() {
        return;
    }
    use sha1::{Digest as _, Sha1};
    let (_temp, config, archive, mut message, recipients) = fixture();
    let bytes = b"retain the attachment with the message";
    let relative = "projects/reconcile-project/attachments/files/evidence.bin";
    message["attachments"] = serde_json::json!([{
        "type": "file", "path": relative, "bytes": bytes.len(),
        "sha1": hex::encode(Sha1::digest(bytes)),
    }]);
    let paths = bundle_paths(&archive, &message, &recipients);
    assert!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .is_err()
    );
    assert!(paths.iter().all(|path| !path.exists()));
    let attachment = archive.repo_root.join(relative);
    crate::ensure_parent_dir(&attachment).unwrap();
    fs::write(&attachment, bytes).unwrap();
    assert_eq!(
        reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap()
        .files_created,
        4,
    );
    assert_committed(&archive, &paths);
    assert_committed(&archive, std::slice::from_ref(&attachment));
    assert_eq!(fs::read(attachment).unwrap(), bytes);
}

fn add_raw_attachment(
    archive: &ProjectArchive,
    message: &mut serde_json::Value,
    name: &str,
    bytes: &[u8],
) -> PathBuf {
    use sha1::{Digest as _, Sha1};
    let relative = format!("projects/{}/attachments/files/{name}", archive.slug);
    let path = archive.repo_root.join(&relative);
    crate::ensure_parent_dir(&path).unwrap();
    fs::write(&path, bytes).unwrap();
    message["attachments"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "type": "file", "path": relative, "bytes": bytes.len(),
            "sha1": hex::encode(Sha1::digest(bytes)),
        }));
    path
}

#[test]
fn attachment_preparation_allows_an_unrelated_reservation_writer_to_publish() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, mut message, recipients) = fixture();
    let attachment = add_raw_attachment(&archive, &mut message, "evidence.bin", b"attachment");
    let other = crate::ensure_archive(&config, "attachment-repair-peer").unwrap();
    let op = crate::WriteOp::FileReservation {
        project_slug: other.slug.clone(),
        config: config.clone(),
        reservations: vec![serde_json::json!({
            "id": 1, "agent": "GreenCastle", "path_pattern": "src/**",
            "exclusive": true, "reason": "unrelated reservation",
            "created_ts": "2026-10-01T00:00:00Z", "expires_ts": "2030-10-01T00:00:00Z",
        })],
    };
    let visited = std::sync::Arc::new(AtomicBool::new(false));
    let hook_visited = visited.clone();
    let observer = ObserveScan::new(move |stage| {
        if stage != "attachment read" || hook_visited.swap(true, Ordering::AcqRel) {
            return;
        }
        let op = op.clone();
        let result = std::thread::spawn(move || crate::write_op_sync_direct(&op))
            .join()
            .unwrap();
        assert!(
            matches!(result, crate::DirectArchiveWrite::Written),
            "attachment preparation blocked an unrelated archive writer: {result:?}"
        );
        crate::flush_async_commits();
    });
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    drop(observer);
    assert!(visited.load(Ordering::Acquire));
    assert_eq!(result.files_created, 4);
    assert_committed(&archive, &bundle_paths(&archive, &message, &recipients));
    assert_committed(&archive, std::slice::from_ref(&attachment));
    let reservation: serde_json::Value =
        serde_json::from_slice(&fs::read(other.root.join("file_reservations/id-1.json")).unwrap())
            .unwrap();
    assert_eq!(reservation["agent"], "GreenCastle");
    assert_eq!(reservation["path_pattern"], "src/**");
    assert_scan_locks_released(&archive);
}

#[test]
fn attachment_cancellation_preserves_sources_before_any_publication() {
    if isolated() {
        return;
    }
    for (stage, after) in [
        ("attachment metadata", 1),
        ("attachment read", 2),
        ("attachment prepared", 1),
    ] {
        let (_temp, config, archive, mut message, recipients) = fixture();
        let first = add_raw_attachment(&archive, &mut message, "a.bin", b"first");
        let second = add_raw_attachment(&archive, &mut message, "b.bin", b"second");
        let paths = bundle_paths(&archive, &message, &recipients);
        let repo = Repository::open(&archive.repo_root).unwrap();
        let head = repo.head().unwrap().target();
        let epoch = crate::archive_mutation_epoch();
        let observer = StopOnScan::new(stage, after);
        let error = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &observer.stop,
        )
        .unwrap_err();
        assert_scan_interrupted(&error, stage);
        assert_eq!(observer.visits.load(Ordering::Acquire), after);
        assert_eq!(crate::archive_mutation_epoch(), epoch);
        assert_eq!(repo.head().unwrap().target(), head);
        assert!(paths.iter().all(|path| !path.exists()));
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert_scan_locks_released(&archive);
        drop(observer);
        let result = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.files_created, 4);
        assert_committed(&archive, &paths);
        assert_committed(&archive, &[first, second]);
    }
}

#[test]
fn cancellation_during_locked_attachment_comparison_preserves_the_bundle() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, mut message, recipients) = fixture();
    let bytes = vec![0x5a; ARTIFACT_COMPARE_CHUNK * 2 + 1];
    let path = add_raw_attachment(&archive, &mut message, "large.bin", &bytes);
    let paths = bundle_paths(&archive, &message, &recipients);
    let repo = Repository::open(&archive.repo_root).unwrap();
    let before = repo.head().unwrap().target();
    // All message destinations are absent. The only comparison is the locked
    // recheck of the surviving attachment, after preparation and before writes.
    let observer = StopOnScan::new("artifact comparison", 2);
    let error = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &observer.stop,
    )
    .unwrap_err();
    assert_scan_interrupted(&error, "artifact comparison");
    assert_eq!(repo.head().unwrap().target(), before);
    assert!(paths.iter().all(|path| !path.exists()));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_scan_locks_released(&archive);
    drop(observer);
    reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_committed(&archive, &paths);
    assert_committed(&archive, &[path]);
}

#[test]
fn comparison_rejects_length_changes_after_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("evidence");
    let bytes = vec![0x41; ARTIFACT_COMPARE_CHUNK * 2];
    for length in [ARTIFACT_COMPARE_CHUNK, bytes.len() + 1] {
        fs::write(&path, &bytes).unwrap();
        let evidence = path.clone();
        let mut chunks = 0;
        let _observer = ObserveScan::new(move |stage| {
            if stage == "artifact comparison" {
                chunks += 1;
                if chunks == 2 {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&evidence)
                        .unwrap()
                        .set_len(length as u64)
                        .unwrap();
                }
            }
        });
        let control = RepairControl {
            cx: &Cx::for_testing(),
            stop: &AtomicBool::new(false),
        };
        let error = artifact_missing(&path, &bytes, Some(control)).unwrap_err();
        assert!(matches!(error, StorageError::InvalidPath(_)), "{error}");
        assert_eq!(fs::metadata(&path).unwrap().len(), length as u64);
    }
}

#[test]
fn prepared_attachments_are_rechecked_against_concurrent_disk_and_git_changes() {
    if isolated() {
        return;
    }
    for commit_conflict in [false, true] {
        let (_temp, config, archive, mut message, recipients) = fixture();
        let attachment = add_raw_attachment(&archive, &mut message, "evidence.bin", b"before");
        let evidence = config.storage_root.join("concurrent-attachment.bin");
        let hook_attachment = attachment.clone();
        let hook_evidence = evidence.clone();
        let hook_config = config.clone();
        let repo_root = archive.repo_root.clone();
        let canonical_repo_root = archive.canonical_repo_root.clone();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let expected_head =
            std::sync::Arc::new(std::sync::Mutex::new(repo.head().unwrap().target()));
        let hook_head = expected_head.clone();
        let visited = std::sync::Arc::new(AtomicBool::new(false));
        let hook_visited = visited.clone();
        let observer = ObserveScan::new(move |stage| {
            if stage != "attachment prepared" || hook_visited.swap(true, Ordering::AcqRel) {
                return;
            }
            fs::write(&hook_attachment, b"after!").unwrap();
            if commit_conflict {
                let relative =
                    crate::rel_path_cached(&canonical_repo_root, &hook_attachment).unwrap();
                crate::commit_paths_with_retry(
                    &repo_root,
                    &hook_config,
                    "fixture: concurrent attachment",
                    &[relative.as_str()],
                )
                .unwrap();
                *hook_head.lock().unwrap() = Repository::open(&repo_root)
                    .unwrap()
                    .head()
                    .unwrap()
                    .target();
                fs::rename(&hook_attachment, &hook_evidence).unwrap();
            }
        });
        let result = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        );
        drop(observer);
        assert!(visited.load(Ordering::Acquire));
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("conflicts with authoritative message"),
            "{error}"
        );
        assert_eq!(
            repo.head().unwrap().target(),
            *expected_head.lock().unwrap()
        );
        assert!(
            bundle_paths(&archive, &message, &recipients)
                .iter()
                .all(|path| !path.exists())
        );
        if commit_conflict {
            assert!(!attachment.exists());
            assert_eq!(fs::read(&evidence).unwrap(), b"after!");
        } else {
            assert_eq!(fs::read(&attachment).unwrap(), b"after!");
        }
        assert_scan_locks_released(&archive);
    }
}

/// Cancel at a named real scan boundary on this test thread. The observer never
/// substitutes a directory entry, file read, Git object or publication result.
struct StopOnScan {
    stop: std::sync::Arc<AtomicBool>,
    visits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl StopOnScan {
    fn new(stage: &'static str, after: usize) -> Self {
        assert!(after > 0);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let visits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_stop = stop.clone();
        let hook_visits = visits.clone();
        SCAN_HOOK.with(|slot| {
            assert!(slot.borrow().is_none(), "nested scan observer");
            *slot.borrow_mut() = Some(Box::new(move |observed| {
                if observed == stage && hook_visits.fetch_add(1, Ordering::AcqRel) + 1 >= after {
                    hook_stop.store(true, Ordering::Release);
                }
            }));
        });
        Self { stop, visits }
    }
}

impl Drop for StopOnScan {
    fn drop(&mut self) {
        SCAN_HOOK.with(|slot| {
            drop(slot.borrow_mut().take());
        });
    }
}

pub(super) struct ObserveScan;

impl ObserveScan {
    pub(super) fn new(hook: impl FnMut(&'static str) + 'static) -> Self {
        SCAN_HOOK.with(|slot| {
            assert!(slot.borrow().is_none(), "nested scan observer");
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        Self
    }
}

impl Drop for ObserveScan {
    fn drop(&mut self) {
        SCAN_HOOK.with(|slot| {
            drop(slot.borrow_mut().take());
        });
    }
}

#[test]
fn historical_git_scan_allows_a_direct_reservation_writer_to_publish() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let source = archive.root.join("messages/2025/01/other.md");
    crate::ensure_parent_dir(&source).unwrap();
    fs::write(&source, b"---json\n{\"id\":99}\n---\n\nretained").unwrap();
    let relative = crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
    crate::commit_paths_with_retry(
        &archive.repo_root,
        &config,
        "fixture: immutable history",
        &[relative.as_str()],
    )
    .unwrap();
    let other = crate::ensure_archive(&config, "reservation-peer").unwrap();
    let op = crate::WriteOp::FileReservation {
        project_slug: other.slug.clone(),
        config: config.clone(),
        reservations: vec![serde_json::json!({
            "id": 1, "agent": "GreenCastle", "path_pattern": "src/**",
            "exclusive": true, "reason": "unrelated reservation",
            "created_ts": "2026-10-01T00:00:00Z", "expires_ts": "2030-10-01T00:00:00Z",
        })],
    };
    let visited = std::sync::Arc::new(AtomicBool::new(false));
    let hook_visited = visited.clone();
    let observer = ObserveScan::new(move |stage| {
        if stage != "git blob" || hook_visited.swap(true, Ordering::AcqRel) {
            return;
        }
        let op = op.clone();
        let result = std::thread::spawn(move || crate::write_op_sync_direct(&op))
            .join()
            .unwrap();
        assert!(
            matches!(result, crate::DirectArchiveWrite::Written),
            "{result:?}"
        );
        crate::flush_async_commits();
    });
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    drop(observer);
    assert!(visited.load(Ordering::Acquire));
    assert_eq!(result.files_created, 4);
    assert_committed(&archive, &bundle_paths(&archive, &message, &recipients));
    let reservation: serde_json::Value =
        serde_json::from_slice(&fs::read(other.root.join("file_reservations/id-1.json")).unwrap())
            .unwrap();
    assert_eq!(reservation["agent"], "GreenCastle");
    assert_eq!(reservation["path_pattern"], "src/**");
    assert_scan_locks_released(&archive);
}

#[test]
fn publication_revalidates_history_and_new_staging_after_immutable_preparation() {
    if isolated() {
        return;
    }
    for case in ["committed-conflict", "staged-conflict", "foreign-commit"] {
        let (_temp, config, archive, message, recipients) = fixture();
        let other = crate::ensure_archive(&config, "unrelated-history").unwrap();
        let source = if case == "foreign-commit" {
            other.root.join("messages/2025/01/prior.md")
        } else {
            archive.root.join("messages/2025/01/prior.md")
        };
        let evidence = config.storage_root.join(format!("{case}-evidence.md"));
        let evidence_for_hook = evidence.clone();
        let repo_root = archive.repo_root.clone();
        let canonical_repo_root = archive.canonical_repo_root.clone();
        let hook_config = config.clone();
        let visited = std::sync::Arc::new(AtomicBool::new(false));
        let hook_visited = visited.clone();
        let bytes = b"---json\n{\"id\":42}\n---\n\nretained prior identity";
        let observer = ObserveScan::new(move |stage| {
            if stage != "git scan result" || hook_visited.swap(true, Ordering::AcqRel) {
                return;
            }
            crate::ensure_parent_dir(&source).unwrap();
            fs::write(&source, bytes).unwrap();
            let relative = crate::rel_path_cached(&canonical_repo_root, &source).unwrap();
            if case == "staged-conflict" {
                let repo = Repository::open(&repo_root).unwrap();
                let mut index = repo.index().unwrap();
                index.add_path(Path::new(&relative)).unwrap();
                index.write().unwrap();
            } else {
                crate::commit_paths_with_retry(
                    &repo_root,
                    &hook_config,
                    "fixture: concurrent identity",
                    &[relative.as_str()],
                )
                .unwrap();
            }
            fs::rename(&source, &evidence_for_hook).unwrap();
        });
        let result = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        );
        drop(observer);
        assert!(visited.load(Ordering::Acquire), "{case}");
        let paths = bundle_paths(&archive, &message, &recipients);
        if case == "foreign-commit" {
            assert_eq!(result.unwrap().files_created, 4);
            assert_committed(&archive, &paths);
        } else {
            let error = result.unwrap_err();
            if case == "committed-conflict" {
                assert!(
                    matches!(error, StorageError::LockContention { .. }),
                    "{error}"
                );
            } else {
                assert!(error.to_string().contains("already staged"), "{error}");
            }
            assert!(paths.iter().all(|path| !path.exists()), "{case}");
        }
        assert_eq!(fs::read(evidence).unwrap(), bytes);
        assert_scan_locks_released(&archive);
    }
}

fn assert_scan_interrupted(error: &StorageError, stage: &str) {
    assert!(
        matches!(error, StorageError::Io(error)
            if error.kind() == std::io::ErrorKind::Interrupted),
        "{error}"
    );
    assert!(error.to_string().contains(stage), "{error}");
}

fn assert_scan_locks_released(archive: &ProjectArchive) {
    assert_eq!(crate::ARCHIVE_MUTATION_DEPTH.with(std::cell::Cell::get), 0);
    assert_eq!(crate::archive_mutations_active(), 0);
    assert!(crate::archive_publication_fence_holder().is_none());
    let process = crate::archive_process_lock(archive).unwrap();
    let lock = process.try_lock().expect("scan retained project mutex");
    drop(lock);
    let fence = crate::ArchiveMutationGuard::try_begin_repair(&archive.repo_root, || false)
        .expect("scan retained publication fence");
    drop(fence);
}

#[test]
fn disk_header_cancellation_releases_locks_and_restarts_complete_identity_proof() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let source = archive.root.join("messages/2025/01/unrelated.md");
    crate::ensure_parent_dir(&source).unwrap();
    let bytes = format!(
        "---json\n{{\n{}\"id\": 99\n}}\n---\n\nretained",
        "\n".repeat(32)
    );
    fs::write(&source, &bytes).unwrap();
    let paths = bundle_paths(&archive, &message, &recipients);
    let repo = Repository::open(&archive.repo_root).unwrap();
    let head = repo.head().unwrap().target();
    let observer = StopOnScan::new("disk header", 8);
    let error = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &observer.stop,
    )
    .unwrap_err();
    assert_scan_interrupted(&error, "disk header");
    assert_eq!(observer.visits.load(Ordering::Acquire), 8);
    assert!(paths.iter().all(|path| !path.exists()));
    assert_eq!(repo.head().unwrap().target(), head);
    assert_eq!(fs::read(&source).unwrap(), bytes.as_bytes());
    assert_scan_locks_released(&archive);
    drop(observer);
    let result = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(result.files_created, 4);
    assert_committed(&archive, &paths);
    assert_eq!(fs::read(source).unwrap(), bytes.as_bytes());
}

#[test]
fn cancelled_disk_identity_decode_never_certifies_a_conflicting_id_as_absent() {
    if isolated() {
        return;
    }
    let (_temp, config, archive, message, recipients) = fixture();
    let source = archive.root.join("messages/2025/01/prior.md");
    crate::ensure_parent_dir(&source).unwrap();
    let bytes = b"---json\n{\"id\": 42}\n---\n\nretain prior generation";
    fs::write(&source, bytes).unwrap();
    let paths = bundle_paths(&archive, &message, &recipients);
    let repo = Repository::open(&archive.repo_root).unwrap();
    let head = repo.head().unwrap().target();
    let observer = StopOnScan::new("disk decode", 1);
    let error = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &observer.stop,
    )
    .unwrap_err();
    assert_scan_interrupted(&error, "disk decode");
    assert_eq!(observer.visits.load(Ordering::Acquire), 1);
    assert!(paths.iter().all(|path| !path.exists()));
    assert_scan_locks_released(&archive);
    drop(observer);
    let error = reconcile_message_bundle_cancellable(
        &Cx::for_testing(),
        &archive,
        &config,
        entry(&message, &recipients),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("canonical message id 42"),
        "{error}"
    );
    assert!(paths.iter().all(|path| !path.exists()));
    assert_eq!(repo.head().unwrap().target(), head);
    assert_eq!(fs::read(source).unwrap(), bytes);
}

#[test]
fn cancelled_git_identity_scan_keeps_committed_conflicts_authoritative() {
    if isolated() {
        return;
    }
    for stage in [
        "entry",
        "git header",
        "git blob",
        "git digest",
        "git decode",
        "git result",
    ] {
        let (_temp, config, archive, message, recipients) = fixture();
        let source = archive.root.join("messages/2025/01/prior.md");
        let bytes = b"---json\n{\"id\": 42}\n---\n\nretained Git identity";
        crate::ensure_parent_dir(&source).unwrap();
        fs::write(&source, bytes).unwrap();
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
        crate::commit_paths_with_retry(
            &archive.repo_root,
            &config,
            "fixture: prior identity",
            &[relative.as_str()],
        )
        .unwrap();
        let evidence = config.storage_root.join("prior-git-evidence.md");
        fs::rename(&source, &evidence).unwrap();
        let paths = bundle_paths(&archive, &message, &recipients);
        let repo = Repository::open(&archive.repo_root).unwrap();
        let head = repo.head().unwrap().target();
        let observer = StopOnScan::new(stage, 1);
        let error = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &observer.stop,
        )
        .unwrap_err();
        assert_scan_interrupted(&error, stage);
        assert_eq!(observer.visits.load(Ordering::Acquire), 1, "{stage}");
        assert!(paths.iter().all(|path| !path.exists()), "{stage}");
        assert_scan_locks_released(&archive);
        drop(observer);
        let error = reconcile_message_bundle_cancellable(
            &Cx::for_testing(),
            &archive,
            &config,
            entry(&message, &recipients),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("already committed"), "{error}");
        assert!(paths.iter().all(|path| !path.exists()), "{stage}");
        assert_eq!(repo.head().unwrap().target(), head, "{stage}");
        assert_eq!(fs::read(evidence).unwrap(), bytes);
    }
}

#[test]
fn stopped_scan_consumes_no_entry_or_byte_admission() {
    let cx = Cx::for_testing();
    let stop = AtomicBool::new(true);
    let mut budget = CanonicalScanBudget {
        entries_left: 7,
        bytes_left: 2048,
        control: Some(RepairControl {
            cx: &cx,
            stop: &stop,
        }),
        ..Default::default()
    };
    assert_scan_interrupted(&budget.visit().unwrap_err(), "entry");
    assert_eq!((budget.entries_left, budget.bytes_left), (7, 2048));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("not-created.md");
    assert_scan_interrupted(&budget.read_id(&path).unwrap_err(), "disk open");
    assert!(!path.exists());
    assert_eq!((budget.entries_left, budget.bytes_left), (7, 2048));
}
