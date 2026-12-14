//! Discharge terminal-release WBQ failures only after a fresh complete proof.
//!
//! The ordinary history repair captures tickets before publication. Its
//! source-promotion exclusion remains held while confirmation checks out one
//! reader, then tries a verification-only fence and the existing project locks.
//! No pool checkout or artifact mutation occurs inside that proof window.

use std::sync::atomic::{AtomicBool, Ordering};

use asupersync::Cx;
use fastmcp_core::block_on;
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbConn, DbPool, corruption_circuit_breaker};

use super::{
    PassVerification, ReleaseFailure, ReleaseSource, ReleaseTargets, ReservationArchiveState,
    invalid, outcome, prepare_release_targets, read_source_connection, repair_lock,
    require_writable, validate_source,
};
use crate::ProjectArchive;
use crate::recovery::message_reconcile::database::durability::releases::{self, Tickets};

fn ready(cx: &Cx, stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Acquire) || cx.checkpoint().is_err() {
        return Err("reservation durability proof cancelled".into());
    }
    if corruption_circuit_breaker().is_tripped()
        || mcp_agent_mail_core::global_metrics()
            .system
            .disk_pressure_level
            .load()
            >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
    {
        return Err("reservation durability proof deferred by source or disk health".into());
    }
    Ok(())
}

fn source_ready(pool: &DbPool, config: &Config, source_identity: &str) -> Result<(), String> {
    validate_source(pool, config)?;
    if pool.is_closed() || pool.sqlite_identity_key() != source_identity {
        return Err("reservation durability source changed after selection".into());
    }
    Ok(())
}

/// Catch only source reads and decoding. Failed readers are retired after all
/// archive guards unwind; a panic never becomes an archive proof or payload.
fn read_current(conn: &DbConn, id: i64, second: bool) -> Result<ReleaseSource, ReleaseFailure> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        tests::before_source_read(conn, second)?;
        require_writable(conn)?;
        read_source_connection(conn, id)?
            .ok_or_else(|| "reservation durability proof lacks a live terminal source".into())
    }))
    .unwrap_or_else(|_| {
        Err(ReleaseFailure::source_unavailable(if second {
            "final reservation durability source read panicked"
        } else {
            "initial reservation durability source read panicked"
        }))
    })
}

#[derive(PartialEq, Eq)]
struct ArtifactProof {
    targets: Vec<(String, Vec<u8>)>,
}

/// Read every currently owned target from working files and a fresh Git
/// object cache. The shared preparation also checks project identity, paths,
/// release ownership and the complete surviving mutable revision.
fn verify_artifacts(
    archive: &ProjectArchive,
    source: &ReleaseSource,
    tickets: &Tickets,
) -> crate::Result<ArtifactProof> {
    let repo_root = crate::archive_repo_root_checked(archive)?;
    let mut verification = PassVerification::default();
    let (repo, head) = verification.repository(repo_root)?;
    let tree = head
        .map(|head| repo.find_object(head, None)?.peel_to_tree())
        .transpose()?;
    let prepared = prepare_release_targets(
        archive,
        &repo,
        tree.as_ref(),
        source,
        ReleaseTargets::WithOwnedAliases,
        &mut ReservationArchiveState::default(),
        &mut verification,
    )?;
    if prepared.preserved_alias {
        return Err(invalid(
            "reused reservation alias lacks durability ownership proof; preserved",
        ));
    }
    if prepared.targets.is_empty() {
        return Err(invalid(
            "reservation durability proof lacks its canonical target",
        ));
    }
    let mut targets = Vec::with_capacity(prepared.targets.len());
    for target in prepared.targets {
        let complete = target.committed_matches
            && target.working.as_ref().is_some_and(|working| {
                working.bytes == target.bytes && releases::matches_artifact(&working.value, tickets)
            });
        if !complete {
            return Err(invalid(
                "reservation durability proof requires exact terminal working and Git artifacts",
            ));
        }
        targets.push((target.relative, target.bytes));
    }
    // Other projects may advance HEAD in another process. Only the exact
    // selected paths and bytes belong to this release's durability proof.
    Ok(ArtifactProof { targets })
}

fn verify(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    source_identity: &str,
    original: &ReleaseSource,
    tickets: &Tickets,
    stop: &AtomicBool,
) -> Result<(), String> {
    #[cfg(test)]
    tests::before_confirmation();
    ready(cx, stop)?;
    source_ready(pool, config, source_identity)?;
    // Checkout can wait behind an owner that needs the archive fence. Retain
    // this one reader across both observations; never acquire another inside.
    let conn = outcome(block_on(pool.acquire(cx)))?;
    let mut source_transient = false;
    let result = (|| -> crate::Result<()> {
        let _fence = repair_lock::try_admit(cx)?;
        let archive = crate::open_prepared_reservation_archive(config, &original.project_slug)?;
        repair_lock::with_release_verification_lock(cx, &archive, || {
            ready(cx, stop).map_err(invalid)?;
            source_ready(pool, config, source_identity).map_err(invalid)?;
            let source = read_current(&conn, original.id, false).map_err(|error| {
                source_transient |= error.transient;
                invalid(error.detail)
            })?;
            if &source != original
                || !releases::matches_current(
                    config,
                    &source.project_slug,
                    &source.artifact,
                    tickets,
                )
            {
                return Err(invalid(
                    "failed reservation generation or projection is no longer authoritative",
                ));
            }
            let observed = verify_artifacts(&archive, &source, tickets)?;
            let latest = read_current(&conn, original.id, true).map_err(|error| {
                source_transient |= error.transient;
                invalid(error.detail)
            })?;
            ready(cx, stop).map_err(invalid)?;
            source_ready(pool, config, source_identity).map_err(invalid)?;
            if latest != source
                || !releases::matches_current(
                    config,
                    &latest.project_slug,
                    &latest.artifact,
                    tickets,
                )
                || verify_artifacts(&archive, &latest, tickets)? != observed
            {
                return Err(invalid(
                    "reservation source or archive changed during durability verification",
                ));
            }
            ready(cx, stop).map_err(invalid)?;
            source_ready(pool, config, source_identity).map_err(invalid)?;
            Ok(())
        })
    })();
    if source_transient {
        mcp_agent_mail_db::close_db_conn(
            conn.detach(),
            "failed reservation durability source read",
        );
    }
    result.map_err(|error| error.to_string())
}

/// The caller retains its original source-promotion exclusion. This only
/// confirms WithOwnedAliases history repairs; StableOnly closeout cannot prove
/// that an independently scanned reusable alias has stopped blocking guards.
/// Confirmation never changes successful repair counts or consumes a write
/// slot. Failure postpones the ticket instead of reopening a hot retry lane.
pub(super) fn confirm_repaired(
    cx: &Cx,
    pool: &DbPool,
    config: &Config,
    source_identity: &str,
    original: &ReleaseSource,
    tickets: &Tickets,
    stop: &AtomicBool,
) {
    if tickets.is_empty() {
        return;
    }
    match verify(cx, pool, config, source_identity, original, tickets, stop) {
        Ok(()) => releases::complete(tickets),
        Err(reason) => {
            releases::postpone(tickets);
            tracing::warn!(target: "maintenance", event = "wbq_reservation_durability_repair_deferred",
                reservation_id = original.id, reason = %reason,
                "failed reservation release remains unverified; preserving write refusal");
        }
    }
}

#[cfg(test)]
mod tests;
