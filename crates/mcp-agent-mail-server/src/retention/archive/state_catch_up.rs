//! Finish committed receipt/contact mutations without another client request.
//!
//! SQLite owns pending payloads and versions. The DB publisher seals recovery
//! files before retiring those versions; this lane supplies only bounded,
//! independently scheduled admission against the configured writable mailbox.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use asupersync::{Cx, Outcome};
use fastmcp_core::block_on;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::recovery_state::{
    PendingStateCursor, PendingStateReport, try_reconcile_pending_state_for_pool,
};
use mcp_agent_mail_db::{DbError, DbPool, corruption_circuit_breaker};

use super::schedule::{MaintenanceTurn, WorkHint};

const RECORDS_PER_BATCH: usize = 32;
const MAX_BATCHES_PER_TURN: usize = 8;

#[derive(Debug, Default)]
pub(super) struct Cursor {
    source_identity: String,
    pending: PendingStateCursor,
}

pub(super) fn enabled(config: &Config) -> bool {
    mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url).is_some()
        && mcp_agent_mail_core::config::process_env_value("AM_RECOVERY_STATE_RECONCILE_ENABLED")
            .as_deref()
            .is_none_or(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
}

pub(super) fn run(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    cursor: &mut Cursor,
    stop: &AtomicBool,
    turn: &MaintenanceTurn,
) -> Result<WorkHint, String> {
    let mut progressed = false;
    for _ in 0..MAX_BATCHES_PER_TURN {
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            return Ok(WorkHint::Interrupted);
        }
        if turn.exhausted(Instant::now()) {
            return Ok(WorkHint::Runnable);
        }
        if mcp_agent_mail_core::global_metrics()
            .system
            .disk_pressure_level
            .load()
            >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
        {
            return Ok(WorkHint::ResourcePaused);
        }
        if corruption_circuit_breaker().is_tripped() {
            return Err(
                "recovery state reconciliation refused: source corruption breaker is open".into(),
            );
        }
        validate_binding(pool, config)?;
        let report = run_batch(cx, pool, cursor, stop, turn)?;
        progressed |= report.published > 0;
        if report.published > 0 {
            // A restarted, quiet server may not have sent a message yet. Wake
            // the ordinary publisher so durable recovery files also reach Git.
            let _ = mcp_agent_mail_storage::get_commit_coalescer();
        }
        if report.attempted > 0 || report.contended {
            tracing::info!(target: "maintenance", event = "recovery_state_reconcile",
                attempted = report.attempted, published = report.published,
                more = report.more,
                contended = report.contended, interrupted = report.interrupted,
                "bounded receipt and contact recovery publication completed");
        }
        if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
            return Ok(WorkHint::Interrupted);
        }
        if report.contended {
            return Ok(WorkHint::Contended { progressed });
        }
        if !report.more {
            return Ok(WorkHint::Idle);
        }
        if report.interrupted || turn.exhausted(Instant::now()) {
            return Ok(WorkHint::Runnable);
        }
    }
    Ok(WorkHint::Runnable)
}

fn validate_binding(pool: &DbPool, config: &Config) -> Result<(), String> {
    let configured =
        mcp_agent_mail_core::disk::sqlite_file_path_from_database_url(&config.database_url)
            .ok_or("recovery state reconciliation requires a file-backed source")?;
    let configured = std::fs::canonicalize(configured).map_err(|error| error.to_string())?;
    let source = std::fs::canonicalize(pool.sqlite_path()).map_err(|error| error.to_string())?;
    if configured != source {
        return Err("recovery state pool is not the configured live database".into());
    }
    let configured_root =
        std::fs::canonicalize(&config.storage_root).map_err(|error| error.to_string())?;
    let source_root =
        std::fs::canonicalize(pool.storage_root()).map_err(|error| error.to_string())?;
    if configured_root != source_root {
        return Err("recovery state pool and archive roots do not match".into());
    }
    Ok(())
}

