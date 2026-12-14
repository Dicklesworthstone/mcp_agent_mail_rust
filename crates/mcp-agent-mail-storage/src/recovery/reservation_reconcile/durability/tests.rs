//! Native WBQ-to-release recovery regressions. Each fixture runs in its own
//! process because the queue and durability ledger are process-global.

use super::super::{
    ReleaseFailure, ReservationReconcileCursor, ReservationReconcileReport, outcome, read_source,
    reconcile_released_reservation, reconcile_reservation_releases, tests::fixture,
};
use asupersync::Cx;
use fastmcp_core::block_on;
use git2::Repository;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbConn, DbPool};
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{ProjectArchive, WbqEnqueueResult, WbqFlushOutcome, WriteOp};

thread_local! {
    static BEFORE_CONFIRMATION: RefCell<Option<Box<dyn FnOnce()>>> = const {
        RefCell::new(None)
    };
    static SOURCE_FAULT: Cell<Option<(bool, bool)>> = const { Cell::new(None) };
    static BEFORE_FINAL_READ: RefCell<Option<Box<dyn FnOnce()>>> = const {
        RefCell::new(None)
    };
}

pub(super) fn before_confirmation() {
    let hook = BEFORE_CONFIRMATION.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) fn before_source_read(conn: &DbConn, second: bool) -> Result<(), ReleaseFailure> {
    if second {
        let hook = BEFORE_FINAL_READ.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
    let fault = SOURCE_FAULT.with(|slot| {
        let (phase, panic) = slot.get()?;
        if phase != second {
            return None;
        }
        slot.set(None);
        Some(panic)
    });
    let Some(panic) = fault else { return Ok(()) };
    // A connection-local marker exposes accidental recycling of a failed
    // reader. The failure itself is a real engine query or a caught unwind.
    conn.execute_raw("PRAGMA query_only = ON")
        .map_err(ReleaseFailure::source_unavailable)?;
    assert!(!panic, "private-release-durability-read-panic");
    conn.query_sync("SELECT * FROM missing_release_durability_probe", &[])
        .map(|_| ())
        .map_err(ReleaseFailure::source_unavailable)
}

fn operation(cx: &Cx, pool: &DbPool, config: &Config, ids: &[i64]) -> WriteOp {
    WriteOp::FileReservation {
        config: config.clone(),
        project_slug: "project".to_string(),
        reservations: ids
            .iter()
            .map(|id| read_source(cx, pool, *id).unwrap().unwrap().artifact)
            .collect(),
    }
}

fn records(op: &WriteOp) -> &[Value] {
    let WriteOp::FileReservation { reservations, .. } = op else {
        panic!("terminal reservation fixture")
    };
    reservations
}

fn stable(config: &Config, value: &Value) -> PathBuf {
    config
        .storage_root
        .join("projects/project/file_reservations")
        .join(
            mcp_agent_mail_core::reservation_artifact::reservation_artifact_filename(
                value["db_generation"].as_str(),
                value["id"].as_i64().unwrap(),
            ),
        )
}

fn alias(config: &Config, value: &Value) -> PathBuf {
    let digest = hex::encode(Sha1::digest(
        value["path_pattern"].as_str().unwrap().as_bytes(),
    ));
    config
        .storage_root
        .join("projects/project/file_reservations")
        .join(format!("{digest}.json"))
}

fn seed_active(config: &Config, op: &WriteOp) -> ProjectArchive {
    let archive = crate::ensure_archive(config, "project").unwrap();
    let mut active = records(op).to_vec();
    for value in &mut active {
        value["released_ts"] = Value::Null;
    }
    crate::write_file_reservation_records(&archive, config, &active).unwrap();
    crate::flush_async_commits();
    archive
}

fn enqueue_failed_release(config: &Config, op: &WriteOp) {
    let archive = crate::ensure_archive(config, "project").unwrap();
    let process = crate::archive_process_lock(&archive).unwrap();
    let owner = process.lock().unwrap();
    crate::wbq_start();
    let before = crate::wbq_stats().unrecoverable_errors;
    assert_eq!(crate::wbq_enqueue(op.clone()), WbqEnqueueResult::Enqueued);
    assert_eq!(
        crate::wbq_flush_status(),
        WbqFlushOutcome::PersistenceFailed
    );
    assert_eq!(
        crate::wbq_stats().unrecoverable_errors,
        before + 1,
        "one failed batch has one queue error but an obligation for every row"
    );
    assert!(crate::durability_degraded());
    drop(owner);
}

fn assert_committed(config: &Config, path: &Path) -> Value {
    let bytes = fs::read(path).unwrap();
    let repo = Repository::open(&config.storage_root).unwrap();
    let tree = repo.head().unwrap().peel_to_tree().unwrap();
    let entry = tree
        .get_path(path.strip_prefix(&config.storage_root).unwrap())
        .unwrap();
    assert_eq!(repo.find_blob(entry.id()).unwrap().content(), bytes);
    serde_json::from_slice(&bytes).unwrap()
}

fn assert_terminal(config: &Config, expected: &Value, owned_alias: bool) {
    let mut paths = vec![stable(config, expected)];
    if owned_alias {
        paths.push(alias(config, expected));
    }
    for path in paths {
        let published = assert_committed(config, &path);
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&published[key], value, "projection field {key}: {path:?}");
        }
    }
}

