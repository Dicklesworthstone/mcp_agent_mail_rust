//! Track failed terminal reservation publications without retaining a replay.
//!
//! Modern release records carry their own database generation. Every failed row
//! is an independent obligation, bound to its complete normalized projection and
//! the exact mailbox scope. Active, legacy, incomplete and extended failed
//! payloads remain unknown failures requiring explicit operator review.
//!
//! The release reconciler owns the proof: a live writable source, the exact
//! canonical working/Git target and every surviving owned alias must agree.
//! These helpers neither publish artifacts nor authorize a lease from a ticket.

use std::path::Path;
use std::time::Instant;

use mcp_agent_mail_core::Config;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{Fingerprint, Scope, Ticket, Witness, WitnessKind, ledger};

const MAX_RELEASE_BYTES: usize = 128 * 1024;
const MAX_READY_RELEASES: usize = 8;
const RELEASE_FIELDS: [&str; 11] = [
    "id",
    "project",
    "agent",
    "path_pattern",
    "exclusive",
    "reason",
    "created_ts",
    "expires_ts",
    "released_ts",
    "revision",
    "db_generation",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    generation: String,
}

struct Projection<'a> {
    id: i64,
    generation: &'a str,
    digest: [u8; 32],
}

/// Failed input must be the complete production projection. An unknown field
/// can carry another persistence obligation; repairing known fields cannot
/// forgive its loss. Surviving archive extensions are handled separately below.
fn supported_projection(value: &Value) -> Option<Projection<'_>> {
    let fields = value.as_object()?;
    if fields.len() != RELEASE_FIELDS.len()
        || fields
            .keys()
            .any(|key| !RELEASE_FIELDS.contains(&key.as_str()))
    {
        return None;
    }
    projection(value)
}

/// The canonical fields have the same meaning in the failed operation, current
/// source and verified archive. Normalize only what the actual reservation
/// writer/readers normalize; bind every immutable and mutable field, including
/// the terminal timestamp and revision. Extra archived notes remain preserved.
fn projection(value: &Value) -> Option<Projection<'_>> {
    value.as_object()?;
    let mut bounded = Fingerprint {
        hash: Sha256::new(),
        remaining: MAX_RELEASE_BYTES,
    };
    bounded.json(value, 0)?;

    let id = value.get("id")?.as_i64().filter(|id| *id > 0)?;
    let generation = value.get("db_generation")?.as_str()?;
    if generation.is_empty()
        || generation.len() > 128
        || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let project = value.get("project")?.as_str()?;
    if !Path::new(project).is_absolute() {
        return None;
    }
    let agent = value.get("agent")?.as_str()?;
    if crate::validate_archive_component("agent name", agent).ok()? != agent {
        return None;
    }
    let pattern = value.get("path_pattern")?.as_str()?.trim();
    if pattern.is_empty() {
        return None;
    }
    let exclusive = value.get("exclusive")?.as_bool()?;
    let reason = value.get("reason")?.as_str()?;
    let revision = value
        .get("revision")?
        .as_i64()
        .filter(|revision| *revision >= 0)?;
    let created = crate::archive_publication_timestamp(value.get("created_ts")?)?;
    let expires = crate::archive_publication_timestamp(value.get("expires_ts")?)?;
    let released = crate::archive_publication_timestamp(value.get("released_ts")?)?;
    if released <= 0
        || [created, expires, released]
            .into_iter()
            .any(|timestamp| chrono::DateTime::from_timestamp_micros(timestamp).is_none())
    {
        return None;
    }

    let mut identity = Fingerprint {
        hash: Sha256::new(),
        remaining: MAX_RELEASE_BYTES,
    };
    identity.feed(b"agent-mail-wbq-terminal-reservation-v1")?;
    identity.feed(&id.to_le_bytes())?;
    identity.text(generation)?;
    identity.text(project)?;
    identity.text(agent)?;
    identity.text(pattern)?;
    identity.feed(&[u8::from(exclusive)])?;
    identity.text(reason)?;
    for integer in [revision, created, expires, released] {
        identity.feed(&integer.to_le_bytes())?;
    }
    Some(Projection {
        id,
        generation,
        digest: identity.hash.finalize().into(),
    })
}

