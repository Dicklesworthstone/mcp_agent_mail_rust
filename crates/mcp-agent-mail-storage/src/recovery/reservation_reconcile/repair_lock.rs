//! Cooperative, bounded lock admission for replayable archive repair.
//!
//! Use the same process mutex and filesystem lock as ordinary archive writers.
//! A caller already holding the global publication fence must try each lock
//! once, so a busy project cannot stall publication in unrelated projects.
//! Without the fence, spend one short budget across both waits.
//! Contention defers repair; it never authorizes breaking a live lock or
//! publishing without ownership.
//! Filesystem operations, registry access, and the admitted closure are not
//! subject to a hard deadline. Fresh releases use `try_admit` and retained
//! retries request a bounded cooperative turn with `admit_retry`. Both hold
//! the fence through verification and open a mutation window only as needed.

use std::sync::TryLockError;
use std::time::{Duration, Instant};

use asupersync::Cx;

use crate::{FileLock, ProjectArchive, Result, StorageError};

mod fence;
pub(super) use fence::{admit_retry, try_admit, wait_for_release_turn};

const REPAIR_LOCK_BUDGET: Duration = Duration::from_millis(250);
const WAIT_SLICE: Duration = Duration::from_millis(10);

#[derive(Clone, Copy)]
enum RepairPurpose {
    MayWriteMessages,
    ReservationsOnly,
    ReservationVerification,
}

/// The caller holds the publication fence before opening a mutation window.
/// Refuse a project directory that vanished after lookup without recreating it.
pub(super) fn with_release_verification_lock<T>(
    cx: &Cx,
    archive: &ProjectArchive,
    repair: impl FnOnce() -> Result<T>,
) -> Result<T> {
    with_budget(
        archive,
        RepairPurpose::ReservationVerification,
        REPAIR_LOCK_BUDGET,
        || cx.checkpoint().is_err(),
        repair,
    )
}

#[cfg(test)]
pub(super) fn with_repair_lock<T>(
    cx: &Cx,
    archive: &ProjectArchive,
    repair: impl FnOnce() -> Result<T>,
) -> Result<T> {
    archive.with_reservation_repair_lock(|| cx.checkpoint().is_err(), repair)
}

impl ProjectArchive {
    /// Reservation repairs never touch canonical messages. Preserve the
    /// single-writer ID index across both lease and release repair passes.
    pub(in crate::recovery) fn with_reservation_repair_lock<T>(
        &self,
        cancelled: impl FnMut() -> bool,
        repair: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        with_budget(
            self,
            RepairPurpose::ReservationsOnly,
            REPAIR_LOCK_BUDGET,
            cancelled,
            repair,
        )
    }

    /// Recovery-only admission shared with message repair. Callers retain the
    /// native publication fence before entering, so both project lock layers
    /// refuse contention immediately. The ordinary ownership protocol and
    /// cancellation checks still apply to every successful acquisition.
    pub(in crate::recovery) fn with_repair_lock<T>(
        &self,
        cancelled: impl FnMut() -> bool,
        repair: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        with_budget(
            self,
            RepairPurpose::MayWriteMessages,
            REPAIR_LOCK_BUDGET,
            cancelled,
            repair,
        )
    }
}

fn deferred() -> StorageError {
    StorageError::LockTimeout("archive repair lock budget exhausted; repair deferred".to_string())
}

fn contended() -> StorageError {
    StorageError::LockContention {
        message: "archive repair project lock busy; repair deferred".to_string(),
    }
}

fn remaining(
    started: Instant,
    budget: Duration,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Duration> {
    if cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "archive repair lock acquisition cancelled",
        )
        .into());
    }
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(deferred());
    }
    Ok(remaining)
}