fn drive(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut ReservationReconcileCursor,
    stop: &AtomicBool,
) -> ReservationReconcileReport {
    cursor
        .reconcile_checkpointed(cx, pool, config, stop)
        .unwrap()
}

#[test]
fn failed_release_batch_clears_refusal_only_after_every_row_is_verified() {
    fixture(|cx, pool, config| {
        let conn = outcome(block_on(pool.acquire(cx))).unwrap();
        for id in 402..406 {
            conn.execute_raw(&format!(
                "INSERT INTO file_reservations(id,project_id,agent_id,path_pattern,\"exclusive\",reason,created_ts,expires_ts,released_ts) \
                 VALUES({id},71,81,'batch/{id}.rs',1,'batch-release',1000000,9000000,5000000)"
            ))
            .unwrap();
        }
        drop(conn);
        let op = operation(cx, pool, config, &[401, 402, 403, 404, 405]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let errors = crate::wbq_stats().unrecoverable_errors;
        let mut cursor = ReservationReconcileCursor::default();
        let stop = AtomicBool::new(false);
        let mut repaired = 0;
        for (pass, expected_repairs) in [2, 2, 1].into_iter().enumerate() {
            let report = drive(cx, pool, config, &mut cursor, &stop);
            assert_eq!(report.repaired, expected_repairs, "{report:?}");
            assert_eq!(report.deferred, 0);
            repaired += report.repaired;
            assert_eq!(
                crate::durability_degraded(),
                pass < 2,
                "partial release recovery cannot forgive unverified batch members"
            );
            let terminal_count = records(&op)
                .iter()
                .filter(|value| {
                    let path = stable(config, value);
                    let current: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                    current["released_ts"].is_string()
                })
                .count();
            assert_eq!(terminal_count, repaired);
        }
        assert_eq!(repaired, 5);
        for value in records(&op) {
            assert_terminal(config, value, true);
        }
        assert_eq!(crate::wbq_stats().unrecoverable_errors, errors);
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn stable_only_closeout_cannot_forgive_an_active_owned_alias() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let captured = outcome(block_on(
            mcp_agent_mail_db::queries::get_reservations_by_ids(cx, pool, &[401]),
        ))
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
        assert!(reconcile_released_reservation(cx, pool, config, &captured, "aabb").unwrap());
        assert_terminal(config, &records(&op)[0], false);
        let active: Value =
            serde_json::from_slice(&fs::read(alias(config, &records(&op)[0])).unwrap()).unwrap();
        assert!(active["released_ts"].is_null());
        assert!(crate::durability_degraded());

        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        assert_terminal(config, &records(&op)[0], true);
        assert!(!crate::durability_degraded());
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn absent_alias_is_proved_absent_without_recreating_a_shared_path() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        let source = read_source(cx, pool, 401).unwrap().unwrap();
        let (path, _) = super::super::tests::seed_artifact(config, &source, "aabb", false);
        let relative = path
            .strip_prefix(&config.storage_root)
            .unwrap()
            .to_str()
            .unwrap();
        crate::commit_paths_with_retry(
            &config.storage_root,
            config,
            "test: canonical only",
            &[relative],
        )
        .unwrap();
        let legacy = alias(config, &records(&op)[0]);
        assert!(!legacy.exists());
        enqueue_failed_release(config, &op);
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        assert_terminal(config, &records(&op)[0], false);
        assert!(!legacy.exists());
        let repo = Repository::open(&config.storage_root).unwrap();
        assert!(
            repo.head()
                .unwrap()
                .peel_to_tree()
                .unwrap()
                .get_path(legacy.strip_prefix(&config.storage_root).unwrap())
                .is_err()
        );
        assert!(!crate::durability_degraded());
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn unproven_reowned_alias_is_preserved_and_cannot_clear_refusal() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let legacy = alias(config, &records(&op)[0]);
        let mut other = records(&op)[0].clone();
        other["id"] = json!(402);
        other["created_ts"] = json!("1970-01-01T00:00:02Z");
        other["released_ts"] = Value::Null;
        let bytes = serde_json::to_vec_pretty(&other).unwrap();
        fs::write(&legacy, &bytes).unwrap();
        let relative = legacy
            .strip_prefix(&config.storage_root)
            .unwrap()
            .to_str()
            .unwrap();
        crate::commit_paths_with_retry(
            &config.storage_root,
            config,
            "test: reowned alias",
            &[relative],
        )
        .unwrap();
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        assert_terminal(config, &records(&op)[0], false);
        assert_eq!(fs::read(&legacy).unwrap(), bytes);
        assert_eq!(assert_committed(config, &legacy), other);
        assert!(crate::durability_degraded());
        assert_eq!(
            crate::wbq_shutdown_status(),
            WbqFlushOutcome::PersistenceFailed
        );
    });
}

#[test]
fn higher_surviving_archive_revision_is_not_forgiven_by_source_projection_alone() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        let archive = seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let mut newer = records(&op)[0].clone();
        newer["revision"] = json!(3);
        newer["exclusive"] = json!(false);
        newer["reason"] = json!("later surviving intent");
        newer["expires_ts"] = json!("1970-01-01T00:00:10Z");
        newer["released_ts"] = Value::Null;
        crate::write_file_reservation_records(&archive, config, &[newer]).unwrap();
        crate::flush_async_commits();
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        let actual = assert_committed(config, &stable(config, &records(&op)[0]));
        assert_eq!(actual["revision"], 3);
        assert_eq!(actual["reason"], "later surviving intent");
        assert_eq!(actual["released_ts"], records(&op)[0]["released_ts"]);
        assert!(crate::durability_degraded());
        assert_eq!(
            crate::wbq_shutdown_status(),
            WbqFlushOutcome::PersistenceFailed
        );
    });
}