fn run_batch(
    cx: &Cx,
    pool: &DbPool,
    cursor: &mut Cursor,
    stop: &AtomicBool,
    turn: &MaintenanceTurn,
) -> Result<PendingStateReport, String> {
    let conn = match block_on(pool.acquire(cx)) {
        Outcome::Ok(conn) => conn,
        Outcome::Err(error) => return Err(source_error(&DbError::Sqlite(error.to_string()))),
        Outcome::Cancelled(_) => return Err("recovery state source acquisition cancelled".into()),
        Outcome::Panicked(_) => return Err("recovery state source acquisition panicked".into()),
    };
    // Checkout precedes counted write admission: cold-pool bootstrap can
    // itself require exclusive recovery admission. The DB wrapper rechecks
    // retirement and frozen source/archive authorities after acquiring its
    // nonblocking write lease, and retains it through publication and clearing.
    let identity = pool.sqlite_identity_key();
    if cursor.source_identity != identity {
        *cursor = Cursor {
            source_identity: identity,
            pending: PendingStateCursor::default(),
        };
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Refuse a read-only source before publishing any of its state. Its
        // subsequent conditional DELETE is part of this lane's write contract.
        let rows = conn
            .query_sync("PRAGMA query_only", &[])
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        let row = rows
            .first()
            .ok_or_else(|| DbError::Internal("missing source query_only state".into()))?;
        let query_only = row
            .get_as::<i64>(0)
            .map_err(|error| DbError::Sqlite(error.to_string()))?;
        if query_only != 0 {
            return Err(DbError::Internal(
                "recovery state source is query-only".into(),
            ));
        }
        try_reconcile_pending_state_for_pool(
            pool,
            &*conn,
            &mut cursor.pending,
            RECORDS_PER_BATCH,
            &|| {
                !stop.load(Ordering::Acquire)
                    && cx.checkpoint().is_ok()
                    && !turn.exhausted(Instant::now())
                    && !corruption_circuit_breaker().is_tripped()
            },
        )
    }))
    .unwrap_or_else(|_| {
        Err(DbError::Internal(
            "recovery state publication panicked".into(),
        ))
    });
    if result.is_err() {
        // Never return an uncertain transaction/pager to the one-slot worker
        // pool. Durable SQL debt survives both returned errors and unwinds.
        mcp_agent_mail_db::close_db_conn(conn.detach(), "failed recovery state publication");
    }
    result.map_err(|error| source_error(&error))
}

