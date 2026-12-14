//! Bounded admission to the existing archive mutation protocol.
//!
//! Terminal repair already holds a database write-activity lease. Waiting for
//! an archive writer here would retain that lease behind an unrelated stalled
//! publisher. Refuse contention before opening the archive or advancing either
//! mutation epoch. An admitted release can verify an existing archive before
//! opening a mutation window. Promotion transfers the same fence to the ordinary
//! guard, including its persisted epoch edges, depth and unwind cleanup.
//! Maintenance can request a short cancellable opening without holding a
//! connection or database admission. Retained maintenance retries can request
//! another bounded turn after source preparation. Fresh reservation discovery
//! and targeted closeout remain nonblocking.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, TryLockError};
use std::time::{Duration, Instant};

use asupersync::Cx;

use crate::{ArchiveMutationGuard, FenceHolderRecord, FenceLease, Result, StorageError};

const REPAIR_WAIT_BUDGET: Duration = Duration::from_millis(50);
const REPAIR_WAIT_SLICE: Duration = Duration::from_millis(1);

// A release worker must read the live row and obtain a publication reader
// between observing a free fence and trying to acquire it. Keep the ordinary
// writer give-way signal alive for at most one opening across those checkouts.
// A slow database cannot cause subsequent writers to keep yielding.
static TURN_CLOCK: LazyLock<Instant> = LazyLock::new(Instant::now);
static RELEASE_TURN_UNTIL_US: AtomicU64 = AtomicU64::new(0);

impl crate::RepairFenceWaiter {
    pub(crate) fn pending() -> bool {
        if crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) != 0 {
            return true;
        }
        let until = RELEASE_TURN_UNTIL_US.load(Ordering::Acquire);
        until != 0 && crate::instant_elapsed_micros_u64(*TURN_CLOCK) < until
    }
}

/// Advisory only. Never holds a fence, publishes an epoch or grants ownership.
pub(in crate::recovery::reservation_reconcile) struct ReleaseTurn(u64);