#[test]
fn failure_recorded_after_ticket_capture_requires_a_new_complete_proof() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let newer_op = op.clone();
        let newer_config = config.clone();
        BEFORE_CONFIRMATION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                enqueue_failed_release(&newer_config, &newer_op);
            }));
        });
        let mut cursor = ReservationReconcileCursor::default();
        let stop = AtomicBool::new(false);
        let first = drive(cx, pool, config, &mut cursor, &stop);
        assert_eq!(first.repaired, 1);
        assert!(crate::durability_degraded());
        assert_eq!(crate::wbq_stats().unrecoverable_errors, 2);
        assert_terminal(config, &records(&op)[0], true);
        let second = drive(cx, pool, config, &mut cursor, &stop);
        assert_eq!(second.repaired, 0);
        assert!(second.verified_releases > 0);
        assert!(!crate::durability_degraded());
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn unrelated_git_commit_during_confirmation_does_not_strand_a_verified_release() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let peer_root = config.storage_root.clone();
        let committed = Arc::new(AtomicBool::new(false));
        let peer_committed = Arc::clone(&committed);
        BEFORE_FINAL_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                // Model another process publishing unrelated repository work.
                // It shares Git history but not this process's native fence.
                let repo = Repository::open(&peer_root).unwrap();
                let parent = repo.head().unwrap().peel_to_commit().unwrap();
                let parent_tree = parent.tree().unwrap();
                let mut builder = repo.treebuilder(Some(&parent_tree)).unwrap();
                let bytes = b"unrelated peer progress";
                fs::write(peer_root.join("peer-proof.txt"), bytes).unwrap();
                let blob = repo.blob(bytes).unwrap();
                builder.insert("peer-proof.txt", blob, 0o100644).unwrap();
                let tree = repo.find_tree(builder.write().unwrap()).unwrap();
                let sig =
                    git2::Signature::now("Release Proof Test", "release-proof@example.invalid")
                        .unwrap();
                repo.commit(
                    Some("HEAD"),
                    &sig,
                    &sig,
                    "test: unrelated peer publication during release proof",
                    &tree,
                    &[&parent],
                )
                .unwrap();
                peer_committed.store(true, Ordering::Release);
            }));
        });
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        assert!(committed.load(Ordering::Acquire));
        assert_terminal(config, &records(&op)[0], true);
        let repo = Repository::open(&config.storage_root).unwrap();
        assert!(
            repo.head()
                .unwrap()
                .peel_to_tree()
                .unwrap()
                .get_path(Path::new("peer-proof.txt"))
                .is_ok()
        );
        assert!(!crate::durability_degraded());
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn owned_alias_changed_during_confirmation_keeps_the_release_pending() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let alias_path = alias(config, &records(&op)[0]);
        let changed_path = alias_path.clone();
        let changed = Arc::new(AtomicBool::new(false));
        let peer_changed = Arc::clone(&changed);
        BEFORE_FINAL_READ.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut active: Value =
                    serde_json::from_slice(&fs::read(&changed_path).unwrap()).unwrap();
                active["released_ts"] = Value::Null;
                fs::write(&changed_path, serde_json::to_vec_pretty(&active).unwrap()).unwrap();
                peer_changed.store(true, Ordering::Release);
            }));
        });
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert_eq!(report.repaired, 1);
        assert!(changed.load(Ordering::Acquire));
        assert_terminal(config, &records(&op)[0], false);
        let alias_now: Value = serde_json::from_slice(&fs::read(alias_path).unwrap()).unwrap();
        assert!(alias_now["released_ts"].is_null());
        assert!(crate::durability_degraded());
        assert_eq!(
            crate::wbq_shutdown_status(),
            WbqFlushOutcome::PersistenceFailed
        );
    });
}