fn source_error(error: &DbError) -> String {
    corruption_circuit_breaker().observe_error(error);
    format!("recovery state reconciliation failed: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_agent_mail_db::recovery_state::{self, RecoveryRecord};
    use mcp_agent_mail_db::{DbPoolConfig, create_pool};

    struct Fixture {
        cx: Cx,
        pool: DbPool,
        config: Config,
        _temp: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let database_url = mcp_agent_mail_core::disk::sqlite_url_from_path(
            &temp.path().join("pending-state.sqlite3"),
        );
        let storage_root = temp.path().join("archive");
        std::fs::create_dir(&storage_root).unwrap();
        let pool = create_pool(&DbPoolConfig {
            database_url: database_url.clone(),
            storage_root: Some(storage_root.clone()),
            min_connections: 1,
            max_connections: 1,
            ..DbPoolConfig::default()
        })
        .unwrap();
        let cx = Cx::for_testing();
        let conn = block_on(pool.acquire(&cx)).into_result().unwrap();
        conn.execute_raw(
            "INSERT INTO projects(id, slug, human_key, created_at) \
             VALUES(7, 'pending-state', '/work/pending-state', 1); \
             INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) \
             VALUES(17, 7, 'BlueLake', 'test', 'test', 1, 1), \
                   (29, 7, 'RedFox', 'test', 'test', 1, 1); \
             INSERT INTO messages(id, project_id, sender_id, subject, body_md, created_ts) \
             VALUES(41, 7, 17, 'Committed before crash', 'body', 100); \
             INSERT INTO message_recipients(message_id, agent_id, kind) VALUES(41, 29, 'to'); \
             INSERT INTO agent_links(id, a_project_id, a_agent_id, b_project_id, b_agent_id, \
                                     status, reason, created_ts, updated_ts) \
             VALUES(93, 7, 17, 7, 29, 'approved', 'review', 10, 20)",
        )
        .unwrap();
        recovery_state::ensure_checkpoint(&*conn, &storage_root).unwrap();
        // Model a crash after the real SQL commit and before the foreground
        // publisher even invalidated the prior completed archive revision.
        conn.execute_raw(
            "BEGIN IMMEDIATE; \
             UPDATE message_recipients SET read_ts=111, ack_ts=222 WHERE message_id=41; \
             UPDATE agent_links SET status='blocked', reason='changed', updated_ts=30 WHERE id=93; \
             COMMIT",
        )
        .unwrap();
        drop(conn);
        Fixture {
            cx,
            pool,
            config: Config {
                database_url,
                storage_root,
                ..Config::default()
            },
            _temp: temp,
        }
    }

    fn pending(fixture: &Fixture) -> i64 {
        let conn = block_on(fixture.pool.acquire(&fixture.cx))
            .into_result()
            .unwrap();
        conn.query_sync(
            "SELECT (SELECT COUNT(*) FROM recovery_receipt_outbox) \
                  + (SELECT COUNT(*) FROM recovery_contact_outbox) AS n",
            &[],
        )
        .unwrap()[0]
            .get_named("n")
            .unwrap()
    }

    fn drain(fixture: &Fixture, cursor: &mut Cursor) {
        let stop = AtomicBool::new(false);
        for _ in 0..32 {
            let hint = run(
                &fixture.cx,
                &fixture.pool,
                &fixture.config,
                cursor,
                &stop,
                &MaintenanceTurn::new(Instant::now()),
            )
            .unwrap();
            assert!(matches!(hint, WorkHint::Idle | WorkHint::Runnable));
            if pending(fixture) == 0 {
                return;
            }
        }
        panic!("finite committed state did not converge within bounded worker turns");
    }

    #[test]
    fn quiet_worker_archives_committed_receipts_and_contacts_without_client_retry() {
        let fixture = fixture();
        assert!(pending(&fixture) > 0);
        let before = recovery_state::read_revision_witness(&fixture.config.storage_root).unwrap();
        drain(&fixture, &mut Cursor::default());
        let after = recovery_state::read_revision_witness(&fixture.config.storage_root).unwrap();
        assert!(after.is_some());
        assert_ne!(before, after);
        let mut receipt = None;
        let mut contact = None;
        recovery_state::visit_records(&fixture.config.storage_root, |record| {
            match record {
                RecoveryRecord::Receipt(value) if value.message_id == 41 => receipt = Some(value),
                RecoveryRecord::Contact(value) if value.id == 93 => contact = Some(value),
                _ => {}
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
        let receipt = receipt.unwrap();
        assert_eq!((receipt.read_ts, receipt.ack_ts), (Some(111), Some(222)));
        let contact = contact.unwrap();
        assert_eq!(contact.status, "blocked");
        assert_eq!(contact.reason, "changed");
        let conn = block_on(fixture.pool.acquire(&fixture.cx))
            .into_result()
            .unwrap();
        assert_eq!(
            conn.query_sync("SELECT COUNT(*) AS n FROM messages", &[])
                .unwrap()[0]
                .get_named::<i64>("n")
                .unwrap(),
            1,
            "recovery must not redeliver mail"
        );
        assert_eq!(
            conn.query_sync("SELECT last_active_ts FROM agents WHERE id=29", &[])
                .unwrap()[0]
                .get_named::<i64>("last_active_ts")
                .unwrap(),
            1,
            "maintenance must not manufacture recipient activity"
        );
    }

    #[test]
    fn busy_state_lock_and_shutdown_preserve_debt_and_pool_for_later_turn() {
        let fixture = fixture();
        let before = pending(&fixture);
        let witness = recovery_state::read_revision_witness(&fixture.config.storage_root).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(
                fixture
                    .config
                    .storage_root
                    .join("recovery-state/.state.lock"),
            )
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        let mut cursor = Cursor::default();
        let stop = AtomicBool::new(false);
        let hint = run(
            &fixture.cx,
            &fixture.pool,
            &fixture.config,
            &mut cursor,
            &stop,
            &MaintenanceTurn::new(Instant::now()),
        )
        .unwrap();
        assert_eq!(hint, WorkHint::Contended { progressed: false });
        assert_eq!(pending(&fixture), before);
        assert_eq!(
            recovery_state::read_revision_witness(&fixture.config.storage_root).unwrap(),
            witness
        );
        drop(lock);
        stop.store(true, Ordering::Release);
        assert_eq!(
            run(
                &fixture.cx,
                &fixture.pool,
                &fixture.config,
                &mut cursor,
                &stop,
                &MaintenanceTurn::new(Instant::now()),
            )
            .unwrap(),
            WorkHint::Interrupted
        );
        assert_eq!(pending(&fixture), before);
        drain(&fixture, &mut cursor);
        assert_eq!(pending(&fixture), 0);
    }
}