impl Drop for ReleaseTurn {
    fn drop(&mut self) {
        // A different mailbox may already have requested a later opening.
        let _ =
            RELEASE_TURN_UNTIL_US.compare_exchange(self.0, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Only the maintenance owner waits, once per previously blocked turn, before
/// entering any per-ID source scope. On timeout the FIFO remains untouched.
pub(in crate::recovery::reservation_reconcile) fn wait_for_release_turn(
    mut cancelled: impl FnMut() -> bool,
) -> Option<ReleaseTurn> {
    let deadline = Instant::now() + REPAIR_WAIT_BUDGET;
    let mut waiting = None;
    while !cancelled() {
        if crate::publication_fence_available_for_repair_turn() {
            if cancelled() {
                return None;
            }
            let until = crate::instant_elapsed_micros_u64(*TURN_CLOCK)
                .saturating_add(crate::duration_as_micros_u64(crate::DIRECT_WAITER_GIVE_WAY));
            RELEASE_TURN_UNTIL_US.fetch_max(until, Ordering::AcqRel);
            return Some(ReleaseTurn(until));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        waiting.get_or_insert_with(crate::RepairFenceWaiter::register);
        std::thread::sleep(remaining.min(REPAIR_WAIT_SLICE));
    }
    None
}

#[cfg(test)]
#[track_caller]
fn try_begin_at(cx: &Cx, path: &Path) -> Result<ArchiveMutationGuard> {
    try_begin_checked(path, || cx.checkpoint().is_err())
}

/// The caller owns exclusion from other publishers, but has no permission to
/// change archive contents until it consumes this admission with `begin`.
pub(in crate::recovery::reservation_reconcile) struct RepairAdmission {
    fence: Option<FenceLease>,
    next_depth: u32,
}

#[track_caller]
pub(in crate::recovery::reservation_reconcile) fn try_admit(cx: &Cx) -> Result<RepairAdmission> {
    try_admit_checked(|| cx.checkpoint().is_err())
}

impl ArchiveMutationGuard {
    /// Share the existing repair admission protocol with other recovery paths.
    /// The predicate can include a worker stop flag as well as its Cx budget.
    /// This is still the native guard, not a parallel fence or epoch protocol.
    #[track_caller]
    pub(crate) fn try_begin_repair(path: &Path, cancelled: impl FnMut() -> bool) -> Result<Self> {
        try_begin_checked(path, cancelled)
    }

    /// Give deferred repair a short, cancellation-aware chance to enter the
    /// native fence. Every attempt remains a try-lock; no project lock, fence
    /// or mutation epoch is held while waiting. Background and direct publishers
    /// observe the waiter and yield their usual bounded admission window.
    #[track_caller]
    pub(crate) fn begin_repair(path: &Path, cancelled: impl FnMut() -> bool) -> Result<Self> {
        admit_retry(cancelled)?.begin(path)
    }
}

#[track_caller]
pub(in crate::recovery::reservation_reconcile) fn admit_retry(
    mut cancelled: impl FnMut() -> bool,
) -> Result<RepairAdmission> {
    let deadline = Instant::now() + REPAIR_WAIT_BUDGET;
    let mut waiting = None;
    loop {
        let contention = match try_admit_checked(&mut cancelled) {
            Err(error @ StorageError::LockContention { .. }) => error,
            result => return result,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(contention);
        }
        waiting.get_or_insert_with(crate::RepairFenceWaiter::register);
        std::thread::sleep(remaining.min(REPAIR_WAIT_SLICE));
    }
}

fn unavailable(reason: &str) -> StorageError {
    StorageError::LockContention {
        message: format!("archive repair publication admission deferred: {reason}"),
    }
}

fn check_cancelled(cancelled: &mut impl FnMut() -> bool) -> Result<()> {
    if cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "archive repair publication admission cancelled",
        )
        .into());
    }
    Ok(())
}

#[track_caller]
fn try_begin_checked(path: &Path, cancelled: impl FnMut() -> bool) -> Result<ArchiveMutationGuard> {
    try_admit_checked(cancelled)?.begin(path)
}

#[track_caller]
fn try_admit_checked(mut cancelled: impl FnMut() -> bool) -> Result<RepairAdmission> {
    check_cancelled(&mut cancelled)?;
    let depth = crate::ARCHIVE_MUTATION_DEPTH
        .try_with(std::cell::Cell::get)
        .map_err(|_| unavailable("mutation tracking is unavailable"))?;
    let next_depth = depth
        .checked_add(1)
        .ok_or_else(|| unavailable("mutation nesting exhausted"))?;
    let fence = if depth == 0 {
        let guard = match crate::ARCHIVE_PUBLICATION_FENCE.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(unavailable("publication fence busy")),
        };
        // Do not trade the publication wait for an unbounded diagnostic wait.
        // On refusal the raw fence guard drops without a mutation window.
        let mut holder = match crate::FENCE_HOLDER.try_lock() {
            Ok(holder) => holder,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(unavailable("holder metadata busy")),
        };
        let thread = std::thread::current();
        *holder = Some(FenceHolderRecord {
            thread: format!(
                "{} ({:?})",
                thread.name().unwrap_or("<unnamed>"),
                thread.id()
            ),
            site: std::panic::Location::caller(),
            since: Instant::now(),
        });
        drop(holder);
        Some(FenceLease { guard: Some(guard) })
    } else {
        None
    };
    // A cancellation racing acquisition must not stamp an epoch or publish.
    // FenceLease performs the ordinary holder-clear-before-unlock cleanup.
    check_cancelled(&mut cancelled)?;
    Ok(RepairAdmission { fence, next_depth })
}