#[test]
fn cancellation_after_publication_keeps_the_obligation_for_later_verification() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&stop);
        BEFORE_CONFIRMATION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || cancelled.store(true, Ordering::Release)));
        });
        let mut cursor = ReservationReconcileCursor::default();
        let report = drive(cx, pool, config, &mut cursor, &stop);
        assert!(report.interrupted);
        assert!(crate::durability_degraded());
        assert_terminal(config, &records(&op)[0], true);
        stop.store(false, Ordering::Release);
        let report = drive(cx, pool, config, &mut cursor, &stop);
        assert_eq!(report.repaired, 0);
        assert!(report.verified_releases > 0);
        assert!(!crate::durability_degraded());
        assert_eq!(crate::wbq_shutdown_status(), WbqFlushOutcome::Drained);
    });
}

#[test]
fn same_file_generation_change_cannot_borrow_the_old_release_proof() {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        let changed_pool = pool.clone();
        let changed_cx = cx.clone();
        BEFORE_CONFIRMATION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let conn = outcome(block_on(changed_pool.acquire(&changed_cx))).unwrap();
                conn.execute_raw("UPDATE db_identity SET generation_id='ccdd' WHERE singleton=0")
                    .unwrap();
            }));
        });
        let report = reconcile_reservation_releases(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.repaired, 1);
        assert_terminal(config, &records(&op)[0], true);
        assert!(crate::durability_degraded());
        assert_eq!(
            crate::wbq_shutdown_status(),
            WbqFlushOutcome::PersistenceFailed
        );
    });
}

fn exercise_failed_confirmation(second: bool, panic: bool) {
    fixture(|cx, pool, config| {
        let op = operation(cx, pool, config, &[401]);
        seed_active(config, &op);
        enqueue_failed_release(config, &op);
        SOURCE_FAULT.set(Some((second, panic)));
        let report = drive(
            cx,
            pool,
            config,
            &mut ReservationReconcileCursor::default(),
            &AtomicBool::new(false),
        );
        assert!(
            SOURCE_FAULT.get().is_none(),
            "the real confirmation read was reached"
        );
        assert_eq!(report.repaired, 1);
        assert_terminal(config, &records(&op)[0], true);
        assert!(crate::durability_degraded());
        let conn = outcome(block_on(pool.acquire(cx))).unwrap();
        assert_eq!(
            conn.query_sync("PRAGMA query_only", &[]).unwrap()[0]
                .get_as::<i64>(0)
                .unwrap(),
            0,
            "the failed proof reader must not return its connection-local state to the pool"
        );
        drop(conn);
        assert_eq!(
            crate::wbq_shutdown_status(),
            WbqFlushOutcome::PersistenceFailed
        );
    });
}

#[test]
fn first_confirmation_query_failure_retires_the_reader_and_retains_debt() {
    exercise_failed_confirmation(false, false);
}

#[test]
fn final_confirmation_query_failure_retires_the_reader_and_retains_debt() {
    exercise_failed_confirmation(true, false);
}

#[test]
fn final_confirmation_panic_retires_the_reader_and_retains_debt() {
    exercise_failed_confirmation(true, true);
}