pub(super) fn witness(config: &Config, project: &str, value: &Value) -> Option<Witness> {
    if project.len() > 1024
        || crate::validate_archive_component("project slug", project).ok()? != project
    {
        return None;
    }
    let projected = supported_projection(value)?;
    Some(Witness {
        kind: WitnessKind::ReservationRelease(Binding {
            generation: projected.generation.to_owned(),
        }),
        scope: Scope::capture(config)?,
        project: project.to_owned(),
        id: projected.id,
        digest: projected.digest,
    })
}

fn matches_projection(witness: &Witness, projected: &Projection<'_>) -> bool {
    let WitnessKind::ReservationRelease(binding) = &witness.kind else {
        return false;
    };
    binding.generation == projected.generation
        && witness.id == projected.id
        && witness.digest == projected.digest
}

fn matches(witness: &Witness, scope: &Scope, project: &str, projected: &Projection<'_>) -> bool {
    witness.scope == *scope && witness.project == project && matches_projection(witness, projected)
}

/// Immutable sequence snapshots captured before this release's proof begins.
pub(crate) struct Tickets(Vec<Ticket>);

impl Tickets {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) fn tickets_for(config: &Config, project: &str, source: &Value) -> Tickets {
    let capture = || {
        let projected = supported_projection(source)?;
        let scope = Scope::capture(config)?;
        Some(
            ledger()
                .entries
                .iter()
                .filter(|entry| matches(&entry.witness, &scope, project, &projected))
                .cloned()
                .collect(),
        )
    };
    if !crate::durability_degraded() || super::disk_is_critical() {
        return Tickets(Vec::new());
    }
    Tickets(capture().unwrap_or_default())
}

/// The caller obtains this projection, including its generation, from the real
/// writable source. An archive sidecar or a retained failed payload is not that
/// authority, even if its numeric reservation ID still exists.
pub(crate) fn matches_current(
    config: &Config,
    project: &str,
    source: &Value,
    tickets: &Tickets,
) -> bool {
    let Some(projected) = supported_projection(source) else {
        return false;
    };
    let Some(scope) = Scope::capture(config) else {
        return false;
    };
    !tickets.is_empty()
        && tickets
            .0
            .iter()
            .all(|ticket| matches(&ticket.witness, &scope, project, &projected))
}

/// Compare the actual verified target, not merely the source used to prepare
/// it. Publication preserves a higher surviving archive revision; that target
/// cannot discharge an obligation for a different complete release projection.
pub(crate) fn matches_artifact(value: &Value, tickets: &Tickets) -> bool {
    let Some(projected) = projection(value) else {
        return false;
    };
    !tickets.is_empty()
        && tickets
            .0
            .iter()
            .all(|ticket| matches_projection(&ticket.witness, &projected))
}

/// Called only after the release reconciler has proved the current source and
/// canonical/owned-alias coverage under its normal publication exclusion.
/// A newer failure replaces its sequence and cannot be cleared by this proof.
pub(crate) fn complete(tickets: &Tickets) {
    for ticket in &tickets.0 {
        super::complete(ticket);
    }
}

pub(crate) fn postpone(tickets: &Tickets) {
    let now = Instant::now();
    let mut state = ledger();
    for ticket in &tickets.0 {
        state.postpone(ticket, now);
    }
}