fn with_budget<T>(
    archive: &ProjectArchive,
    purpose: RepairPurpose,
    budget: Duration,
    mut cancelled: impl FnMut() -> bool,
    repair: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let started = Instant::now();
    remaining(started, budget, &mut cancelled)?;
    // Verification already owns the global fence at mutation depth zero.
    // Never wait for a project owner that may itself need that fence.
    let verifying = matches!(purpose, RepairPurpose::ReservationVerification);
    let fenced = verifying || crate::ARCHIVE_MUTATION_DEPTH.with(|depth| depth.get() != 0);
    let process_lock = crate::archive_process_lock(archive)?;
    let project_root = crate::archive_project_root_checked(archive)?;
    let _process = loop {
        let left = remaining(started, budget, &mut cancelled)?;
        match process_lock.try_lock() {
            Ok(guard) => break guard,
            Err(TryLockError::Poisoned(error)) => break error.into_inner(),
            Err(TryLockError::WouldBlock) if fenced => return Err(contended()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(left.min(WAIT_SLICE)),
        }
    };
    let mut lock = loop {
        let left = remaining(started, budget, &mut cancelled)?;
        // FileLock's default minimum-attempt floor is intentionally disabled:
        // it must not extend a short recovery budget. Short slices also let
        // caller cancellation interrupt contention on a foreign process lock.
        let candidate = FileLock::new(project_root.join(".archive.lock"))
            .with_timeout(if fenced {
                Duration::ZERO
            } else {
                left.min(WAIT_SLICE)
            })
            .with_max_retries(0);
        let mut candidate = match purpose {
            RepairPurpose::MayWriteMessages => candidate,
            RepairPurpose::ReservationsOnly | RepairPurpose::ReservationVerification => {
                candidate.without_message_tree_mutation()
            }
        };
        // Directory preparation could recursively acquire the publication
        // fence before the verification admission has been promoted.
        let acquired = if verifying {
            candidate.acquire_existing_parent()
        } else {
            candidate.acquire()
        };
        match acquired {
            Ok(()) => break candidate,
            Err(StorageError::LockTimeout(_)) if fenced => return Err(contended()),
            Err(StorageError::LockTimeout(_)) => {}
            Err(error) => return Err(error),
        }
    };
    // A late acquisition or cancellation never authorizes a repair. Dropping
    // the owned FileLock releases it on this path as well as during unwinding.
    remaining(started, budget, &mut cancelled)?;
    mcp_agent_mail_core::global_metrics()
        .storage
        .archive_lock_wait_us
        .record(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
    let result = repair();
    lock.release()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    fn archive(root: &std::path::Path) -> ProjectArchive {
        crate::ensure_archive(
            &mcp_agent_mail_core::Config {
                storage_root: root.to_path_buf(),
                ..Default::default()
            },
            "repair-lock",
        )
        .unwrap()
    }

    // The fast index requires Unix change-time stamps.
    #[cfg(unix)]
    #[test]
    fn reservation_repair_preserves_message_index_but_general_repair_forces_a_walk() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let config = mcp_agent_mail_core::Config {
            storage_root: temp.path().to_path_buf(),
            ..Default::default()
        };
        let publish = |subject: &str| {
            crate::write_message_bundle(
                &archive,
                &config,
                &serde_json::json!({
                    "id": 42,
                    "subject": subject,
                    "created_ts": "2026-01-15T10:00:00Z",
                    "project": archive.slug,
                }),
                "body",
                "SenderAgent",
                &["RecipientAgent".to_string()],
                &[],
                None,
            )
        };
        publish("Original").unwrap();
        // Keep unrelated publishers from forcing a revalidation between
        // preparation and the collision check. Both paths must refuse ID 42.
        let _mutation = crate::ArchiveMutationGuard::begin_at(&archive.repo_root);
        let collision_walks = || {
            crate::reset_canonical_id_check_fs_counts();
            let error = publish("Different path").unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("canonical message id 42 already exists")
            );
            crate::canonical_id_check_fs_counts().0
        };
        with_release_verification_lock(&Cx::for_testing(), &archive, || Ok(())).unwrap();
        assert_eq!(collision_walks(), 0);
        archive
            .with_reservation_repair_lock(|| false, || Ok(()))
            .unwrap();
        assert_eq!(collision_walks(), 0);
        archive.with_repair_lock(|| false, || Ok(())).unwrap();
        assert!(collision_walks() > 0);
    }

    #[test]
    fn release_verification_never_recreates_a_missing_project() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        std::fs::rename(&archive.root, archive.root.with_file_name("moved")).unwrap();
        let result = with_release_verification_lock(&Cx::for_testing(), &archive, || Ok(()));
        assert!(matches!(result, Err(StorageError::Io(ref error))
            if error.kind() == std::io::ErrorKind::NotFound));
        assert!(!archive.root.exists());
    }

    #[test]
    fn an_in_process_owner_defers_repair_without_releasing_the_owner() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let lock = crate::archive_process_lock(&archive).unwrap();
        let held = lock.lock().unwrap();
        let called = AtomicBool::new(false);
        let started = Instant::now();
        let result = with_budget(
            &archive,
            RepairPurpose::ReservationsOnly,
            Duration::from_millis(20),
            || false,
            || {
                called.store(true, Ordering::Release);
                Ok(())
            },
        );
        assert!(matches!(result, Err(StorageError::LockTimeout(_))));
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert!(!called.load(Ordering::Acquire));
        let result = with_release_verification_lock(&Cx::for_testing(), &archive, || Ok(()));
        assert!(matches!(result, Err(StorageError::LockContention { .. })));
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        assert_eq!(
            with_repair_lock(&Cx::for_testing(), &archive, || Ok(42)).unwrap(),
            42
        );
    }

    #[test]
    fn a_foreign_flock_defers_without_changing_its_file_or_metadata() {
        use fs2::FileExt;
        use std::io::Read;
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let path = archive.root.join(".archive.lock");
        let metadata = archive.root.join(".archive.lock.owner.json");
        std::fs::write(&path, b"held lock evidence").unwrap();
        std::fs::write(&metadata, b"operator evidence").unwrap();
        let mut held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        held.try_lock_exclusive().unwrap();
        let result: Result<()> = with_budget(
            &archive,
            RepairPurpose::ReservationsOnly,
            Duration::from_millis(20),
            || false,
            || panic!("contended flock must not invoke repair"),
        );
        assert!(matches!(result, Err(StorageError::LockTimeout(_))));
        let result = with_release_verification_lock(&Cx::for_testing(), &archive, || Ok(()));
        assert!(matches!(result, Err(StorageError::LockContention { .. })));
        // Keep the exclusive owner alive while checking its bytes. Windows
        // refuses a read of this range through any second file handle.
        let mut evidence = Vec::new();
        held.read_to_end(&mut evidence).unwrap();
        assert_eq!(evidence, b"held lock evidence");
        assert_eq!(std::fs::read(&metadata).unwrap(), b"operator evidence");
        let contender = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(contender.try_lock_exclusive().is_err());
        fs2::FileExt::unlock(&held).unwrap();
        assert!(with_repair_lock(&Cx::for_testing(), &archive, || Ok(())).is_ok());
    }

    #[test]
    fn cancellation_interrupts_process_lock_contention_before_its_long_budget() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let lock = crate::archive_process_lock(&archive).unwrap();
        let held = lock.lock().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&cancelled);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = with_budget(
                &archive,
                RepairPurpose::ReservationsOnly,
                Duration::from_secs(30),
                || {
                    let _ = entered_tx.send(());
                    observed.load(Ordering::Acquire)
                },
                || Ok(()),
            );
            let _ = done_tx.send(matches!(result, Err(StorageError::Io(ref error))
                if error.kind() == std::io::ErrorKind::Interrupted));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancelled.store(true, Ordering::Release);
        let interrupted_while_held = done_rx.recv_timeout(Duration::from_secs(5));
        drop(held);
        worker.join().unwrap();
        assert!(interrupted_while_held.unwrap());
    }

    #[test]
    fn cancellation_after_acquisition_prevents_publication_and_releases_both_locks() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let mut checks = 0;
        let result = with_budget(
            &archive,
            RepairPurpose::ReservationsOnly,
            Duration::from_secs(5),
            || {
                checks += 1;
                checks == 4
            },
            || Ok("must not run"),
        );
        assert!(matches!(result, Err(StorageError::Io(ref error))
            if error.kind() == std::io::ErrorKind::Interrupted));
        assert!(with_repair_lock(&Cx::for_testing(), &archive, || Ok(())).is_ok());
    }

    #[test]
    fn repair_error_and_panic_release_both_locks() {
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let result: Result<()> = with_repair_lock(&Cx::for_testing(), &archive, || {
            Err(StorageError::InvalidPath("injected repair error".into()))
        });
        assert!(matches!(result, Err(StorageError::InvalidPath(_))));
        assert!(
            std::panic::catch_unwind(|| {
                let _: Result<()> = with_repair_lock(&Cx::for_testing(), &archive, || {
                    panic!("injected repair panic");
                });
            })
            .is_err()
        );
        assert!(with_repair_lock(&Cx::for_testing(), &archive, || Ok(())).is_ok());
    }

    #[test]
    fn admission_holds_both_existing_locks_and_zero_budget_never_calls_repair() {
        use fs2::FileExt;
        let temp = tempfile::tempdir().unwrap();
        let archive = archive(temp.path());
        let process = crate::archive_process_lock(&archive).unwrap();
        let path = archive.root.join(".archive.lock");
        let zero: Result<()> = with_budget(
            &archive,
            RepairPurpose::ReservationsOnly,
            Duration::ZERO,
            || false,
            || {
                panic!("an exhausted budget cannot publish");
            },
        );
        assert!(matches!(zero, Err(StorageError::LockTimeout(_))));
        assert!(!path.exists());
        with_repair_lock(&Cx::for_testing(), &archive, || {
            assert!(matches!(process.try_lock(), Err(TryLockError::WouldBlock)));
            let contender = std::fs::OpenOptions::new().write(true).open(&path)?;
            assert!(contender.try_lock_exclusive().is_err());
            Ok(())
        })
        .unwrap();
        assert!(process.try_lock().is_ok());
    }
}