impl RepairAdmission {
    pub(in crate::recovery::reservation_reconcile) fn begin(
        self,
        path: &Path,
    ) -> Result<ArchiveMutationGuard> {
        // Allocate before changing tracking. Nested windows retain the
        // enclosing window's anchor, exactly as the ordinary entrypoint.
        let epoch_anchor = self.fence.is_some().then(|| path.to_path_buf());
        crate::ARCHIVE_MUTATION_DEPTH
            .try_with(|depth| {
                if depth.get().checked_add(1) != Some(self.next_depth) {
                    return Err(unavailable("mutation nesting changed"));
                }
                depth.set(self.next_depth);
                Ok(())
            })
            .map_err(|_| unavailable("mutation tracking disappeared"))??;
        crate::ARCHIVE_MUTATIONS_ACTIVE.fetch_add(1, Ordering::AcqRel);
        crate::ARCHIVE_MUTATION_EPOCH.fetch_add(1, Ordering::AcqRel);
        // Construct before the filesystem work so unwind runs the usual exit.
        let window = ArchiveMutationGuard {
            fence: self.fence,
            epoch_anchor,
        };
        if let Some(anchor) = window.epoch_anchor.as_deref()
            && let Some(git_dir) = crate::resolve_archive_epoch_git_dir(anchor)
        {
            crate::rewrite_archive_epoch_file(&git_dir);
        }
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    // These assertions concern the real process-global fence and counters.
    // Other libtests must not mutate them between observations.
    fn isolated() -> bool {
        const CHILD: &str = "AM_TEST_REPAIR_FENCE_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .output()
            .expect("run isolated archive admission test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated {name} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        true
    }

    fn archive_root() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        crate::ensure_archive(
            &mcp_agent_mail_core::Config {
                storage_root: temp.path().to_path_buf(),
                ..Default::default()
            },
            "fence-repair",
        )
        .unwrap();
        temp
    }

    fn token(root: &Path) -> Vec<u8> {
        std::fs::read(root.join(".git").join(crate::ARCHIVE_EPOCH_FILE_NAME)).unwrap()
    }

    fn tracking() -> (u32, usize, u64) {
        (
            crate::ARCHIVE_MUTATION_DEPTH.with(std::cell::Cell::get),
            crate::archive_mutations_active(),
            crate::archive_mutation_epoch(),
        )
    }

    #[test]
    fn a_busy_publication_fence_preserves_tracking_and_the_owners_evidence() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            crate::with_archive_snapshot_publication_fence(|| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5))
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let held = crate::archive_publication_fence_holder().unwrap();
        let refused = try_begin_at(&Cx::for_testing(), root.path()).err();
        let after = tracking();
        let after_stamp = token(root.path());
        let still_held = crate::archive_publication_fence_holder().unwrap();
        let _ = release_tx.send(());
        let explicitly_released = owner.join().unwrap();
        assert!(
            explicitly_released.is_ok(),
            "repair waited for the owner's cleanup timeout"
        );
        assert!(
            refused
                .unwrap()
                .to_string()
                .contains("publication fence busy")
        );
        assert_eq!(after, before);
        assert_eq!(after_stamp, stamp);
        assert_eq!(still_held.thread, held.thread);
        assert_eq!(still_held.site, held.site);
        let window = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
        assert_eq!(tracking().0, 1, "refusal did not leak a reentrant depth");
        drop(window);
        assert_eq!(tracking().0, 0);
    }

    #[test]
    fn release_verification_excludes_publishers_without_advancing_epochs_until_promotion() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let cx = Cx::for_testing();
        let before = tracking();
        let stamp = token(root.path());
        let verification = try_admit(&cx).unwrap();
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_err());
        assert!(try_admit(&cx).is_err());
        drop(verification);
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);
        assert!(crate::archive_publication_fence_holder().is_none());

        let retry = admit_retry(|| false).unwrap();
        let holder = crate::archive_publication_fence_holder().unwrap();
        assert_eq!(tracking(), before);
        let mutation = retry.begin(root.path()).unwrap();
        assert_eq!(tracking(), (1, 1, before.2 + 1));
        assert_eq!(
            crate::archive_publication_fence_holder().unwrap().site,
            holder.site
        );
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_err());
        let entry = token(root.path());
        assert_ne!(entry, stamp);
        drop(mutation);
        assert_ne!(token(root.path()), entry);
        assert_eq!(tracking(), (0, 0, before.2 + 2));
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok());
    }

    #[test]
    fn release_turn_yields_to_shutdown_and_expires_even_if_checkout_stalls() {
        if isolated() {
            return;
        }
        let before = tracking();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            crate::with_archive_snapshot_publication_fence(|| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5))
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Stop during the wait, after the writer can see the request.
        let mut stopped = false;
        assert!(
            wait_for_release_turn(|| {
                stopped = crate::RepairFenceWaiter::pending();
                stopped
            })
            .is_none()
        );
        assert!(stopped);
        assert!(!crate::RepairFenceWaiter::pending());
        assert_eq!(tracking(), before);

        // A real holder only gives up its fence after seeing a waiter.
        let mut owner = Some(owner);
        let turn = wait_for_release_turn(|| {
            if crate::RepairFenceWaiter::pending()
                && let Some(writer) = owner.take()
            {
                release_tx.send(()).unwrap();
                writer.join().unwrap().unwrap();
            }
            false
        })
        .expect("observe the publisher's opening");
        assert!(owner.is_none());
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(RELEASE_TURN_UNTIL_US.load(Ordering::Acquire), turn.0);
        assert!(crate::publication_fence_available_for_repair_turn());
        assert_eq!(
            tracking(),
            before,
            "a scheduling hint cannot advance epochs"
        );

        // The DB checkout could take much longer than the writer's give-way
        // window. A live turn must not make later writers wait indefinitely.
        std::thread::sleep(crate::DIRECT_WAITER_GIVE_WAY + REPAIR_WAIT_SLICE);
        assert!(!crate::RepairFenceWaiter::pending());
        let newer = wait_for_release_turn(|| false).unwrap();
        drop(turn);
        assert_eq!(RELEASE_TURN_UNTIL_US.load(Ordering::Acquire), newer.0);
        drop(newer);
        assert_eq!(RELEASE_TURN_UNTIL_US.load(Ordering::Acquire), 0);
    }

    #[test]
    fn message_repair_admission_is_bounded_and_cancellation_releases_its_turn() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            crate::with_archive_snapshot_publication_fence(|| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5))
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        let deferred = ArchiveMutationGuard::begin_repair(root.path(), || false);
        let waited = started.elapsed();
        assert!(matches!(deferred, Err(StorageError::LockContention { .. })));
        assert!(waited >= Duration::from_millis(50));
        assert!(waited < Duration::from_secs(1), "{waited:?}");
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        let cancelled = ArchiveMutationGuard::begin_repair(root.path(), || {
            crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) != 0
        });
        assert!(matches!(cancelled, Err(StorageError::Io(ref error))
            if error.kind() == std::io::ErrorKind::Interrupted));
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);
        assert!(crate::archive_publication_fence_holder().is_some());
        release_tx.send(()).unwrap();
        owner.join().unwrap().unwrap();
        drop(ArchiveMutationGuard::begin_repair(root.path(), || false).unwrap());
        assert_eq!(tracking().0, 0);
        assert_eq!(crate::archive_mutations_active(), 0);
    }

    #[test]
    fn back_to_back_publishers_give_a_waiting_message_repair_an_execution_turn() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let writer_root = root.path().to_path_buf();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let mutation = ArchiveMutationGuard::begin_at(&writer_root);
            ready_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "repair never requested admission"
                );
                std::thread::yield_now();
            }
            drop(mutation);
            // This is the WBQ/coalescer's actual native reacquisition path.
            // Its bounded give-way window lets the polling repair enter.
            drop(ArchiveMutationGuard::begin_at(&writer_root));
            finished_tx.send(()).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let repair = ArchiveMutationGuard::begin_repair(root.path(), || false)
            .expect("background reacquisition must admit bounded message repair");
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(tracking().0, 1);
        drop(repair);
        // A repair owns no permanent turn: ordinary publication must complete
        // promptly once that one native mutation window releases.
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        writer.join().unwrap();
        assert_eq!(crate::archive_mutations_active(), 0);
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn back_to_back_direct_publishers_give_a_waiting_repair_an_execution_turn() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let writer_root = root.path().to_path_buf();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let admit = || {
                crate::admit_direct_publication(
                    &writer_root,
                    Instant::now() + Duration::from_secs(1),
                    &mut || false,
                )
                .unwrap()
            };
            let first = admit();
            ready_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "repair never requested admission"
                );
                std::thread::yield_now();
            }
            drop(first);
            // The direct request's actual acquisition path must yield too.
            // Hold its second acquisition until the repair has reported, so
            // barging here cannot accidentally pass after a later release.
            let second = admit();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(second);
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let repair = ArchiveMutationGuard::begin_repair(root.path(), || false);
        let admitted = repair.is_ok();
        drop(repair);
        release_tx.send(()).unwrap();
        writer.join().unwrap();
        assert!(
            admitted,
            "the repair must run before the second direct publication"
        );
        assert_eq!(crate::archive_mutations_active(), 0);
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn direct_publication_cannot_barge_after_a_busy_repair_probe_races_release() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        let (owner_ready_tx, owner_ready_rx) = mpsc::channel();
        let (owner_release_tx, owner_release_rx) = mpsc::channel();
        let (owner_dropped_tx, owner_dropped_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            let fence = FenceLease::acquire();
            owner_ready_tx.send(()).unwrap();
            owner_release_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            drop(fence);
            owner_dropped_tx.send(()).unwrap();
        });
        owner_ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (repair_waiting_tx, repair_waiting_rx) = mpsc::channel();
        let (repair_resume_tx, repair_resume_rx) = mpsc::channel();
        let (repair_finished_tx, repair_finished_rx) = mpsc::channel();
        let repair_root = root.path().to_path_buf();
        let order = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let repair_order = std::sync::Arc::clone(&order);
        let repair = std::thread::spawn(move || {
            let mut paused = false;
            let admitted = ArchiveMutationGuard::begin_repair(&repair_root, || {
                if !paused && crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire) != 0 {
                    paused = true;
                    repair_waiting_tx.send(()).unwrap();
                    repair_resume_rx
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                false
            })
            .expect("the waiting repair must retain its native admission");
            let position = repair_order.fetch_add(1, Ordering::AcqRel);
            drop(admitted);
            repair_finished_tx.send(position).unwrap();
        });
        repair_waiting_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);

        // Release the actual owner only after the direct writer has observed
        // a busy fence. The repair is already waiting but has not retried yet,
        // making the probe-to-acquisition race independent of thread timing.
        crate::DIRECT_PUBLICATION_AFTER_REPAIR_PROBE_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |available| {
                assert!(!available, "the controlled probe must see the owner");
                owner_release_tx.send(()).unwrap();
                owner_dropped_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }));
        });
        let mut resume_repair = Some(repair_resume_tx);
        let mut repaired_at = None;
        let direct = crate::admit_direct_publication(
            root.path(),
            Instant::now() + Duration::from_secs(1),
            &mut || {
                // Once the direct writer follows its normal contention path,
                // let the ready repair execute before its next attempt. A
                // barging acquisition never registers that wait and therefore
                // completes before the repair is allowed to resume.
                if crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire) != 0
                    && let Some(resume) = resume_repair.take()
                {
                    resume.send(()).unwrap();
                    repaired_at = Some(
                        repair_finished_rx
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap(),
                    );
                }
                false
            },
        );
        let published_at = order.fetch_add(1, Ordering::AcqRel);
        let admitted = direct.is_ok();
        drop(direct);
        // Complete both peers even when the incumbent implementation barges;
        // the assertion below must report ordering, not a cleanup timeout.
        if let Some(resume) = resume_repair {
            resume.send(()).unwrap();
            repaired_at = Some(
                repair_finished_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap(),
            );
        }
        owner.join().unwrap();
        repair.join().unwrap();
        assert!(admitted, "ordinary direct publication must still complete");
        assert!(
            repaired_at.unwrap() < published_at,
            "the repair must run before a direct writer racing the owner's release"
        );
        assert_eq!(
            tracking(),
            (0, 0, before.2 + 4),
            "only the repair and direct publication open mutation windows"
        );
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn direct_repair_give_way_is_bounded_cancellable_and_respects_request_deadline() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let waiter = crate::RepairFenceWaiter::register();
        // A repair thread that makes no progress cannot reserve the fence:
        // an ordinary request still obtains the real native guard promptly.
        let started = Instant::now();
        drop(
            crate::admit_direct_publication(
                root.path(),
                started + Duration::from_secs(1),
                &mut || false,
            )
            .unwrap(),
        );
        let elapsed = started.elapsed();
        assert!(elapsed >= crate::DIRECT_WAITER_GIVE_WAY);
        assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");

        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            crate::with_archive_snapshot_publication_fence(|| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let before = tracking();
        let stamp = token(root.path());
        let started = Instant::now();
        let refused = crate::admit_direct_publication(
            root.path(),
            started + Duration::from_millis(1),
            &mut || false,
        );
        assert!(matches!(refused, Err(StorageError::LockContention { .. })));
        assert!(started.elapsed() < Duration::from_millis(250));
        let mut checks = 0;
        let cancelled = crate::admit_direct_publication(
            root.path(),
            Instant::now() + Duration::from_secs(1),
            &mut || {
                checks += 1;
                checks > 1
            },
        );
        assert!(matches!(cancelled, Err(StorageError::Io(ref error))
            if error.kind() == std::io::ErrorKind::Interrupted));
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);
        assert_eq!(crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire), 0);
        drop(waiter);
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
    }

    #[test]
    fn queued_direct_publishers_keep_the_repair_opening_until_the_fence_releases() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let waiter = crate::RepairFenceWaiter::register();
        let owner = FenceLease::acquire();
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..3)
                .map(|_| {
                    let path = root.path();
                    scope.spawn(move || {
                        let guard = crate::admit_direct_publication(
                            path,
                            Instant::now() + Duration::from_secs(5),
                            &mut || false,
                        )
                        .unwrap();
                        let admitted = Instant::now();
                        drop(guard);
                        admitted
                    })
                })
                .collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            while crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire) != writers.len() {
                assert!(
                    Instant::now() < deadline,
                    "direct requests did not begin waiting"
                );
                std::thread::yield_now();
            }
            // A long unrelated hold must not spend all queued requests'
            // one-time repair openings before an actual release is possible.
            std::thread::sleep(crate::DIRECT_WAITER_GIVE_WAY * 2);
            let released = Instant::now();
            drop(owner);
            for writer in writers {
                let waited = writer.join().unwrap().duration_since(released);
                assert!(waited >= crate::DIRECT_WAITER_GIVE_WAY, "{waited:?}");
                assert!(waited < Duration::from_secs(1), "{waited:?}");
            }
        });
        drop(waiter);
        assert_eq!(crate::DIRECT_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(crate::REPAIR_FENCE_WAITERS.load(Ordering::Acquire), 0);
        assert_eq!(crate::archive_mutations_active(), 0);
    }

    #[test]
    fn direct_writer_refuses_busy_fence_without_waiting_for_owner() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let config = mcp_agent_mail_core::Config {
            storage_root: root.path().to_path_buf(),
            ..Default::default()
        };
        // A warm project takes the short-hold path; a cold one's first write
        // keeps the bounded window around the directories it creates (sh27).
        // Warm it before the fence is held: creating a directory takes it.
        let warm = crate::ensure_archive(&config, "fence-repair").unwrap();
        crate::ensure_dir(&warm.root.join("file_reservations")).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        // The owner must outlast both writers' admission budgets, so each
        // refusal comes from a budget, never from the owner timing out.
        let owner_patience = crate::DIRECT_FENCE_ADMISSION_BUDGET * 2 + Duration::from_secs(15);
        let owner = std::thread::spawn(move || {
            crate::with_archive_snapshot_publication_fence(|| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(owner_patience)
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let outcomes = ["fence-repair", "fence-cold"].map(|slug| {
            // A reservation with something to publish: an empty batch needs
            // no fence at all.
            let op = crate::WriteOp::FileReservation {
                project_slug: slug.to_string(),
                config: config.clone(),
                reservations: vec![serde_json::json!({
                    "id": 3,
                    "agent": "GreenCastle",
                    "path_pattern": "src/**",
                    "exclusive": true,
                })],
            };
            let started = Instant::now();
            let outcome = crate::write_op_sync_direct(&op);
            (slug, outcome, started.elapsed())
        });
        let still_held = crate::archive_publication_fence_holder().is_some();

        let _ = release_tx.send(());
        let explicitly_released = owner.join().unwrap();
        assert!(
            explicitly_released.is_ok(),
            "direct writer waited for the owner's cleanup timeout"
        );
        for (slug, outcome, elapsed) in outcomes {
            assert!(
                matches!(
                    outcome,
                    crate::DirectArchiveWrite::Failed(crate::StorageError::LockContention {
                        ref message
                    }) if message.contains("publication fence busy")
                ),
                "{slug}: busy direct writer must fail with publication-fence contention"
            );
            assert!(
                elapsed < crate::DIRECT_FENCE_ADMISSION_BUDGET + Duration::from_secs(2),
                "{slug}: busy direct writer blocked past its admission budget: {elapsed:?}"
            );
        }
        assert!(still_held, "writer returned only after the owner released");
    }

    /// sh27: a direct reservation writer that finds the project's archive lock
    /// busy gives the fence back while it waits, instead of sleeping on it,
    /// and publishes once the project frees within its budget.
    #[test]
    fn direct_reservation_writer_releases_the_fence_while_the_project_is_busy() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let config = mcp_agent_mail_core::Config {
            storage_root: root.path().to_path_buf(),
            ..Default::default()
        };
        let archive = crate::ensure_archive(&config, "fence-repair").unwrap();
        // A warm project: a first write keeps the bounded window around the
        // directories it creates.
        crate::ensure_dir(&archive.root.join("file_reservations")).unwrap();
        let project = crate::archive_process_lock(&archive).unwrap();
        let held = project.lock().unwrap();
        let op = crate::WriteOp::FileReservation {
            project_slug: "fence-repair".to_string(),
            config,
            reservations: vec![serde_json::json!({
                "id": 4,
                "agent": "GreenCastle",
                "path_pattern": "src/**",
                "exclusive": true,
            })],
        };
        let writer = std::thread::spawn(move || crate::write_op_sync_direct(&op));

        std::thread::sleep(Duration::from_millis(50));
        // While the writer waits for the project, asking for the fence gets it
        // at once, and no mutation window opens: the epoch token, rewritten on
        // both edges of every window, stays put.
        let token_before = token(root.path());
        let mut slowest = Duration::ZERO;
        for _ in 0..20 {
            let asked = Instant::now();
            while crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_err() {
                assert!(
                    asked.elapsed() < Duration::from_secs(2),
                    "the fence never came free"
                );
                std::thread::sleep(Duration::from_micros(100));
            }
            slowest = slowest.max(asked.elapsed());
            std::thread::sleep(Duration::from_millis(10));
        }
        let token_after = token(root.path());
        drop(held);
        let result = writer.join().unwrap();

        assert!(
            slowest < Duration::from_millis(50),
            "the writer waiting for the project must not hold the fence: slowest acquisition {slowest:?}"
        );
        assert_eq!(
            token_after, token_before,
            "the writer must wait for the project without opening a mutation window"
        );
        assert!(
            matches!(result, crate::DirectArchiveWrite::Written),
            "{result:?}"
        );
    }

    fn busy_project_does_not_hold_publication(foreign_flock: bool) {
        use fs2::FileExt;
        use std::io::Read;

        let root = archive_root();
        let config = mcp_agent_mail_core::Config {
            storage_root: root.path().to_path_buf(),
            ..Default::default()
        };
        let archive = crate::ensure_archive(&config, "fence-repair").unwrap();
        let other = crate::ensure_archive(&config, "unrelated-writer").unwrap();
        crate::ensure_dir(&other.root.join("file_reservations")).unwrap();
        let process = crate::archive_process_lock(&archive).unwrap();
        let held_process = (!foreign_flock).then(|| process.lock().unwrap());
        let lock_path = archive.root.join(".archive.lock");
        let owner_path = archive.root.join(".archive.lock.owner.json");
        let held_file = foreign_flock.then(|| {
            std::fs::write(&lock_path, b"foreign lock evidence").unwrap();
            std::fs::write(&owner_path, b"foreign owner evidence").unwrap();
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            file.try_lock_exclusive().unwrap();
            file
        });
        let (entered_tx, entered_rx) = mpsc::channel();
        let repair = std::thread::spawn(move || {
            let mutation = try_begin_at(&Cx::for_testing(), &archive.repo_root).unwrap();
            let mut announced = false;
            // A long fixture budget makes waiting distinguishable from
            // immediate refusal without a fragile sub-250ms timing gate.
            // Production still uses its unchanged 250ms overall budget.
            let result = super::super::with_budget(
                &archive,
                super::super::RepairPurpose::ReservationsOnly,
                Duration::from_secs(30),
                || {
                    if !announced {
                        entered_tx.send(()).unwrap();
                        announced = true;
                    }
                    false
                },
                || Ok(()),
            );
            drop(mutation);
            result
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (completed_tx, completed_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let result = crate::write_op_sync_direct(&crate::WriteOp::FileReservation {
                project_slug: "unrelated-writer".to_string(),
                config,
                reservations: vec![serde_json::json!({
                    "id": 41,
                    "agent": "GreenCastle",
                    "path_pattern": "src/**",
                    "exclusive": true,
                })],
            });
            completed_tx.send(result).unwrap();
        });
        let completed_while_owned = completed_rx.recv_timeout(Duration::from_secs(2));
        let owner_preserved = if foreign_flock {
            // Windows denies reads of an exclusively locked range through a
            // second handle, including in this process. Inspect the evidence
            // through its still-locked owner without releasing its authority.
            let mut owner = held_file.as_ref().expect("foreign file owner");
            let mut evidence = Vec::new();
            owner.read_to_end(&mut evidence).unwrap();
            let contender = std::fs::OpenOptions::new()
                .write(true)
                .open(&lock_path)
                .unwrap();
            contender.try_lock_exclusive().is_err()
                && evidence == b"foreign lock evidence"
                && std::fs::read(&owner_path).unwrap() == b"foreign owner evidence"
        } else {
            matches!(process.try_lock(), Err(TryLockError::WouldBlock))
        };
        // Always release the real owner and join both workers before asserting,
        // including on the old implementation's expected timeout failure.
        drop(held_file);
        drop(held_process);
        let result = repair.join().unwrap();
        writer.join().unwrap();
        assert!(
            matches!(
                completed_while_owned,
                Ok(crate::DirectArchiveWrite::Written)
            ),
            "an unrelated request remained behind a repair's project-lock wait: {completed_while_owned:?}"
        );
        assert!(
            matches!(result, Err(StorageError::LockContention { ref message })
            if message.contains("project lock busy")),
            "{result:?}"
        );
        assert!(owner_preserved, "repair changed the held owner's evidence");
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(other.root.join("file_reservations/id-41.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["id"], 41);
        assert_eq!(written["agent"], "GreenCastle");
    }

    #[test]
    fn fenced_repair_yields_a_busy_project_mutex_to_unrelated_publication() {
        if isolated() {
            return;
        }
        busy_project_does_not_hold_publication(false);
    }

    #[test]
    fn fenced_repair_yields_a_busy_project_flock_without_changing_its_owner() {
        if isolated() {
            return;
        }
        busy_project_does_not_hold_publication(true);
    }

    #[test]
    fn fenced_project_admission_rechecks_cancellation_before_publication() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let archive = crate::ensure_archive(
            &mcp_agent_mail_core::Config {
                storage_root: root.path().to_path_buf(),
                ..Default::default()
            },
            "fence-repair",
        )
        .unwrap();
        let mutation = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
        for cancel_at in [1, 4] {
            let mut checks = 0;
            let result: Result<()> = archive.with_repair_lock(
                || {
                    checks += 1;
                    checks == cancel_at
                },
                || panic!("cancelled repair must not publish"),
            );
            assert!(matches!(result, Err(StorageError::Io(ref error))
                if error.kind() == std::io::ErrorKind::Interrupted));
            assert!(
                crate::archive_process_lock(&archive)
                    .unwrap()
                    .try_lock()
                    .is_ok()
            );
            archive.with_repair_lock(|| false, || Ok(())).unwrap();
        }
        drop(mutation);
        assert!(crate::archive_publication_fence_holder().is_none());
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok());
    }

    #[test]
    fn admitted_and_nested_windows_use_the_native_epoch_and_holder_protocol() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        assert_eq!((before.0, before.1), (0, 0));
        let old_stamp = token(root.path());
        let outer = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
        assert_eq!(tracking(), (1, 1, before.2 + 1));
        let entry_stamp = token(root.path());
        assert_ne!(entry_stamp, old_stamp);
        let holder = crate::archive_publication_fence_holder().unwrap();
        assert!(matches!(
            crate::ARCHIVE_PUBLICATION_FENCE.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        let nested = crate::ArchiveMutationGuard::begin_at(root.path());
        assert_eq!(tracking(), (2, 2, before.2 + 2));
        assert_eq!(token(root.path()), entry_stamp);
        let repair_nested = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
        assert_eq!(tracking(), (3, 3, before.2 + 3));
        assert_eq!(
            crate::archive_publication_fence_holder().unwrap().site,
            holder.site
        );
        drop(repair_nested);
        drop(nested);
        assert_eq!(tracking(), (1, 1, before.2 + 5));
        assert_eq!(token(root.path()), entry_stamp);
        drop(outer);
        assert_eq!(tracking(), (0, 0, before.2 + 6));
        assert_ne!(token(root.path()), entry_stamp);
        assert!(crate::archive_publication_fence_holder().is_none());
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok());
    }

    #[test]
    fn cancellation_before_or_after_acquisition_never_opens_a_mutation_window() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        for cancel_at in [1, 2] {
            let mut checks = 0;
            let result = try_begin_checked(root.path(), || {
                checks += 1;
                checks == cancel_at
            });
            assert!(matches!(result, Err(StorageError::Io(ref error))
                if error.kind() == std::io::ErrorKind::Interrupted));
            assert_eq!(tracking(), before);
            assert_eq!(token(root.path()), stamp);
            assert!(crate::archive_publication_fence_holder().is_none());
            assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok());
        }
    }

    #[test]
    fn busy_diagnostic_metadata_defers_without_retaining_the_publication_lock() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        let holder = crate::FENCE_HOLDER.lock().unwrap();
        let refused = try_begin_at(&Cx::for_testing(), root.path()).err().unwrap();
        assert!(refused.to_string().contains("holder metadata busy"));
        assert_eq!(tracking(), before);
        assert_eq!(token(root.path()), stamp);
        assert!(crate::ARCHIVE_PUBLICATION_FENCE.try_lock().is_ok());
        assert!(holder.is_none());
        drop(holder);
        drop(try_begin_at(&Cx::for_testing(), root.path()).unwrap());
    }

    #[test]
    fn unwinding_an_admitted_window_cleans_up_and_allows_poison_recovery() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        assert!(
            std::panic::catch_unwind(|| {
                let _window = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
                panic!("injected admitted repair panic");
            })
            .is_err()
        );
        assert_eq!(tracking(), (before.0, before.1, before.2 + 2));
        assert!(crate::archive_publication_fence_holder().is_none());
        let window = try_begin_at(&Cx::for_testing(), root.path()).unwrap();
        assert_eq!(tracking().0, 1);
        drop(window);
        assert_eq!(tracking().0, 0);
        assert_eq!(tracking().1, 0);
    }

    #[test]
    fn exhausted_depth_refuses_without_changing_any_epoch() {
        if isolated() {
            return;
        }
        let root = archive_root();
        let before = tracking();
        let stamp = token(root.path());
        crate::ARCHIVE_MUTATION_DEPTH.with(|depth| depth.set(u32::MAX));
        let refused = try_begin_at(&Cx::for_testing(), root.path()).err();
        let observed = tracking();
        crate::ARCHIVE_MUTATION_DEPTH.with(|depth| depth.set(before.0));
        assert!(
            refused
                .unwrap()
                .to_string()
                .contains("mutation nesting exhausted")
        );
        assert_eq!(observed, (u32::MAX, before.1, before.2));
        assert_eq!(token(root.path()), stamp);
        assert!(crate::archive_publication_fence_holder().is_none());
    }
}