/// Seed the existing bounded release retry lane. The callback only mutates its
/// cursor and refuses already queued or capacity-blocked IDs. Those refusals
/// never reset a retry's backoff or consume this admission limit. When the pass
/// has a live generation binding, older generations are excluded before the
/// limit. An unbound hint still grants no authority to publish or clear debt.
pub(crate) fn seed_retries(
    config: &Config,
    live_generation: Option<&str>,
    mut admit: impl FnMut(i64) -> bool,
) {
    if !crate::durability_degraded() || super::disk_is_critical() {
        return;
    }
    let Some(scope) = Scope::capture(config) else {
        return;
    };
    let now = Instant::now();
    let mut state = ledger();
    let mut admitted = Vec::with_capacity(MAX_READY_RELEASES);
    for entry in &state.entries {
        if admitted.len() == MAX_READY_RELEASES {
            break;
        }
        let WitnessKind::ReservationRelease(binding) = &entry.witness.kind else {
            continue;
        };
        if entry.witness.scope != scope
            || live_generation.is_some_and(|generation| binding.generation != generation)
            || entry.ready_at > now
            || admitted
                .iter()
                .any(|prior: &Ticket| prior.witness.id == entry.witness.id)
            || !admit(entry.witness.id)
        {
            continue;
        }
        admitted.push(entry.clone());
    }
    // Different failed projections of one row remain separate obligations,
    // but they share one retry operation. Cool every existing projection of
    // an admitted row so an older revision cannot immediately reinject it
    // after a successful repair forgets that ID from the retry queue.
    for entry in &mut state.entries {
        if matches!(&entry.witness.kind, WitnessKind::ReservationRelease(_))
            && entry.witness.scope == scope
            && admitted
                .iter()
                .any(|ticket| ticket.witness.id == entry.witness.id)
        {
            entry.ready_at = now + super::RETRY_DELAY;
        }
    }
    for ticket in admitted {
        state.postpone(&ticket, now);
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::retention_fixture;
    use super::super::{MAX_FAILURES, clear_by_operator, ledger, record_failures};
    use super::*;
    use crate::WriteOp;
    use serde_json::json;

    fn terminal(id: i64) -> Value {
        json!({
            "id": id,
            "project": std::env::temp_dir().join("release-proof-project").to_string_lossy(),
            "agent": "GreenCastle",
            "path_pattern": "src/**",
            "exclusive": true,
            "reason": "completed work",
            "created_ts": "1970-01-01T00:00:01Z",
            "expires_ts": "1970-01-01T00:00:09Z",
            "released_ts": "1970-01-01T00:00:05Z",
            "revision": 1,
            "db_generation": "aabb",
        })
    }

    fn operation(config: &Config, reservations: Vec<Value>) -> WriteOp {
        WriteOp::FileReservation {
            config: config.clone(),
            project_slug: "project".into(),
            reservations,
        }
    }

    #[test]
    fn release_projection_normalizes_writer_paths_and_timestamp_representations() {
        let original = terminal(401);
        let digest = supported_projection(&original).unwrap().digest;
        let mut equivalent = original.clone();
        equivalent["path_pattern"] = json!("  src/**  ");
        equivalent["created_ts"] = json!(1_000_000);
        equivalent["expires_ts"] = json!("9000000");
        equivalent["released_ts"] = json!("1970-01-01T00:00:05+00:00");
        assert_eq!(supported_projection(&equivalent).unwrap().digest, digest);
        let reversed = Value::Object(
            equivalent
                .as_object()
                .unwrap()
                .iter()
                .rev()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        assert_eq!(supported_projection(&reversed).unwrap().digest, digest);
    }

    #[test]
    fn release_projection_binds_terminal_identity_revision_and_mutable_intent() {
        let original = terminal(401);
        let digest = supported_projection(&original).unwrap().digest;
        for (field, value) in [
            ("id", json!(402)),
            ("agent", json!("BlueLake")),
            ("path_pattern", json!("tests/**")),
            ("exclusive", json!(false)),
            ("reason", json!("another intent")),
            ("created_ts", json!(2_000_000)),
            ("expires_ts", json!(10_000_000)),
            ("released_ts", json!(6_000_000)),
            ("revision", json!(2)),
            ("db_generation", json!("ccdd")),
            (
                "project",
                json!(
                    std::env::temp_dir()
                        .join("another-release-project")
                        .to_string_lossy()
                ),
            ),
        ] {
            let mut changed = original.clone();
            changed[field] = value;
            assert_ne!(
                supported_projection(&changed).unwrap().digest,
                digest,
                "{field} must belong to the failure obligation",
            );
        }
    }

    #[test]
    fn unsupported_or_active_release_inputs_never_gain_automatic_clear_authority() {
        let original = terminal(401);
        for field in RELEASE_FIELDS {
            let mut incomplete = original.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(supported_projection(&incomplete).is_none(), "{field}");
        }
        for (field, value) in [
            ("id", json!(0)),
            ("revision", json!(-1)),
            ("exclusive", json!(1)),
            ("reason", Value::Null),
            ("released_ts", Value::Null),
            ("released_ts", json!(0)),
            ("released_ts", json!("none")),
            ("released_ts", json!(i64::MAX)),
            ("created_ts", json!("not a timestamp")),
            ("expires_ts", json!(false)),
            ("path_pattern", json!("   ")),
            ("project", json!("relative/project")),
            ("agent", json!("../GreenCastle")),
            ("db_generation", Value::Null),
            ("db_generation", json!("not-a-generation")),
            ("db_generation", json!("a".repeat(129))),
        ] {
            let mut invalid = original.clone();
            invalid[field] = value;
            assert!(supported_projection(&invalid).is_none(), "{field}");
        }
        let mut extended = original.clone();
        extended["private_extension"] = json!("unverified extra obligation");
        assert!(supported_projection(&extended).is_none());
        let mut oversized = original;
        oversized["reason"] = json!("x".repeat(MAX_RELEASE_BYTES + 1));
        assert!(supported_projection(&oversized).is_none());
    }

    #[test]
    fn archived_extensions_are_preserved_but_cannot_hide_a_changed_release_projection() {
        let original = terminal(401);
        let digest = supported_projection(&original).unwrap().digest;
        let mut archived = original;
        archived["operator_note"] = json!("preserved archive note");
        assert_eq!(projection(&archived).unwrap().digest, digest);
        assert!(supported_projection(&archived).is_none());
        archived["revision"] = json!(2);
        assert_ne!(projection(&archived).unwrap().digest, digest);
    }

    #[test]
    fn every_failed_release_row_has_an_independent_completion_obligation() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let records = (401..406).map(terminal).collect::<Vec<_>>();
            let failed = operation(config, records.clone());
            record_failures(std::iter::once(&failed));
            assert!(crate::durability_degraded());
            assert_eq!(ledger().entries.len(), records.len());
            assert!(!ledger().unknown_failure);
            assert_eq!(ledger().pending_registrations, 0);

            for (index, record) in records.iter().enumerate() {
                let tickets = tickets_for(config, "project", record);
                assert!(!tickets.is_empty());
                assert!(matches_current(config, "project", record, &tickets));
                assert!(matches_artifact(record, &tickets));
                complete(&tickets);
                assert_eq!(ledger().entries.len(), records.len() - index - 1);
                assert_eq!(
                    crate::durability_degraded(),
                    index + 1 < records.len(),
                    "completing one row must not forgive another row from its failed batch",
                );
            }
        });
    }

    #[test]
    fn mixed_empty_and_unsupported_release_batches_preserve_unknown_debt() {
        retention_fixture(1, |_, _, config| {
            let mut active = terminal(402);
            active["released_ts"] = Value::Null;
            let mut unsupported = terminal(403);
            unsupported["extra_file"] = json!("another unverified path");
            for records in [
                Vec::new(),
                vec![terminal(401), active],
                vec![terminal(401), unsupported],
            ] {
                clear_by_operator();
                let failed = operation(config, records);
                record_failures(std::iter::once(&failed));
                assert!(ledger().unknown_failure);
                assert_eq!(ledger().pending_registrations, 0);
                let tickets = tickets_for(config, "project", &terminal(401));
                complete(&tickets);
                assert!(crate::durability_degraded());
            }
        });
    }

    #[test]
    fn release_row_limit_is_shared_across_failed_operations_without_eviction() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let half = i64::try_from(MAX_FAILURES / 2).unwrap();
            let limit = i64::try_from(MAX_FAILURES).unwrap();
            let first = operation(config, (1..=half).map(terminal).collect());
            let second = operation(config, (half + 1..=limit + 1).map(terminal).collect());
            record_failures([&first, &second]);
            let state = ledger();
            assert_eq!(state.entries.len(), MAX_FAILURES);
            assert!(state.unknown_failure);
            assert_eq!(state.entries.front().unwrap().witness.id, 1);
            assert_eq!(state.entries.back().unwrap().witness.id, limit);
            assert_eq!(state.pending_registrations, 0);
            drop(state);
            complete(&tickets_for(config, "project", &terminal(1)));
            assert_eq!(ledger().entries.len(), MAX_FAILURES - 1);
            assert!(crate::durability_degraded());
        });
    }

    #[test]
    fn release_tickets_bind_source_scope_project_and_the_actual_archived_projection() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let source = terminal(401);
            record_failures(std::iter::once(&operation(config, vec![source.clone()])));
            let tickets = tickets_for(config, "project", &source);
            assert!(!tickets.is_empty());
            assert!(!matches_current(
                config,
                "another-project",
                &source,
                &tickets
            ));
            let mut different_scope = config.clone();
            different_scope.storage_root = config.storage_root.join("another-archive");
            std::fs::create_dir(&different_scope.storage_root).unwrap();
            assert!(!matches_current(
                &different_scope,
                "project",
                &source,
                &tickets
            ));

            let mut archive = source.clone();
            archive["operator_note"] = json!("retained");
            assert!(matches_artifact(&archive, &tickets));
            archive["revision"] = json!(2);
            assert!(!matches_artifact(&archive, &tickets));
            assert!(!matches_current(config, "project", &archive, &tickets));
            let mut another_generation = source;
            another_generation["db_generation"] = json!("ccdd");
            assert!(!matches_current(
                config,
                "project",
                &another_generation,
                &tickets
            ));
            assert!(tickets_for(config, "project", &another_generation).is_empty());
            assert!(crate::durability_degraded());
        });
    }

    #[test]
    fn a_new_failed_release_cannot_be_cleared_by_an_older_captured_ticket() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let source = terminal(401);
            let failed = operation(config, vec![source.clone()]);
            record_failures(std::iter::once(&failed));
            let older = tickets_for(config, "project", &source);
            assert!(!older.is_empty());
            record_failures(std::iter::once(&failed));
            complete(&older);
            assert!(crate::durability_degraded());
            assert_eq!(ledger().entries.len(), 1);
            let current = tickets_for(config, "project", &source);
            assert_ne!(older.0[0].sequence, current.0[0].sequence);
            complete(&current);
            assert!(!crate::durability_degraded());
        });
    }

    #[test]
    fn admitted_release_id_cools_every_existing_failed_projection_of_that_row() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let mut records = (1..=5)
                .map(|revision| {
                    let mut record = terminal(401);
                    record["revision"] = json!(revision);
                    record
                })
                .collect::<Vec<_>>();
            let latest = records.last().unwrap().clone();
            records.push(terminal(402));
            record_failures(std::iter::once(&operation(config, records)));
            assert_eq!(ledger().entries.len(), 6);

            let before = Instant::now();
            let mut admitted = Vec::new();
            seed_retries(config, Some("aabb"), |id| {
                if id != 401 {
                    return false;
                }
                admitted.push(id);
                true
            });
            assert_eq!(admitted, [401]);
            assert!(
                ledger()
                    .entries
                    .iter()
                    .filter(|entry| entry.witness.id == 401)
                    .all(|entry| entry.ready_at > before)
            );

            // The retry queue forgets the repaired row after one successful
            // publication, but four different failed projections still exist.
            complete(&tickets_for(config, "project", &latest));
            assert_eq!(ledger().entries.len(), 5);
            assert!(crate::durability_degraded());
            let mut next = Vec::new();
            seed_retries(config, Some("aabb"), |id| {
                next.push(id);
                true
            });
            assert_eq!(next, [402]);
        });
    }

    #[test]
    fn release_retry_seeding_filters_generation_and_skips_queued_or_cooling_rows() {
        retention_fixture(1, |_, _, config| {
            clear_by_operator();
            let mut foreign = terminal(201);
            foreign["db_generation"] = json!("ccdd");
            let mut records = (1..=20).map(terminal).collect::<Vec<_>>();
            records.push(foreign);
            record_failures(std::iter::once(&operation(config, records)));
            let mut first = Vec::new();
            seed_retries(config, Some("aabb"), |id| {
                if id == 1 {
                    return false;
                }
                first.push(id);
                true
            });
            assert_eq!(first, (2..=9).collect::<Vec<_>>());
            let mut second = Vec::new();
            seed_retries(config, Some("aabb"), |id| {
                second.push(id);
                true
            });
            assert_eq!(second, [1, 10, 11, 12, 13, 14, 15, 16]);
            let mut different_generation = Vec::new();
            seed_retries(config, Some("ccdd"), |id| {
                different_generation.push(id);
                true
            });
            assert_eq!(different_generation, [201]);
            assert_eq!(ledger().entries.len(), 21);
            assert!(crate::durability_degraded());

            let tickets = tickets_for(config, "project", &terminal(20));
            postpone(&tickets);
            let mut remaining = Vec::new();
            seed_retries(config, Some("aabb"), |id| {
                remaining.push(id);
                true
            });
            assert_eq!(remaining, [17, 18, 19]);
        });
    }
}
