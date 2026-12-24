//! World-class `am doctor` surface — the agent-ergonomic upgrade.
//!
//! This module adds the missing world-class verbs to `am doctor`:
//! `capabilities`, `robot-docs`, `undo`, `ls`, `health`,
//! plus the per-run `.doctor/runs/<run-id>/` artifact layout, the
//! `mutate()` chokepoint, and the agent-ergonomic JSON contract.
//!
//! The existing verbs (`check`, `repair`, `backups`, `restore`,
//! `reconstruct`, `archive-scan`, `archive-verify`, `archive-normalize`, `fix`,
//! `fix-orphan-refs`, `pack-archive`) continue to work while fixers move
//! through the chokepoint.
//!
//! Every public surface here matches CLI-SURFACE.md from the
//! `world-class-doctor-mode-for-cli-tools` skill verbatim. The handbook
//! at `am doctor robot-docs` is the single source of truth for agents.

#![forbid(unsafe_code)]

pub mod capabilities;
pub mod fixers;
pub mod manifest;
pub mod mutate;
pub(crate) mod platform;
pub mod process_owner;
pub mod robot_docs;
pub mod runs;
pub mod selftest;
pub mod undo;

use crate::output::CliOutputFormat;
use crate::{CliError, CliResult};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_storage::recovery::{active_reservations, reservation_reconcile};
use mcp_agent_mail_tools::reservation_parity::{
    ReservationParityReport, check_reservation_parity_with_canonical_conn,
    check_reservation_parity_with_sync_query,
};
use serde::Serialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Print `capabilities --json` (or text fallback for `--format toon`).
pub fn handle_capabilities(format: Option<CliOutputFormat>) -> CliResult<()> {
    let tool_version = env!("CARGO_PKG_VERSION").to_string();
    // Existing fixers compute write scopes lazily; expose the canonical set
    // known by the doctor surface.
    let write_scopes = default_write_scopes();
    let report = capabilities::build_report(tool_version, write_scopes);

    let fmt = format.unwrap_or(CliOutputFormat::Json);
    match fmt {
        CliOutputFormat::Json | CliOutputFormat::Toon | CliOutputFormat::Table => {
            // Capabilities is a contract — always JSON regardless of format
            // request. (TOON would erase types; table is lossy.)
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| CliError::Other(format!("serializing capabilities: {e}")))?;
            println!("{json}");
            Ok(())
        }
    }
}

/// Print `robot-docs` to stdout. Markdown.
///
/// The static handbook is followed by the Air Traffic Control configuration
/// section, generated from the flag registry so it can never drift from the
/// knobs the binary actually reads (GH#290).
pub fn handle_robot_docs() -> CliResult<()> {
    println!("{}", robot_docs::handbook());
    println!("{}", robot_docs::atc_configuration_section());
    Ok(())
}

/// `am doctor triage` — mega-command. Returns `{summary, findings,
/// actions_planned, recommended_command, capabilities_url}` in one
/// round-trip. Collapses the typical 3-call agent loop into one.
///
/// Reads `.doctor/latest/report.json` if available; else returns a stub
/// directing the agent to `am doctor` first. JSON only.
///
/// Full triage runs the same read-only live-mailbox probe as
/// `am doctor health` and injects a synthetic finding when it fails
/// (GH#185). Cached findings never replace that live evidence.
///
/// `--quick` runs only bounded filesystem metadata and recovery-control
/// checks against the locally configured mailbox. It does not contact the
/// daemon, open SQLite, copy its family, or traverse the archive. Its
/// `live_health.coverage` lists the executed and skipped checks, and a clean
/// preflight remains `partial`: it cannot establish database integrity.
/// Existing findings remain visible in both modes.
pub fn handle_triage(target: &std::path::Path, quick: bool) -> CliResult<()> {
    let envelope = triage_envelope(target, quick)?;
    let output = serde_json::to_string_pretty(&envelope)
        .map_err(|e| CliError::Other(format!("serializing triage envelope: {e}")))?;
    println!("{output}");
    Ok(())
}

fn triage_envelope(target: &std::path::Path, quick: bool) -> CliResult<serde_json::Value> {
    let core_config = Config::from_env();
    let probe_target = if quick {
        // Network discovery is deliberately outside the quick-mode budget.
        // Keep the existing explicit "local_config_unattested" attribution.
        doctor_live_probe_target_from_server_config(&core_config, None)
    } else {
        doctor_live_probe_target(&core_config)
    };
    triage_envelope_with_probe(
        target,
        quick,
        &probe_target,
        crate::doctor_database_fix_strategy_read_only,
    )
}

fn triage_envelope_with_probe(
    target: &Path,
    quick: bool,
    probe_target: &DoctorLiveProbeTarget,
    full_probe: impl FnOnce(&str, &Path) -> CliResult<crate::DoctorDatabaseFixStrategy>,
) -> CliResult<serde_json::Value> {
    let root = runs::doctor_root(target);
    let report_path = if quick {
        // Preserve a present but unreadable leaf as evidence. In particular,
        // a symlinked report is available, but the bounded loader refuses it.
        resolve_latest_doctor_run_dir(&root)
            .map(|run_dir| run_dir.join("report.json"))
            .filter(|path| !path_absent_without_following_symlink(path))
    } else {
        latest_doctor_report_path_for_root(&root)
    };

    // A report is historical evidence, not a prerequisite for inspecting the
    // live mailbox. An interrupted `--fix` can leave an empty or truncated
    // report behind; treating that as a triage error hid the useful live probe
    // behind an unrelated EOF parse failure.
    let (report_value, report_warning): (serde_json::Value, Option<String>) =
        if let Some(rp) = report_path.as_ref() {
            let report = if quick {
                load_quick_triage_doctor_report(rp)
            } else {
                load_stored_doctor_report(rp)
            };
            match report {
                Ok(value) => (value, None),
                Err(reason) => (
                    serde_json::json!({
                        "ok": null,
                        "summary": null,
                        "findings": [],
                    }),
                    Some(format!(
                        "skipped unreadable historical report {}: {}",
                        rp.display(),
                        reason.describe()
                    )),
                ),
            }
        } else {
            (
                serde_json::json!({
                    "ok": null,
                    "summary": null,
                    "findings": [],
                }),
                None,
            )
        };
    let report_warning = report_warning.map(|warning| {
        if quick {
            format!("{warning}; run `{TRIAGE_SCAN_COMMAND}` for the full read-only scan")
        } else {
            warning
        }
    });
    let report_usable = report_path.is_some() && report_warning.is_none();

    let summary = report_value
        .get("summary")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let mut findings = report_value
        .get("findings")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    // GH#214: with NO report on disk there is no evidence either way, so the
    // count is an explicit unknown (`null`), never a `0` indistinguishable
    // from a clean scan. A live-probe finding below still materializes a
    // concrete count.
    // GH#214/GH#315: a report we could not read is no evidence either way, so
    // the count stays `null`. A concrete `0` here is indistinguishable from a
    // clean scan, which is exactly the confusion GH#214 removed for the
    // report-absent case.
    let mut total_findings: Option<u64> = report_usable.then(|| {
        summary
            .get("total_findings")
            .and_then(|n| n.as_u64())
            .unwrap_or_else(|| findings.as_array().map(|arr| arr.len() as u64).unwrap_or(0))
    });

    // GH#185: live read-only mailbox probe (identical to `am doctor health`,
    // safe while a server owns the mailbox). A failing live probe must never
    // hide behind a stale-but-green cached report.
    let probe_source = probe_target.source;
    let (live_health, live_findings, live_recommended) = if quick {
        quick_triage_live_probe(probe_target)?
    } else {
        let (health, finding, recommended) = match full_probe(
            &probe_target.database_url,
            &probe_target.storage_root,
        ) {
            Ok(crate::DoctorDatabaseFixStrategy::None(detail)) => (
                serde_json::json!({
                    "status": "ok",
                    "detail": detail,
                    "probe_target": probe_source,
                }),
                None,
                None,
            ),
            Ok(crate::DoctorDatabaseFixStrategy::Repair(detail)) => (
                serde_json::json!({
                    "status": "fail",
                    "detail": detail,
                    "probe_target": probe_source,
                }),
                Some(serde_json::json!({
                    "id": "live-mailbox-needs-repair",
                    "severity": "P0",
                    "source": "live_probe",
                    "summary": format!("live mailbox needs repair: {detail}"),
                    "remediation": "am doctor repair --dry-run",
                })),
                Some("am doctor repair --dry-run".to_string()),
            ),
            Ok(crate::DoctorDatabaseFixStrategy::Reconstruct(detail)) => {
                // GH#286: one P0 "needs reconstruct" covered both
                // leaked-pages-only (space accounting waste, every row
                // readable) and genuine structural damage. Classify so the
                // finding id/severity — and any alert rule built on them —
                // can tell the two apart.
                let classification = if crate::doctor_detail_is_integrity_verdict(&detail) {
                    crate::doctor_live_integrity_classification(&probe_target.database_url)
                } else {
                    // Archive drift / missing tables / open failures keep the
                    // reconstruct verdict regardless of page accounting.
                    None
                };
                let leaked_only = classification.as_ref().is_some_and(|c| {
                    c.class == mcp_agent_mail_db::integrity::IntegrityClass::LeakedPagesOnly
                });
                if leaked_only {
                    let leaked = classification.as_ref().map_or(0, |c| c.leaked_pages);
                    (
                        serde_json::json!({
                            "status": "degraded",
                            "detail": format!(
                                "{detail}; integrity class leaked_pages_only: {leaked} orphaned \
                                 page(s), 0 structural errors — all rows readable, reclaim \
                                 recommended"
                            ),
                            "probe_target": probe_source,
                            "integrity_class": "leaked_pages_only",
                            "leaked_pages": leaked,
                            "structural_errors": 0,
                        }),
                        Some(serde_json::json!({
                            "id": "live-mailbox-leaked-pages",
                            "severity": "P2",
                            "source": "live_probe",
                            "summary": format!(
                                "live mailbox has {leaked} orphaned page(s) (space accounting \
                                 only; every b-tree/index intact and all rows readable): {detail}"
                            ),
                            "remediation": "am doctor vacuum",
                            "integrity_class": "leaked_pages_only",
                            "leaked_pages": leaked,
                            "structural_errors": 0,
                            "first_structural_error": serde_json::Value::Null,
                        })),
                        Some("am doctor vacuum".to_string()),
                    )
                } else {
                    let mut finding = serde_json::json!({
                        "id": "live-mailbox-needs-reconstruct",
                        "severity": "P0",
                        "source": "live_probe",
                        "summary": format!("live mailbox needs reconstruct: {detail}"),
                        "remediation": "am doctor reconstruct --dry-run",
                    });
                    if let (Some(c), Some(obj)) = (classification.as_ref(), finding.as_object_mut())
                    {
                        obj.insert(
                            "integrity_class".to_string(),
                            serde_json::json!(c.class.as_str()),
                        );
                        obj.insert(
                            "leaked_pages".to_string(),
                            serde_json::json!(c.leaked_pages),
                        );
                        obj.insert(
                            "structural_errors".to_string(),
                            serde_json::json!(c.structural_errors),
                        );
                        obj.insert(
                            "first_structural_error".to_string(),
                            serde_json::json!(c.first_structural_error),
                        );
                    }
                    // GH#287: the recovery breaker beside the DB may already
                    // record that reconstruct fails deterministically here.
                    // Keep the remediation visible but annotate it as blocked
                    // so operators/agents do not loop on a known-failing
                    // command.
                    if let Some(note) =
                        crate::doctor_recovery_breaker_note(&probe_target.database_url)
                        && let Some(obj) = finding.as_object_mut()
                    {
                        obj.insert("blocked".to_string(), serde_json::json!(true));
                        obj.insert("blocked_reason".to_string(), serde_json::json!(note.reason));
                        obj.insert(
                            "blocked_since".to_string(),
                            serde_json::json!(doctor_unix_seconds_to_rfc3339(
                                note.last_failure_unix
                            )),
                        );
                        obj.insert(
                            "blocked_tripped".to_string(),
                            serde_json::json!(note.tripped),
                        );
                        obj.insert(
                            "blocked_consecutive_failures".to_string(),
                            serde_json::json!(note.consecutive_failures),
                        );
                    }
                    (
                        serde_json::json!({
                            "status": "fail",
                            "detail": detail,
                            "probe_target": probe_source,
                        }),
                        Some(finding),
                        Some("am doctor reconstruct --dry-run".to_string()),
                    )
                }
            }
            Err(error) => {
                let detail = error.to_string();
                let classification = mcp_agent_mail_db::classify_db_error_message(&detail);
                if classification.class == mcp_agent_mail_db::DbErrorClass::WalCertificateCorruption
                {
                    let guidance = mcp_agent_mail_db::error::WAL_CERTIFICATE_RECOVERY_GUIDANCE;
                    let policy = mcp_agent_mail_db::error::DbFailurePolicy::from(classification);
                    (
                        serde_json::json!({
                            "status": "error",
                            "detail": detail,
                            "probe_target": probe_source,
                            "class": classification.class.as_str(),
                            "policy": policy,
                            "recovery_guidance": guidance,
                        }),
                        Some(serde_json::json!({
                            "id": "live-mailbox-wal-certificate-invalid",
                            "severity": classification.severity.as_str(),
                            "source": "live_probe",
                            "class": classification.class.as_str(),
                            "summary": format!("WAL commit certificate validation failed: {error}"),
                            "remediation": classification.recommended_command,
                            "recovery_guidance": guidance,
                            "policy": policy,
                            "blocked": true,
                            "blocked_reason": "Automatic repair is not authorized by a WAL commit certificate failure; preserve the complete SQLite family.",
                        })),
                        Some(classification.recommended_command.to_string()),
                    )
                } else {
                    (
                        serde_json::json!({
                            "status": "error",
                            "detail": detail,
                            "probe_target": probe_source,
                        }),
                        Some(serde_json::json!({
                            "id": "live-mailbox-probe-failed",
                            "severity": "P0",
                            "source": "live_probe",
                            "summary": format!("live mailbox health probe failed: {error}"),
                            "remediation": "am doctor health",
                        })),
                        Some("am doctor health".to_string()),
                    )
                }
            }
        };
        (health, finding.into_iter().collect::<Vec<_>>(), recommended)
    };
    for finding in live_findings.into_iter().rev() {
        if let Some(arr) = findings.as_array_mut() {
            arr.insert(0, finding);
        } else {
            findings = serde_json::json!([finding]);
        }
        total_findings = Some(total_findings.unwrap_or(0).saturating_add(1));
    }

    let recommended_command = if let Some(live) = live_recommended {
        // An active live-probe failure outranks any cached-report advice.
        live
    } else if total_findings.unwrap_or(0) == 0 {
        if report_usable {
            "am doctor health".to_string()
        } else {
            // No usable report says what is broken: the next step is the
            // read-only scan of every registered FM.
            TRIAGE_SCAN_COMMAND.to_string()
        }
    } else {
        triage_findings_command(&findings)
    };

    let actions_planned: Vec<serde_json::Value> = findings
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let id = f.get("id")?.as_str()?;
                    let severity = f.get("severity").and_then(|s| s.as_str()).unwrap_or("P3");
                    // Synthetic live-probe findings have no registered fixer id;
                    // their action is the remediation command itself.
                    if f.get("source").and_then(|s| s.as_str()) == Some("live_probe") {
                        let remediation = f
                            .get("remediation")
                            .and_then(|r| r.as_str())
                            .unwrap_or("am doctor health");
                        let mut action = serde_json::json!({
                            "id": id,
                            "severity": severity,
                            "fix_command": remediation,
                            "explain_command": "am doctor health",
                        });
                        if f.get("class").and_then(|class| class.as_str())
                            == Some(
                                mcp_agent_mail_db::DbErrorClass::WalCertificateCorruption.as_str(),
                            )
                        {
                            // Backup inventory is a safe diagnostic, not a
                            // repair or permission to replace newer commits.
                            action["fix_command"] = serde_json::Value::Null;
                            action["diagnostic_command"] = serde_json::json!(remediation);
                            action["explain_command"] = serde_json::json!(remediation);
                        }
                        // GH#287: carry the breaker-blocked annotation onto the
                        // planned action, so an agent branching on
                        // `actions_planned` sees the block without re-joining
                        // against `findings`.
                        if let Some(obj) = action.as_object_mut() {
                            for key in ["blocked", "blocked_reason", "blocked_since"] {
                                if let Some(value) = f.get(key) {
                                    obj.insert(key.to_string(), value.clone());
                                }
                            }
                        }
                        return Some(action);
                    }
                    Some(serde_json::json!({
                        "id": id,
                        "severity": severity,
                        "fix_command": fixers::fix_only_command(id),
                        "explain_command": format!("am doctor explain {}", id),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();

    let report_available = report_path.is_some();
    let mut envelope = serde_json::json!({
        "schema_version": "1.0",
        "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "quick": quick,
        // GH#214: an explicit report disposition. `"absent"` + a null
        // `total_findings` means "never scanned", which must never read like
        // a clean scan's `"present"` + `0`.
        "report": if report_available { "present" } else { "absent" },
        "report_available": report_available,
        // Present on disk but unreadable => available, not usable.
        "report_usable": report_usable,
        "report_path": report_path.map(|p| p.to_string_lossy().into_owned()),
        "report_warning": report_warning,
        "live_health": live_health,
        "summary": summary,
        "total_findings": total_findings,
        "findings": findings,
        "actions_planned": actions_planned,
        "recommended_command": recommended_command,
        "capabilities_url": "am doctor capabilities --json",
        "robot_docs_url": "am doctor robot-docs",
    });
    if !report_available && let Some(map) = envelope.as_object_mut() {
        map.insert(
            "report_note".to_string(),
            serde_json::Value::String(format!(
                "No doctor report exists yet for this target — the finding count is unknown, \
                 not zero. A report is written only by a fix that changed something; run \
                 `{TRIAGE_SCAN_COMMAND}` to scan every registered failure mode read-only."
            )),
        );
    }

    Ok(envelope)
}

type TriageLiveProbe = (serde_json::Value, Vec<serde_json::Value>, Option<String>);

/// Bounded checks for the quick path. In particular, do not open the primary
/// SQLite inode: closing an extra descriptor can release this process's
/// classic fcntl locks if another library consumer already has it open.
fn quick_triage_live_probe(target: &DoctorLiveProbeTarget) -> CliResult<TriageLiveProbe> {
    let mut checks = Vec::new();
    let mut findings = Vec::new();
    let config = mcp_agent_mail_db::DbPoolConfig {
        database_url: target.database_url.clone(),
        ..Default::default()
    };
    let database_path = match config.sqlite_path() {
        Ok(path) if path == ":memory:" => {
            checks.push(serde_json::json!({
                "id": "database_file_metadata",
                "status": "skipped",
                "reason": "in_memory_database_has_no_disk_metadata",
            }));
            None
        }
        Ok(path) => Some(PathBuf::from(crate::resolve_sqlite_runtime_path(&path))),
        Err(error) => {
            let detail = format!("Cannot resolve the configured database: {error}");
            checks.push(serde_json::json!({
                "id": "database_file_metadata", "status": "fail", "detail": detail,
            }));
            findings.push(quick_triage_problem(
                "live-mailbox-preflight-failed",
                "P0",
                &detail,
            ));
            None
        }
    };

    if let Some(path) = database_path {
        match crate::require_existing_regular_sqlite_path_metadata(&path, "quick triage") {
            Ok(()) => {
                checks.push(serde_json::json!({
                    "id": "database_file_metadata",
                    "status": "ok",
                    "detail": "Regular file with space for a SQLite header; contents were not read.",
                }));
                let permissions =
                    fixers::world_readable_storage_db::detect(std::slice::from_ref(&path));
                checks.push(serde_json::json!({
                    "id": fixers::world_readable_storage_db::FM_ID,
                    "status": if cfg!(unix) {
                        if permissions.is_empty() { "ok" } else { "fail" }
                    } else {
                        "not_applicable"
                    },
                }));
                for permission in permissions {
                    let mut finding =
                        serde_json::to_value(permission.to_finding()).map_err(|error| {
                            CliError::Other(format!(
                                "serializing quick permission finding: {error}"
                            ))
                        })?;
                    finding["source"] = serde_json::json!("quick_probe");
                    findings.push(finding);
                }
            }
            Err(error) => {
                let detail = error.to_string();
                checks.push(serde_json::json!({
                    "id": "database_file_metadata", "status": "fail", "detail": detail,
                }));
                findings.push(quick_triage_problem(
                    "live-mailbox-preflight-failed",
                    "P0",
                    &detail,
                ));
            }
        }

        // The shared loader rejects symlinks and caps this control file at
        // 16 KiB. Historical failures are evidence to inspect, not proof that
        // today's primary is corrupt or authority to reconstruct it.
        match mcp_agent_mail_db::recovery_breaker::load(&path) {
            Ok(state) => {
                let has_history = state.as_ref().is_some_and(|state| {
                    state.tripped || state.consecutive_failures > 0 || state.attempt_in_progress
                });
                checks.push(serde_json::json!({
                    "id": "recovery_breaker",
                    "status": if has_history { "warning" } else { "ok" },
                    "recorded_state": state,
                    "current_database_fingerprint_verified": false,
                }));
                if has_history {
                    findings.push(quick_triage_problem(
                        "live-mailbox-recorded-recovery-failures",
                        "P1",
                        "Recovery history records failures or an unfinished attempt. Verify the current mailbox with full read-only triage before choosing a repair.",
                    ));
                }
            }
            Err(error) => {
                let detail = format!("Recovery-breaker evidence could not be read: {error}");
                checks.push(serde_json::json!({
                    "id": "recovery_breaker", "status": "fail", "detail": detail,
                }));
                findings.push(quick_triage_problem(
                    "live-mailbox-recovery-evidence-unavailable",
                    "P1",
                    &detail,
                ));
            }
        }
    }

    let failed = checks.iter().any(|check| check["status"] == "fail");
    let status = if failed {
        "fail"
    } else if findings.is_empty() {
        "partial"
    } else {
        "degraded"
    };
    let recommended = findings
        .iter()
        .any(|finding| finding["source"] == "live_probe")
        .then(|| "am doctor health".to_string());
    Ok((
        serde_json::json!({
            "status": status,
            "detail": "Quick preflight does not establish mailbox integrity; use full triage or am doctor health for the live read-only checks.",
            "probe_target": target.source,
            "coverage": {
                "mode": "quick",
                "integrity_verified": false,
                "database_opened": false,
                "checks": checks,
                "skipped": [
                    "live_server_mailbox_discovery",
                    "database_header_and_schema",
                    "database_integrity",
                    "relational_consistency",
                    "archive_db_parity",
                    "canonical_corruption_cross_check",
                ],
            },
        }),
        findings,
        recommended,
    ))
}

fn quick_triage_problem(id: &str, severity: &str, detail: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "severity": severity,
        "source": "live_probe",
        "summary": detail,
        "remediation": "am doctor health",
        "probe_scope": "metadata_only",
        "corruption_established": false,
    })
}

/// The read-only scan of every registered FM: triage's next step whenever no
/// usable report names what is broken.
const TRIAGE_SCAN_COMMAND: &str = "am doctor fix --list --json";

/// Triage's next step for findings carried by a stored report: apply the
/// first P0 FM's fix, else rehearse the first FM's fix. A report that names
/// no finding (per-FM run envelopes carry only counts) sends the agent back
/// to the scan, which re-detects from current state.
fn triage_findings_command(findings: &serde_json::Value) -> String {
    fn id_of(finding: &serde_json::Value) -> Option<&str> {
        finding.get("id").and_then(serde_json::Value::as_str)
    }
    let findings = findings.as_array().map_or(&[][..], Vec::as_slice);
    let p0 = findings
        .iter()
        .filter(|f| f.get("severity").and_then(serde_json::Value::as_str) == Some("P0"))
        .find_map(id_of);
    if let Some(id) = p0 {
        fixers::fix_only_command(id)
    } else if let Some(id) = findings.iter().find_map(id_of) {
        format!("am doctor fix --only {id} --dry-run")
    } else {
        TRIAGE_SCAN_COMMAND.to_string()
    }
}

/// A small archive-only parity discrepancy is operational debt, not evidence
/// that SQLite (the live reservation authority) is unable to serve locks.
/// Keep the threshold deliberately tight: larger drift, parse failures, and
/// any mismatch to reservation semantics remain unhealthy and retain exit 1.
const COSMETIC_RESERVATION_PARITY_DRIFT_THRESHOLD: usize = 3;

/// How recently the mailbox owner's reservation reconciler must have finished
/// a pass, and republished a release, for health to call its drift converging.
const RESERVATION_RECONCILE_PROGRESS_WINDOW_US: i64 = 10 * 60 * 1_000_000;

/// Whether reservation drift is the background reconcilers' work in progress
/// (br-kp1in.19). `Ok(note)` only when every drift item belongs either to a row
/// released in `SQLite` whose artifact still reads active (owned by
/// `reservation_reconcile`) or to a valid active row missing its live-generation
/// artifact (owned by `active_reservations`), and each needed reconciler has
/// both run and republished within the window. A reconciler that is absent,
/// idle, or running without repairing anything keeps health failing;
/// `Err(Some(note))` says which, for drift it would otherwise own.
fn reservation_parity_reconciling(
    report: &ReservationParityReport,
    release_progress: Option<&reservation_reconcile::ReservationReconcileProgress>,
    active_progress: Option<&active_reservations::ActiveReservationProgress>,
    now_us: i64,
) -> Result<String, Option<String>> {
    let drift = &report.drift;
    if drift.total() == 0
        || drift
            .release_pending_mismatches
            .saturating_add(drift.active_pending_rows)
            != drift.total()
    {
        return Err(None);
    }
    let fix = fixers::fix_only_command("fm-db-state-files-reservation-db-archive-parity");
    // A time further in the future than clock skew explains is not evidence
    // of recent progress (the clock moved back since it was written).
    let recent = |ts_us: i64| {
        ts_us <= now_us.saturating_add(reservation_reconcile::PROGRESS_CLOCK_SKEW_US)
            && now_us.saturating_sub(ts_us) <= RESERVATION_RECONCILE_PROGRESS_WINDOW_US
    };
    let window_min = RESERVATION_RECONCILE_PROGRESS_WINDOW_US / 60_000_000;
    let mut converging_notes = Vec::new();

    if drift.release_pending_rows > 0 {
        let rows = drift.release_pending_rows;
        let Some(progress) = release_progress.filter(|progress| recent(progress.pass_us)) else {
            return Err(Some(format!(
                "reservation_parity: {rows} released reservation(s) await the background \
                 reconciler, which has not run in the last {window_min} min (is the server up?); \
                 next: {fix}"
            )));
        };
        match progress.last_repair_us.filter(|ts_us| recent(*ts_us)) {
            Some(last_repair_us) => converging_notes.push(format!(
                "reconciling {rows} released reservation(s); the background reconciler (pid {}) \
                 last republished one {}s ago",
                progress.pid,
                now_us.saturating_sub(last_repair_us) / 1_000_000
            )),
            None => {
                return Err(Some(format!(
                    "reservation_parity: the background reconciler (pid {}) is running but has not \
                     republished any of {rows} pending release(s) in the last {window_min} min; \
                     next: {fix}",
                    progress.pid
                )));
            }
        }
    }

    if drift.active_pending_rows > 0 {
        let rows = drift.active_pending_rows;
        let Some(progress) = active_progress.filter(|progress| recent(progress.pass_us)) else {
            return Err(Some(format!(
                "reservation_parity: {rows} active reservation(s) missing archive artifact(s) \
                 await the background reconciler, which has not run in the last {window_min} min \
                 (is the server up?); next: {fix}"
            )));
        };
        match progress.last_repair_us.filter(|ts_us| recent(*ts_us)) {
            Some(last_repair_us) => converging_notes.push(format!(
                "reconciling {rows} active reservation(s) missing archive artifact(s); the \
                 background reconciler (pid {}) last republished one {}s ago",
                progress.pid,
                now_us.saturating_sub(last_repair_us) / 1_000_000
            )),
            None => {
                return Err(Some(format!(
                    "reservation_parity: the background reconciler (pid {}) is running but has not \
                     republished any of {rows} missing active reservation artifact(s) in the last \
                     {window_min} min; next: {fix}",
                    progress.pid
                )));
            }
        }
    }

    if converging_notes.is_empty() {
        return Err(None);
    }
    Ok(format!(
        "warn: reservation parity: {}",
        converging_notes.join("; ")
    ))
}

fn reservation_parity_is_cosmetic(report: &ReservationParityReport) -> bool {
    let drift = &report.drift;
    report.drift.total() <= COSMETIC_RESERVATION_PARITY_DRIFT_THRESHOLD
        && drift.agent_id_mismatches == 0
        && drift.released_ts_mismatches == 0
        && drift.active_status_mismatches == 0
        && drift.path_pattern_mismatches == 0
        && drift.exclusive_mismatches == 0
        && drift.thread_provenance_mismatches == 0
        && drift.parse_errors == 0
}

fn json_usize(value: &serde_json::Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
}

/// A cached doctor report can only be downgraded when every finding is the
/// reservation-parity FM and its serialized drift contains no semantic
/// disagreement. The live parity check still runs first, so a stale cached
/// warning never masks a current live failure.
fn historical_report_has_only_cosmetic_reservation_parity(report: &serde_json::Value) -> bool {
    const PARITY_FM: &str = "fm-db-state-files-reservation-db-archive-parity";
    let Some(findings) = report.get("findings").and_then(serde_json::Value::as_array) else {
        return false;
    };
    if findings.is_empty() {
        return false;
    }

    findings.iter().all(|finding| {
        if finding.get("id").and_then(serde_json::Value::as_str) != Some(PARITY_FM) {
            return false;
        }
        let Some(drift) = finding.pointer("/evidence/report/drift") else {
            return false;
        };
        let allowed_total = [
            "missing_archive_artifacts",
            "archive_without_db_rows",
            "archive_id_collisions",
        ]
        .into_iter()
        .map(|key| json_usize(drift, key))
        .try_fold(0_usize, |total, count| {
            count.map(|count| total.saturating_add(count))
        });
        let Some(allowed_total) = allowed_total else {
            return false;
        };
        let semantic_is_clean = [
            "agent_id_mismatches",
            "released_ts_mismatches",
            "active_status_mismatches",
            "path_pattern_mismatches",
            "exclusive_mismatches",
            "thread_provenance_mismatches",
            "parse_errors",
        ]
        .into_iter()
        .all(|key| json_usize(drift, key) == Some(0));
        semantic_is_clean
            && (1..=COSMETIC_RESERVATION_PARITY_DRIFT_THRESHOLD).contains(&allowed_total)
    })
}

/// GH#287: render a breaker `last_failure_unix` for the blocked annotation.
/// Falls back to the raw number when the timestamp is out of chrono's range.
fn doctor_unix_seconds_to_rfc3339(unix_seconds: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(unix_seconds, 0).map_or_else(
        || unix_seconds.to_string(),
        |ts| ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DoctorLiveProbeTarget {
    database_url: String,
    storage_root: PathBuf,
    source: &'static str,
    server_uptime_secs: Option<u64>,
    /// The live server's integrity-guard state, when it advertises one.
    integrity_guard_enabled: Option<bool>,
}

/// A proactive backup older than this, while the live owner has run past
/// [`PROACTIVE_BACKUP_GRACE_SECS`], requires attention. Failed verification
/// or backup admission can prevent the guard from publishing a fresh backup.
const STALE_PROACTIVE_BACKUP_SECS: u64 = 24 * 60 * 60;
/// Owner uptime after which the integrity guard has had cycles to refresh.
const PROACTIVE_BACKUP_GRACE_SECS: u64 = 2 * 60 * 60;

/// `(status, detail)` for the live mailbox's proactive `.bak` (br-31eew).
///
/// `guard_attested` is false when the server did not report whether its
/// integrity guard runs and `guard_enabled` is the CLI's own setting; a stale
/// backup is then only a warning. `backup_age_secs` is `None` when no backup
/// exists; `standalone` is false when the backup carries `-wal`/`-shm`/sidecar
/// companions. The guard diagnostics determine whether those companions
/// prevent a refresh or can be quarantined automatically.
fn proactive_backup_health(
    guard_enabled: bool,
    guard_attested: bool,
    backup_age_secs: Option<u64>,
    owner_age_secs: Option<u64>,
    standalone: bool,
) -> (&'static str, String) {
    let hours = |secs: u64| format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60);
    let unattested = if guard_attested {
        ""
    } else {
        " (the server did not report whether its integrity guard runs)"
    };
    if !guard_enabled {
        return (
            "ok",
            format!("the integrity guard is off, so no proactive backup is expected{unattested}"),
        );
    }
    let problem_status = if guard_attested { "fail" } else { "warn" };
    if !standalone {
        let main = backup_age_secs.map_or_else(
            || "there is no main backup file".to_string(),
            |age| format!("backup is {} old", hours(age)),
        );
        return (
            problem_status,
            format!(
                "{main} and backup companion files are present. The backup is unavailable for standalone recovery{unattested}. Check the server's integrity guard diagnostics"
            ),
        );
    }
    let settled = owner_age_secs.is_some_and(|age| age >= PROACTIVE_BACKUP_GRACE_SECS);
    match backup_age_secs {
        None if settled => (
            "warn",
            format!(
                "no proactive backup after {} of server uptime; check the server's integrity guard diagnostics and 'automatic backup failed' warnings",
                hours(owner_age_secs.unwrap_or_default())
            ),
        ),
        None => ("ok", "no proactive backup yet".to_string()),
        Some(age) if age > STALE_PROACTIVE_BACKUP_SECS && settled => (
            problem_status,
            format!(
                "proactive backup is {} old although the server has run {}: automatic backups are blocked or failing. Check the server's integrity guard diagnostics and 'automatic backup failed' warnings{unattested}",
                hours(age),
                hours(owner_age_secs.unwrap_or_default())
            ),
        ),
        Some(age) => ("ok", format!("age {}", hours(age))),
    }
}

fn proactive_backup_age_secs(path: &Path) -> std::io::Result<Option<u64>> {
    use fixers::empty_or_truncated_db::{SQLITE_HEADER_BYTES, SQLITE_MAGIC};

    let mut file = match mcp_agent_mail_core::disk::open_regular_file_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.len() == 0 {
        return Err(std::io::Error::other("backup file is empty"));
    }
    if metadata.len() < SQLITE_HEADER_BYTES {
        return Err(std::io::Error::other(
            "backup is shorter than a SQLite header",
        ));
    }
    let mut header = [0; SQLITE_HEADER_BYTES as usize];
    file.read_exact(&mut header)?;
    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(std::io::Error::other(
            "backup is missing the SQLite file signature",
        ));
    }
    let encoded_page_size = u16::from_be_bytes([header[16], header[17]]);
    let page_size = match encoded_page_size {
        1 => 65_536,
        size if size >= 512 && size.is_power_of_two() => u64::from(size),
        _ => {
            return Err(std::io::Error::other(
                "backup has an invalid SQLite page size",
            ));
        }
    };
    let len = metadata.len();
    if !len.is_multiple_of(page_size) {
        return Err(std::io::Error::other(format!(
            "backup ends within a SQLite page ({len} bytes with {page_size}-byte pages)"
        )));
    }
    let physical_pages = len / page_size;
    // Older SQLite writers may leave a stale page count. It is authoritative
    // only when it is nonzero and the change counter matches version-valid-for.
    let declared_pages = u64::from(u32::from_be_bytes([
        header[28], header[29], header[30], header[31],
    ]));
    if header[24..28] == header[92..96] && declared_pages > physical_pages {
        return Err(std::io::Error::other(format!(
            "backup contains {physical_pages} SQLite pages of the declared {declared_pages}"
        )));
    }
    metadata
        .modified()?
        .elapsed()
        .map(|age| Some(age.as_secs()))
        .map_err(|_| std::io::Error::other("backup modification time is in the future"))
}

fn inspect_proactive_backup_health(
    path: &Path,
    guard_enabled: bool,
    guard_attested: bool,
    owner_age_secs: Option<u64>,
) -> (&'static str, String) {
    if !guard_enabled {
        return proactive_backup_health(false, guard_attested, None, owner_age_secs, true);
    }
    match proactive_backup_age_secs(path) {
        Ok(age) => proactive_backup_health(
            true,
            guard_attested,
            age,
            owner_age_secs,
            mcp_agent_mail_db::pool::sqlite_recovery_candidate_is_standalone(path),
        ),
        Err(error) => (
            if guard_attested { "fail" } else { "warn" },
            format!(
                "cannot establish proactive backup freshness at {}: {error}",
                path.display()
            ),
        ),
    }
}

/// `(status, detail)` for verified-snapshot metadata and periodic backup
/// retention (GH#355). Unrecognized metadata makes every verified backup
/// fail and parks rotation, and a footprint at the producer's limit pauses
/// automatic backups: both leave the mailbox without a fresh restore point,
/// so they fail. Legacy metadata is replaced by the next verified backup.
fn backup_retention_health(
    metadata_path: &Path,
    metadata: &mcp_agent_mail_db::snapshot::SnapshotMetadataState,
    footprint: &mcp_agent_mail_server::backup_rotation::PeriodicBackupFootprint,
    periodic_reclamation: bool,
) -> (&'static str, String) {
    use mcp_agent_mail_db::snapshot::SnapshotMetadataState;

    let mut status = "ok";
    let mut problems = Vec::new();
    let label = match metadata {
        SnapshotMetadataState::Absent => "none",
        SnapshotMetadataState::Current => "current",
        SnapshotMetadataState::Legacy => {
            status = "warn";
            problems.push(format!(
                "{} is an unversioned record written by v0.3.13-v0.3.30; the next verified backup keeps it as a .legacy-<sha256>.json sibling and replaces it",
                metadata_path.display()
            ));
            "legacy"
        }
        SnapshotMetadataState::Unrecognized(reason) => {
            status = "fail";
            problems.push(format!(
                "verified backups cannot replace {} and rotation keeps every backup generation while it is there ({reason}); next: move that file aside, keeping it as evidence, so the next verified backup records fresh metadata",
                metadata_path.display()
            ));
            "unrecognized"
        }
    };
    if footprint.publication_refused() {
        status = "fail";
        let remedy = if !periodic_reclamation {
            "automatic deletion is off (AM_BACKUP_ROTATION_DELETE=false, or a platform without it), so old timestamped .bak files must be removed by hand"
        } else if *metadata == SnapshotMetadataState::Current {
            "retention deletes the superseded generations it can prove came from this mailbox, a bounded batch per backup attempt; if backup_images stops falling, stop the server and remove the remaining old timestamped .bak files by hand, keeping the plain .bak and the newest few"
        } else {
            "retention deletes nothing until a verified backup records current metadata, and the server makes only one verified repair backup while over the limit; if snapshot_metadata is still not current after the next backup attempt, stop the server and remove old timestamped .bak files by hand, keeping the plain .bak and the newest few"
        };
        problems.push(format!(
            "automatic backups are paused: {} backup images and {} retained (plus {} for the next backup) are at the limit of {} images or {}; {remedy}",
            footprint.images,
            crate::format_bytes(footprint.retained_bytes),
            crate::format_bytes(footprint.projected_bytes),
            footprint.image_limit,
            crate::format_bytes(footprint.byte_limit),
        ));
    }
    let mut detail = format!(
        "snapshot_metadata={label} backup_images={}/{} retained={}",
        footprint.images,
        footprint.image_limit,
        crate::format_bytes(footprint.retained_bytes),
    );
    for problem in problems {
        detail.push_str("; ");
        detail.push_str(&problem);
    }
    (status, detail)
}

/// Read-only retention footprint for the same mailbox selected by the health
/// probe. The resident total de-duplicates archive-reconcile files, which are
/// visible both to direct backup rotation and recovery-debris reclaim.
///
/// The computation lives in the db crate
/// ([`mcp_agent_mail_db::recovery_retention::retention_resident_stats`]) so
/// the MCP `health_check` `retention` block and this `am doctor health`
/// surface consume ONE implementation (GH#210).
struct DoctorRetentionHealth {
    stats: mcp_agent_mail_db::recovery_retention::RetentionResidentStats,
    staging: mcp_agent_mail_db::recovery_retention::staging::AutomaticBackupStagingAssessment,
}

fn doctor_retention_health(
    probe_target: &DoctorLiveProbeTarget,
) -> Result<Option<DoctorRetentionHealth>, String> {
    if mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&probe_target.database_url) {
        return Ok(None);
    }
    let resolved = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&probe_target.database_url)
        .map_err(|error| format!("resolving live database path: {error}"))?;
    let database_path = PathBuf::from(&resolved.canonical_path);
    let stats = mcp_agent_mail_db::recovery_retention::retention_resident_stats(
        &probe_target.storage_root,
        &database_path,
        None,
    )
    .map_err(|error| format!("inspecting retained recovery evidence: {error}"))?;
    let staging = mcp_agent_mail_db::recovery_retention::staging::assess_automatic_backup_staging(
        &database_path,
        stats.proactive_backup_staging,
    )
    .map_err(|error| format!("automatic backup staging assessment unavailable: {error}"))?;
    Ok(Some(DoctorRetentionHealth { stats, staging }))
}

fn doctor_backup_retention_health(
    probe_target: &DoctorLiveProbeTarget,
) -> Result<(&'static str, String), String> {
    let resolved = mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&probe_target.database_url)
        .map_err(|error| format!("resolving live database path: {error}"))?;
    let database_path = PathBuf::from(&resolved.canonical_path);
    let metadata = mcp_agent_mail_db::snapshot::snapshot_metadata_state(&database_path)
        .map_err(|error| format!("inspecting snapshot metadata: {error}"))?;
    let footprint = mcp_agent_mail_server::backup_rotation::periodic_backup_footprint(
        &probe_target.storage_root,
        &database_path,
        mcp_agent_mail_server::backup_rotation::resolved_keep_per_kind(),
    )
    .map_err(|error| format!("inspecting periodic backups: {error}"))?;
    Ok(backup_retention_health(
        &mcp_agent_mail_db::snapshot::snapshot_meta_path(&database_path),
        &metadata,
        &footprint,
        cfg!(unix) && mcp_agent_mail_server::backup_rotation::periodic_reclamation_enabled(),
    ))
}

fn format_resident_to_live_database_ratio(
    resident_bytes: u64,
    live_database_bytes: Option<u64>,
) -> String {
    let Some(live_database_bytes) = live_database_bytes.filter(|bytes| *bytes > 0) else {
        return "unavailable".to_string();
    };
    let hundredths = u128::from(resident_bytes)
        .saturating_mul(100)
        .checked_div(u128::from(live_database_bytes))
        .unwrap_or(0);
    format!("{}.{:02}x", hundredths / 100, hundredths % 100)
}

fn doctor_live_probe_target_from_server_config(
    config: &Config,
    server_config: Option<crate::robot::LiveServerMailboxConfig>,
) -> DoctorLiveProbeTarget {
    if let Some(server_config) = server_config {
        return DoctorLiveProbeTarget {
            database_url: server_config.database_url,
            storage_root: server_config.storage_root,
            source: "live_server",
            server_uptime_secs: server_config.server_uptime_secs,
            integrity_guard_enabled: server_config.integrity_guard_enabled,
        };
    }
    DoctorLiveProbeTarget {
        database_url: config.database_url.clone(),
        storage_root: config.storage_root.clone(),
        source: "local_config_unattested",
        server_uptime_secs: None,
        integrity_guard_enabled: None,
    }
}

/// Prefer the live MCP server's advertised mailbox pair. A CLI can have a
/// different XDG environment from the daemon, and probing its local default
/// would otherwise report a healthy-but-unrelated SQLite file.
fn doctor_live_probe_target(config: &Config) -> DoctorLiveProbeTarget {
    doctor_live_probe_target_from_server_config(
        config,
        crate::robot::fetch_live_server_mailbox_config(config).ok(),
    )
}

/// `am doctor explain <finding-id>` — drill into a single finding.
///
/// Two-stage lookup (pass-23):
/// 1. Try `.doctor/latest/report.json` for a matching finding from the
///    most recent run. If found, emit the full finding (with `evidence`,
///    `remediation`, etc.) in `mode: "latest_run"`.
/// 2. Fall back to `fixers::registry()` lookup. If the id matches a
///    registered FM, emit its static `FixerSpec` (severity, subsystem,
///    `op_pattern`, `auto_fixable`, `source_module`,
///    `one_line_description`) in `mode: "registry"` — useful when no
///    run has happened yet or the FM isn't currently triggering. This
///    keeps `am doctor explain <fm-id>` informative regardless of run
///    history.
/// 3. If neither stage matches, exit 64 with a hint pointing operators
///    at `am doctor fixers` (enumerate registry) and
///    `am doctor fix --list --json` (list current findings).
pub fn handle_explain(
    target: &std::path::Path,
    finding_id: &str,
    format: Option<CliOutputFormat>,
) -> CliResult<()> {
    // Stage 1: try the latest-run report. Failures here (no symlink,
    // no report, no matching finding) fall through to stage 2 rather
    // than aborting — silently better UX for `explain` on a registered
    // FM that simply hasn't fired in any run yet.
    let root = runs::doctor_root(target);
    let specs = fixers::registry();
    let spec = specs.iter().find(|s| s.id == finding_id);
    let latest_envelope = latest_doctor_report_path_for_root(&root).and_then(|report_path| {
        let body = std::fs::read_to_string(&report_path).ok()?;
        let v: serde_json::Value = serde_json::from_str(&body).ok()?;
        let findings = v.get("findings")?.as_array()?;
        let matched = findings.iter().find(|f| {
            f.get("id").and_then(|i| i.as_str()) == Some(finding_id)
                || f.get("check").and_then(|i| i.as_str()) == Some(finding_id)
        })?;
        // A legacy check name matched above is not an FM id; `fix --only`
        // would refuse it with exit 64, so only an FM gets a fix command.
        let first_action = if spec.is_some() {
            fixers::fix_only_command(finding_id)
        } else {
            TRIAGE_SCAN_COMMAND.to_string()
        };
        Some(serde_json::json!({
            "schema_version": "1.0",
            "mode": "latest_run",
            "finding_id": finding_id,
            "finding": matched,
            "report_path": report_path.to_string_lossy(),
            "next_actions": [
                first_action,
                "am doctor capabilities --json".to_string(),
            ],
        }))
    });

    if let Some(envelope) = latest_envelope {
        emit_explain_envelope(&envelope, format)?;
        return Ok(());
    }

    // Stage 2: registry fallback. Useful for `explain <fm-id>` when
    // the FM is registered but hasn't fired in any run.
    if let Some(spec) = spec {
        let envelope = serde_json::json!({
            "schema_version": "1.0",
            "mode": "registry",
            "finding_id": finding_id,
            "fixer_spec": spec,
            "note": "No matching finding in latest run; showing the FM's static contract from the registry.",
            "next_actions": [
                format!("am doctor fix --only {finding_id} --list --json"),
                fixers::fix_only_command(finding_id),
                "am doctor fixers --format json".to_string(),
                "am doctor capabilities --json".to_string(),
            ],
        });
        emit_explain_envelope(&envelope, format)?;
        return Ok(());
    }

    // Stage 3: not in latest run, not in registry → truly unknown.
    eprintln!("error: finding `{finding_id}` not found in latest run AND not a registered FM.");
    eprintln!(
        "       Run `am doctor fixers` to enumerate registered FM ids, or `{TRIAGE_SCAN_COMMAND}` to list current findings."
    );
    Err(CliError::ExitCode(64))
}

fn emit_explain_envelope(
    envelope: &serde_json::Value,
    format: Option<CliOutputFormat>,
) -> CliResult<()> {
    match format.unwrap_or(CliOutputFormat::Json) {
        CliOutputFormat::Json | CliOutputFormat::Toon | CliOutputFormat::Table => {
            let pretty = serde_json::to_string_pretty(envelope)
                .map_err(|e| CliError::Other(format!("serializing explain: {e}")))?;
            println!("{pretty}");
        }
    }
    Ok(())
}

/// `am doctor selftest` — end-to-end exercise of the chokepoint primitives.
///
/// In an isolated tempdir:
/// 1. WriteFile mutation through `mutate()` (verifies pending+completed
///    actions.jsonl entries, per-mutation seq backup, atomic write).
/// 2. AppendFile mutation (verifies append + O_NOFOLLOW path).
/// 3. Chmod mutation (verifies chmod_via_fd + before_mode/after_mode).
/// 4. Rename mutation (verifies destination-lock + RenameDestinationExists guard).
/// 5. Run undo. Verify byte-identical restoration.
///
/// Reports JSON:
/// ```json
/// {
///   "schema_version": "1.0",
///   "doctor_version": "1.0.0",
///   "tool_version": "0.2.52",
///   "ok": true,
///   "checks": [
///     {"name": "write_file_mutation", "ok": true},
///     {"name": "append_file_mutation", "ok": true},
///     ...
///   ],
///   "duration_ms": 12
/// }
/// ```
///
/// `am doctor fixers` — pass-14 verb. Lists all registered per-FM
/// detector+fixer pairs in this build with their Op pattern, severity,
/// subsystem, and auto-fixable status.
///
/// JSON output is an array of `FixerSpec` from `fixers::registry()`.
/// Table output is a human-readable table for operator browsing.
pub fn handle_fixers(format: Option<CliOutputFormat>) -> CliResult<()> {
    let specs = fixers::registry();
    let fmt = format.unwrap_or_else(|| {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            CliOutputFormat::Table
        } else {
            CliOutputFormat::Json
        }
    });
    match fmt {
        CliOutputFormat::Json | CliOutputFormat::Toon => {
            let envelope = serde_json::json!({
                "schema_version": "1.0",
                "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
                "tool": "am",
                "tool_version": env!("CARGO_PKG_VERSION"),
                "fixers_count": specs.len(),
                "fixers": specs,
            });
            let s = serde_json::to_string_pretty(&envelope)
                .map_err(|e| CliError::Other(format!("serializing fixers: {e}")))?;
            println!("{s}");
        }
        CliOutputFormat::Table => {
            println!(
                "{:6}  {:9}  {:28}  {:14}  {:6}  FM id",
                "Sev", "Auto-fix", "Subsystem", "Op", "Count"
            );
            println!(
                "{:6}  {:9}  {:28}  {:14}  {:6}  -----",
                "---", "--------", "----------------------------", "--------------", "-----"
            );
            for spec in &specs {
                println!(
                    "{:6}  {:9}  {:28}  {:14}  {:6}  {}",
                    spec.severity,
                    if spec.auto_fixable { "yes" } else { "no" },
                    spec.subsystem,
                    spec.op_pattern,
                    "",
                    spec.id,
                );
                println!(
                    "                                                                              {}",
                    spec.one_line_description
                );
            }
            println!();
            println!("Total: {} FM-level fixers registered", specs.len());
        }
    }
    Ok(())
}

/// `am doctor fix --only <fm-id>` — pass-15 verb.
///
/// Routes a single registered FM through the `mutate()` chokepoint.
/// Validates the id against `fixers::registry()`; unknown ids exit 64
/// with a hint listing valid ids. Builds default `DispatchInputs` from
/// `Config::from_env()` + cwd + the operator's well-known config dirs,
/// scaffolds a `.doctor/runs/<run-id>/` directory, runs the dispatcher,
/// and emits a JSON envelope to stdout. Exit codes follow the doctor
/// contract and always equal the envelope's `exit_code`: 0 (clean after
/// the fix, or `--dry-run`), 1 (findings remain and nothing was mutated),
/// 2 (actions taken but findings remain — partial fix), 3 (mutate failed),
/// 4 (refused unsafe / out-of-scope), 64 (unknown id or missing required
/// input).
pub fn handle_fix_only(fm_id: &str, dry_run: bool, yes: bool, _json: bool) -> CliResult<()> {
    use std::sync::Mutex;
    use std::time::Instant;

    let started_at = Instant::now();

    let specs = fixers::registry();
    let Some(spec) = specs.iter().find(|s| s.id == fm_id) else {
        eprintln!("error: unknown FM id `{fm_id}`");
        eprintln!("valid ids (run `am doctor fixers --format json` for the contract):");
        for s in &specs {
            eprintln!("  {} [{}, {}]", s.id, s.severity, s.subsystem);
        }
        return Err(CliError::ExitCode(64));
    };

    if !confirm_mutating_doctor_action_for_only(fm_id, spec.severity, dry_run, yes)? {
        // Suppressing the run on operator decline is *not* an error; emit
        // a structured envelope so wrapper scripts can detect it.
        let envelope = serde_json::json!({
            "schema_version": "1.0",
            "doctor_version": runs::DOCTOR_VERSION,
            "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
            "fm_id": fm_id,
            "skipped": true,
            "reason": "operator declined",
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&envelope)
                .map_err(|e| CliError::Other(format!("serializing fix-only envelope: {e}")))?
        );
        return Ok(());
    }

    let repo_root =
        std::env::current_dir().map_err(|e| CliError::Other(format!("getting cwd: {e}")))?;
    let config = Config::from_env();
    let storage_root = config.storage_root.clone();
    let canonical_mcp_url = canonical_mcp_url_for_config(&config);
    // Every auto-fixable detector in the retained logical-read family must
    // revalidate and mutate while mailbox DB/archive authority is exclusive.
    let _db_mutation_locks = if !dry_run
        && matches!(
            fm_id,
            fixers::inbox_stats_divergence::FM_ID
                | fixers::legacy_fts_residue::FM_ID
                | fixers::orphan_foreign_key_rows::FM_ID
                | fixers::reservation_db_archive_parity::FM_ID
                | fixers::reservation_artifact_normalize::FM_ID
        ) {
        Some(crate::acquire_cli_mailbox_mutation_locks(
            &config.database_url,
            Some(&storage_root),
        )?)
    } else {
        None
    };

    let inputs = fixers::DispatchInputs {
        repo_root: repo_root.clone(),
        archive_roots: enumerate_archive_roots(&storage_root),
        storage_root: Some(storage_root.clone()),
        pid_hint_candidates: default_listener_pid_candidates(&storage_root),
        token_backup_candidates: default_token_backup_candidates(&storage_root),
        mcp_config_candidates: default_mcp_config_candidates(),
        canonical_mcp_url: Some(canonical_mcp_url),
        canonical_bearer_token: config.http_bearer_token.clone(),
        git_detect: build_git_detect_inputs(),
        am_git_binary_detect: build_am_git_binary_detect_inputs(),
        jwt_detect: Some(build_jwt_detect_inputs(&config)),
        port_bind_probe: Some(build_port_bind_probe_inputs(&config)),
        gitignore_target: Some(repo_root.join(".gitignore")),
        db_file_candidates: default_db_file_candidates(),
        doctor_latest_target: Some(runs::doctor_root(&repo_root).join("latest")),
        doctor_runs_dir: Some(runs::doctor_root(&repo_root).join("runs")),
        orphan_run_dir_min_age_override: None,
        // None → each FM falls back to its own canonical DEFAULT_STALE_SECONDS.
        stale_seconds_override: None,
        missing_project_json_detect_override: None,
        // Production: Some(default) invokes the canonical
        // MCP-config-dir walk so the quarantined-bak FM is reachable.
        quarantined_bak_detect: Some(fixers::quarantined_bak_files::DetectInputs::default()),
        // I4 (br-bvq1x.9.4): the unified process-owner snapshot drives the
        // supervisor-respawn-loop and service-manager-divergence FMs.
        process_owner: Some(crate::gather_process_owner_model(&config)),
        search_index_root: fixers::corrupt_search_index::index_root_from_env(),
    };

    let run_id = format!(
        "{}__only_{}",
        runs::now_iso_seconds(),
        short_run_suffix(fm_id),
    );
    let run_dir = if dry_run {
        runs::doctor_root(&repo_root).join("dry-run").join(&run_id)
    } else {
        runs::scaffold_run_dir(&repo_root, &run_id)
            .map_err(|e| CliError::Other(format!("scaffolding run dir: {e}")))?
    };
    // Pass-22: the bypassing call to `runs::ensure_gitignore_entry` that
    // used to live here is gone. The pass-21 FM
    // `fm-archive-state-files-missing-doctor-gitignore-entry` now owns
    // that mutation. Operators invoke it explicitly via
    // `am doctor fix --only <id>` and get the full chokepoint
    // guarantees (verbatim backup, hash-witnessed action, reversible
    // via `am doctor undo`). Doing it here would silently mutate
    // `.gitignore` on every unrelated --only run and the change
    // wouldn't be undone by `am doctor undo` of that run-id.
    let actions_file = if dry_run {
        tempfile::tempfile()
            .map_err(|e| CliError::Other(format!("creating dry-run actions sink: {e}")))?
    } else {
        runs::open_actions_log(&run_dir)
            .map_err(|e| CliError::Other(format!("opening actions.jsonl: {e}")))?
    };

    let mut write_scopes = default_write_scopes();
    write_scopes.push(repo_root.clone());
    write_scopes.push(run_dir.clone());

    let ctx = mutate::MutateContext {
        run_id: run_id.clone(),
        run_dir: run_dir.clone(),
        capabilities: mutate::Capabilities { write_scopes },
        actions_file: Mutex::new(actions_file),
        fixer_id: fm_id.to_string(),
        repo_root: repo_root.clone(),
        dry_run,
        start: started_at,
        extra_locks: Vec::new(),
    };

    let outcome = match fixers::dispatch_only(fm_id, &ctx, &inputs) {
        Ok(o) => o,
        Err(fixers::DispatchError::UnknownFm(id)) => {
            // Registry-validated above, so this is genuinely impossible.
            eprintln!("error: dispatcher reported unknown FM id `{id}` after registry check");
            return Err(CliError::ExitCode(64));
        }
        Err(fixers::DispatchError::MissingInput { fm_id, field }) => {
            eprintln!("error: required input `{field}` missing for FM `{fm_id}`");
            return Err(CliError::ExitCode(64));
        }
        Err(fixers::DispatchError::Mutate(me)) => {
            eprintln!("error: mutate() refused or failed for `{fm_id}`: {me}");
            // `OutOfScope` and `RenameDestinationExists` map to 4 (refused unsafe);
            // everything else maps to 3 (fix failed, possibly rolled back).
            let code = match me {
                mutate::MutateError::OutOfScope(_)
                | mutate::MutateError::RenameDestinationExists(_) => 4,
                _ => 3,
            };
            return Err(CliError::ExitCode(code));
        }
    };

    // Pass-16: in dry-run the dispatcher's `actions_taken` is actually
    // "planned" (chokepoint returned success without writing). Surface
    // both fields explicitly so JSON consumers can pick the right one
    // without needing to inspect `dry_run` first.
    let (actions_taken, actions_planned) = if dry_run {
        (0_usize, outcome.actions_taken)
    } else {
        (outcome.actions_taken, outcome.actions_taken)
    };

    let post_detect = if !dry_run && outcome.actions_taken > 0 {
        match fixers::detect_only(fm_id, &inputs) {
            Ok(detected) => Some(detected),
            Err(err) => {
                eprintln!("warning: post-fix detection failed for `{fm_id}`: {err}");
                None
            }
        }
    } else {
        None
    };
    let remaining_findings = post_detect
        .as_ref()
        .map(|detected| detected.findings_count)
        .unwrap_or(outcome.findings_count);

    // Pass-34D fresh-eyes (Codex F5): decouple "the command
    // succeeded" from "no findings remain." Four cases, using the
    // exit-code table published by `am doctor capabilities`:
    //
    // 1. `--dry-run`: the dry-run itself is the success
    //    condition. Remaining findings are *expected* (the
    //    chokepoint didn't mutate anything). exit_code 0.
    //
    // 2. Nothing was mutated and findings remain (a detect-only
    //    FM, or an auto-fixable FM that skipped every action as
    //    ambiguous): "needs operator action", not a command
    //    failure. exit_code 1 = `findings_present_no_fix`
    //    (matches `am doctor check`'s "findings = 1" convention).
    //
    // 3. Actions were taken but findings remain after the
    //    post-fix detection: exit_code 2 = `fix_partial`.
    //
    // 4. Clean after the fix (or clean to begin with): 0.
    //
    // The process exits with this same code (GH#311): previously
    // the envelope reported `ok: false, exit_code: 1` while the
    // process exited 0, so shell callers had to parse the JSON to
    // notice that drift survived the fix.
    let exit_code: i32 = if dry_run || remaining_findings == 0 {
        0
    } else if actions_taken > 0 {
        2
    } else {
        1
    };
    let ok = exit_code == 0;

    let run_dir_json = if dry_run {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(run_dir.to_string_lossy().into_owned())
    };

    let envelope = serde_json::json!({
        "schema_version": "1.0",
        "doctor_version": runs::DOCTOR_VERSION,
        "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "ok": ok,
        "exit_code": exit_code,
        "fm_id": fm_id,
        "severity": spec.severity,
        "subsystem": spec.subsystem,
        "op_pattern": spec.op_pattern,
        "mode": if dry_run { "dry-run" } else { "fix" },
        "dry_run": dry_run,
        "run_id": run_id,
        "run_dir": run_dir_json,
        "duration_ms": started_at.elapsed().as_millis() as u64,
        "actions_taken": actions_taken,
        "actions_planned": actions_planned,
        "summary": {
            "total_findings": remaining_findings,
            "initial_findings": outcome.findings_count,
            "actions_taken": actions_taken,
            "actions_skipped": outcome.actions_skipped,
        },
        "post_fix": post_detect,
        "outcome": outcome,
    });

    if !dry_run && actions_taken > 0 {
        runs::write_run_artifacts(&run_dir, &run_id, &envelope)
            .map_err(|e| CliError::Other(format!("writing doctor run artifacts: {e}")))?;
        // B3 (br-bvq1x.2.3): seal a tamper-evident chain-of-custody
        // manifest binding actions.jsonl + backups/ under the per-install
        // HMAC key, so `am doctor undo` can prove the run artifacts are
        // the bytes the doctor wrote. Best-effort: a seal failure must not
        // fail an otherwise-successful fix — undo simply falls back to the
        // legacy (unverified) path for an unsealed run.
        if let Err(e) = manifest::seal_run_manifest_default(&run_dir, &run_id) {
            eprintln!("warning: could not seal doctor undo manifest for {run_id}: {e}");
        }
    }

    if !dry_run && outcome.actions_taken > 0 {
        runs::update_latest_symlink(&repo_root, &run_id)
            .map_err(|e| CliError::Other(format!("updating .doctor/latest: {e}")))?;
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&envelope)
            .map_err(|e| CliError::Other(format!("serializing fix-only envelope: {e}")))?
    );
    if exit_code == 0 {
        Ok(())
    } else {
        // Envelope already printed; `CliError::ExitCode` is silent on stderr.
        Err(CliError::ExitCode(exit_code))
    }
}

/// Summary returned to the legacy `archive-normalize` verb after it routes the
/// reservation-artifact portion through the modern `mutate()` chokepoint.
#[derive(Debug, Default, Serialize)]
pub(crate) struct ArchiveNormalizeReservationArtifactOutcome {
    pub findings_count: usize,
    pub actions_taken: usize,
    pub actions_skipped: usize,
    pub quarantined_paths: Vec<PathBuf>,
    pub run_dir: Option<PathBuf>,
}

/// Detect generation-keyed reservation archive artifacts for the
/// `archive-normalize` compatibility verb. Kept separate from the mutation so
/// the command can include these actions in its single confirmation prompt.
///
/// Returns the findings and, separately, the reasons detection could not run
/// for a database (GH#299): a refused or failed diagnostic open used to
/// yield a silent `reservation_artifact_actions: 0`, indistinguishable from
/// "nothing to do".
pub(crate) fn detect_archive_normalize_reservation_artifacts(
    storage_root: &Path,
    database_path: Option<&Path>,
) -> (
    Vec<fixers::reservation_artifact_normalize::ReservationArtifactNormalizeFinding>,
    Vec<String>,
) {
    let Some(database_path) = database_path else {
        return (
            Vec::new(),
            vec![
                "reservation artifact detection skipped: DATABASE_URL does not name a SQLite file"
                    .to_string(),
            ],
        );
    };
    let read_candidates = vec![
        fixers::DoctorDbReadCandidate::open_live_or_explicit_offline(
            database_path,
            "archive-normalize reservation artifact detection",
        ),
    ];
    let mut skipped = Vec::new();
    for candidate in &read_candidates {
        if let Some(error) = candidate.open_error() {
            skipped.push(format!(
                "reservation artifact detection skipped for {}: {error}",
                candidate.target_path().display()
            ));
        } else if candidate.connection().is_some()
            && fixers::reservation_artifact_normalize::read_current_generation_of(candidate)
                .is_none()
        {
            skipped.push(format!(
                "reservation artifact detection skipped for {}: the database carries no db_identity generation (pre-generation mailbox)",
                candidate.target_path().display()
            ));
        }
    }
    let findings = fixers::reservation_artifact_normalize::detect_prepared(
        Some(storage_root),
        &read_candidates,
    );
    (findings, skipped)
}

/// Apply a pre-confirmed `archive-normalize` reservation artifact plan.
///
/// The old verb owns its user confirmation; this helper owns only the doctor
/// run scaffold and the mutation contract. All writes still flow through the
/// same hash-witnessed, undo-reversible `mutate()` chokepoint as `fix --only`.
pub(crate) fn apply_archive_normalize_reservation_artifacts(
    findings: &[fixers::reservation_artifact_normalize::ReservationArtifactNormalizeFinding],
    storage_root: &Path,
    dry_run: bool,
) -> CliResult<ArchiveNormalizeReservationArtifactOutcome> {
    use std::sync::Mutex;
    use std::time::Instant;

    if findings.is_empty() {
        return Ok(ArchiveNormalizeReservationArtifactOutcome::default());
    }

    let mut database_paths: Vec<PathBuf> = findings
        .iter()
        .map(|finding| finding.db_path.clone())
        .collect();
    database_paths.sort();
    database_paths.dedup();
    let _database_mutation_locks: Vec<_> = if dry_run {
        Vec::new()
    } else {
        database_paths
            .iter()
            .map(|path| crate::acquire_doctor_mailbox_activity_lock_for_sqlite_path(path, false))
            .collect::<CliResult<Vec<_>>>()?
    };
    let read_candidates: Vec<_> = database_paths
        .iter()
        .map(|path| {
            fixers::DoctorDbReadCandidate::open_live_or_explicit_offline(
                path,
                "archive-normalize reservation artifact pre-fix source",
            )
        })
        .collect();

    let started_at = Instant::now();
    let repo_root =
        std::env::current_dir().map_err(|e| CliError::Other(format!("getting cwd: {e}")))?;
    let run_id = format!(
        "{}__archive_normalize_reservation_artifacts_{}",
        runs::now_iso_seconds(),
        short_run_suffix(fixers::reservation_artifact_normalize::FM_ID),
    );
    let run_dir = if dry_run {
        runs::doctor_root(&repo_root).join("dry-run").join(&run_id)
    } else {
        runs::scaffold_run_dir(&repo_root, &run_id)
            .map_err(|e| CliError::Other(format!("scaffolding run dir: {e}")))?
    };
    let actions_file = if dry_run {
        tempfile::tempfile()
            .map_err(|e| CliError::Other(format!("creating dry-run actions sink: {e}")))?
    } else {
        runs::open_actions_log(&run_dir)
            .map_err(|e| CliError::Other(format!("opening actions.jsonl: {e}")))?
    };
    let mut write_scopes = default_write_scopes();
    write_scopes.extend([
        repo_root.clone(),
        run_dir.clone(),
        storage_root.to_path_buf(),
    ]);
    let ctx = mutate::MutateContext {
        run_id: run_id.clone(),
        run_dir: run_dir.clone(),
        capabilities: mutate::Capabilities { write_scopes },
        actions_file: Mutex::new(actions_file),
        fixer_id: fixers::reservation_artifact_normalize::FM_ID.to_string(),
        repo_root: repo_root.clone(),
        dry_run,
        start: started_at,
        extra_locks: Vec::new(),
    };

    let mut outcome = ArchiveNormalizeReservationArtifactOutcome {
        findings_count: findings.len(),
        ..ArchiveNormalizeReservationArtifactOutcome::default()
    };
    for finding in findings {
        let Some(candidate) = read_candidates
            .iter()
            .find(|candidate| candidate.target_path() == finding.db_path)
        else {
            outcome.actions_skipped += 1;
            continue;
        };
        let result = fixers::reservation_artifact_normalize::fix_prepared(&ctx, finding, candidate)
            .map_err(|error| {
                CliError::Other(format!(
                    "archive-normalize reservation artifact mutation failed: {error}"
                ))
            })?;
        outcome.actions_taken += result.actions_taken;
        outcome.actions_skipped += result.actions_skipped;
        outcome.quarantined_paths.extend(result.quarantined_paths);
    }

    if !dry_run && outcome.actions_taken > 0 {
        let envelope = serde_json::json!({
            "schema_version": "1.0",
            "doctor_version": runs::DOCTOR_VERSION,
            "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
            "fm_id": fixers::reservation_artifact_normalize::FM_ID,
            "mode": "archive-normalize",
            "run_id": run_id,
            "duration_ms": started_at.elapsed().as_millis() as u64,
            "outcome": &outcome,
        });
        runs::write_run_artifacts(&run_dir, &run_id, &envelope)
            .map_err(|e| CliError::Other(format!("writing doctor run artifacts: {e}")))?;
        if let Err(error) = manifest::seal_run_manifest_default(&run_dir, &run_id) {
            eprintln!("warning: could not seal doctor undo manifest for {run_id}: {error}");
        }
        runs::update_latest_symlink(&repo_root, &run_id)
            .map_err(|e| CliError::Other(format!("updating .doctor/latest: {e}")))?;
        outcome.run_dir = Some(run_dir);
    }

    Ok(outcome)
}

/// Pass-16 verb: `am doctor fix --only <fm-id> --list`.
///
/// Pure-detection variant — runs the FM's detector and prints a JSON
/// envelope of `findings[]` + `actions_planned` without touching the
/// `mutate()` chokepoint. No run-dir is scaffolded, no `actions.jsonl`
/// is written, no advisory locks are taken. Exit codes match
/// `handle_fix_only` for usage errors (64 for unknown id / missing
/// input); the success path always exits 0 — findings ≠ failure.
pub fn handle_fix_only_list(fm_id: &str, _json: bool) -> CliResult<()> {
    use std::time::Instant;

    let started_at = Instant::now();
    let specs = fixers::registry();
    let Some(spec) = specs.iter().find(|s| s.id == fm_id) else {
        eprintln!("error: unknown FM id `{fm_id}`");
        eprintln!("valid ids (run `am doctor fixers --format json` for the contract):");
        for s in &specs {
            eprintln!("  {} [{}, {}]", s.id, s.severity, s.subsystem);
        }
        return Err(CliError::ExitCode(64));
    };

    let repo_root =
        std::env::current_dir().map_err(|e| CliError::Other(format!("getting cwd: {e}")))?;
    let config = Config::from_env();
    let storage_root = config.storage_root.clone();
    let canonical_mcp_url = canonical_mcp_url_for_config(&config);

    let inputs = fixers::DispatchInputs {
        repo_root: repo_root.clone(),
        archive_roots: enumerate_archive_roots(&storage_root),
        storage_root: Some(storage_root.clone()),
        pid_hint_candidates: default_listener_pid_candidates(&storage_root),
        token_backup_candidates: default_token_backup_candidates(&storage_root),
        mcp_config_candidates: default_mcp_config_candidates(),
        canonical_mcp_url: Some(canonical_mcp_url),
        canonical_bearer_token: config.http_bearer_token.clone(),
        git_detect: build_git_detect_inputs(),
        am_git_binary_detect: build_am_git_binary_detect_inputs(),
        jwt_detect: Some(build_jwt_detect_inputs(&config)),
        port_bind_probe: Some(build_port_bind_probe_inputs(&config)),
        gitignore_target: Some(repo_root.join(".gitignore")),
        db_file_candidates: default_db_file_candidates(),
        doctor_latest_target: Some(runs::doctor_root(&repo_root).join("latest")),
        doctor_runs_dir: Some(runs::doctor_root(&repo_root).join("runs")),
        orphan_run_dir_min_age_override: None,
        // None → each FM falls back to its own canonical DEFAULT_STALE_SECONDS.
        stale_seconds_override: None,
        missing_project_json_detect_override: None,
        // Production: Some(default) invokes the canonical
        // MCP-config-dir walk so the quarantined-bak FM is reachable.
        quarantined_bak_detect: Some(fixers::quarantined_bak_files::DetectInputs::default()),
        // I4 (br-bvq1x.9.4): the unified process-owner snapshot drives the
        // supervisor-respawn-loop and service-manager-divergence FMs.
        process_owner: Some(crate::gather_process_owner_model(&config)),
        search_index_root: fixers::corrupt_search_index::index_root_from_env(),
    };

    let outcome = match fixers::detect_only(fm_id, &inputs) {
        Ok(o) => o,
        Err(fixers::DispatchError::UnknownFm(id)) => {
            eprintln!("error: detect_only reported unknown FM id `{id}` after registry check");
            return Err(CliError::ExitCode(64));
        }
        Err(fixers::DispatchError::MissingInput { fm_id, field }) => {
            eprintln!("error: required input `{field}` missing for FM `{fm_id}`");
            return Err(CliError::ExitCode(64));
        }
        Err(fixers::DispatchError::Mutate(me)) => {
            // detect_only doesn't call mutate(), so this is structurally
            // impossible. Treat as an internal invariant violation.
            eprintln!("error: internal — detect_only surfaced a MutateError: {me}");
            return Err(CliError::ExitCode(1));
        }
    };

    let envelope = serde_json::json!({
        "schema_version": "1.0",
        "doctor_version": runs::DOCTOR_VERSION,
        "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "fm_id": fm_id,
        "severity": spec.severity,
        "subsystem": spec.subsystem,
        "op_pattern": spec.op_pattern,
        "mode": "list",
        "duration_ms": started_at.elapsed().as_millis() as u64,
        "findings_count": outcome.findings_count,
        "actions_planned": outcome.actions_planned,
        "findings": outcome.findings,
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&envelope)
            .map_err(|e| CliError::Other(format!("serializing fix-only-list envelope: {e}")))?
    );
    Ok(())
}

/// Pass-24 verb: `am doctor fix --list` (without `--only`).
///
/// Single agent-visible "what's broken across the entire FM surface"
/// call. Iterates `fixers::registry()`, runs each FM's detector via
/// `fixers::detect_only`, and emits a combined JSON envelope without
/// touching the `mutate()` chokepoint at all (no run-dir, no
/// actions.jsonl, no advisory locks).
///
/// FMs whose detector hits a `MissingInput` (e.g., `git_detect` for
/// the known-bad-git FM when `git` isn't on PATH) are recorded in
/// the envelope's `skipped[]` array with the missing field name —
/// agents can decide whether the missing input is recoverable.
///
/// Exit 0 on success regardless of finding count (findings ≠
/// failure). Exit 1 only on internal serialization error.
pub fn handle_fix_list_all(_json: bool) -> CliResult<()> {
    use std::time::Instant;

    let started_at = Instant::now();
    let repo_root =
        std::env::current_dir().map_err(|e| CliError::Other(format!("getting cwd: {e}")))?;
    let config = Config::from_env();
    let storage_root = config.storage_root.clone();
    let canonical_mcp_url = canonical_mcp_url_for_config(&config);

    let inputs = fixers::DispatchInputs {
        repo_root: repo_root.clone(),
        archive_roots: enumerate_archive_roots(&storage_root),
        storage_root: Some(storage_root.clone()),
        pid_hint_candidates: default_listener_pid_candidates(&storage_root),
        token_backup_candidates: default_token_backup_candidates(&storage_root),
        mcp_config_candidates: default_mcp_config_candidates(),
        canonical_mcp_url: Some(canonical_mcp_url),
        canonical_bearer_token: config.http_bearer_token.clone(),
        git_detect: build_git_detect_inputs(),
        am_git_binary_detect: build_am_git_binary_detect_inputs(),
        jwt_detect: Some(build_jwt_detect_inputs(&config)),
        port_bind_probe: Some(build_port_bind_probe_inputs(&config)),
        gitignore_target: Some(repo_root.join(".gitignore")),
        db_file_candidates: default_db_file_candidates(),
        doctor_latest_target: Some(runs::doctor_root(&repo_root).join("latest")),
        doctor_runs_dir: Some(runs::doctor_root(&repo_root).join("runs")),
        orphan_run_dir_min_age_override: None,
        stale_seconds_override: None,
        missing_project_json_detect_override: None,
        // Production: Some(default) invokes the canonical
        // MCP-config-dir walk so the quarantined-bak FM is reachable.
        quarantined_bak_detect: Some(fixers::quarantined_bak_files::DetectInputs::default()),
        // I4 (br-bvq1x.9.4): the unified process-owner snapshot drives the
        // supervisor-respawn-loop and service-manager-divergence FMs.
        process_owner: Some(crate::gather_process_owner_model(&config)),
        search_index_root: fixers::corrupt_search_index::index_root_from_env(),
    };

    let outcome = match fixers::detect_all(&inputs) {
        Ok(o) => o,
        Err(fixers::DispatchError::Mutate(me)) => {
            // detect_all only calls detect_only(), so this is an
            // internal invariant violation rather than user input.
            eprintln!("error: internal — detect_all surfaced a MutateError: {me}");
            return Err(CliError::ExitCode(1));
        }
        Err(fixers::DispatchError::UnknownFm(id)) => {
            eprintln!("error: internal — registry id was not recognized: {id}");
            return Err(CliError::ExitCode(1));
        }
        Err(fixers::DispatchError::MissingInput { fm_id, field }) => {
            eprintln!("error: internal — unaggregated missing input `{field}` for FM `{fm_id}`");
            return Err(CliError::ExitCode(1));
        }
    };

    let envelope = serde_json::json!({
        "schema_version": "1.0",
        "doctor_version": runs::DOCTOR_VERSION,
        "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "mode": "list_all",
        "duration_ms": started_at.elapsed().as_millis() as u64,
        "fm_count": outcome.fm_count,
        "total_findings": outcome.total_findings,
        "total_actions_planned": outcome.total_actions_planned,
        "per_fm": outcome.per_fm,
        "skipped": outcome.skipped,
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&envelope)
            .map_err(|e| CliError::Other(format!("serializing list_all envelope: {e}")))?
    );
    Ok(())
}

/// Prompt-or-bypass helper for `handle_fix_only`. Lifted from
/// `confirm_mutating_doctor_action` in lib.rs so we don't have to
/// expose its internals; matches the same semantics.
fn confirm_mutating_doctor_action_for_only(
    fm_id: &str,
    severity: &str,
    dry_run: bool,
    yes: bool,
) -> CliResult<bool> {
    let prompt = format!(
        "Proceed with `am doctor fix --only {fm_id}` (severity {severity})? This routes mutations through the chokepoint and is reversible via `am doctor undo`.",
    );
    crate::confirm_mutating_doctor_action(&prompt, dry_run, yes)
}

/// One level of children of `<storage_root>/projects/` containing a `.git/`.
fn enumerate_archive_roots(storage_root: &Path) -> Vec<PathBuf> {
    let projects = storage_root.join("projects");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&projects) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.join(".git").exists() {
            out.push(path);
        }
    }
    out
}

/// Common listener.pid hint locations.
fn default_listener_pid_candidates(storage_root: &Path) -> Vec<PathBuf> {
    let mut v = vec![storage_root.join("listener.pid")];
    if let Some(home) = dirs::home_dir() {
        v.push(
            home.join(".local")
                .join("share")
                .join("mcp-agent-mail")
                .join("listener.pid"),
        );
        v.push(home.join(".mcp_agent_mail").join("listener.pid"));
    }
    if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME") {
        v.push(
            PathBuf::from(xdg_state)
                .join("mcp-agent-mail")
                .join("listener.pid"),
        );
    }
    v
}

/// Top-level (non-recursive) backup-suffixed files under the operator's
/// storage root, Agent Mail config dirs, and common MCP client config
/// dirs. Top-level only — recursion is intentionally avoided to keep
/// latency bounded.
///
/// The accepted suffix set is the canonical
/// `fixers::world_readable_token_bak::BACKUP_SUFFIX_HINTS` — referencing
/// the module's `pub const` directly (instead of duplicating the list)
/// keeps the enumeration here structurally aligned with the detector's
/// accept-set. If the detector broadens the accept-set, this enumeration
/// picks it up automatically.
fn token_backup_candidates(storage_root: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![storage_root.to_path_buf()];
    if let Some(home) = home {
        roots.push(home.join(".config").join("mcp-agent-mail"));
        roots.push(home.join(".mcp_agent_mail"));
        roots.push(home.join(".codex"));
        roots.push(home.join(".claude"));
        roots.push(home.join(".cursor"));
        roots.push(home.join(".windsurf"));
        roots.push(home.join(".gemini"));
    }
    let suffixes = fixers::world_readable_token_bak::BACKUP_SUFFIX_HINTS;
    let mut out = Vec::new();
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if suffixes.iter().any(|s| name.ends_with(s)) {
                out.push(p);
            }
        }
    }
    out
}

/// Resolve the canonical SQLite DB file path from
/// `DbPoolConfig::from_env().database_url`. Returns an empty list for
/// `:memory:` URLs or anything we can't parse as a filesystem path.
///
/// Accepts `sqlite:///abs/path/db.sqlite3`,
/// `sqlite:///./relative/db.sqlite3`,
/// `sqlite+aiosqlite:///./path` (legacy Python alias),
/// and bare absolute paths.
fn default_db_file_candidates() -> Vec<PathBuf> {
    let url = mcp_agent_mail_db::DbPoolConfig::from_env().database_url;
    if url == ":memory:" || url.ends_with("/:memory:") {
        return Vec::new();
    }
    // Strip the scheme: `sqlite:///`, `sqlite+aiosqlite:///`, etc.
    let path_str = if let Some(rest) = url.strip_prefix("sqlite+aiosqlite:///") {
        rest.to_string()
    } else if let Some(rest) = url.strip_prefix("sqlite:///") {
        rest.to_string()
    } else if let Some(rest) = url.strip_prefix("sqlite://") {
        // Unusual shape but tolerate.
        rest.to_string()
    } else {
        url.clone()
    };
    if path_str.is_empty() {
        return Vec::new();
    }
    let path = PathBuf::from(path_str);
    // Pass-34 fresh-eyes (Codex F4): return the resolved path
    // even when it doesn't exist. The `empty_or_truncated_db`
    // FM explicitly models `Reason::Missing` for the
    // missing-DB case and needs the path to surface that
    // finding. Detectors that don't want to flag missing files
    // (e.g. `world_readable_storage_db`, `wal_mode_disabled`)
    // check `is_file()` themselves and skip cleanly. The
    // `:memory:` filter above already eliminates non-file URLs.
    vec![path]
}

fn default_token_backup_candidates(storage_root: &Path) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    token_backup_candidates(storage_root, home.as_deref())
}

/// Common MCP client JSON config paths (per-client, no recursion).
fn default_mcp_config_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(home) = dirs::home_dir() {
        // `~/.claude.json` is Claude Code's primary config and the file
        // `claude mcp add` actually writes to (top-level `mcpServers`
        // for user scope, `projects.<path>.mcpServers` for local scope).
        // This is the exact file that drifted in the ts1 401 incident
        // (br-5gfrd); the stale-bearer/wrong-url/duplicate FMs need to
        // see it. Keep `.claude/.mcp.json` too for older layouts.
        v.push(home.join(".claude.json"));
        v.push(home.join(".claude").join(".mcp.json"));
        v.push(home.join(".cursor").join("mcp.json"));
        v.push(home.join(".windsurf").join("mcp_config.json"));
        v.push(home.join(".codex").join("mcp.json"));
        v.push(home.join(".gemini").join("settings.json"));
        v.push(home.join(".opencode.json"));
        v.push(home.join(".factory.mcp.json"));
        v.push(home.join(".cline.mcp.json"));
    }
    v.extend(
        mcp_agent_mail_core::mcp_config::detect_mcp_config_mutation_locations_default()
            .into_iter()
            .map(|location| location.config_path),
    );
    let mut seen = std::collections::HashSet::new();
    v.retain(|path| seen.insert(path.clone()));
    v
}

fn canonical_mcp_url_for_config(config: &Config) -> String {
    crate::check_inbox_server_url(&config.http_host, config.http_port, &config.http_path)
}

/// Shell out to `git --version`, read `AM_GIT_BINARY`. Returns `None` if
/// `git` isn't on PATH (the known-bad-git FM is unreachable in that case).
fn build_git_detect_inputs() -> Option<fixers::known_bad_git_no_override::DetectInputs> {
    use std::process::Command;
    let which_git = Command::new("sh") // ubs:ignore — fixed literal command below has no interpolated input; this local doctor resolves the operator's PATH git
        .arg("-c")
        .arg("command -v git")
        .output()
        .ok()?;
    if !which_git.status.success() {
        return None;
    }
    let system_git_path = PathBuf::from(
        String::from_utf8_lossy(&which_git.stdout)
            .trim()
            .to_string(),
    );
    let out = Command::new(&system_git_path) // ubs:ignore — executable is the operator's PATH git resolved by the fixed command above, not request content
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let system_git_version = git_version_text_from_stdout(&raw);
    let am_git_binary_env = mcp_agent_mail_core::config::infra_env_value("AM_GIT_BINARY");
    let am_git_binary_version = am_git_binary_env
        .as_deref()
        .and_then(|path| Command::new(path).arg("--version").output().ok()) // ubs:ignore — AM_GIT_BINARY is an explicit trusted local executable override being diagnosed
        .filter(|output| output.status.success())
        .map(|output| git_version_text_from_stdout(&String::from_utf8_lossy(&output.stdout)));
    Some(fixers::known_bad_git_no_override::DetectInputs {
        system_git_path,
        system_git_version,
        am_git_binary_env,
        am_git_binary_version,
    })
}

/// Resolve `AM_GIT_BINARY` from the doctor-managed config file
/// (`$XDG_CONFIG_HOME/mcp-agent-mail/config.env`) + process env,
/// and hand off to the `am_git_binary_missing` detector.
///
/// Returns `None` when AM_GIT_BINARY is unset in BOTH surfaces —
/// that case is the territory of `known_bad_git_no_override`, not
/// this FM.
fn build_am_git_binary_detect_inputs() -> Option<fixers::am_git_binary_missing::DetectInputs> {
    let config_env_value = read_am_git_binary_from_config_env();
    let process_env_value = std::env::var("AM_GIT_BINARY").ok();
    if config_env_value.is_none() && process_env_value.is_none() {
        return None;
    }
    Some(fixers::am_git_binary_missing::DetectInputs {
        config_env_value,
        process_env_value,
        home_override: None,
    })
}

/// Build JWT detector inputs from the live `Config`. Secret bytes
/// are NEVER read; only `is_some() && !is_empty()` presence is
/// captured.
fn build_jwt_detect_inputs(config: &Config) -> fixers::jwt_enabled_without_keys::DetectInputs {
    fixers::jwt_enabled_without_keys::DetectInputs {
        http_jwt_enabled: config.http_jwt_enabled,
        http_jwt_algorithms: config.http_jwt_algorithms.clone(),
        http_jwt_secret_present: config
            .http_jwt_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty()),
        http_jwt_jwks_url_present: config
            .http_jwt_jwks_url
            .as_ref()
            .is_some_and(|s| !s.is_empty()),
        http_jwt_issuer: config.http_jwt_issuer.clone(),
        http_jwt_audience: config.http_jwt_audience.clone(),
    }
}

/// Build port-bind-probe inputs from the live `Config`. The
/// detector will try a transient `TcpListener::bind` against
/// host:port to determine whether the address is held.
fn build_port_bind_probe_inputs(
    config: &Config,
) -> fixers::port_bound_by_foreign_process::DetectInputs {
    fixers::port_bound_by_foreign_process::DetectInputs {
        host: config.http_host.clone(),
        port: config.http_port,
    }
}

fn read_am_git_binary_from_config_env() -> Option<String> {
    let cfg_dir = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
    let cfg_path = cfg_dir.join("mcp-agent-mail").join("config.env");
    let contents = std::fs::read_to_string(&cfg_path).ok()?;
    for line in contents.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("AM_GIT_BINARY=") {
            // Strip optional surrounding quotes (dotenv convention).
            let v = rest.trim();
            let unquoted = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(v);
            return Some(unquoted.to_string());
        }
    }
    None
}

fn git_version_text_from_stdout(raw: &str) -> String {
    raw.trim()
        .strip_prefix("git version ")
        .unwrap_or(raw.trim())
        .to_string()
}

/// 6-char hex suffix derived from the FM id; keeps run-ids unique when
/// the same FM is invoked multiple times in the same wall-clock second.
fn short_run_suffix(fm_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(fm_id.as_bytes());
    h.update(b"\0");
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.update(now_ns.to_le_bytes());
    let digest = h.finalize();
    (0..3).map(|i| format!("{:02x}", digest[i])).collect()
}

const SELFTEST_RUN_ID: &str = "selftest__inline";

/// Exit 0 on pass, 1 on fail. For operators after install/upgrade.
pub fn handle_selftest(format: Option<CliOutputFormat>) -> CliResult<()> {
    use std::fs;
    use std::sync::Mutex;
    use std::time::Instant;

    let started_at = Instant::now();
    let td = match tempfile::TempDir::new() {
        Ok(t) => t,
        Err(e) => {
            return Err(CliError::Other(format!("could not create tempdir: {e}")));
        }
    };

    let run_id = SELFTEST_RUN_ID;
    let run_dir = match runs::scaffold_run_dir(td.path(), run_id) {
        Ok(d) => d,
        Err(e) => {
            return Err(CliError::Other(format!("scaffold_run_dir failed: {e}")));
        }
    };
    let actions_file = match runs::open_actions_log(&run_dir) {
        Ok(f) => f,
        Err(e) => {
            return Err(CliError::Other(format!(
                "opening actions.jsonl failed: {e}"
            )));
        }
    };

    let ctx = mutate::MutateContext {
        run_id: run_id.to_string(),
        run_dir: run_dir.clone(),
        capabilities: mutate::Capabilities {
            write_scopes: vec![td.path().to_path_buf()],
        },
        actions_file: Mutex::new(actions_file),
        fixer_id: "selftest".to_string(),
        repo_root: td.path().to_path_buf(),
        dry_run: false,
        start: started_at,
        extra_locks: Vec::new(),
    };

    let mut checks = Vec::<serde_json::Value>::new();
    let mut all_ok = true;

    // Step 1: WriteFile mutation.
    let target_a = td.path().join("alpha.txt");
    fs::write(&target_a, b"alpha original\n").ok();
    let r1 = mutate::mutate(
        &ctx,
        &target_a,
        mutate::Op::WriteFile {
            content: b"alpha new\n".to_vec(),
            mode: 0o644,
        },
    );
    let ok1 = r1.is_ok() && fs::read_to_string(&target_a).ok().as_deref() == Some("alpha new\n");
    all_ok &= ok1;
    checks.push(serde_json::json!({"name": "write_file_mutation", "ok": ok1}));

    // Step 2: AppendFile mutation.
    let r2 = mutate::mutate(
        &ctx,
        &target_a,
        mutate::Op::AppendFile {
            content: b"appended\n".to_vec(),
        },
    );
    let ok2 = r2.is_ok()
        && fs::read_to_string(&target_a).ok().as_deref() == Some("alpha new\nappended\n");
    all_ok &= ok2;
    checks.push(serde_json::json!({"name": "append_file_mutation", "ok": ok2}));

    // Step 3: Chmod mutation.
    //
    // On Unix the chokepoint applies real POSIX mode bits, so we verify the
    // exact `0o600`. On Windows there are no POSIX modes — `Op::Chmod` maps
    // the owner-write bit to the read-only attribute via
    // `platform::set_permission_mode` — so the meaningful check is that the
    // mutation succeeded and the synthesized mode reflects writability
    // (`0o600` carries the owner-write bit ⇒ not read-only ⇒ `permission_mode`
    // reports `0o644`).
    let r3 = mutate::mutate(&ctx, &target_a, mutate::Op::Chmod { mode: 0o600 });
    let chmod_applied = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&target_a)
                .map(|m| m.permissions().mode() & 0o777 == 0o600)
                .unwrap_or(false)
        }
        #[cfg(not(unix))]
        {
            fs::metadata(&target_a)
                .map(|m| crate::doctor::platform::permission_mode(&m) == 0o644)
                .unwrap_or(false)
        }
    };
    let ok3 = r3.is_ok() && chmod_applied;
    all_ok &= ok3;
    checks.push(serde_json::json!({"name": "chmod_mutation", "ok": ok3}));

    // Step 4: Rename mutation (to a quarantine path).
    let target_b = td.path().join("beta.txt");
    fs::write(&target_b, b"beta original\n").ok();
    let quarantine = td.path().join("quarantine_beta.txt");
    let r4 = mutate::mutate(
        &ctx,
        &target_b,
        mutate::Op::Rename {
            to: quarantine.clone(),
        },
    );
    let ok4 = r4.is_ok() && !target_b.exists() && quarantine.exists();
    all_ok &= ok4;
    checks.push(serde_json::json!({"name": "rename_mutation", "ok": ok4}));

    // Drop ctx so actions.jsonl flushes before we read it.
    drop(ctx);

    // Step 5: Verify per-mutation seq backups exist.
    let backups_root = run_dir.join("backups");
    let seq_dirs: Vec<_> = std::fs::read_dir(&backups_root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("seq_"))
        .collect();
    let ok5 = seq_dirs.len() >= 4;
    all_ok &= ok5;
    checks.push(serde_json::json!({
        "name": "per_mutation_seq_backups",
        "ok": ok5,
        "seq_dir_count": seq_dirs.len(),
    }));

    // Step 6: Seal the run, verify it at replay time and check byte-identical recovery.
    let undo_summary = undo::run_selftest_undo(&td);
    let ok6 = undo_summary
        .as_ref()
        .is_ok_and(|s| s.manifest_status == "verified" && s.failures.is_empty())
        && fs::read_to_string(&target_a).ok().as_deref() == Some("alpha original\n")
        && fs::read_to_string(&target_b).ok().as_deref() == Some("beta original\n")
        && !quarantine.exists();
    all_ok &= ok6;
    checks.push(serde_json::json!({
        "name": "undo_round_trip_byte_identical",
        "ok": ok6,
        "manifest_status": undo_summary.as_ref().ok().map(|s| &s.manifest_status),
        "actions_replayed": undo_summary.as_ref().map(|s| s.actions_replayed).unwrap_or(0),
        "failures": undo_summary
            .as_ref()
            .map(|s| s.failures.clone())
            .unwrap_or_else(|error| vec![error.to_string()]),
    }));

    let duration_ms = started_at.elapsed().as_millis() as u64;

    let envelope = serde_json::json!({
        "schema_version": "1.0",
        "doctor_version": runs::DOCTOR_VERSION,
        "doctor_contract_version": runs::DOCTOR_CONTRACT_VERSION,
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "ok": all_ok,
        "checks": checks,
        "duration_ms": duration_ms,
        "tempdir": td.path().to_string_lossy(),
    });

    match format.unwrap_or(CliOutputFormat::Json) {
        CliOutputFormat::Json | CliOutputFormat::Toon | CliOutputFormat::Table => {
            let s = serde_json::to_string_pretty(&envelope)
                .map_err(|e| CliError::Other(format!("serializing selftest: {e}")))?;
            println!("{s}");
        }
    }

    if !all_ok {
        eprintln!("error: doctor selftest had failing checks");
        return Err(CliError::ExitCode(1));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct SupportBundleOptions {
    pub(crate) output_dir: Option<PathBuf>,
    pub(crate) stdout_log: Option<PathBuf>,
    pub(crate) stderr_log: Option<PathBuf>,
    pub(crate) redact_subjects: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct SupportBundleResult {
    pub(crate) schema_version: &'static str,
    pub(crate) bundle_kind: &'static str,
    pub(crate) bundle_path: String,
    pub(crate) manifest_path: String,
    pub(crate) summary_path: String,
    pub(crate) file_count: usize,
    pub(crate) current_recovery_decision: String,
    pub(crate) observed_recovery_command: Option<String>,
}

#[derive(Debug)]
struct SupportRedactionContext {
    storage_root: PathBuf,
    database_path: PathBuf,
    redact_subjects: bool,
}

/// Build a sanitized, shareable incident bundle for mailbox startup/recovery
/// incidents. Unlike the raw forensic bundle captured by repair/reconstruct,
/// this command never copies SQLite databases, message bodies, or attachment
/// contents.
pub fn handle_support_bundle(
    output_dir: Option<PathBuf>,
    stdout_log: Option<PathBuf>,
    stderr_log: Option<PathBuf>,
    redact_subjects: bool,
    format: Option<CliOutputFormat>,
    json: bool,
) -> CliResult<()> {
    let config = Config::from_env();
    let database_url = mcp_agent_mail_db::DbPoolConfig::from_env().database_url;
    let result = create_support_bundle(
        &config,
        &database_url,
        SupportBundleOptions {
            output_dir,
            stdout_log,
            stderr_log,
            redact_subjects,
        },
    )?;

    let format = if json {
        CliOutputFormat::Json
    } else {
        format.unwrap_or(CliOutputFormat::Table)
    };
    match format {
        CliOutputFormat::Json => {
            let body = serde_json::to_string_pretty(&result)
                .map_err(|err| CliError::Other(format!("serializing support bundle: {err}")))?;
            println!("{body}");
        }
        CliOutputFormat::Table | CliOutputFormat::Toon => {
            println!("Support bundle: {}", result.bundle_path);
            println!("Manifest: {}", result.manifest_path);
            println!(
                "Decision: current={} observed={}",
                result.current_recovery_decision,
                result
                    .observed_recovery_command
                    .as_deref()
                    .unwrap_or("unknown")
            );
        }
    }
    Ok(())
}

pub(crate) fn create_support_bundle(
    config: &Config,
    database_url: &str,
    options: SupportBundleOptions,
) -> CliResult<SupportBundleResult> {
    let database_path = crate::resolve_mailbox_activity_sqlite_path(database_url)
        .unwrap_or_else(|_| PathBuf::from("<unresolved-database-path>"));
    let redaction = SupportRedactionContext {
        storage_root: config.storage_root.clone(),
        database_path: database_path.clone(),
        redact_subjects: options.redact_subjects,
    };

    let parent = options
        .output_dir
        .clone()
        .unwrap_or_else(|| config.storage_root.join("doctor").join("support-bundles"));
    reject_symlink_ancestor(&parent, "support bundle output root")?;
    fs::create_dir_all(&parent)?;
    reject_symlink_ancestor(&parent, "support bundle output root")?;

    let bundle_name = format!(
        "support-bundle-{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        std::process::id()
    );
    let bundle_dir = parent.join(bundle_name);
    reject_symlink_ancestor(&bundle_dir, "support bundle directory")?;
    if bundle_dir.exists() {
        return Err(CliError::Other(format!(
            "support bundle destination already exists: {}",
            bundle_dir.display()
        )));
    }
    fs::create_dir(&bundle_dir)?;

    let mut files = Vec::<serde_json::Value>::new();
    let mut omitted = Vec::<serde_json::Value>::new();

    let decision = support_recovery_decision(database_url, &config.storage_root, &redaction);
    let sidecars = support_sqlite_sidecar_metadata(&database_path);
    let latest_forensic = latest_forensic_manifest(&config.storage_root);
    let observed_recovery_command = latest_forensic
        .as_ref()
        .and_then(|path| read_json_file(path).ok())
        .and_then(|value| {
            value
                .get("command")
                .and_then(|command| command.as_str())
                .map(|command| redact_support_text(command, &redaction))
        });

    if let Some(path) = latest_forensic.as_ref() {
        if let Ok(value) = read_json_file(path) {
            let sanitized = redact_support_json(value, &redaction, None);
            write_support_json_file(
                &bundle_dir,
                "reports/latest-forensic-manifest.json",
                &sanitized,
                "sanitized_metadata",
                "raw_forensic_manifest",
                &mut files,
            )?;
        } else {
            omitted.push(serde_json::json!({
                "source": "latest forensic manifest",
                "source_path_class": "raw_forensic_manifest",
                "reason": "unreadable",
            }));
        }

        let summary = path.parent().map(|dir| dir.join("summary.json"));
        if let Some(summary_path) = summary
            && summary_path.exists()
        {
            if let Ok(value) = read_json_file(&summary_path) {
                let sanitized = redact_support_json(value, &redaction, None);
                write_support_json_file(
                    &bundle_dir,
                    "reports/latest-forensic-summary.json",
                    &sanitized,
                    "sanitized_metadata",
                    "raw_forensic_summary",
                    &mut files,
                )?;
            } else {
                omitted.push(serde_json::json!({
                    "source": "latest forensic summary",
                    "source_path_class": "raw_forensic_summary",
                    "reason": "unreadable",
                }));
            }
        }
    } else {
        omitted.push(serde_json::json!({
            "source": "doctor forensic manifest",
            "source_path_class": "raw_forensic_manifest",
            "reason": "no repair/reconstruct forensic bundle found",
        }));
    }

    if let Some(report_path) = latest_doctor_report_path()
        && report_path.exists()
    {
        if let Ok(value) = read_json_file(&report_path) {
            let sanitized = redact_support_json(value, &redaction, None);
            write_support_json_file(
                &bundle_dir,
                "reports/latest-doctor-report.json",
                &sanitized,
                "sanitized_metadata",
                "doctor_run_report",
                &mut files,
            )?;
        } else {
            omitted.push(serde_json::json!({
                "source": "latest doctor report",
                "source_path_class": "doctor_run_report",
                "reason": "unreadable",
            }));
        }
    }

    if let Some(path) = options.stdout_log.as_ref() {
        write_redacted_operator_log(&bundle_dir, "logs/stdout.log", path, &redaction, &mut files)?;
    } else {
        omitted.push(serde_json::json!({
            "source": "stdout log",
            "source_path_class": "operator_supplied_log",
            "reason": "not supplied; pass --stdout-log",
        }));
    }
    if let Some(path) = options.stderr_log.as_ref() {
        write_redacted_operator_log(&bundle_dir, "logs/stderr.log", path, &redaction, &mut files)?;
    } else {
        omitted.push(serde_json::json!({
            "source": "stderr log",
            "source_path_class": "operator_supplied_log",
            "reason": "not supplied; pass --stderr-log",
        }));
    }

    omitted.push(serde_json::json!({
        "source": "SQLite database and sidecars",
        "source_path_class": "local_database_file",
        "reason": "raw mailbox data; use the raw forensic bundle only for local encrypted escalation",
    }));
    omitted.push(serde_json::json!({
        "source": "message bodies and canonical message files",
        "source_path_class": "mail_archive_content",
        "reason": "private message content is excluded by default",
    }));
    omitted.push(serde_json::json!({
        "source": "attachment contents and attachment filenames",
        "source_path_class": "mail_attachment_content",
        "reason": "attachment data and names are redacted by default",
    }));

    // N2 (br-bvq1x.14.2): reliability snapshot. Capture the cheap,
    // always-available diagnostic surfaces this reliability epic added —
    // inline, so an incident responder no longer has to reconstruct
    // "which binary, which mailbox, was the host under pressure, were the
    // TUI/runtime loops alive, who owns the port and the lock" from
    // scattered notes. Every input here is non-mutating and bounded
    // (filesystem/`/proc`/loadavg syscalls + one bounded HTTP probe + one
    // bounded TCP probe), and the whole object is redaction-safe
    // (paths/secrets are scrubbed by `redact_support_json`). Nothing here
    // OPENS the (possibly wedged) database, so the bundle never blocks:
    //
    //   - runtime_identity (J2/J3): which `am`/mailbox/version/PID + the
    //     offline known-bad/obsolete `am_version` verdict.
    //   - host (J1): host-pressure section.
    //   - tui_liveness (I1/I2): TUI/runtime loop heartbeats + liveness
    //     verdict, best-effort over the live server's System Health
    //     payload (an `unreachable` report when the server is down — never
    //     fatal).
    //   - process_owner (I4): the unified five-dimension process-owner
    //     model (expected-service vs actual-process vs port-owner vs
    //     binary-path vs DB-path) plus its classified service-manager
    //     divergences and supervisor-respawn verdict.
    //   - mailbox_ownership (D1): activity-lock owners + PID liveness from
    //     `inspect_mailbox_ownership`, which is filesystem/`/proc`-based and
    //     does NOT open the database (safe even on a wedged mailbox).
    //
    // The one surface still left to a replay command is `am doctor drain
    // --json` (its `safe_to_mutate` probe opens the DB).
    let reliability_runtime_identity = crate::runtime_identity_json(
        &config.storage_root,
        database_url,
        &config.http_host,
        config.http_port,
        Some(&database_path.display().to_string()),
    );
    let reliability_host = mcp_agent_mail_core::host_health::sample_host_health(config);
    let reliability_tui_liveness = crate::robot::fetch_live_tui_liveness(config);
    let reliability_process_owner = crate::gather_process_owner_model(config);
    let reliability_process_owner_divergences =
        crate::doctor::process_owner::classify_service_manager_divergences(
            &reliability_process_owner,
        );
    let reliability_supervisor_respawn = crate::doctor::process_owner::classify_supervisor_respawn(
        &reliability_process_owner,
        crate::doctor::process_owner::DEFAULT_RESPAWN_THRESHOLD,
    );
    let reliability_mailbox_ownership =
        mcp_agent_mail_db::pool::inspect_mailbox_ownership(&database_path, &config.storage_root);
    let reliability_snapshot = serde_json::json!({
        "schema_version": "1.1",
        "section": "reliability_snapshot",
        "captured_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "field_schema": {
            "runtime_identity": "binary_path, version, pid, storage_root, database_url, db_file, http_host, http_port, server_pids, am_version{installed,state[,repair_command,verdict]} (J2/J3)",
            "host": "status, host_pressure_likely, reasons[], disk_free_pct, inodes_free, load_per_cpu, mem_available_pct, db_file_bytes, db_dir_writable, ... (J1)",
            "tui_liveness": "source(live|unreachable), overall(alive|stalled|unknown), loops[{name,state,...}], stalled_loops[], headless_fallback_command, readout_command (I1/I2)",
            "process_owner": "expected_service{manager,installed,active_state,n_restarts,main_pid,configured_host,configured_port}, actual_processes[{pid,binary_path,command,is_python_shadow,executable_deleted,holds_lock,holds_db_file}], port{host,port,class,holder_pids,reachable}, self_binary_path, db_path, storage_root (I4)",
            "process_owner_divergences": "[manager_active_no_server|main_pid_not_owner|unmanaged_server_running|configured_bind_mismatch|python_shadow_owner] (I4)",
            "supervisor_respawn": "null | {manager,n_restarts,threshold,active_state,sub_state,result} (I4)",
            "mailbox_ownership": "disposition, storage_lock_path, sqlite_lock_path, processes[], competing_pids[], supervised_restart_required, detail (D1; fs/proc-based, no DB open)",
            "coordination_via_replay": "am doctor drain --json => {safe_to_mutate, read_only, owner_class} (opens the DB; run separately)",
        },
        "runtime_identity": reliability_runtime_identity,
        "host": reliability_host,
        "tui_liveness": reliability_tui_liveness,
        "process_owner": reliability_process_owner,
        "process_owner_divergences": reliability_process_owner_divergences,
        "supervisor_respawn": reliability_supervisor_respawn,
        "mailbox_ownership": reliability_mailbox_ownership,
    });
    let reliability_snapshot = redact_support_json(reliability_snapshot, &redaction, None);
    write_support_json_file(
        &bundle_dir,
        "reports/reliability-snapshot.json",
        &reliability_snapshot,
        "sanitized_metadata",
        "generated",
        &mut files,
    )?;

    let replay_commands = support_replay_commands();
    let summary = serde_json::json!({
        "schema_version": "1.0",
        "bundle_kind": "doctor_support_bundle",
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "config_shape": {
            "database_url": redact_support_text(database_url, &redaction),
            "database_path": redact_support_text(&database_path.display().to_string(), &redaction),
            "storage_root": redact_support_text(&config.storage_root.display().to_string(), &redaction),
            "http_host": config.http_host,
            "http_port": config.http_port,
            "http_path": config.http_path,
            "http_auth": if config.http_bearer_token.is_some() { "configured" } else { "not_configured" },
            "tui_enabled": config.tui_enabled,
            "interface_mode": std::env::var("AM_INTERFACE_MODE").unwrap_or_else(|_| "unset".to_string()),
        },
        "database": {
            "recovery_decision": decision,
            "sidecars": sidecars,
            "schema_versions": support_schema_versions(database_url, &redaction),
        },
        "latest_forensic": {
            "manifest_found": latest_forensic.is_some(),
            "observed_recovery_command": observed_recovery_command,
        },
        "reliability_snapshot": {
            "file": "reports/reliability-snapshot.json",
            "host_pressure_likely": reliability_snapshot
                .pointer("/host/host_pressure_likely")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            "am_version_state": reliability_snapshot
                .pointer("/runtime_identity/am_version/state")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            // I1/I2: at-a-glance loop liveness so triage sees a stalled TUI
            // without opening the full snapshot.
            "tui_liveness_overall": reliability_snapshot
                .pointer("/tui_liveness/overall")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            // I4: count of service-manager divergences (0 == runtime story
            // consistent). The detail lives in process_owner_divergences[].
            "process_owner_divergence_count": reliability_snapshot
                .pointer("/process_owner_divergences")
                .and_then(|v| v.as_array())
                .map_or(serde_json::Value::Null, |a| {
                    serde_json::Value::from(a.len())
                }),
            "supervisor_respawn_loop": serde_json::Value::Bool(
                !reliability_snapshot
                    .pointer("/supervisor_respawn")
                    .unwrap_or(&serde_json::Value::Null)
                    .is_null(),
            ),
            // D1: who owns the mailbox activity lock (no DB open).
            "mailbox_ownership_disposition": reliability_snapshot
                .pointer("/mailbox_ownership/disposition")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        },
        "redaction": support_redaction_policy(options.redact_subjects),
        "replay_commands": replay_commands,
    });
    write_support_json_file(
        &bundle_dir,
        "summary.json",
        &summary,
        "sanitized_metadata",
        "generated",
        &mut files,
    )?;

    write_support_text_file(
        &bundle_dir,
        "README.md",
        support_bundle_readme(),
        "generated_public_guidance",
        "generated",
        &mut files,
    )?;

    let current_recovery_decision = summary["database"]["recovery_decision"]["decision"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let observed_recovery_command = summary["latest_forensic"]["observed_recovery_command"]
        .as_str()
        .map(ToString::to_string);

    let mut manifest_files = files.clone();
    manifest_files.push(serde_json::json!({
        "path": "manifest.json",
        "redaction_mode": "sanitized_metadata",
        "source_path_class": "generated",
        "bytes": "self",
    }));
    let manifest = serde_json::json!({
        "schema_version": "1.0",
        "bundle_kind": "doctor_support_bundle",
        "tool": "am",
        "tool_version": env!("CARGO_PKG_VERSION"),
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "command": {
            "name": "am doctor support-bundle",
            "args": {
                "redact_subjects": options.redact_subjects,
                "stdout_log_supplied": options.stdout_log.is_some(),
                "stderr_log_supplied": options.stderr_log.is_some(),
            },
        },
        "current_recovery_decision": current_recovery_decision,
        "observed_recovery_command": observed_recovery_command,
        "source_path_classes": {
            "generated": "created by support-bundle",
            "local_database_file": "local SQLite path; raw file omitted",
            "raw_forensic_manifest": "doctor repair/reconstruct forensic manifest; sanitized copy only",
            "raw_forensic_summary": "doctor repair/reconstruct forensic summary; sanitized copy only",
            "doctor_run_report": "latest .doctor report; sanitized copy only",
            "operator_supplied_log": "operator-provided stdout/stderr log; redacted and truncated",
            "mail_archive_content": "message archive content; omitted",
            "mail_attachment_content": "attachment content or filename; omitted",
        },
        "redaction": support_redaction_policy(options.redact_subjects),
        "files": manifest_files,
        "omitted": omitted,
        "replay_commands": support_replay_commands(),
        "safe_sharing_limits": [
            "This bundle is designed for maintainer triage, not public posting.",
            "Raw SQLite files, canonical message files, message bodies, and attachments are omitted.",
            "Review the manifest before sharing; paths and secrets are redacted best-effort.",
        ],
    });
    write_support_json_exact(&bundle_dir.join("manifest.json"), &manifest)?;

    Ok(SupportBundleResult {
        schema_version: "1.0",
        bundle_kind: "doctor_support_bundle",
        bundle_path: bundle_dir.display().to_string(),
        manifest_path: bundle_dir.join("manifest.json").display().to_string(),
        summary_path: bundle_dir.join("summary.json").display().to_string(),
        file_count: files.len() + 1,
        current_recovery_decision,
        observed_recovery_command,
    })
}

fn support_recovery_decision(
    database_url: &str,
    storage_root: &Path,
    redaction: &SupportRedactionContext,
) -> serde_json::Value {
    match crate::doctor_database_fix_strategy_read_only(database_url, storage_root) {
        Ok(crate::DoctorDatabaseFixStrategy::None(detail)) => serde_json::json!({
            "decision": "none",
            "detail": redact_support_text(&detail, redaction),
        }),
        Ok(crate::DoctorDatabaseFixStrategy::Repair(detail)) => serde_json::json!({
            "decision": "repair",
            "detail": redact_support_text(&detail, redaction),
        }),
        Ok(crate::DoctorDatabaseFixStrategy::Reconstruct(detail)) => serde_json::json!({
            "decision": "reconstruct",
            "detail": redact_support_text(&detail, redaction),
        }),
        Err(err) => serde_json::json!({
            "decision": "unavailable",
            "detail": redact_support_text(&err.to_string(), redaction),
        }),
    }
}

fn support_schema_versions(
    database_url: &str,
    redaction: &SupportRedactionContext,
) -> serde_json::Value {
    let sample_from_query =
        |query_fn: &dyn Fn(&str) -> Option<Vec<mcp_agent_mail_db::sqlmodel_core::Row>>| {
            let user_version = query_fn("PRAGMA user_version").and_then(|rows| {
                rows.first()
                    .and_then(|row| row.get_named::<i64>("user_version").ok())
            });
            let sqlite_version =
                query_fn("SELECT sqlite_version() AS sqlite_version").and_then(|rows| {
                    rows.first()
                        .and_then(|row| row.get_named::<String>("sqlite_version").ok())
                });
            serde_json::json!({
                "status": "captured",
                "database_user_version": user_version,
                "sqlite_version": sqlite_version,
            })
        };
    if let Ok(conn) = crate::open_db_sync_read_only_with_database_url(database_url) {
        return sample_from_query(&|sql| conn.query_sync(sql, &[]).ok());
    }
    match crate::open_db_for_doctor_check_read_only_with_context(database_url) {
        Ok(opened) => sample_from_query(&|sql| opened.conn.query_sync(sql, &[]).ok()),
        Err(err) => serde_json::json!({
            "status": "unavailable",
            "detail": redact_support_text(&err.to_string(), redaction),
        }),
    }
}

fn support_sqlite_sidecar_metadata(database_path: &Path) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (kind, path) in [
        ("db", database_path.to_path_buf()),
        (
            "wal",
            PathBuf::from(format!("{}-wal", database_path.display())),
        ),
        (
            "shm",
            PathBuf::from(format!("{}-shm", database_path.display())),
        ),
        (
            "journal",
            PathBuf::from(format!("{}-journal", database_path.display())),
        ),
    ] {
        let value = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => serde_json::json!({
                "status": "omitted",
                "reason": "symlink refused",
            }),
            Ok(meta) => serde_json::json!({
                "status": "present",
                "bytes": meta.len(),
                "readonly": meta.permissions().readonly(),
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::json!({
                "status": "missing",
            }),
            Err(err) => serde_json::json!({
                "status": "unavailable",
                "detail": err.to_string(),
            }),
        };
        map.insert(kind.to_string(), value);
    }
    serde_json::Value::Object(map)
}

fn support_redaction_policy(redact_subjects: bool) -> serde_json::Value {
    serde_json::json!({
        "mode": "support_bundle_sanitized",
        "database_url": "credentials_redacted",
        "auth_tokens": "redacted",
        "env_secrets": "redacted",
        "home_paths": "redacted",
        "storage_and_database_paths": "redacted",
        "message_bodies": "redacted_or_omitted",
        "subjects": if redact_subjects { "redacted" } else { "preserved" },
        "attachments": "contents_and_names_redacted_or_omitted",
        "raw_sqlite": "omitted",
    })
}

fn support_replay_commands() -> Vec<&'static str> {
    vec![
        "am doctor check --json",
        "am doctor repair --dry-run",
        "am doctor reconstruct --dry-run --json",
        "am doctor support-bundle --json",
    ]
}

fn support_bundle_readme() -> &'static str {
    "# MCP Agent Mail Doctor Support Bundle\n\n\
This directory is a sanitized incident bundle for maintainer triage.\n\n\
Safe-sharing limits:\n\n\
- Raw SQLite databases, WAL/SHM/journal sidecars, canonical message files, message bodies, and attachments are not included.\n\
- Operator stdout/stderr logs are redacted and truncated when supplied.\n\
- Subjects are preserved by default; rerun with `--redact-subjects` when subjects may be sensitive.\n\
- Review `manifest.json` before sharing. It lists every included file and every omitted source class.\n\n\
Contents:\n\n\
- `summary.json` — top-level triage view: recovery decision, config shape, and a `reliability_snapshot` quick-projection (host pressure, am-version state, TUI liveness overall, process-owner divergence count, supervisor respawn loop flag, mailbox-ownership disposition).\n\
- `reports/reliability-snapshot.json` — the full reliability snapshot. Its `field_schema` object documents every section. Sections (with the reliability-epic track each comes from):\n\
  - `runtime_identity` (J2/J3): which `am` binary/mailbox/version/PID + the offline known-bad/obsolete `am_version` verdict.\n\
  - `host` (J1): host-pressure section (disk/inode/load/memory + DB file sizes).\n\
  - `tui_liveness` (I1/I2): TUI/runtime loop heartbeats + liveness verdict, best-effort over the live server (`source: unreachable` when no server is up).\n\
  - `process_owner` (I4): the unified five-dimension process-owner model (expected-service vs actual-process vs port-owner vs binary-path vs DB-path), plus `process_owner_divergences` and `supervisor_respawn`.\n\
  - `mailbox_ownership` (D1): activity-lock owners + PID liveness, filesystem/`/proc`-based (does not open the database, so it never blocks).\n\
- `reports/latest-forensic-*.json`, `reports/latest-doctor-report.json` — sanitized copies of the most recent repair/reconstruct forensic artifacts and doctor run, when present.\n\
- `logs/` — redacted, truncated operator stdout/stderr logs (only when supplied via `--stdout-log`/`--stderr-log`).\n\n\
Replay commands (run separately; the drain probe opens the DB):\n\n\
```bash\n\
am doctor check --json\n\
am doctor drain --json   # safe_to_mutate / owner_class (opens the DB)\n\
am doctor repair --dry-run\n\
am doctor reconstruct --dry-run --json\n\
am doctor support-bundle --json\n\
```\n"
}

fn write_support_json_file(
    bundle_dir: &Path,
    rel: &str,
    value: &serde_json::Value,
    redaction_mode: &str,
    source_path_class: &str,
    files: &mut Vec<serde_json::Value>,
) -> CliResult<()> {
    let path = bundle_dir.join(rel);
    write_support_json_exact(&path, value)?;
    record_support_file(bundle_dir, rel, redaction_mode, source_path_class, files)
}

fn write_support_json_exact(path: &Path, value: &serde_json::Value) -> CliResult<()> {
    if path.exists() {
        return Err(CliError::Other(format!(
            "support bundle refusing to overwrite {}",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(value)
        .map_err(|err| CliError::Other(format!("serializing support bundle JSON: {err}")))?;
    fs::write(path, body)?;
    Ok(())
}

fn write_support_text_file(
    bundle_dir: &Path,
    rel: &str,
    body: &str,
    redaction_mode: &str,
    source_path_class: &str,
    files: &mut Vec<serde_json::Value>,
) -> CliResult<()> {
    let path = bundle_dir.join(rel);
    if path.exists() {
        return Err(CliError::Other(format!(
            "support bundle refusing to overwrite {}",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, body)?;
    record_support_file(bundle_dir, rel, redaction_mode, source_path_class, files)
}

fn record_support_file(
    bundle_dir: &Path,
    rel: &str,
    redaction_mode: &str,
    source_path_class: &str,
    files: &mut Vec<serde_json::Value>,
) -> CliResult<()> {
    let path = bundle_dir.join(rel);
    let bytes = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    files.push(serde_json::json!({
        "path": rel,
        "redaction_mode": redaction_mode,
        "source_path_class": source_path_class,
        "bytes": bytes,
    }));
    Ok(())
}

fn write_redacted_operator_log(
    bundle_dir: &Path,
    rel: &str,
    source: &Path,
    redaction: &SupportRedactionContext,
    files: &mut Vec<serde_json::Value>,
) -> CliResult<()> {
    reject_symlink_ancestor(source, "operator log")?;
    let meta = fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() {
        return Err(CliError::Other(format!(
            "operator log is a symlink and will not be followed: {}",
            source.display()
        )));
    }
    let mut file = fs::File::open(source)?;
    let mut bytes = Vec::new();
    let mut limited = file.by_ref().take(512 * 1024 + 1);
    limited.read_to_end(&mut bytes)?;
    let truncated = bytes.len() > 512 * 1024;
    if truncated {
        bytes.truncate(512 * 1024);
    }
    let mut body = String::from_utf8_lossy(&bytes).into_owned();
    body = redact_support_text(&body, redaction);
    if truncated {
        body.push_str("\n<truncated after 512 KiB>\n");
    }
    write_support_text_file(
        bundle_dir,
        rel,
        &body,
        "redacted_truncated_log",
        "operator_supplied_log",
        files,
    )
}

fn read_json_file(path: &Path) -> CliResult<serde_json::Value> {
    reject_symlink_ancestor(path, "JSON evidence")?;
    let body = fs::read_to_string(path)?;
    serde_json::from_str(&body)
        .map_err(|err| CliError::Other(format!("parsing {}: {err}", path.display())))
}

fn latest_forensic_manifest(storage_root: &Path) -> Option<PathBuf> {
    latest_named_file(
        &storage_root.join("doctor").join("forensics"),
        "manifest.json",
    )
}

fn latest_doctor_report_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let doctor_root = runs::doctor_root(&cwd);
    latest_doctor_report_path_for_root(&doctor_root)
}

/// Why a stored `report.json` could not be used as doctor history.
///
/// GH#315: a doctor report is *evidence about a past run*. When that evidence
/// is unreadable we know strictly less than we did before — we do not know
/// that the live mailbox is broken. Every variant here means "unknown", never
/// "unhealthy".
#[derive(Debug, Clone, PartialEq, Eq)]
enum UnusableDoctorReport {
    /// Zero bytes (or only whitespace) on disk.
    Empty,
    /// Present but not valid JSON — truncated writes land here.
    Unparseable(String),
    /// On disk but could not be read at all (permissions, I/O error, or a
    /// refused symlink component).
    Unreadable(String),
    /// Valid JSON that is not a JSON object (array, string, number, null).
    NotAnObject,
    /// A JSON object carrying none of the doctor report's own fields.
    MissingReportFields,
}

impl UnusableDoctorReport {
    fn describe(&self) -> String {
        match self {
            Self::Empty => "zero-byte report".to_string(),
            Self::Unparseable(detail) => format!("malformed JSON ({detail})"),
            Self::Unreadable(detail) => format!("unreadable ({detail})"),
            Self::NotAnObject => "JSON value is not a report object".to_string(),
            Self::MissingReportFields => "JSON object carries no doctor report fields".to_string(),
        }
    }
}

/// Parse a stored doctor report, rejecting anything that cannot be read as one.
///
/// A doctor report always carries at least one of `ok` / `summary` /
/// `exit_code` / `findings` (see [`runs::write_run_artifacts`]). Demanding one
/// of them keeps a stray `{}` — or some unrelated JSON that happens to live at
/// `report.json` — from being scored as a clean run with zero findings.
fn parse_stored_doctor_report(body: &str) -> Result<serde_json::Value, UnusableDoctorReport> {
    if body.trim().is_empty() {
        return Err(UnusableDoctorReport::Empty);
    }
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| UnusableDoctorReport::Unparseable(err.to_string()))?;
    let Some(object) = value.as_object() else {
        return Err(UnusableDoctorReport::NotAnObject);
    };
    const REPORT_FIELDS: [&str; 4] = ["ok", "summary", "exit_code", "findings"];
    if !REPORT_FIELDS
        .iter()
        .any(|field| object.contains_key(*field))
    {
        return Err(UnusableDoctorReport::MissingReportFields);
    }
    Ok(value)
}

/// Read a run's `report.json`, classifying an I/O failure the same way as a
/// parse failure: unreadable evidence, not a mailbox verdict.
fn load_stored_doctor_report(path: &Path) -> Result<serde_json::Value, UnusableDoctorReport> {
    // Same guard `read_json_file` applies to every other piece of JSON
    // evidence: a doctor report is only ever read from inside `.doctor/`.
    if let Err(error) = reject_symlink_ancestor(path, "doctor report") {
        return Err(UnusableDoctorReport::Unreadable(error.to_string()));
    }
    match fs::read_to_string(path) {
        Ok(body) => parse_stored_doctor_report(&body),
        Err(err) => Err(UnusableDoctorReport::Unreadable(err.to_string())),
    }
}

/// Historical reports can grow with the archive. Quick triage must reject
/// oversized evidence instead of turning its metadata preflight into a scan.
const QUICK_TRIAGE_REPORT_MAX_BYTES: u64 = 4 * 1024 * 1024;

fn load_quick_triage_doctor_report(path: &Path) -> Result<serde_json::Value, UnusableDoctorReport> {
    reject_symlink_ancestor(path, "doctor report")
        .map_err(|error| UnusableDoctorReport::Unreadable(error.to_string()))?;
    let bytes = mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        path,
        QUICK_TRIAGE_REPORT_MAX_BYTES,
    )
    .map_err(|error| UnusableDoctorReport::Unreadable(error.to_string()))?;
    let body = std::str::from_utf8(&bytes)
        .map_err(|error| UnusableDoctorReport::Unreadable(error.to_string()))?;
    parse_stored_doctor_report(body)
}

/// A stale run whose report could not be used, with the evidence an operator
/// needs to decide what to do about it.
#[derive(Debug, Clone)]
struct SkippedDoctorReport {
    report_path: PathBuf,
    run_id: String,
    reason: UnusableDoctorReport,
    /// Bytes in the run's `actions.jsonl`. Non-zero means the run recorded
    /// real mutations before dying, so the directory is crash evidence that
    /// must be preserved (never quarantined as no-op scaffolding).
    recorded_action_bytes: u64,
}

impl SkippedDoctorReport {
    fn new(report_path: PathBuf, reason: UnusableDoctorReport) -> Self {
        let run_dir = report_path.parent().map(Path::to_path_buf);
        let run_id = run_dir
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<unknown-run>".to_string());
        let recorded_action_bytes = run_dir
            .map(|dir| dir.join("actions.jsonl"))
            .and_then(|actions| fs::symlink_metadata(&actions).ok())
            .filter(|metadata| metadata.file_type().is_file())
            .map_or(0, |metadata| metadata.len());
        Self {
            report_path,
            run_id,
            reason,
            recorded_action_bytes,
        }
    }
}

/// Every `.doctor/runs/<id>` directory, newest first.
///
/// Run ids are `<ISO8601-seconds>__<hash6>` (see [`runs::derive_run_id`]), so a
/// reverse lexicographic sort is a reverse chronological sort. Symlinked
/// entries are skipped for the same reason [`resolve_latest_doctor_run_dir`]
/// refuses them: a run directory must live inside `.doctor/runs/`.
fn doctor_run_dirs_newest_first(doctor_root: &Path) -> Vec<PathBuf> {
    let runs_dir = doctor_root.join("runs");
    let Ok(entries) = fs::read_dir(&runs_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|file_type| file_type.is_dir() && !file_type.is_symlink())
        })
        .map(|entry| entry.path())
        .collect();
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    dirs
}

/// Walk doctor history newest-first for a report that can actually be read,
/// skipping (and recording) every unusable one along the way.
///
/// `already_skipped` is the report at `.doctor/latest` when it was itself
/// unusable; its run directory is not revisited.
fn newest_usable_doctor_report(
    doctor_root: &Path,
    already_skipped: &[SkippedDoctorReport],
) -> (
    Option<(PathBuf, serde_json::Value)>,
    Vec<SkippedDoctorReport>,
) {
    let mut skipped = Vec::new();
    for run_dir in doctor_run_dirs_newest_first(doctor_root) {
        let report_path = run_dir.join("report.json");
        if already_skipped
            .iter()
            .any(|entry| entry.report_path == report_path)
        {
            continue;
        }
        if reject_symlink_ancestor(&run_dir, "doctor run directory").is_err() {
            continue;
        }
        // A run with no report.json at all is scaffolding or an in-flight run,
        // not damaged evidence; `fm-doctor-state-files-orphan-run-dirs` owns
        // that case. Stay quiet about it here.
        if !fs::symlink_metadata(&report_path).is_ok_and(|metadata| metadata.file_type().is_file())
        {
            continue;
        }
        match load_stored_doctor_report(&report_path) {
            Ok(value) => return (Some((report_path, value)), skipped),
            Err(reason) => skipped.push(SkippedDoctorReport::new(report_path, reason)),
        }
    }
    (None, skipped)
}

/// How many unusable historical reports `am doctor health` lists before it
/// summarizes the rest. `health` is the cheap one-line surface; `am doctor ls`
/// is where a full run inventory belongs.
const MAX_REPORTED_UNUSABLE_REPORTS: usize = 3;

/// Print the operator-facing account of one unusable historical report.
///
/// Deliberately never mutates: `am doctor health` is a read-only probe, and the
/// run directory may hold `actions.jsonl` crash evidence that `am doctor undo`
/// still needs. Quarantining is `am doctor fix`'s job, under the `mutate()`
/// chokepoint.
fn print_skipped_doctor_report(skipped: &SkippedDoctorReport) {
    ftui_runtime::ftui_println!(
        "doctor_history: unusable report at {} ({}); live mailbox verdict above is unaffected",
        skipped.report_path.display(),
        skipped.reason.describe()
    );
    if skipped.recorded_action_bytes > 0 {
        ftui_runtime::ftui_println!(
            "doctor_history: run {} recorded {} of actions before its report was lost — preserved as crash evidence; inspect with: am doctor undo {} --dry-run",
            skipped.run_id,
            crate::format_bytes(skipped.recorded_action_bytes),
            skipped.run_id
        );
    }
}

/// The single recovery instruction for damaged doctor history. Printed once
/// per invocation, however many reports were skipped.
fn print_doctor_history_recovery_hint() {
    ftui_runtime::ftui_println!(
        "doctor_history: next: {TRIAGE_SCAN_COMMAND}  (re-detects from current state; the next fix that changes something writes a fresh report and repoints .doctor/latest; nothing needs to be deleted)"
    );
}

fn latest_doctor_report_path_for_root(doctor_root: &Path) -> Option<PathBuf> {
    let run_dir = resolve_latest_doctor_run_dir(doctor_root)?;
    let report_path = run_dir.join("report.json");
    fs::symlink_metadata(&report_path)
        .ok()
        .filter(|metadata| metadata.file_type().is_file())?;
    Some(report_path)
}

fn resolve_latest_doctor_run_dir(doctor_root: &Path) -> Option<PathBuf> {
    let latest = doctor_root.join("latest");
    let target = fs::read_link(&latest).ok()?;
    let mut components = target.components();
    match components.next()? {
        std::path::Component::Normal(segment) if segment == "runs" => {}
        _ => return None,
    }
    let run_id = match components.next()? {
        std::path::Component::Normal(segment) => segment,
        _ => return None,
    };
    if components.next().is_some() {
        return None;
    }
    let run_dir = doctor_root.join("runs").join(run_id);
    reject_symlink_ancestor(&run_dir, "doctor latest target").ok()?;
    fs::symlink_metadata(&run_dir)
        .ok()
        .filter(|metadata| metadata.file_type().is_dir())?;
    Some(run_dir)
}

fn path_absent_without_following_symlink(path: &Path) -> bool {
    matches!(
        fs::symlink_metadata(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

fn latest_named_file(root: &Path, file_name: &str) -> Option<PathBuf> {
    if !root.exists() {
        return None;
    }
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() || entry.file_name() != file_name {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if latest
            .as_ref()
            .map(|(seen, _)| modified > *seen)
            .unwrap_or(true)
        {
            latest = Some((modified, entry.path().to_path_buf()));
        }
    }
    latest.map(|(_, path)| path)
}

fn reject_symlink_ancestor(path: &Path, label: &str) -> CliResult<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta)
                if meta.file_type().is_symlink()
                    && crate::is_trusted_system_directory_alias(&current) => {}
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CliError::Other(format!(
                    "{label} contains a symlink component and will not be followed: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(CliError::Other(format!(
                    "checking {label} {}: {err}",
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

fn redact_support_json(
    value: serde_json::Value,
    ctx: &SupportRedactionContext,
    key: Option<&str>,
) -> serde_json::Value {
    if let Some(key) = key {
        if support_key_is_body(key) {
            return serde_json::Value::String("<redacted-message-body>".to_string());
        }
        if support_key_is_subject(key) && ctx.redact_subjects {
            return serde_json::Value::String("<redacted-subject>".to_string());
        }
        if support_key_is_attachment(key) {
            return match value {
                serde_json::Value::Array(values) if values.is_empty() => {
                    serde_json::Value::Array(vec![])
                }
                serde_json::Value::Null => serde_json::Value::Null,
                _ => serde_json::json!("<redacted-attachment-metadata>"),
            };
        }
        if support_key_is_secret(key) {
            return serde_json::Value::String("<redacted-secret>".to_string());
        }
    }

    match value {
        serde_json::Value::String(text) => {
            serde_json::Value::String(redact_support_text(&text, ctx))
        }
        serde_json::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(|value| redact_support_json(value, ctx, key))
                .collect(),
        ),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let redacted = redact_support_json(value, ctx, Some(&key));
                    (key, redacted)
                })
                .collect(),
        ),
        other => other,
    }
}

fn support_key_is_body(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "body" | "body_md" | "message_body" | "content"
    )
}

fn support_key_is_subject(key: &str) -> bool {
    key.eq_ignore_ascii_case("subject")
}

fn support_key_is_attachment(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "attachment" || key == "attachments" || key.contains("attachment_path")
}

fn support_key_is_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("token")
        || key.contains("secret")
        || key.contains("password")
        || key.contains("api_key")
        || key.contains("apikey")
        || key.contains("authorization")
        || key.contains("bearer")
        || key == "database_url"
        || key == "http_bearer_token"
}

fn redact_support_text(input: &str, ctx: &SupportRedactionContext) -> String {
    let mut out = input.to_string();
    for raw in [
        ctx.database_path.display().to_string(),
        ctx.storage_root.display().to_string(),
    ] {
        if !raw.is_empty() && raw != "." {
            out = out.replace(&raw, "<redacted-path>");
        }
    }
    if let Some(home) = dirs::home_dir() {
        let home = home.display().to_string();
        if !home.is_empty() {
            out = out.replace(&home, "<home>");
        }
    }

    for (pattern, replacement) in [
        (
            r#"(?i)Bearer\s+[A-Za-z0-9._~+/\-=]+"#,
            "Bearer <redacted-token>",
        ),
        (
            r#"(?i)\b([A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|PASS|KEY|AUTH)[A-Z0-9_]*)\s*(?:=|:|\x{ff1a})\s*([^\s'"]+)"#,
            "$1=<redacted-secret>",
        ),
        (
            r#"(?i)\bDATABASE_URL\s*(?:=|:|\x{ff1a})\s*([^\s'"]+)"#,
            "DATABASE_URL=<redacted-database-url>",
        ),
        (
            r#"(?i)"([^"]*(?:token|secret|password|authorization|bearer)[^"]*)"\s*:\s*"[^"]*""#,
            "\"$1\":\"<redacted-secret>\"",
        ),
        (
            r#"(?i)"database_url"\s*:\s*"[^"]*""#,
            "\"database_url\":\"<redacted-database-url>\"",
        ),
        (
            r#"(?i)"body(?:_md)?"\s*:\s*"[^"]*""#,
            "\"body\":\"<redacted-message-body>\"",
        ),
        (
            r#"(?im)^(body|body_md|message_body)\s*[:=]\s*.*$"#,
            "$1=<redacted-message-body>",
        ),
        (
            r#"(?i)\b(body|body_md|message_body)=\S+"#,
            "$1=<redacted-message-body>",
        ),
        (
            r#"(?is)"attachments?"\s*:\s*\[[^\]]*\]"#,
            "\"attachments\":[\"<redacted-attachment-metadata>\"]",
        ),
        (
            r#"(?i)\battachments?=\S+"#,
            "attachments=<redacted-attachment-metadata>",
        ),
        (r#"([a-zA-Z][a-zA-Z0-9+.-]*://)[^/@\s]+@"#, "$1****@"),
    ] {
        let re = regex::Regex::new(pattern).expect("valid support-bundle redaction regex");
        out = re.replace_all(&out, replacement).into_owned();
    }

    if ctx.redact_subjects {
        for (pattern, replacement) in [
            (
                r#"(?i)"subject"\s*:\s*"[^"]*""#,
                "\"subject\":\"<redacted-subject>\"",
            ),
            (
                r#"(?im)^subject\s*[:=]\s*.*$"#,
                "subject=<redacted-subject>",
            ),
            (r#"(?i)\bsubject=\S+"#, "subject=<redacted-subject>"),
        ] {
            let re = regex::Regex::new(pattern).expect("valid support-bundle subject regex");
            out = re.replace_all(&out, replacement).into_owned();
        }
    }

    out
}

/// Size of a `-wal` file with content that has no `-shm` file beside it, as a
/// killed command or a copy of the mailbox can leave it. Commands open the
/// mailbox read-only first when no server runs, and the engine never creates a
/// missing `-shm` for a reader, so all of them refuse it (br-5f9al).
fn wal_without_shared_index(database_url: &str) -> Option<u64> {
    let path = mcp_agent_mail_db::DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    }
    .sqlite_path()
    .ok()?;
    let sidecars = mcp_agent_mail_db::pool::inspect_mailbox_sidecar_state(Path::new(&path));
    sidecars.wal_bytes.filter(|bytes| {
        !sidecars.shm_exists && *bytes > mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES
    })
}

/// Print `am doctor health` — one-line liveness summary + exit 0/1.
///
/// Cheap. For CI scheduling. Probes the live mailbox first, then reads
/// `.doctor/latest/report.json` if present.
pub fn handle_health(target: &std::path::Path) -> CliResult<()> {
    let config = Config::from_env();
    let probe_target = doctor_live_probe_target(&config);
    if probe_target.source == "live_server" {
        ftui_runtime::ftui_println!(
            "database_target: live_server (using the running MCP server's DATABASE_URL)"
        );
    } else {
        ftui_runtime::ftui_println!(
            "database_target: local_config_unattested (live server config unavailable)"
        );
    }
    let live_health = crate::robot::probe_live_server_mailbox_health(
        &config,
        &probe_target.database_url,
        &probe_target.storage_root,
    )?;
    if let Some(health) = &live_health {
        match health.server_level {
            mcp_agent_mail_core::HealthLevel::Red => {
                ftui_runtime::ftui_println!("fail: {}", health.server_detail);
                return Err(CliError::ExitCode(1));
            }
            mcp_agent_mail_core::HealthLevel::Yellow => {
                // Temporary archive reconciliation remains advisory here;
                // the mailbox checks below still decide whether it is safe.
                ftui_runtime::ftui_println!("warn: {}", health.server_detail);
            }
            mcp_agent_mail_core::HealthLevel::Green => {}
        }
    }
    let mut live_mailbox_degraded = false;
    let served = live_health.is_some();
    let fix_strategy = if live_health.is_some_and(|health| health.mailbox_healthy) {
        Ok(crate::DoctorDatabaseFixStrategy::None(
            "Database passed live server health_check probes".to_string(),
        ))
    } else {
        crate::doctor_database_fix_strategy_read_only(
            &probe_target.database_url,
            &probe_target.storage_root,
        )
    };
    match fix_strategy {
        Ok(crate::DoctorDatabaseFixStrategy::None(_)) => {}
        Ok(crate::DoctorDatabaseFixStrategy::Repair(detail)) => {
            ftui_runtime::ftui_println!(
                "fail: live mailbox needs repair: {detail}; next: am doctor repair --dry-run"
            );
            return Err(CliError::ExitCode(1));
        }
        Ok(crate::DoctorDatabaseFixStrategy::Reconstruct(detail)) => {
            // GH#286: leaked-pages-only is space accounting waste (every
            // b-tree/index intact, all rows readable), not damage — report it
            // as a distinct degraded class with a reclaim remediation instead
            // of the same P0 line as structural corruption, so alert rules can
            // page on damage without drowning in a standing benign condition.
            let classification = if crate::doctor_detail_is_integrity_verdict(&detail) {
                crate::doctor_live_integrity_classification(&probe_target.database_url)
            } else {
                // Archive drift / missing tables / open failures keep the
                // reconstruct verdict regardless of page accounting.
                None
            };
            if let Some(c) = classification.as_ref()
                && c.class == mcp_agent_mail_db::integrity::IntegrityClass::LeakedPagesOnly
            {
                ftui_runtime::ftui_println!(
                    "degraded: live mailbox has {} orphaned page(s) (integrity_class=leaked_pages_only; space accounting only, all rows readable); next: am doctor vacuum",
                    c.leaked_pages
                );
                live_mailbox_degraded = true;
            } else {
                if let Some(c) = classification.as_ref() {
                    ftui_runtime::ftui_println!(
                        "integrity_class: {} ({} structural error(s), {} leaked page(s){})",
                        c.class.as_str(),
                        c.structural_errors,
                        c.leaked_pages,
                        c.first_structural_error
                            .as_deref()
                            .map(|e| format!("; first: {e}"))
                            .unwrap_or_default()
                    );
                }
                ftui_runtime::ftui_println!(
                    "fail: live mailbox needs reconstruct: {detail}; next: am doctor reconstruct --dry-run"
                );
                // GH#287: if the recovery breaker beside the DB records that
                // reconstruct already fails here, say so next to the advice
                // instead of letting the operator loop on a known-failing
                // command.
                if let Some(note) = crate::doctor_recovery_breaker_note(&probe_target.database_url)
                {
                    ftui_runtime::ftui_println!(
                        "note: recovery breaker records {} prior reconstruct failure(s) (tripped={}) at {}: {}",
                        note.consecutive_failures,
                        note.tripped,
                        doctor_unix_seconds_to_rfc3339(note.last_failure_unix),
                        note.reason
                    );
                }
                return Err(CliError::ExitCode(1));
            }
        }
        Err(error) => {
            ftui_runtime::ftui_println!("fail: live mailbox health probe failed: {error}");
            return Err(CliError::ExitCode(1));
        }
    }
    if !served && let Some(bytes) = wal_without_shared_index(&probe_target.database_url) {
        ftui_runtime::ftui_println!(
            "fail: the live mailbox has a -wal file of {bytes} bytes but no -shm file, so \
             commands refuse it while no server runs; next: start the server, or run \
             am doctor repair --yes"
        );
        return Err(CliError::ExitCode(1));
    }

    // A5 (br-bvq1x.1.5): surface corruption-class metrics when any have fired
    // in this process. Counters are process-global atomics, so a fresh CLI
    // invocation usually reads zero; this line is meaningful when the same
    // process already classified an error (e.g. a doctor probe) or in a
    // long-lived host. Stay quiet on a clean slate to avoid healthy-run noise.
    let corruption = mcp_agent_mail_core::global_metrics().corruption.snapshot();
    if corruption.corruption_class_total > 0 {
        ftui_runtime::ftui_println!(
            "corruption_metrics: {} corruption-class error(s), {} integrity detection(s); next: am doctor check --json",
            corruption.corruption_class_total,
            corruption.detections_total
        );
    } else if corruption.detections_total > 0 {
        ftui_runtime::ftui_println!(
            "corruption_metrics: {} integrity detection(s) recorded (no edit-blocking corruption class)",
            corruption.detections_total
        );
    }

    // I2 (br-bvq1x.9.2): when a live server is reachable, surface its per-loop
    // TUI/runtime liveness so a "freeze but still running" symptom classifies
    // without gdb. Quiet (no line) when no server is reachable, matching the
    // "stay silent on a clean slate" ethos above. The mailbox verdict (and exit
    // code) is unaffected — a frozen TUI is an operability finding, not mailbox
    // corruption — but the headless fallback command is printed for recovery.
    let tui_liveness = crate::robot::fetch_live_tui_liveness(&config);
    if tui_liveness.source == "live" {
        let loops = tui_liveness
            .loops
            .iter()
            .map(|entry| format!("{}={}", entry.loop_name, entry.state))
            .collect::<Vec<_>>()
            .join(" ");
        ftui_runtime::ftui_println!("tui_liveness: {} ({loops})", tui_liveness.overall);
        if let Some(command) = tui_liveness.headless_fallback_command.as_deref() {
            ftui_runtime::ftui_println!(
                "tui_liveness: suspected freeze (server alive); next: {command}"
            );
        }
    }

    // GH#333: `fd_exhaustion` tool errors send operators here, so show the live
    // owner's descriptor headroom. Sampled from /proc, which still works when
    // the server can no longer answer. Quiet when no owner runs; imminent
    // exhaustion is a finding.
    let self_pid = std::process::id();
    let mut owner_config = config.clone();
    owner_config
        .database_url
        .clone_from(&probe_target.database_url);
    owner_config
        .storage_root
        .clone_from(&probe_target.storage_root);
    let owner_pids: Vec<u32> = crate::gather_process_owner_model(&owner_config)
        .actual_owner_pids()
        .into_iter()
        .filter(|pid| *pid != self_pid)
        .collect();
    if !owner_pids.is_empty() {
        let descriptors = crate::doctor_server_descriptor_check(&owner_pids);
        ftui_runtime::ftui_println!(
            "server_descriptors: {} ({})",
            descriptors.status,
            descriptors.detail
        );
        if descriptors.status == "fail" {
            return Err(CliError::ExitCode(1));
        }
    }

    let mut reservation_health_failed = false;
    let reservation_parity =
        match crate::open_db_sync_read_only_with_database_url(&probe_target.database_url) {
            Ok(conn) => check_reservation_parity_with_sync_query(&conn, &probe_target.storage_root)
                .map_err(|error| {
                    CliError::Other(format!("reservation parity check failed: {error}"))
                }),
            Err(_) => {
                crate::open_db_for_doctor_check_read_only_with_context(&probe_target.database_url)
                    .and_then(|opened| {
                        check_reservation_parity_with_canonical_conn(
                            &opened.conn,
                            &probe_target.storage_root,
                        )
                        .map_err(|error| {
                            CliError::Other(format!("reservation parity check failed: {error}"))
                        })
                    })
            }
        };
    match reservation_parity {
        Ok(report) => {
            ftui_runtime::ftui_println!("{}", report.health_line());
            if !report.ok {
                if reservation_parity_is_cosmetic(&report) {
                    ftui_runtime::ftui_println!(
                        "warn: reservation parity has {} archive-only drift item(s), within cosmetic threshold {}; live SQLite reservations remain authoritative",
                        report.drift.total(),
                        COSMETIC_RESERVATION_PARITY_DRIFT_THRESHOLD,
                    );
                } else {
                    let release_progress =
                        reservation_reconcile::read_progress(&probe_target.storage_root);
                    let active_progress =
                        active_reservations::read_progress(&probe_target.storage_root);
                    match reservation_parity_reconciling(
                        &report,
                        release_progress.as_ref(),
                        active_progress.as_ref(),
                        mcp_agent_mail_core::timestamps::now_micros(),
                    ) {
                        Ok(note) => ftui_runtime::ftui_println!("{note}"),
                        Err(Some(stalled)) => {
                            ftui_runtime::ftui_println!("{stalled}");
                            reservation_health_failed = true;
                        }
                        Err(None) => reservation_health_failed = true,
                    }
                }
            }
        }
        Err(error) => {
            ftui_runtime::ftui_println!("reservation_parity: not_run ({error})");
        }
    }

    // br-fv0s1: surface the isolated ATC telemetry sidecar (atc.sqlite3) —
    // presence, size, and quick_check integrity. The sidecar is deliberately
    // isolated from the mailbox DB (br-bvq1x.11.7), so a corrupt/large sidecar
    // is observability, not mailbox corruption: this line never changes the
    // health exit code. Quiet on a clean slate (no sidecar => ATC never wrote).
    if let Ok(resolved) =
        mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&probe_target.database_url)
    {
        let sidecar = mcp_agent_mail_db::pool::inspect_atc_sidecar_health(&resolved.canonical_path);
        if sidecar.present {
            let size = crate::format_bytes(sidecar.size_bytes);
            let rows = sidecar
                .experience_rows
                .map_or_else(|| "unknown".to_string(), |count| count.to_string());
            let cap = if config.atc_experience_max_rows > 0 {
                config.atc_experience_max_rows.to_string()
            } else {
                "disabled".to_string()
            };
            let share = sidecar.size_share_basis_points.map_or_else(
                || "unknown".to_string(),
                |basis_points| format!("{}.{:02}%", basis_points / 100, basis_points % 100),
            );
            match sidecar.quick_check_ok {
                Some(true) => {
                    ftui_runtime::ftui_println!(
                        "atc_sidecar: ok rows={rows} cap={cap} size={size} share={share} quick_check=ok"
                    );
                }
                Some(false) => {
                    ftui_runtime::ftui_println!(
                        "atc_sidecar: warn rows={rows} cap={cap} size={size} share={share} quick_check=corrupt ({}); next: am atc reprocess-features --dry-run",
                        sidecar.detail
                    );
                }
                None => {
                    ftui_runtime::ftui_println!(
                        "atc_sidecar: warn rows={rows} cap={cap} size={size} share={share} quick_check=not_run ({})",
                        sidecar.detail
                    );
                }
            }
        }
    }

    // Retention and staging refusal are operational degradation. They must
    // affect this health result without becoming mailbox-corruption claims.
    // Use the exact live mailbox target selected above and the producer's
    // shared count/projected-byte assessment; byte alarms cannot mask refusal.
    let mut backup_health_unavailable_or_blocked = false;
    // Use the serving mailbox's clock even on systems without /proc. Older
    // servers can still use the age of a locally observed mailbox owner.
    if (probe_target.source == "live_server" || !owner_pids.is_empty())
        && !mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&probe_target.database_url)
        && let Ok(resolved) =
            mcp_agent_mail_db::pool::resolve_mailbox_sqlite_path(&probe_target.database_url)
    {
        let backup = PathBuf::from(format!("{}.bak", resolved.canonical_path));
        let owner_age_secs = probe_target.server_uptime_secs.or_else(|| {
            owner_pids
                .iter()
                .filter_map(|pid| crate::process_age_seconds(*pid))
                .max()
        });
        let (status, detail) = inspect_proactive_backup_health(
            &backup,
            probe_target
                .integrity_guard_enabled
                .unwrap_or(config.integrity_guard_enabled),
            probe_target.integrity_guard_enabled.is_some(),
            owner_age_secs,
        );
        ftui_runtime::ftui_println!("proactive_backup: {status} ({detail})");
        backup_health_unavailable_or_blocked = status == "fail";
    }
    match doctor_retention_health(&probe_target) {
        Ok(Some(DoctorRetentionHealth { stats, staging })) => {
            let live_database = stats
                .live_database_bytes
                .map_or_else(|| "unavailable".to_string(), crate::format_bytes);
            let ratio = format_resident_to_live_database_ratio(
                stats.resident_bytes,
                stats.live_database_bytes,
            );
            ftui_runtime::ftui_println!(
                "retention_resident: {} active artifact(s) (recovery_debris={} direct_backups={} reclaimable_staged={}) resident={} live_db={} ratio={} staging_artifacts={} resident_attention={}",
                stats.recovery_debris_artifacts
                    + stats.direct_backup_only_artifacts
                    + stats.proactive_backup_staging.artifacts(),
                stats.recovery_debris_artifacts,
                stats.direct_backup_only_artifacts,
                crate::format_bytes(stats.reclaimable_staging_bytes),
                crate::format_bytes(stats.resident_bytes),
                live_database,
                ratio,
                stats.proactive_backup_staging.artifacts(),
                stats.resident_attention(config.doctor_retention_alert_bytes),
            );
            if stats.resident_attention(config.doctor_retention_alert_bytes) {
                backup_health_unavailable_or_blocked = true;
                ftui_runtime::ftui_println!(
                    "retention_resident: warn retained recovery evidence exceeds the configured absolute and live-database ratio thresholds; inspect the retained evidence and am doctor reclaim --dry-run (lists reclaimable debris only); this is not database corruption"
                );
            }
            match staging.check_budget() {
                Ok(()) => ftui_runtime::ftui_println!(
                    "automatic_backup_staging: ok retained_artifacts={}/{} retained_bytes={} projected_bytes={} byte_limit={}",
                    staging.inventory.artifacts(),
                    mcp_agent_mail_db::recovery_retention::staging::MAX_RETAINED_STAGES,
                    staging.inventory.bytes,
                    staging.projected_bytes,
                    staging.byte_limit,
                ),
                Err(error) => {
                    backup_health_unavailable_or_blocked = true;
                    ftui_runtime::ftui_println!(
                        "automatic_backup_staging: fail (automatic backups refused: {error}); {}",
                        mcp_agent_mail_db::recovery_retention::staging::STAGING_REMEDIATION,
                    );
                }
            }
        }
        Ok(None) => {
            ftui_runtime::ftui_println!(
                "automatic_backup_staging: not_applicable (in-memory mailbox)"
            );
        }
        Err(error) => {
            backup_health_unavailable_or_blocked = true;
            ftui_runtime::ftui_println!(
                "automatic_backup_staging: unavailable ({error}); inspect mailbox paths and permissions; no clean backup staging budget was established"
            );
        }
    }

    // GH#355: metadata that verified backups cannot replace, or a periodic
    // footprint at the producer's limit, silently stopped fresh restore
    // points while this command still reported a healthy mailbox.
    if !mcp_agent_mail_core::disk::is_sqlite_memory_database_url(&probe_target.database_url) {
        match doctor_backup_retention_health(&probe_target) {
            Ok((status, detail)) => {
                ftui_runtime::ftui_println!("backup_retention: {status} ({detail})");
                if status == "fail" {
                    backup_health_unavailable_or_blocked = true;
                }
            }
            Err(error) => {
                backup_health_unavailable_or_blocked = true;
                ftui_runtime::ftui_println!("backup_retention: unavailable ({error})");
            }
        }
    }
    if backup_health_unavailable_or_blocked || reservation_health_failed {
        return Err(CliError::ExitCode(1));
    }

    let root = runs::doctor_root(target);
    let latest = root.join("latest");
    let runs_dir = root.join("runs");

    if path_absent_without_following_symlink(&latest)
        && path_absent_without_following_symlink(&runs_dir)
    {
        if live_mailbox_degraded {
            ftui_runtime::ftui_println!(
                "ok: live mailbox degraded (leaked pages only, reclaimable); no prior runs"
            );
        } else {
            ftui_runtime::ftui_println!("ok: live mailbox healthy; no prior runs");
        }
        return Ok(());
    }

    let report_path = latest_doctor_report_path_for_root(&root);

    let Some(report_path) = report_path else {
        ftui_runtime::ftui_println!("warn: no report.json in latest run");
        // Explicit exit 1: findings are present and no fix was run.
        return Err(CliError::ExitCode(1));
    };

    // GH#315: historical evidence must never be able to abort the live verdict.
    // An old zero-byte or truncated `report.json` used to propagate a bare
    // `parsing report.json: EOF while parsing a value at line 1 column 0` out
    // of `handle_health` *after* every live check had already passed, so a
    // healthy mailbox reported a hard failure with no path and no remedy.
    // Unreadable history means "unknown", so we say exactly that, name the
    // file, keep it on disk, and fall back to the newest report that does
    // parse. Only a report we could actually read may set the exit code.
    let mut skipped: Vec<SkippedDoctorReport> = Vec::new();
    let v = match load_stored_doctor_report(&report_path) {
        Ok(value) => value,
        Err(reason) => {
            skipped.push(SkippedDoctorReport::new(report_path, reason));
            let (fallback, more_skipped) = newest_usable_doctor_report(&root, &skipped);
            skipped.extend(more_skipped);
            for entry in skipped.iter().take(MAX_REPORTED_UNUSABLE_REPORTS) {
                print_skipped_doctor_report(entry);
            }
            let hidden = skipped.len().saturating_sub(MAX_REPORTED_UNUSABLE_REPORTS);
            if hidden > 0 {
                ftui_runtime::ftui_println!(
                    "doctor_history: {hidden} older unusable report(s) not listed; see: am doctor ls"
                );
            }
            print_doctor_history_recovery_hint();
            match fallback {
                Some((path, value)) => {
                    ftui_runtime::ftui_println!(
                        "doctor_history: falling back to the newest readable report at {}",
                        path.display()
                    );
                    value
                }
                None => {
                    // No readable history anywhere. The live mailbox checks
                    // above are the whole verdict — exactly as they are for a
                    // target that never ran doctor at all.
                    if live_mailbox_degraded {
                        ftui_runtime::ftui_println!(
                            "ok: live mailbox degraded (leaked pages only, reclaimable); no readable doctor report"
                        );
                    } else {
                        ftui_runtime::ftui_println!(
                            "ok: live mailbox healthy; no readable doctor report"
                        );
                    }
                    return Ok(());
                }
            }
        }
    };

    let ok = v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
    let total = v
        .get("summary")
        .and_then(|sm| sm.get("total_findings"))
        .and_then(|n| n.as_u64())
        .unwrap_or(0);
    let exit_code = v.get("exit_code").and_then(|n| n.as_i64()).unwrap_or(0);

    if historical_report_has_only_cosmetic_reservation_parity(&v) {
        ftui_runtime::ftui_println!(
            "warn: {} historical reservation-parity finding(s) are archive-only cosmetic drift; exit 0",
            total
        );
        return Ok(());
    }

    if ok && total == 0 {
        ftui_runtime::ftui_println!("ok: 0 findings (last run exit {exit_code})");
        Ok(())
    } else {
        ftui_runtime::ftui_println!(
            "findings_present: {} findings (last run exit {})",
            total,
            exit_code
        );
        // Explicit exit 1: findings are present and no fix was run.
        Err(CliError::ExitCode(1))
    }
}

/// Print `am doctor ls` — list of runs.
pub fn handle_ls(target: &std::path::Path, format: Option<CliOutputFormat>) -> CliResult<()> {
    let runs =
        runs::list_runs(target).map_err(|e| CliError::Other(format!("listing runs: {e}")))?;
    let fmt = format.unwrap_or_else(|| {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            CliOutputFormat::Table
        } else {
            CliOutputFormat::Json
        }
    });
    match fmt {
        CliOutputFormat::Json => {
            let json = serde_json::to_string_pretty(&serde_json::json!({
                "schema_version": "1.0",
                "runs": runs,
                "count": runs.len(),
            }))
            .map_err(|e| CliError::Other(format!("serializing runs: {e}")))?;
            println!("{json}");
        }
        CliOutputFormat::Table | CliOutputFormat::Toon => {
            if runs.is_empty() {
                println!("(no runs)");
            } else {
                println!("{:36}  {:8}  {:8}  findings", "run_id", "exit", "actions");
                for r in &runs {
                    println!(
                        "{:36}  {:8}  {:8}  {}",
                        r.run_id,
                        r.exit_code.map(|c| c.to_string()).unwrap_or("-".into()),
                        r.action_count,
                        r.finding_count.map(|n| n.to_string()).unwrap_or("-".into()),
                    );
                }
            }
        }
    }
    Ok(())
}

/// `am doctor undo <run-id>` (or `latest`).
///
/// Reads `actions.jsonl` in reverse and restores from `backups/`.
pub fn handle_undo(
    target: &std::path::Path,
    run_id_arg: &str,
    dry_run: bool,
    strict: bool,
    format: Option<CliOutputFormat>,
) -> CliResult<()> {
    let run_id = undo::resolve_run_id(target, run_id_arg)
        .ok_or_else(|| CliError::Other(format!("could not resolve run-id '{run_id_arg}'")))?;
    if undo::undo_complete(target, &run_id) {
        // Idempotent.
        let json = serde_json::json!({
            "schema_version": "1.0",
            "run_id": run_id,
            "status": "already_undone",
            "actions_replayed": 0,
            "actions_skipped": 0,
        });
        match format.unwrap_or(CliOutputFormat::Json) {
            CliOutputFormat::Json => {
                let s = serde_json::to_string_pretty(&json)
                    .map_err(|e| CliError::Other(format!("serializing undo result: {e}")))?;
                println!("{s}");
            }
            _ => println!("undo already complete for {}", run_id),
        }
        return Ok(());
    }
    let summary = undo::run_undo(target, &run_id, dry_run, strict)
        // Undo I/O failures use exit 3 (`fix_failed_rolled_back`).
        .map_err(|e| {
            eprintln!("error: undo failed: {e}");
            CliError::ExitCode(3)
        })?;

    let json = serde_json::json!({
        "schema_version": "1.0",
        "run_id": summary.run_id,
        "actions_replayed": summary.actions_replayed,
        "actions_skipped": summary.actions_skipped,
        "failures": summary.failures,
        "manifest_status": summary.manifest_status,
        "dry_run": dry_run,
        "strict": strict,
    });
    match format.unwrap_or(CliOutputFormat::Json) {
        CliOutputFormat::Json => {
            // Avoid unwraps in the user-facing JSON path.
            let s = serde_json::to_string_pretty(&json)
                .map_err(|e| CliError::Other(format!("serializing undo result: {e}")))?;
            println!("{s}");
        }
        _ => println!(
            "undo {}: replayed={} skipped={} failures={} manifest={}",
            summary.run_id,
            summary.actions_replayed,
            summary.actions_skipped,
            summary.failures.len(),
            summary.manifest_status,
        ),
    }

    if !summary.failures.is_empty() {
        // Undo failures use exit 3 (`fix_failed_rolled_back`).
        eprintln!("error: undo had {} failures", summary.failures.len());
        return Err(CliError::ExitCode(3));
    }
    Ok(())
}

/// Compute the canonical write_scopes for `am doctor fix` and `undo`.
///
/// These match `analysis/safety_envelope.md` (Phase 3 synthesis).
pub(crate) fn default_write_scopes() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(home) = dirs::home_dir() {
        v.push(home.join(".config").join("mcp-agent-mail"));
        v.push(home.join(".codex"));
        v.push(home.join(".claude"));
        // Claude Code's primary config is a file beside `.claude`, not
        // inside it. Match the detector's explicit input without granting
        // write authority over the rest of HOME.
        v.push(home.join(".claude.json"));
        v.push(home.join(".gemini"));
        v.push(home.join(".cursor"));
        v.push(home.join(".windsurf"));
        v.push(home.join(".opencode.json"));
        v.push(home.join(".factory.mcp.json"));
        v.push(home.join(".cline.mcp.json"));
        v.push(home.join(".mcp_agent_mail"));
    }
    if let Ok(xdg_config) = std::env::var("XDG_CONFIG_HOME") {
        v.push(PathBuf::from(xdg_config).join("mcp-agent-mail"));
    }
    if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
        v.push(PathBuf::from(xdg_data).join("mcp-agent-mail"));
    }
    // The storage root doctor repairs, as Config resolves it: STORAGE_ROOT from
    // the process env or the authority-checked user envfile (never a project
    // `.env`), else the default. A raw process-env read left an envfile-set
    // root outside the write scope.
    v.push(mcp_agent_mail_core::Config::from_env().storage_root);
    if let Some(home) = dirs::home_dir() {
        v.push(home.join(".local").join("share").join("mcp-agent-mail"));
        v.push(home.join(".mcp_agent_mail_git_mailbox_repo"));
    }
    // Per-repo scope: <cwd>/.doctor/, <cwd>/.git/hooks/, <cwd>/.gitignore
    v.push(PathBuf::from(".doctor"));
    v.push(PathBuf::from(".git/hooks"));
    v.push(PathBuf::from(".gitignore"));
    if let Ok(project) = std::env::current_dir() {
        // Per-FM fix already authorizes its project root, but undo uses
        // these defaults. Admit the same supported project config files
        // without granting undo authority over arbitrary project contents.
        v.extend(project_config_write_scopes(
            &project,
            default_mcp_config_candidates(),
        ));
    }
    v
}

fn project_config_write_scopes(
    project: &Path,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    let Ok(canonical_project) = project.canonicalize() else {
        return Vec::new();
    };
    candidates
        .into_iter()
        .filter(|path| path.starts_with(project))
        .filter_map(|path| mutate::canonicalize_existing_or_parent(&path).ok())
        .filter(|path| path.starts_with(&canonical_project))
        .collect()
}

#[cfg(test)]
fn ensure_private_test_git_root(root: &Path) {
    // RCH places TMPDIR inside its checkout. A fixture must own its nearest
    // Git authority instead of contending on that enclosing repository's
    // nonblocking mutation guard. Preserve explicitly prepared repositories.
    if !root.join(".git").exists() {
        let initialized = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q"])
            .output()
            .expect("initialize private doctor fixture repository");
        assert!(
            initialized.status.success(),
            "fixture git init failed: {}",
            String::from_utf8_lossy(&initialized.stderr)
        );
    }
    let discovered = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .expect("discover doctor fixture Git authority");
    assert!(
        discovered.status.success(),
        "fixture Git discovery failed: {}",
        String::from_utf8_lossy(&discovered.stderr)
    );
    let discovered = String::from_utf8(discovered.stdout).expect("fixture Git root is UTF-8");
    assert_eq!(
        std::fs::canonicalize(discovered.trim()).unwrap(),
        std::fs::canonicalize(root).unwrap(),
        "doctor fixture must not inherit an enclosing Git authority"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    static DOCTOR_HEALTH_STDIO_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

    const FIX_ONLY_LOCK_DB_ENV: &str = "AM_DOCTOR_FIX_ONLY_LOCK_DB";
    const FIX_ONLY_LOCK_READY_ENV: &str = "AM_DOCTOR_FIX_ONLY_LOCK_READY";
    const FIX_ONLY_LOCK_RELEASE_ENV: &str = "AM_DOCTOR_FIX_ONLY_LOCK_RELEASE";
    const FIX_ONLY_LOCK_FM_ENV: &str = "AM_DOCTOR_FIX_ONLY_LOCK_FM";
    const FIX_ONLY_LOCK_HOLDER_TEST: &str =
        "doctor::tests::fix_only_shared_sqlite_lock_holder_child";
    const FIX_ONLY_LOCK_INVOKER_TEST: &str = "doctor::tests::fix_only_exclusive_lock_invoker_child";
    const FIX_ONLY_LOCK_HOLDER_WITNESS: &str = "FIX_ONLY_SHARED_LOCK_HOLDER_RAN";
    const FIX_ONLY_LOCK_REFUSAL_WITNESS: &str = "FIX_ONLY_EXCLUSIVE_LOCK_REFUSED";

    #[test]
    fn proactive_backup_health_fails_on_a_backup_that_stopped_refreshing() {
        // br-31eew (GH#337): blocked refresh and non-standalone backups
        // are actionable even when the main backup is a valid SQLite file.
        let day = 24 * 60 * 60;
        let (status, detail) =
            proactive_backup_health(true, true, Some(25 * day), Some(30 * day), false);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("600h00m old"), "{detail}");
        assert!(detail.contains("companion files"), "{detail}");
        for age in [Some(0), None] {
            let (status, detail) = proactive_backup_health(true, true, age, Some(0), false);
            assert_eq!(status, "fail", "{detail}");
            assert!(
                detail.contains("unavailable for standalone recovery"),
                "{detail}"
            );
        }
        let (status, detail) = proactive_backup_health(true, false, Some(0), Some(0), false);
        assert_eq!(status, "warn", "{detail}");
        assert!(detail.contains("did not report"), "{detail}");
        let (status, detail) =
            proactive_backup_health(true, true, Some(2 * day), Some(3 * day), true);
        assert_eq!(status, "fail", "{detail}");
        assert!(!detail.contains("companion"), "{detail}");
        assert_eq!(
            proactive_backup_health(true, true, None, Some(day), true).0,
            "warn"
        );
        // A server that does not report its guard state: the CLI's own
        // setting is a guess, so a stale backup is a warning, not a failure.
        let (status, detail) =
            proactive_backup_health(true, false, Some(2 * day), Some(3 * day), true);
        assert_eq!(status, "warn", "{detail}");
        assert!(detail.contains("did not report"), "{detail}");
        let (status, detail) = proactive_backup_health(false, false, None, Some(3 * day), true);
        assert_eq!(status, "ok", "{detail}");
        assert!(detail.contains("did not report"), "{detail}");
        assert!(
            !proactive_backup_health(false, true, None, Some(3 * day), true)
                .1
                .contains("did not report")
        );

        // Negative controls: a fresh backup, a server that just started
        // (the guard has not had a cycle yet), an unknown owner age, and a
        // disabled guard are all ok.
        for (age, owner, guard) in [
            (Some(3_600), Some(30 * day), true),
            (Some(30 * day), Some(600), true),
            (Some(30 * day), None, true),
            (None, Some(600), true),
            (Some(30 * day), Some(30 * day), false),
        ] {
            let (status, detail) = proactive_backup_health(guard, true, age, owner, true);
            assert_eq!(status, "ok", "{age:?} {owner:?} {guard}: {detail}");
        }
        assert_eq!(
            proactive_backup_health(false, true, Some(0), Some(0), false).0,
            "ok"
        );
    }

    #[test]
    fn proactive_backup_inspection_distinguishes_an_image_from_an_unusable_entry() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("storage.sqlite3.bak");
        let settled = Some(PROACTIVE_BACKUP_GRACE_SECS);
        let inspect = || inspect_proactive_backup_health(&backup, true, true, settled);
        assert_eq!(
            inspect().0,
            "warn",
            "a missing backup retains the startup policy"
        );
        fs::File::create_new(&backup).unwrap();
        let (status, detail) = inspect();
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("empty"), "{detail}");
        assert_eq!(
            inspect_proactive_backup_health(&backup, false, true, settled).0,
            "ok"
        );
        assert_eq!(
            inspect_proactive_backup_health(&backup, true, false, settled).0,
            "warn"
        );

        fs::write(&backup, b"cut short").unwrap();
        assert!(inspect().1.contains("shorter than a SQLite header"));
        fs::write(&backup, [0; 512]).unwrap();
        assert!(inspect().1.contains("SQLite file signature"));
        fs::rename(&backup, dir.path().join("invalid-image")).unwrap();
        seed_healthy_live_mailbox(&backup);
        assert_eq!(inspect().0, "ok");
        let image = fs::read(&backup).unwrap();
        let page_size = match u16::from_be_bytes([image[16], image[17]]) {
            1 => 65_536,
            size => usize::from(size),
        };
        assert!(image.len() > page_size);
        for (name, len, diagnostic) in [
            ("header-only", 100, "ends within a SQLite page"),
            ("partial-page", image.len() - 1, "ends within a SQLite page"),
            ("missing-page", image.len() - page_size, "of the declared"),
        ] {
            let truncated = dir.path().join(name);
            fs::write(&truncated, &image[..len]).unwrap();
            let (status, detail) = inspect_proactive_backup_health(&truncated, true, true, settled);
            assert_eq!(status, "fail", "{name}: {detail}");
            assert!(detail.contains(diagnostic), "{name}: {detail}");
            assert_eq!(fs::read(truncated).unwrap(), &image[..len]);
        }

        let old_header = dir.path().join("stale-header-count");
        let mut image = image;
        let counter_byte = image[92];
        image[24] = counter_byte.wrapping_add(1);
        image[28..32].copy_from_slice(&u32::MAX.to_be_bytes());
        fs::write(&old_header, &image).unwrap();
        assert_eq!(
            inspect_proactive_backup_health(&old_header, true, true, settled).0,
            "ok",
            "SQLite uses physical size when the change counters disagree"
        );
        let invalid_page_size = dir.path().join("invalid-page-size");
        image[16..18].copy_from_slice(&0u16.to_be_bytes());
        fs::write(&invalid_page_size, &image).unwrap();
        let (status, detail) =
            inspect_proactive_backup_health(&invalid_page_size, true, true, settled);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("invalid SQLite page size"), "{detail}");

        let file = fs::OpenOptions::new().write(true).open(&backup).unwrap();
        let now = SystemTime::now();
        let stale_age = Duration::from_secs(STALE_PROACTIVE_BACKUP_SECS + 60);
        file.set_modified(now - stale_age).unwrap();
        assert_eq!(inspect().0, "fail");
        assert_eq!(
            inspect_proactive_backup_health(&backup, true, true, Some(0)).0,
            "ok"
        );
        file.set_modified(now + stale_age).unwrap();
        let (status, detail) = inspect();
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("future"), "{detail}");
        let (status, detail) = inspect_proactive_backup_health(dir.path(), true, true, settled);
        assert_eq!(status, "fail", "{detail}");
        assert!(
            detail.contains(&dir.path().display().to_string()),
            "{detail}"
        );
        // Windows may reject the directory open before its type can be read.
        #[cfg(unix)]
        assert!(detail.contains("regular"), "{detail}");

        #[cfg(unix)]
        {
            file.set_modified(now).unwrap();
            assert_eq!(inspect().0, "ok", "the symlink target must be usable");
            let link = dir.path().join("linked.bak");
            std::os::unix::fs::symlink(&backup, &link).unwrap();
            let (status, detail) = inspect_proactive_backup_health(&link, true, true, settled);
            assert_eq!(status, "fail", "{detail}");
            assert!(detail.contains("linked.bak"), "{detail}");
        }
    }

    #[test]
    fn backup_retention_health_fails_when_backups_cannot_refresh() {
        use mcp_agent_mail_db::snapshot::SnapshotMetadataState;
        use mcp_agent_mail_server::backup_rotation::PeriodicBackupFootprint;

        let meta = Path::new("/mail/storage.sqlite3.bak.meta.json");
        let footprint = |images, retained_bytes| PeriodicBackupFootprint {
            images,
            retained_bytes,
            projected_bytes: 1024,
            image_limit: 6,
            byte_limit: 512 * 1024 * 1024,
        };
        let healthy = footprint(3, 3 * 1024);

        for state in [
            SnapshotMetadataState::Absent,
            SnapshotMetadataState::Current,
        ] {
            let (status, detail) = backup_retention_health(meta, &state, &healthy, true);
            assert_eq!(status, "ok", "{state:?}: {detail}");
            assert!(detail.contains("backup_images=3/6"), "{detail}");
        }

        // A legacy record is replaced by the next verified backup.
        let (status, detail) =
            backup_retention_health(meta, &SnapshotMetadataState::Legacy, &healthy, true);
        assert_eq!(status, "warn", "{detail}");
        assert!(detail.contains("snapshot_metadata=legacy"), "{detail}");
        assert!(detail.contains("v0.3.13-v0.3.30"), "{detail}");

        // Metadata verified backups refuse to replace stops restore points.
        let unrecognized = SnapshotMetadataState::Unrecognized(
            "snapshot metadata refuses to replace unrecognized regular file".to_string(),
        );
        let (status, detail) = backup_retention_health(meta, &unrecognized, &healthy, true);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains(meta.to_str().unwrap()), "{detail}");
        assert!(detail.contains("move that file aside"), "{detail}");

        // GH#355's mailbox: 784 generations, 24.7 GiB, automatic backups paused.
        // Without current metadata nothing can be deleted until a verified
        // repair backup lands, so the operator is told what to do otherwise.
        let backlog = footprint(784, 24_700 * 1024 * 1024);
        let (status, detail) =
            backup_retention_health(meta, &SnapshotMetadataState::Legacy, &backlog, true);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("backup_images=784/6"), "{detail}");
        assert!(detail.contains("automatic backups are paused"), "{detail}");
        assert!(detail.contains("one verified repair backup"), "{detail}");
        assert!(
            detail.contains("remove old timestamped .bak files"),
            "{detail}"
        );
        let (status, detail) =
            backup_retention_health(meta, &SnapshotMetadataState::Current, &backlog, true);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("bounded batch"), "{detail}");
        assert!(detail.contains("stops falling"), "{detail}");
        assert!(!detail.contains("one verified repair backup"), "{detail}");
        let (status, detail) =
            backup_retention_health(meta, &SnapshotMetadataState::Current, &backlog, false);
        assert_eq!(status, "fail", "{detail}");
        assert!(detail.contains("removed by hand"), "{detail}");

        // The byte limit alone also pauses the producer.
        let (status, detail) = backup_retention_health(
            meta,
            &SnapshotMetadataState::Current,
            &footprint(2, 512 * 1024 * 1024),
            true,
        );
        assert_eq!(status, "fail", "{detail}");
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_reports_snapshot_metadata_that_blocks_backups() {
        // GH#355: a stale sidecar blocked rotation and every verified backup
        // while `am doctor health` printed "ok: live mailbox healthy".
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        /// (label, sidecar, .bak generations, exits 1, expected output)
        type Case = (
            &'static str,
            Option<&'static str>,
            usize,
            bool,
            &'static [&'static str],
        );
        let cases: [Case; 4] = [
            (
                "clean",
                None,
                0,
                false,
                &["backup_retention: ok", "snapshot_metadata=none"],
            ),
            (
                "legacy record, no backlog",
                Some("legacy"),
                2,
                false,
                &["backup_retention: warn", "snapshot_metadata=legacy"],
            ),
            (
                "unrecognized record",
                Some("unrecognized"),
                2,
                true,
                &["backup_retention: fail", "move that file aside"],
            ),
            (
                "legacy record with a stranded backlog",
                Some("legacy"),
                40,
                true,
                &[
                    "backup_retention: fail",
                    "snapshot_metadata=legacy",
                    "backup_images=40/",
                    "automatic backups are paused",
                ],
            ),
        ];
        for (label, metadata, generations, fails, expected) in cases {
            let target = tempfile::tempdir().unwrap();
            let storage_root = tempfile::tempdir().unwrap();
            let db_path = storage_root.path().join("storage.sqlite3");
            let db_url = format!("sqlite:///{}", db_path.display());
            seed_healthy_live_mailbox(&db_path);
            let meta_path = storage_root.path().join("storage.sqlite3.bak.meta.json");
            // The v0.3.30 shape from the report: no schema, size or SHA-256.
            let meta_bytes = metadata.map(|kind| match kind {
                "legacy" => serde_json::to_vec_pretty(&serde_json::json!({
                    "created_us": 1_789_546_475_731_049_i64,
                    "integrity_verified": true,
                    "integrity_kind": "integrity_check",
                    "schema_version": 1,
                    "row_counts": {"agents": 21, "messages": 5257},
                    "source_path": db_path.to_str().unwrap(),
                    "snapshot_path": format!("{}.bak", db_path.display()),
                    "binary_version": "0.3.30"
                }))
                .unwrap(),
                _ => b"operator evidence, not snapshot metadata".to_vec(),
            });
            if let Some(bytes) = &meta_bytes {
                fs::write(&meta_path, bytes).unwrap();
            }
            if generations > 0 {
                fs::copy(&db_path, storage_root.path().join("storage.sqlite3.bak")).unwrap();
            }
            for index in 1..generations {
                fs::copy(
                    &db_path,
                    storage_root
                        .path()
                        .join(format!("storage.sqlite3.bak.20260921_{index:06}")),
                )
                .unwrap();
            }

            let (result, output) =
                run_health_capturing(target.path(), &db_url, storage_root.path());

            for needle in expected {
                assert!(output.contains(needle), "{label}: {needle:?} in:\n{output}");
            }
            if fails {
                assert!(
                    matches!(result, Err(CliError::ExitCode(1))),
                    "{label}: {result:?}\n{output}"
                );
                assert!(
                    !output.contains("ok: live mailbox healthy"),
                    "{label}:\n{output}"
                );
            } else {
                assert!(result.is_ok(), "{label}: {result:?}\n{output}");
                assert!(
                    output.contains("ok: live mailbox healthy"),
                    "{label}:\n{output}"
                );
            }
            // Health is read-only: the metadata is reported, never replaced.
            if let Some(bytes) = meta_bytes {
                assert_eq!(fs::read(&meta_path).unwrap(), bytes, "{label}");
            }
        }
    }

    // ---- GH#315: stale unusable doctor reports must not break live health ----

    /// One synthetic `.doctor/runs/<id>`: (run id, `report.json` bytes,
    /// `actions.jsonl` bytes). `None` means the file is absent.
    #[cfg(unix)]
    type DoctorRunFixture<'a> = (&'a str, Option<&'a [u8]>, Option<&'a [u8]>);

    /// Build a healthy live mailbox plus a `.doctor` history whose `latest`
    /// symlink points at `run_id`. Returns (target, storage_root, db_url).
    #[cfg(unix)]
    fn seed_health_target_with_latest_run(
        runs: &[DoctorRunFixture<'_>],
        latest_run_id: &str,
    ) -> (tempfile::TempDir, tempfile::TempDir, String) {
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let doctor_root = target.path().join(".doctor");
        for (run_id, report, actions) in runs {
            let run_dir = doctor_root.join("runs").join(run_id);
            fs::create_dir_all(&run_dir).unwrap();
            if let Some(bytes) = report {
                fs::write(run_dir.join("report.json"), bytes).unwrap();
            }
            if let Some(bytes) = actions {
                fs::write(run_dir.join("actions.jsonl"), bytes).unwrap();
            }
        }
        std::os::unix::fs::symlink(
            Path::new("runs").join(latest_run_id),
            doctor_root.join("latest"),
        )
        .unwrap();

        (target, storage_root, db_url)
    }

    #[cfg(unix)]
    fn run_health_capturing(
        target: &std::path::Path,
        db_url: &str,
        storage_root: &std::path::Path,
    ) -> (CliResult<()>, String) {
        let storage_root_s = storage_root.display().to_string();
        let capture = ftui_runtime::StdioCapture::install().expect("install stdio capture");
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", db_url),
                ("STORAGE_ROOT", &storage_root_s),
                // Unused port so the TUI-liveness probe stays quiet.
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target),
        );
        let output = capture.drain_to_string();
        drop(capture);
        (result, output)
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_survives_zero_byte_stale_report() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let run_id = "2026-08-28T00-00-00Z__empty0";
        let (target, storage_root, db_url) = seed_health_target_with_latest_run(
            &[(run_id, Some(b""), Some(b"{\"op\":\"rename\"}\n"))],
            run_id,
        );

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            result.is_ok(),
            "a zero-byte stale report must not fail a healthy live mailbox: {result:?}\n{output}"
        );
        assert!(
            output.contains(run_id),
            "health must name the offending report path:\n{output}"
        );
        assert!(
            output.contains("am doctor"),
            "health must offer a concrete recovery action:\n{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_survives_truncated_stale_report() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let run_id = "2026-08-28T00-00-00Z__trunc0";
        let (target, storage_root, db_url) = seed_health_target_with_latest_run(
            &[(run_id, Some(br#"{"ok":true,"summary":{"total_find"#), None)],
            run_id,
        );

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            result.is_ok(),
            "a truncated stale report must not fail a healthy live mailbox: {result:?}\n{output}"
        );
        assert!(
            output.contains("unusable report at") && output.contains(run_id),
            "health must name the offending report:\n{output}"
        );
        assert!(
            output.contains("malformed JSON"),
            "health must classify the damage:\n{output}"
        );
        assert!(
            output.contains("ok: live mailbox healthy; no readable doctor report"),
            "health must state the live verdict separately:\n{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_rejects_valid_json_that_is_not_a_report() {
        // Valid JSON of the wrong shape used to be scored as a *clean* run:
        // `ok` missing -> false, `total_findings` missing -> 0, producing a
        // bogus "findings_present: 0 findings" exit 1.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        for (label, body, expect) in [
            ("array", &b"[1,2,3]"[..], "not a report object"),
            ("empty-object", &b"{}"[..], "no doctor report fields"),
            (
                "unrelated-object",
                &br#"{"hello":"world"}"#[..],
                "no doctor report fields",
            ),
        ] {
            let run_id = "2026-08-28T00-00-00Z__shape0";
            let (target, storage_root, db_url) =
                seed_health_target_with_latest_run(&[(run_id, Some(body), None)], run_id);

            let (result, output) =
                run_health_capturing(target.path(), &db_url, storage_root.path());

            assert!(
                result.is_ok(),
                "{label}: wrong-shape report must not fail a healthy mailbox: {result:?}\n{output}"
            );
            assert!(
                output.contains(expect),
                "{label}: expected {expect:?} in:\n{output}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_falls_back_to_the_newest_readable_report() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let newest = "2026-08-28T00-00-00Z__empty0";
        let middle = "2026-08-20T00-00-00Z__empty1";
        let oldest = "2026-08-01T00-00-00Z__clean0";
        let (target, storage_root, db_url) = seed_health_target_with_latest_run(
            &[
                (newest, Some(b""), None),
                (middle, Some(b"not json at all"), None),
                (
                    oldest,
                    Some(br#"{"ok":true,"summary":{"total_findings":0},"exit_code":0}"#),
                    None,
                ),
            ],
            newest,
        );

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            result.is_ok(),
            "a readable older report should decide the verdict: {result:?}\n{output}"
        );
        assert!(
            output.contains("falling back to the newest readable report")
                && output.contains(oldest),
            "health must say which report it fell back to:\n{output}"
        );
        assert!(
            output.contains(newest) && output.contains(middle),
            "both skipped reports must stay visible:\n{output}"
        );
        assert!(
            output.contains("ok: 0 findings (last run exit 0)"),
            "the fallback report's verdict must be used:\n{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_fallback_still_reports_real_findings() {
        // The tolerance is for *unreadable* history only. A readable report
        // carrying findings must still exit 1.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let newest = "2026-08-28T00-00-00Z__empty0";
        let oldest = "2026-08-01T00-00-00Z__dirty0";
        let (target, storage_root, db_url) = seed_health_target_with_latest_run(
            &[
                (newest, Some(b""), None),
                (
                    oldest,
                    Some(br#"{"ok":false,"summary":{"total_findings":4},"exit_code":1}"#),
                    None,
                ),
            ],
            newest,
        );

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "findings in the fallback report must still exit 1: {result:?}\n{output}"
        );
        assert!(
            output.contains("findings_present: 4 findings"),
            "the fallback report's findings must be reported:\n{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_preserves_and_surfaces_recorded_actions() {
        // The reported case: report.json zero-byte, actions.jsonl non-empty.
        // The action log is crash evidence — never disposable scaffolding —
        // so health must name it, point at undo, and leave every byte alone.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let run_id = "2026-08-28T00-00-00Z__actions";
        let actions = br#"{"seq":1,"op":"rename","before":"a","after":"b"}
{"seq":2,"op":"chmod","before":"0666","after":"0600"}
"#;
        let (target, storage_root, db_url) =
            seed_health_target_with_latest_run(&[(run_id, Some(b""), Some(actions))], run_id);
        let actions_path = target
            .path()
            .join(".doctor/runs")
            .join(run_id)
            .join("actions.jsonl");
        let report_path = target
            .path()
            .join(".doctor/runs")
            .join(run_id)
            .join("report.json");

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            result.is_ok(),
            "a healthy mailbox must not fail on lost history: {result:?}\n{output}"
        );
        assert!(
            output.contains("recorded") && output.contains("crash evidence"),
            "recorded actions must be surfaced:\n{output}"
        );
        assert!(
            output.contains(&format!("am doctor undo {run_id} --dry-run")),
            "health must offer the undo inspection path:\n{output}"
        );
        assert!(
            output.contains("am doctor"),
            "health must offer the regeneration path:\n{output}"
        );
        assert_eq!(
            fs::read(&actions_path).unwrap(),
            actions.to_vec(),
            "health must never touch the recorded action log"
        );
        assert!(
            report_path.exists(),
            "health must leave the damaged report on disk"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_keeps_a_healthy_history_green() {
        // Control: an intact report must behave exactly as before.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let run_id = "2026-08-28T00-00-00Z__clean0";
        let (target, storage_root, db_url) = seed_health_target_with_latest_run(
            &[(
                run_id,
                Some(br#"{"ok":true,"summary":{"total_findings":0},"exit_code":0}"#),
                None,
            )],
            run_id,
        );

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            result.is_ok(),
            "healthy history must pass: {result:?}\n{output}"
        );
        assert!(
            output.contains("ok: 0 findings (last run exit 0)"),
            "healthy history keeps its verdict line:\n{output}"
        );
        assert!(
            !output.contains("doctor_history:"),
            "a healthy history must stay quiet:\n{output}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_keeps_exit_one_for_a_dangling_latest_symlink() {
        // `.doctor/latest` pointing at a run that does not exist resolves to
        // no report at all. That is the orphan-run-dir case owned by
        // `fm-doctor-state-files-orphan-run-dirs`, and it deliberately keeps
        // its long-standing exit 1 — this change only relaxes *damaged*
        // reports, never missing ones.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let doctor_root = target.path().join(".doctor");
        fs::create_dir_all(doctor_root.join("runs")).unwrap();
        std::os::unix::fs::symlink(
            Path::new("runs").join("2026-08-28T00-00-00Z__missing"),
            doctor_root.join("latest"),
        )
        .unwrap();

        let (result, output) = run_health_capturing(target.path(), &db_url, storage_root.path());

        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "a dangling latest symlink keeps exit 1: {result:?}\n{output}"
        );
        assert!(
            output.contains("no report.json in latest run"),
            "the existing orphan-run diagnostic must be preserved:\n{output}"
        );
    }

    #[test]
    fn parse_stored_doctor_report_classifies_every_damage_shape() {
        assert_eq!(
            parse_stored_doctor_report(""),
            Err(UnusableDoctorReport::Empty)
        );
        assert_eq!(
            parse_stored_doctor_report("   \n\t "),
            Err(UnusableDoctorReport::Empty)
        );
        assert!(matches!(
            parse_stored_doctor_report(r#"{"ok":true"#),
            Err(UnusableDoctorReport::Unparseable(_))
        ));
        assert_eq!(
            parse_stored_doctor_report("[]"),
            Err(UnusableDoctorReport::NotAnObject)
        );
        assert_eq!(
            parse_stored_doctor_report("null"),
            Err(UnusableDoctorReport::NotAnObject)
        );
        assert_eq!(
            parse_stored_doctor_report("{}"),
            Err(UnusableDoctorReport::MissingReportFields)
        );
        // Any single canonical field is enough to treat it as a report.
        for body in [
            r#"{"ok":true}"#,
            r#"{"summary":{}}"#,
            r#"{"exit_code":0}"#,
            r#"{"findings":[]}"#,
        ] {
            assert!(
                parse_stored_doctor_report(body).is_ok(),
                "{body} should parse as a doctor report"
            );
        }
    }

    #[test]
    fn doctor_run_dirs_are_ordered_newest_first() {
        let root = tempfile::tempdir().unwrap();
        let doctor_root = root.path().join(".doctor");
        for run_id in [
            "2026-08-01T00-00-00Z__aaa",
            "2026-08-28T00-00-00Z__bbb",
            "2026-08-20T00-00-00Z__ccc",
        ] {
            fs::create_dir_all(doctor_root.join("runs").join(run_id)).unwrap();
        }
        // A stray file in runs/ must not be mistaken for a run directory.
        fs::write(doctor_root.join("runs").join("stray.txt"), b"x").unwrap();

        let dirs = doctor_run_dirs_newest_first(&doctor_root);
        let names: Vec<String> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "2026-08-28T00-00-00Z__bbb".to_string(),
                "2026-08-20T00-00-00Z__ccc".to_string(),
                "2026-08-01T00-00-00Z__aaa".to_string(),
            ]
        );
    }

    #[test]
    fn skipped_doctor_report_measures_recorded_actions() {
        let root = tempfile::tempdir().unwrap();
        let run_dir = root.path().join("runs").join("2026-08-28T00-00-00Z__zzz");
        fs::create_dir_all(&run_dir).unwrap();
        let report_path = run_dir.join("report.json");
        fs::write(&report_path, b"").unwrap();

        let without = SkippedDoctorReport::new(report_path.clone(), UnusableDoctorReport::Empty);
        assert_eq!(without.recorded_action_bytes, 0);
        assert_eq!(without.run_id, "2026-08-28T00-00-00Z__zzz");

        fs::write(run_dir.join("actions.jsonl"), b"{\"seq\":1}\n").unwrap();
        let with = SkippedDoctorReport::new(report_path, UnusableDoctorReport::Empty);
        assert_eq!(with.recorded_action_bytes, 10);
    }

    fn quick_triage_test_target(database_path: &Path) -> DoctorLiveProbeTarget {
        DoctorLiveProbeTarget {
            database_url: format!("sqlite:///{}", database_path.display()),
            storage_root: database_path.parent().unwrap().to_path_buf(),
            source: "local_config_unattested",
            server_uptime_secs: None,
            integrity_guard_enabled: None,
        }
    }

    fn write_quick_triage_metadata_fixture(path: &Path) {
        // Deliberately not a valid database: a plausible file length/header
        // must never make a metadata-only preflight attest to its integrity.
        let mut bytes = [0u8; 100];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn quick_triage_skips_full_probe_and_keeps_integrity_unknown() {
        let target = tempfile::tempdir().unwrap();
        let database_path = target.path().join("storage.sqlite3");
        write_quick_triage_metadata_fixture(&database_path);
        let original = fs::read(&database_path).unwrap();
        let probe_target = quick_triage_test_target(&database_path);
        let envelope = triage_envelope_with_probe(target.path(), true, &probe_target, |_, _| {
            panic!("quick triage must not run the full probe")
        })
        .unwrap();

        assert_eq!(envelope["live_health"]["status"], "partial");
        assert_eq!(
            envelope["live_health"]["probe_target"],
            "local_config_unattested"
        );
        let coverage = &envelope["live_health"]["coverage"];
        assert_eq!(coverage["mode"], "quick");
        assert_eq!(coverage["database_opened"], false);
        assert_eq!(coverage["integrity_verified"], false);
        assert!(
            coverage["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| check == "database_integrity")
        );
        assert!(envelope["total_findings"].is_null());
        assert!(envelope["findings"].as_array().unwrap().is_empty());
        assert_eq!(envelope["recommended_command"], TRIAGE_SCAN_COMMAND);
        assert_eq!(fs::read(&database_path).unwrap(), original);

        // Negative dispatch control: the same entry point in full mode must
        // invoke the full probe. This tests routing, not a synthetic verdict.
        let full_calls = std::cell::Cell::new(0);
        let full = triage_envelope_with_probe(target.path(), false, &probe_target, |_, _| {
            full_calls.set(full_calls.get() + 1);
            Err(CliError::Other("full probe routing witness".to_string()))
        })
        .unwrap();
        assert_eq!(full_calls.get(), 1);
        assert_eq!(full["live_health"]["status"], "error");
        assert!(full["live_health"].get("coverage").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn quick_triage_preserves_real_mailbox_bytes_and_namespace() {
        use std::os::unix::fs::PermissionsExt;

        let target = tempfile::tempdir().unwrap();
        let database_path = target.path().join("storage.sqlite3");
        seed_healthy_live_mailbox(&database_path);
        fs::set_permissions(&database_path, fs::Permissions::from_mode(0o600)).unwrap();
        let original = fs::read(&database_path).unwrap();
        let directory_entries = || {
            let mut entries: Vec<_> = fs::read_dir(target.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            entries.sort();
            entries
        };
        let entries_before = directory_entries();
        let envelope = triage_envelope_with_probe(
            target.path(),
            true,
            &quick_triage_test_target(&database_path),
            |_, _| panic!("quick triage must not open the live mailbox"),
        )
        .unwrap();

        assert_eq!(envelope["live_health"]["status"], "partial");
        assert_eq!(fs::read(&database_path).unwrap(), original);
        assert_eq!(directory_entries(), entries_before);
    }

    #[cfg(unix)]
    #[test]
    fn quick_triage_retains_cached_corruption_findings() {
        let target = tempfile::tempdir().unwrap();
        let database_path = target.path().join("storage.sqlite3");
        write_quick_triage_metadata_fixture(&database_path);
        let run_dir = target.path().join(".doctor/runs/prior");
        fs::create_dir_all(&run_dir).unwrap();
        let finding = serde_json::json!({
            "id": fixers::empty_or_truncated_db::FM_ID,
            "severity": "P0",
            "summary": "Prior full scan found a truncated mailbox",
        });
        fs::write(
            run_dir.join("report.json"),
            serde_json::to_vec(&serde_json::json!({
                "summary": { "total_findings": 1 },
                "findings": [finding.clone()],
            }))
            .unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink("runs/prior", target.path().join(".doctor/latest")).unwrap();

        let envelope = triage_envelope_with_probe(
            target.path(),
            true,
            &quick_triage_test_target(&database_path),
            |_, _| panic!("cached findings must not trigger the full probe in quick mode"),
        )
        .unwrap();
        assert_eq!(envelope["report_usable"], true);
        assert_eq!(envelope["live_health"]["status"], "partial");
        assert_eq!(envelope["total_findings"], 1);
        assert_eq!(envelope["findings"], serde_json::json!([finding]));
    }

    #[cfg(unix)]
    #[test]
    fn quick_triage_reports_permissions_and_unreadable_recovery_authority() {
        use std::os::unix::fs::PermissionsExt;

        let target = tempfile::tempdir().unwrap();
        let database_path = target.path().join("storage.sqlite3");
        write_quick_triage_metadata_fixture(&database_path);
        fs::set_permissions(&database_path, fs::Permissions::from_mode(0o644)).unwrap();
        let breaker_path =
            mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(&database_path);
        let breaker_bytes = b"{unfinished recovery record";
        fs::write(&breaker_path, breaker_bytes).unwrap();

        let envelope = triage_envelope_with_probe(
            target.path(),
            true,
            &quick_triage_test_target(&database_path),
            |_, _| panic!("quick triage must not run recovery or integrity scans"),
        )
        .unwrap();
        let findings = envelope["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().any(|finding| {
            finding["id"] == fixers::world_readable_storage_db::FM_ID
                && finding["source"] == "quick_probe"
        }));
        assert!(findings.iter().any(|finding| {
            finding["id"] == "live-mailbox-recovery-evidence-unavailable"
                && finding["corruption_established"] == false
        }));
        assert_eq!(envelope["total_findings"], 2);
        assert_eq!(envelope["live_health"]["status"], "fail");
        assert_eq!(envelope["recommended_command"], "am doctor health");
        assert_eq!(fs::read(&breaker_path).unwrap(), breaker_bytes);
        assert_eq!(
            fs::metadata(&database_path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn quick_triage_rejects_truncated_and_symlinked_primaries_without_repair() {
        for symlinked in [false, true] {
            let target = tempfile::tempdir().unwrap();
            let database_path = target.path().join("storage.sqlite3");
            let sentinel_path = target.path().join("sentinel.sqlite3");
            write_quick_triage_metadata_fixture(&sentinel_path);
            let sentinel_bytes = fs::read(&sentinel_path).unwrap();
            if symlinked {
                std::os::unix::fs::symlink(&sentinel_path, &database_path).unwrap();
            } else {
                fs::write(&database_path, b"truncated").unwrap();
            }
            let envelope = triage_envelope_with_probe(
                target.path(),
                true,
                &quick_triage_test_target(&database_path),
                |_, _| panic!("quick triage must not repair a rejected primary"),
            )
            .unwrap();

            assert_eq!(envelope["live_health"]["status"], "fail");
            let finding = &envelope["findings"][0];
            assert_eq!(finding["id"], "live-mailbox-preflight-failed");
            assert_eq!(finding["corruption_established"], false);
            assert_eq!(envelope["recommended_command"], "am doctor health");
            assert_eq!(fs::read(&sentinel_path).unwrap(), sentinel_bytes);
            assert_eq!(
                fs::symlink_metadata(&database_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                symlinked
            );
            if !symlinked {
                assert_eq!(fs::read(&database_path).unwrap(), b"truncated");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn quick_triage_bounds_historical_reports_and_refuses_report_symlinks() {
        for symlinked in [false, true] {
            let target = tempfile::tempdir().unwrap();
            let database_path = target.path().join("storage.sqlite3");
            write_quick_triage_metadata_fixture(&database_path);
            let run_dir = target.path().join(".doctor/runs/prior");
            fs::create_dir_all(&run_dir).unwrap();
            let report_path = run_dir.join("report.json");
            let sentinel_path = target.path().join("sentinel-report.json");
            let sentinel = br#"{"findings":[]}"#;
            fs::write(&sentinel_path, sentinel).unwrap();
            if symlinked {
                std::os::unix::fs::symlink(&sentinel_path, &report_path).unwrap();
            } else {
                let oversized = serde_json::json!({
                    "findings": [],
                    "padding": "x".repeat(usize::try_from(QUICK_TRIAGE_REPORT_MAX_BYTES).unwrap()),
                });
                fs::write(&report_path, serde_json::to_vec(&oversized).unwrap()).unwrap();
                // The cap belongs only to quick mode. Full triage can still
                // read a valid large report through the existing loader.
                assert!(load_stored_doctor_report(&report_path).is_ok());
            }
            std::os::unix::fs::symlink("runs/prior", target.path().join(".doctor/latest")).unwrap();

            let envelope = triage_envelope_with_probe(
                target.path(),
                true,
                &quick_triage_test_target(&database_path),
                |_, _| panic!("an unusable report must not run the full probe"),
            )
            .unwrap();
            assert_eq!(envelope["report_available"], true);
            assert_eq!(envelope["report_usable"], false);
            assert!(envelope["total_findings"].is_null());
            assert!(envelope["summary"].is_null());
            assert!(envelope["findings"].as_array().unwrap().is_empty());
            assert_eq!(envelope["live_health"]["status"], "partial");
            assert_eq!(envelope["recommended_command"], TRIAGE_SCAN_COMMAND);
            let warning = envelope["report_warning"].as_str().unwrap();
            assert!(warning.contains(TRIAGE_SCAN_COMMAND), "{warning}");
            assert!(
                warning.contains(if symlinked {
                    "symlink component"
                } else {
                    "control-file limit"
                }),
                "{warning}"
            );
            assert_eq!(fs::read(&sentinel_path).unwrap(), sentinel);
            assert_eq!(
                fs::symlink_metadata(&report_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                symlinked
            );
            if !symlinked {
                // Live findings still materialize their known count, without
                // inferring any count from the oversized historical report.
                fs::write(&database_path, b"truncated").unwrap();
                let with_live_failure = triage_envelope_with_probe(
                    target.path(),
                    true,
                    &quick_triage_test_target(&database_path),
                    |_, _| panic!("quick failure must remain metadata-only"),
                )
                .unwrap();
                assert_eq!(with_live_failure["total_findings"], 1);
                assert_eq!(with_live_failure["report_usable"], false);
                assert!(
                    with_live_failure["report_warning"]
                        .as_str()
                        .unwrap()
                        .contains(TRIAGE_SCAN_COMMAND)
                );
            }
        }
    }

    fn seed_healthy_live_mailbox(db_path: &std::path::Path) {
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(db_path.display().to_string())
            .expect("open live db");
        conn.execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
            .expect("apply pragmas");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize schema");
    }

    #[test]
    fn default_write_scopes_includes_known_locations() {
        let scopes = default_write_scopes();
        assert!(!scopes.is_empty());
        let s = scopes
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("|");
        assert!(s.contains(".doctor"));
        // XDG paths are conditional; the per-repo scopes are always present.

        // The storage root comes from Config (one resolution of STORAGE_ROOT).
        // (Config canonicalizes the root, e.g. /tmp -> /private/tmp on macOS.)
        let is_probe = |p: &PathBuf| p.ends_with("am-doctor-scope-probe-root");
        assert!(
            !scopes.iter().any(is_probe),
            "negative control: probe not set"
        );
        let with_root = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("STORAGE_ROOT", "/tmp/am-doctor-scope-probe-root")],
            default_write_scopes,
        );
        assert!(
            with_root.iter().any(is_probe),
            "Config-resolved STORAGE_ROOT must be a write scope: {with_root:?}"
        );
    }

    #[test]
    fn default_mcp_config_candidates_include_omp_native_paths() {
        let candidates = default_mcp_config_candidates();
        assert!(
            candidates
                .iter()
                .any(|path| path.ends_with(".omp/agent/mcp.json")),
            "doctor MCP failure modes must inspect OMP's default-profile config"
        );
        assert!(
            candidates
                .iter()
                .any(|path| path.ends_with(".omp/mcp.json")),
            "doctor MCP failure modes must inspect OMP's project-native config"
        );
    }

    #[test]
    fn default_mcp_config_candidates_include_non_omp_project_paths() {
        let project = std::env::current_dir().expect("current project directory");
        let candidates = default_mcp_config_candidates();
        for relative in [
            ".claude/settings.local.json",
            ".codex/config.toml",
            "codex.mcp.json",
            "cursor.mcp.json",
            "gemini.mcp.json",
            ".vscode/mcp.json",
            "windsurf.mcp.json",
            "cline.mcp.json",
            "opencode.json",
            "factory.mcp.json",
        ] {
            assert!(
                candidates.contains(&project.join(relative)),
                "per-FM fixers must inspect the shared mutable project config {relative}"
            );
        }
    }

    #[test]
    fn default_mcp_config_candidates_exclude_read_only_omp_fallbacks() {
        let project = std::env::current_dir().expect("current project directory");
        let candidates = default_mcp_config_candidates();
        for relative in [".mcp.json", "mcp.json", ".omp/.mcp.json"] {
            assert!(
                !candidates.contains(&project.join(relative)),
                "read-only OMP compatibility source must stay outside mutation authority: {relative}"
            );
        }
    }

    #[test]
    fn default_mcp_config_candidates_home_config_scope_is_file_bounded() {
        let home = dirs::home_dir().expect("private test home directory");
        let config = home.join(".claude.json");
        assert!(default_mcp_config_candidates().contains(&config));
        let caps = mutate::Capabilities {
            write_scopes: default_write_scopes(),
        };
        assert!(mutate::ensure_in_scope(&caps, &config).is_ok());
        for outside in [
            home.clone(),
            home.join(".claude.json.bak"),
            home.join("other.json"),
        ] {
            assert!(
                matches!(
                    mutate::ensure_in_scope(&caps, &outside),
                    Err(mutate::MutateError::OutOfScope(_))
                ),
                "adding the supported Claude config must not authorize {}",
                outside.display()
            );
        }
    }

    #[test]
    fn default_mcp_config_candidates_project_scopes_are_file_bounded() {
        let project = std::env::current_dir().expect("current project directory");
        let caps = mutate::Capabilities {
            write_scopes: default_write_scopes(),
        };
        for relative in [
            "cline.mcp.json",
            "cursor.mcp.json",
            ".claude/settings.local.json",
            ".codex/config.toml",
            ".vscode/mcp.json",
        ] {
            assert!(
                mutate::ensure_in_scope(&caps, &project.join(relative)).is_ok(),
                "undo must admit the supported project config {relative}"
            );
        }
        for outside in [
            project.clone(),
            project.join("operator-note.json"),
            project.join("cursor.mcp.json.bak"),
            project.join(".vscode/other.json"),
            project.join(".mcp.json"),
            project.join("mcp.json"),
            project.join(".omp/.mcp.json"),
            project
                .parent()
                .expect("project parent")
                .join("unrelated-project/cursor.mcp.json"),
        ] {
            assert!(
                matches!(
                    mutate::ensure_in_scope(&caps, &outside),
                    Err(mutate::MutateError::OutOfScope(_))
                ),
                "project config scopes must not authorize {}",
                outside.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_mcp_config_candidates_project_scopes_reject_parent_symlink_escape() {
        let root = tempfile::tempdir().expect("private project scope fixture");
        let project = root.path().join("project");
        let outside = root.path().join("outside");
        fs::create_dir(&project).expect("project directory");
        fs::create_dir(&outside).expect("outside directory");
        fs::write(outside.join("mcp.json"), b"outside bytes").expect("outside config");
        std::os::unix::fs::symlink(&outside, project.join(".vscode"))
            .expect("escaped config parent");
        let supported = project.join("cursor.mcp.json");
        let caps = mutate::Capabilities {
            write_scopes: project_config_write_scopes(
                &project,
                [supported.clone(), project.join(".vscode/mcp.json")],
            ),
        };
        assert!(mutate::ensure_in_scope(&caps, &supported).is_ok());
        for path in [outside.join("mcp.json"), project.join(".vscode/mcp.json")] {
            assert!(
                matches!(
                    mutate::ensure_in_scope(&caps, &path),
                    Err(mutate::MutateError::OutOfScope(_))
                ),
                "an escaped config parent must not authorize {}",
                path.display()
            );
        }
        assert_eq!(
            fs::read(outside.join("mcp.json")).unwrap(),
            b"outside bytes"
        );
    }

    #[test]
    fn fix_only_shared_sqlite_lock_holder_child() {
        let Ok(db_path) = std::env::var(FIX_ONLY_LOCK_DB_ENV) else {
            return;
        };
        let ready_path = PathBuf::from(
            std::env::var(FIX_ONLY_LOCK_READY_ENV).expect("fix-only lock ready path"),
        );
        let release_path = PathBuf::from(
            std::env::var(FIX_ONLY_LOCK_RELEASE_ENV).expect("fix-only lock release path"),
        );
        let _shared = mcp_agent_mail_server::acquire_mailbox_activity_lock_for_sqlite_path(
            Path::new(&db_path),
            mcp_agent_mail_server::MailboxActivityLockMode::Shared,
        )
        .expect("acquire cross-process shared SQLite activity lock")
        .expect("file-backed SQLite lock guard");
        std::fs::write(&ready_path, b"ready").expect("publish shared-lock readiness");
        assert!(
            fixers::wait_for_cross_process_release(&release_path),
            "parent did not release shared-lock child in time"
        );
        println!("{FIX_ONLY_LOCK_HOLDER_WITNESS}");
    }

    #[test]
    fn fix_only_exclusive_lock_invoker_child() {
        let Ok(fm_id) = std::env::var(FIX_ONLY_LOCK_FM_ENV) else {
            return;
        };
        let error = handle_fix_only(&fm_id, false, true, true)
            .expect_err("mutating fixer must refuse shared SQLite authority");
        let detail = error.to_string();
        assert!(
            detail.contains("Resource is temporarily busy")
                && detail.contains("mailbox activity lock is busy"),
            "mutating fixer {fm_id} failed for an unexpected reason: {detail}"
        );
        println!("{FIX_ONLY_LOCK_REFUSAL_WITNESS}:{fm_id}");
    }

    #[test]
    fn every_logical_db_auto_fixer_refuses_cross_process_shared_authority() {
        let td = tempfile::tempdir().expect("fix-only exclusive-lock tempdir");
        let repo_root = td.path().join("repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_root).expect("create isolated repo root");
        std::fs::create_dir_all(&storage_root).expect("create isolated storage root");
        let db_path = storage_root.join("storage.sqlite3");
        seed_healthy_live_mailbox(&db_path);
        let ready_path = td.path().join("holder.ready");
        let release_path = td.path().join("holder.release");
        let test_exe = std::env::current_exe().expect("resolve doctor test executable");

        let holder = std::process::Command::new(&test_exe) // ubs:ignore — cfg(test) reexecutes std::env::current_exe for the real cross-process lock witness
            .arg(FIX_ONLY_LOCK_HOLDER_TEST)
            .arg("--exact")
            .arg("--nocapture")
            .env(FIX_ONLY_LOCK_DB_ENV, &db_path)
            .env(FIX_ONLY_LOCK_READY_ENV, &ready_path)
            .env(FIX_ONLY_LOCK_RELEASE_ENV, &release_path)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn shared SQLite lock holder");
        let holder = fixers::CrossProcessTestChild::new(holder, release_path);
        if !fixers::wait_for_cross_process_signal(&ready_path) {
            let output = holder.release_and_wait().expect("collect unready holder");
            panic!(
                "shared-lock holder never became ready: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let database_url = format!("sqlite:///{}", db_path.display());
        let mut invocations = Vec::new();
        for fm_id in [
            fixers::inbox_stats_divergence::FM_ID,
            fixers::legacy_fts_residue::FM_ID,
            fixers::orphan_foreign_key_rows::FM_ID,
            fixers::reservation_db_archive_parity::FM_ID,
            fixers::reservation_artifact_normalize::FM_ID,
        ] {
            let output = std::process::Command::new(&test_exe) // ubs:ignore — cfg(test) current_exe reexecutes this integration probe against the owned private mailbox
                .arg(FIX_ONLY_LOCK_INVOKER_TEST)
                .arg("--exact")
                .arg("--nocapture")
                .current_dir(&repo_root)
                .env(FIX_ONLY_LOCK_FM_ENV, fm_id)
                .env("DATABASE_URL", &database_url)
                .env("STORAGE_ROOT", &storage_root)
                .output()
                .expect("run fix-only exclusive-lock invoker");
            invocations.push((fm_id, output));
        }

        let holder_output = holder
            .release_and_wait()
            .expect("collect shared-lock holder");
        assert!(
            holder_output.status.success(),
            "shared-lock holder failed: stdout={} stderr={}",
            String::from_utf8_lossy(&holder_output.stdout),
            String::from_utf8_lossy(&holder_output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&holder_output.stdout).contains(FIX_ONLY_LOCK_HOLDER_WITNESS),
            "shared-lock holder filter was vacuous: stdout={} stderr={}",
            String::from_utf8_lossy(&holder_output.stdout),
            String::from_utf8_lossy(&holder_output.stderr)
        );
        for (fm_id, output) in invocations {
            assert!(
                output.status.success(),
                "fix-only invoker failed for {fm_id}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains(&format!("{FIX_ONLY_LOCK_REFUSAL_WITNESS}:{fm_id}")),
                "fix-only invoker filter was vacuous for {fm_id}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn a_wal_with_content_and_no_shared_index_is_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.sqlite3");
        let url = format!("sqlite:///{}", path.display());
        let wal = dir.path().join("storage.sqlite3-wal");
        fs::write(&path, b"database").unwrap();
        assert_eq!(wal_without_shared_index(&url), None, "no WAL");
        let header = mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES;
        for (bytes, expected) in [(0, None), (header, None), (header + 1, Some(header + 1))] {
            fs::write(&wal, vec![1; usize::try_from(bytes).unwrap()]).unwrap();
            assert_eq!(wal_without_shared_index(&url), expected, "{bytes} bytes");
        }
        fs::write(dir.path().join("storage.sqlite3-shm"), b"").unwrap();
        assert_eq!(
            wal_without_shared_index(&url),
            None,
            "the engine rebuilds an empty one"
        );
    }

    #[test]
    fn doctor_health_accepts_healthy_live_mailbox_without_prior_runs() {
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let storage_root_s = storage_root.path().display().to_string();
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                // Pin to an unused port so the I2 TUI-liveness probe sees
                // "unreachable" (stays silent) rather than contacting a real
                // server bound on the default 8765 during the test.
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target.path()),
        );

        assert!(
            result.is_ok(),
            "healthy live mailbox should pass: {result:?}"
        );
    }

    #[test]
    fn doctor_health_prints_reservation_parity_line() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let storage_root_s = storage_root.path().display().to_string();
        let capture = ftui_runtime::StdioCapture::install().expect("install stdio capture");
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                // Pin to an unused port so the I2 TUI-liveness probe sees
                // "unreachable" (stays silent) rather than contacting a real
                // server bound on the default 8765 during the test.
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target.path()),
        );
        let output = capture.drain_to_string();
        drop(capture);

        assert!(
            result.is_ok(),
            "healthy live mailbox should pass: {result:?}\nstdout:\n{output}"
        );
        assert!(
            output.contains("reservation_parity: ok db=0 archive=0 drift=0"),
            "health output should include reservation parity line:\n{output}"
        );
    }

    #[test]
    fn doctor_health_surfaces_deduplicated_retention_resident_ratio() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        // Direct archive-reconcile snapshots are seen by both backup rotation
        // and recovery-debris enumeration. Health must count its bytes once.
        std::fs::write(
            storage_root
                .path()
                .join("storage.sqlite3.archive-reconcile-20260618_145230_042"),
            vec![0_u8; 100],
        )
        .unwrap();
        let forensic = storage_root
            .path()
            .join("doctor/forensics/storage.sqlite3/repair-20260618_145230_042/sqlite");
        std::fs::create_dir_all(&forensic).unwrap();
        std::fs::write(forensic.join("storage.sqlite3"), vec![0_u8; 200]).unwrap();

        let storage_root_s = storage_root.path().display().to_string();
        let capture = ftui_runtime::StdioCapture::install().expect("install stdio capture");
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target.path()),
        );
        let output = capture.drain_to_string();
        drop(capture);

        assert!(
            result.is_ok(),
            "health should stay informational: {result:?}"
        );
        assert!(
            output.contains(
                "retention_resident: 2 active artifact(s) (recovery_debris=2 direct_backups=0 reclaimable_staged=0 B) resident=300 B"
            ),
            "health must deduplicate direct backup bytes from recovery debris:\n{output}"
        );
        assert!(
            output.contains("ratio="),
            "health must expose the resident/live-DB ratio:\n{output}"
        );
    }

    fn capture_retention_health(
        target: &Path,
        storage_root: &Path,
        primary: &Path,
        alert_bytes: &str,
    ) -> (CliResult<()>, String) {
        let db_url = format!("sqlite:///{}", primary.display());
        let storage_root_s = storage_root.display().to_string();
        let capture = ftui_runtime::StdioCapture::install().expect("install stdio capture");
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                ("HTTP_PORT", "47351"),
                ("DOCTOR_RETENTION_ALERT_BYTES", alert_bytes),
            ],
            || handle_health(target),
        );
        let output = capture.drain_to_string();
        drop(capture);
        (result, output)
    }

    #[test]
    fn memory_mailbox_has_no_filesystem_backup_staging_assessment() {
        let config = Config {
            database_url: "sqlite:///:memory:".to_string(),
            storage_root: PathBuf::from("/not-inspected-by-retention"),
            ..Config::default()
        };
        let target = doctor_live_probe_target_from_server_config(&config, None);
        assert!(matches!(doctor_retention_health(&target), Ok(None)));
    }

    #[test]
    fn doctor_health_fails_on_retained_stages_with_byte_alerts_disabled() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for legacy in [false, true] {
            let target = tempfile::tempdir().unwrap().keep();
            let root = tempfile::tempdir().unwrap().keep();
            let primary = root.join("storage.sqlite3");
            seed_healthy_live_mailbox(&primary);
            let mut evidence = Vec::new();
            for ordinal in 0..3 {
                let path = if legacy {
                    root.join(format!(".snapshot-inspect-{ordinal}.sqlite3"))
                } else {
                    let stage = root.join(format!(".mcp-agent-mail-proactive-backup-{ordinal}"));
                    std::fs::create_dir(&stage).unwrap();
                    stage.join("snapshot.sqlite3")
                };
                std::fs::write(&path, b"retained evidence").unwrap();
                evidence.push(path);
            }
            let (result, output) = capture_retention_health(&target, &root, &primary, "0");
            assert!(
                matches!(result, Err(CliError::ExitCode(1))),
                "{result:?}\n{output}"
            );
            assert!(output.contains("automatic_backup_staging: fail (automatic backups refused: 3 retained staging artifacts"), "{output}");
            assert!(output.contains("resident_attention=false"), "{output}");
            assert!(
                output.contains("am doctor reclaim does not move these stages"),
                "{output}"
            );
            assert!(!output.contains("ok: live mailbox healthy"), "{output}");
            for path in evidence {
                assert_eq!(std::fs::read(path).unwrap(), b"retained evidence");
            }
        }
    }

    #[test]
    fn doctor_health_applies_resident_attention_without_calling_evidence_corrupt() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let target = tempfile::tempdir().unwrap().keep();
        let root = tempfile::tempdir().unwrap().keep();
        let primary = root.join("storage.sqlite3");
        seed_healthy_live_mailbox(&primary);
        let forensic = root.join("doctor/forensics/storage.sqlite3/retained-incident/sqlite");
        std::fs::create_dir_all(&forensic).unwrap();
        let evidence = forensic.join("storage.sqlite3");
        let bytes = std::fs::metadata(&primary)
            .unwrap()
            .len()
            .checked_mul(21)
            .unwrap();
        std::fs::File::create(&evidence)
            .unwrap()
            .set_len(bytes)
            .unwrap();
        let (result, output) = capture_retention_health(&target, &root, &primary, "1");
        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "{result:?}\n{output}"
        );
        assert!(output.contains("resident_attention=true"), "{output}");
        assert!(output.contains("automatic_backup_staging: ok"), "{output}");
        assert!(
            output.contains("this is not database corruption"),
            "{output}"
        );
        let (disabled, output) = capture_retention_health(&target, &root, &primary, "0");
        assert!(disabled.is_ok(), "{disabled:?}\n{output}");
        assert!(output.contains("resident_attention=false"), "{output}");
        assert_eq!(std::fs::metadata(evidence).unwrap().len(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_fails_when_staging_inventory_is_unavailable() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let target = tempfile::tempdir().unwrap().keep();
        let root = tempfile::tempdir().unwrap().keep();
        let primary = root.join("storage.sqlite3");
        seed_healthy_live_mailbox(&primary);
        let outside = root.join("outside-evidence");
        std::fs::write(&outside, b"preserved").unwrap();
        let alias = root.join(".snapshot-inspect-aliased.sqlite3");
        std::os::unix::fs::symlink(&outside, &alias).unwrap();
        let (result, output) = capture_retention_health(&target, &root, &primary, "0");
        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "{result:?}\n{output}"
        );
        assert!(
            output.contains("automatic_backup_staging: unavailable"),
            "{output}"
        );
        assert!(!output.contains("automatic backups refused"), "{output}");
        assert!(!output.contains("ok: live mailbox healthy"), "{output}");
        assert_eq!(std::fs::read_link(alias).unwrap(), outside);
        assert_eq!(std::fs::read(outside).unwrap(), b"preserved");
    }

    #[test]
    fn resident_to_live_database_ratio_is_null_safe_and_precise() {
        assert_eq!(
            format_resident_to_live_database_ratio(22_000, Some(1)),
            "22000.00x"
        );
        assert_eq!(
            format_resident_to_live_database_ratio(22_000, None),
            "unavailable"
        );
        assert_eq!(
            format_resident_to_live_database_ratio(22_000, Some(0)),
            "unavailable"
        );
    }

    #[test]
    fn reservation_parity_classifies_small_archive_only_drift_as_cosmetic() {
        let report = ReservationParityReport {
            schema_version:
                mcp_agent_mail_tools::reservation_parity::RESERVATION_PARITY_SCHEMA_VERSION,
            ok: false,
            live_generation: None,
            db_reservations: 2,
            archive_reservations: 0,
            drift: mcp_agent_mail_tools::reservation_parity::ReservationParityDriftSummary {
                missing_archive_artifacts: COSMETIC_RESERVATION_PARITY_DRIFT_THRESHOLD,
                ..Default::default()
            },
            examples: Vec::new(),
        };

        assert!(reservation_parity_is_cosmetic(&report));
    }

    #[test]
    fn reservation_parity_keeps_semantic_drift_unhealthy_at_small_counts() {
        let report = ReservationParityReport {
            schema_version:
                mcp_agent_mail_tools::reservation_parity::RESERVATION_PARITY_SCHEMA_VERSION,
            ok: false,
            live_generation: None,
            db_reservations: 1,
            archive_reservations: 1,
            drift: mcp_agent_mail_tools::reservation_parity::ReservationParityDriftSummary {
                path_pattern_mismatches: 1,
                ..Default::default()
            },
            examples: Vec::new(),
        };

        assert!(!reservation_parity_is_cosmetic(&report));
    }

    #[test]
    fn health_reports_converging_release_drift_but_never_a_stuck_reconciler() {
        use mcp_agent_mail_tools::reservation_parity::ReservationParityDriftSummary;
        let report = |drift: ReservationParityDriftSummary| ReservationParityReport {
            schema_version:
                mcp_agent_mail_tools::reservation_parity::RESERVATION_PARITY_SCHEMA_VERSION,
            ok: false,
            live_generation: None,
            db_reservations: 32,
            archive_reservations: 32,
            drift,
            examples: Vec::new(),
        };
        // The live-host shape: 16 released-in-DB / active-in-archive rows.
        let pending = report(ReservationParityDriftSummary {
            released_ts_mismatches: 16,
            active_status_mismatches: 16,
            release_pending_rows: 16,
            release_pending_mismatches: 32,
            ..Default::default()
        });
        let minute = 60 * 1_000_000;
        let now = 1_000 * minute;
        let progress =
            |pass_us, last_repair_us| reservation_reconcile::ReservationReconcileProgress {
                pid: 7,
                pass_us,
                last_repair_us,
            };
        let active_progress =
            |pass_us, last_repair_us| active_reservations::ActiveReservationProgress {
                pid: 9,
                pass_us,
                last_repair_us,
            };

        let converging = reservation_parity_reconciling(
            &pending,
            Some(&progress(now - minute, Some(now - 2 * minute))),
            None,
            now,
        )
        .expect("a reconciler that just republished a release is converging");
        assert!(converging.contains("reconciling 16"), "{converging}");

        // No reconciler evidence, a reconciler that stopped running, and one
        // that runs without repairing anything all keep health failing.
        for (label, progress) in [
            ("absent", None),
            (
                "stale pass",
                Some(progress(now - 11 * minute, Some(now - 11 * minute))),
            ),
            (
                "no recent repair",
                Some(progress(now - minute, Some(now - 30 * minute))),
            ),
            ("never repaired", Some(progress(now - minute, None))),
            // Written before the clock was stepped back: not recent.
            (
                "future repair",
                Some(progress(now - minute, Some(now + 30 * minute))),
            ),
            (
                "future pass",
                Some(progress(now + 30 * minute, Some(now + 30 * minute))),
            ),
        ] {
            let stalled = reservation_parity_reconciling(&pending, progress.as_ref(), None, now)
                .expect_err(label)
                .expect("pending releases get a reason");
            assert!(
                stalled.contains("am doctor fix --only"),
                "{label}: {stalled}"
            );
        }

        // Reconcilable missing active artifacts follow the same convergence rule.
        let pending_active = report(ReservationParityDriftSummary {
            missing_archive_artifacts: 8,
            active_pending_rows: 8,
            ..Default::default()
        });
        let converging_active = reservation_parity_reconciling(
            &pending_active,
            None,
            Some(&active_progress(now - minute, Some(now - 2 * minute))),
            now,
        )
        .expect("an active reconciler that just repaired an artifact is converging");
        assert!(
            converging_active.contains("reconciling 8 active reservation(s)"),
            "{converging_active}"
        );
        for (label, progress, expected_detail) in [
            (
                "absent",
                None,
                "active reservation(s) missing archive artifact(s)",
            ),
            (
                "stale pass",
                Some(active_progress(now - 11 * minute, Some(now - 11 * minute))),
                "active reservation(s) missing archive artifact(s)",
            ),
            (
                "no recent repair",
                Some(active_progress(now - minute, Some(now - 30 * minute))),
                "missing active reservation artifact(s)",
            ),
            (
                "never repaired",
                Some(active_progress(now - minute, None)),
                "missing active reservation artifact(s)",
            ),
        ] {
            let stalled =
                reservation_parity_reconciling(&pending_active, None, progress.as_ref(), now)
                    .expect_err(label)
                    .expect("pending active repairs get a reason");
            assert!(
                stalled.contains(expected_detail) && stalled.contains("am doctor fix --only"),
                "{label}: {stalled}"
            );
        }

        // Unreconcilable missing active artifacts (e.g. expired or missing holder)
        // are not owned by the active reconciler and fail without a reconciler note.
        let unreconcilable_active = report(ReservationParityDriftSummary {
            missing_archive_artifacts: 8,
            active_pending_rows: 7,
            ..Default::default()
        });
        assert_eq!(
            reservation_parity_reconciling(
                &unreconcilable_active,
                None,
                Some(&active_progress(now - minute, Some(now - minute))),
                now,
            ),
            Err(None)
        );

        // Drift the reconciler does not own fails without a reconciler note,
        // even while it is visibly repairing other rows.
        let mixed = report(ReservationParityDriftSummary {
            released_ts_mismatches: 16,
            active_status_mismatches: 17,
            release_pending_rows: 16,
            release_pending_mismatches: 32,
            ..Default::default()
        });
        assert_eq!(
            reservation_parity_reconciling(
                &mixed,
                Some(&progress(now - minute, Some(now - minute))),
                None,
                now
            ),
            Err(None)
        );
    }

    #[test]
    fn historical_report_downgrades_only_small_archive_parity_drift() {
        let cosmetic = serde_json::json!({
            "findings": [{
                "id": "fm-db-state-files-reservation-db-archive-parity",
                "evidence": { "report": { "drift": {
                    "missing_archive_artifacts": 1,
                    "archive_without_db_rows": 0,
                    "archive_id_collisions": 0,
                    "agent_id_mismatches": 0,
                    "released_ts_mismatches": 0,
                    "active_status_mismatches": 0,
                    "path_pattern_mismatches": 0,
                    "exclusive_mismatches": 0,
                    "thread_provenance_mismatches": 0,
                    "parse_errors": 0
                }}}
            }]
        });
        assert!(historical_report_has_only_cosmetic_reservation_parity(
            &cosmetic
        ));

        let semantic = serde_json::json!({
            "findings": [{
                "id": "fm-db-state-files-reservation-db-archive-parity",
                "evidence": { "report": { "drift": {
                    "missing_archive_artifacts": 0,
                    "archive_without_db_rows": 0,
                    "archive_id_collisions": 0,
                    "agent_id_mismatches": 0,
                    "released_ts_mismatches": 0,
                    "active_status_mismatches": 0,
                    "path_pattern_mismatches": 1,
                    "exclusive_mismatches": 0,
                    "thread_provenance_mismatches": 0,
                    "parse_errors": 0
                }}}
            }]
        });
        assert!(!historical_report_has_only_cosmetic_reservation_parity(
            &semantic
        ));
    }

    #[test]
    fn doctor_live_probe_target_prefers_the_running_server_mailbox() {
        let config = Config {
            database_url: "sqlite:///cli-default.sqlite3".to_string(),
            storage_root: PathBuf::from("/tmp/cli-default-storage"),
            ..Config::default()
        };
        let target = doctor_live_probe_target_from_server_config(
            &config,
            Some(crate::robot::LiveServerMailboxConfig {
                database_url: "sqlite:////srv/agent-mail/server.sqlite3".to_string(),
                storage_root: PathBuf::from("/srv/agent-mail/archive"),
                integrity_guard_enabled: Some(false),
                server_uptime_secs: Some(10_800),
            }),
        );

        assert_eq!(target.source, "live_server");
        assert_eq!(target.integrity_guard_enabled, Some(false));
        assert_eq!(target.server_uptime_secs, Some(10_800));
        assert_eq!(
            target.database_url,
            "sqlite:////srv/agent-mail/server.sqlite3"
        );
        assert_eq!(
            target.storage_root,
            PathBuf::from("/srv/agent-mail/archive")
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_triage_skips_a_truncated_historical_report() {
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let doctor_root = target.path().join(".doctor");
        let run_id = "2026-08-12T00-00-00Z__truncated";
        let run_dir = doctor_root.join("runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("report.json"), b"").unwrap();
        std::os::unix::fs::symlink(Path::new("runs").join(run_id), doctor_root.join("latest"))
            .unwrap();

        let storage_root_s = storage_root.path().display().to_string();
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                ("HTTP_PORT", "47351"),
            ],
            || triage_envelope(target.path(), false),
        );

        assert!(
            result.is_ok(),
            "truncated report must not crash triage: {result:?}"
        );
        let report = result.expect("triage envelope after successful result");
        assert_eq!(report["report_available"], true);
        assert_eq!(report["report"], "present");
        assert_eq!(report["report_usable"], false);
        assert!(
            report["report_warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("skipped unreadable historical report")),
            "missing historical-report warning: {report}"
        );
        assert_eq!(report["live_health"]["status"], "ok");
        // GH#315: a report present on disk but unreadable is no evidence
        // either way. It used to report a concrete `0` here, which is
        // indistinguishable from a clean scan — the precise confusion GH#214
        // removed for the report-absent case.
        assert!(
            report["total_findings"].is_null(),
            "an unreadable report means UNKNOWN, not zero: {report}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn doctor_triage_reports_absent_report_as_unknown_not_clean() {
        // GH#214: with NO report on disk, triage must say "unknown", never a
        // `total_findings: 0` indistinguishable from a clean scan.
        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        seed_healthy_live_mailbox(&db_path);

        let storage_root_s = storage_root.path().display().to_string();
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                ("HTTP_PORT", "47351"),
            ],
            || triage_envelope(target.path(), false),
        );

        let report = result.expect("triage envelope without any prior run");
        assert_eq!(report["report"], "absent");
        assert_eq!(report["report_available"], false);
        assert!(
            report["total_findings"].is_null(),
            "no report means the finding count is UNKNOWN (null), got: {}",
            report["total_findings"]
        );
        let note = report["report_note"]
            .as_str()
            .expect("absent report must carry a human-readable note");
        assert!(
            note.contains("No doctor report exists yet") && note.contains(TRIAGE_SCAN_COMMAND),
            "note must say the report is missing and what to run instead: {note}"
        );
        // Bare `am doctor` is a clap usage error (exit 2); the next step must
        // be a command that parses and runs read-only.
        assert_eq!(report["recommended_command"], TRIAGE_SCAN_COMMAND);
        assert_doctor_command_parses(TRIAGE_SCAN_COMMAND);
        // The live probe is healthy, so no synthetic finding materializes.
        assert_eq!(report["live_health"]["status"], "ok");
        assert_eq!(report["findings"], serde_json::json!([]));
    }

    fn assert_doctor_command_parses(command: &str) {
        use clap::Parser as _;
        let argv: Vec<&str> = command.split_whitespace().collect();
        if let Err(err) = crate::Cli::try_parse_from(&argv) {
            panic!("`{command}` does not parse: {err}");
        }
    }

    #[cfg(unix)]
    fn seed_native_wal_certificate_mailbox(source: &Path) -> mcp_agent_mail_db::DbConn {
        seed_healthy_live_mailbox(source);
        {
            let settle =
                mcp_agent_mail_db::CanonicalDbConn::open_file(source.display().to_string())
                    .expect("settle source journal mode");
            settle.execute_raw("PRAGMA journal_mode = DELETE").unwrap();
        }
        let writer = mcp_agent_mail_db::DbConn::open_file(source.display().to_string())
            .expect("open native mailbox writer");
        writer.execute_raw("PRAGMA journal_mode = WAL").unwrap();
        writer.execute_raw("PRAGMA wal_autocheckpoint = 0").unwrap();
        writer
            .execute_raw(
                "INSERT INTO projects (id, slug, human_key, created_at) \
                 VALUES (1, 'certificate-commit', '/certificate-commit', 0)",
            )
            .expect("commit data that must stay in the WAL");

        // Keep the writer open so every staged family has an uncheckpointed
        // committed row, as it would after the process crashes (GH#387).
        let control = mcp_agent_mail_db::pool::stage_sqlite_family_for_health_probe(source)
            .unwrap()
            .expect("stage healthy control");
        let control_reader =
            mcp_agent_mail_db::DbConn::open_file(control.path().display().to_string())
                .expect("open complete certificate family");
        let rows = control_reader
            .query_sync("SELECT slug FROM projects WHERE id = 1", &[])
            .unwrap();
        assert_eq!(
            rows[0].get_named::<String>("slug").unwrap(),
            "certificate-commit"
        );
        mcp_agent_mail_db::close_db_conn(control_reader, "close certificate test control");
        writer
    }

    #[cfg(unix)]
    #[test]
    fn zero_filled_wal_certificate_suffix_allows_startup_and_later_commits() {
        use std::io::Write as _;

        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let source_root = tempfile::tempdir().expect("source mailbox");
        let source = source_root.path().join("storage.sqlite3");
        let writer = seed_native_wal_certificate_mailbox(&source);
        let source_certificate = fs::read(crate::sqlite_sidecar_path(&source, "-wal-cert"))
            .expect("native commit certificate");
        let record_len = u32::from_le_bytes(
            source_certificate[source_certificate.len() - 4..]
                .try_into()
                .unwrap(),
        ) as usize;
        assert!(record_len >= 8 && record_len <= source_certificate.len());

        for (zero_bytes, replace_certificate) in [
            (7, false),
            (8, false),
            (record_len, false),
            (record_len, true),
        ] {
            let family = mcp_agent_mail_db::pool::stage_sqlite_family_for_health_probe(&source)
                .unwrap()
                .expect("stage crash image");
            let db_path = family.path();
            let storage_root = db_path.parent().unwrap();
            let cert_path = crate::sqlite_sidecar_path(db_path, "-wal-cert");
            std::fs::OpenOptions::new()
                .write(true)
                .append(!replace_certificate)
                .truncate(replace_certificate)
                .open(&cert_path)
                .unwrap()
                .write_all(&vec![0; zero_bytes])
                .expect("inject unwritten certificate tail");

            let snapshot = || {
                [
                    "",
                    "-journal",
                    "-wal",
                    "-shm",
                    "-wal-cert",
                    "-wal-cert-head",
                    "-fsqlite-ns-gate",
                    "-fsqlite-ns-use",
                ]
                .into_iter()
                .map(|suffix| fs::read(crate::sqlite_sidecar_path(db_path, suffix)).ok())
                .collect::<Vec<_>>()
            };
            let before = snapshot();
            let database_url = format!("sqlite:///{}", db_path.display());
            let storage_root_s = storage_root.display().to_string();
            let target = tempfile::tempdir().unwrap();
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    ("DATABASE_URL", &database_url),
                    ("STORAGE_ROOT", &storage_root_s),
                    ("HTTP_PORT", "47351"),
                ],
                || {
                    for _ in 0..2 {
                        crate::run_startup_database_self_heal_with(
                            &database_url,
                            storage_root,
                            || panic!("an unwritten certificate tail does not need repair"),
                            |_| panic!("an unwritten certificate tail must not reconstruct"),
                        )
                        .expect("zero-filled suffix must pass the server's startup gate");
                    }
                    triage_envelope(target.path(), false).expect("triage with unwritten suffix")
                },
            );
            assert_eq!(report["live_health"]["status"], "ok", "{report}");
            assert_eq!(
                snapshot(),
                before,
                "health probes must preserve source bytes"
            );
            assert!(
                !mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(db_path).exists(),
                "a healthy startup must not enter recovery admission"
            );

            let reopened = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                .expect("runtime mailbox opens after successful preflight");
            let rows = reopened
                .query_sync("SELECT slug FROM projects ORDER BY id", &[])
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].get_named::<String>("slug").unwrap(),
                "certificate-commit"
            );
            reopened
                .execute_raw(
                    "INSERT INTO projects (id, slug, human_key, created_at) \
                     VALUES (2, 'after-zero-tail', '/after-zero-tail', 1)",
                )
                .expect("append a commit after the engine repairs only unwritten space");
            mcp_agent_mail_db::close_db_conn(reopened, "close recovered certificate mailbox");

            let reader = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                .expect("reopen after recovered append");
            let rows = reader
                .query_sync("SELECT slug FROM projects ORDER BY id", &[])
                .unwrap();
            let slugs = rows
                .iter()
                .map(|row| row.get_named::<String>("slug").unwrap())
                .collect::<Vec<_>>();
            assert_eq!(slugs, ["certificate-commit", "after-zero-tail"]);
            mcp_agent_mail_db::close_db_conn(reader, "close recovered certificate reader");
        }
        mcp_agent_mail_db::close_db_conn(writer, "close source certificate fixture");
    }

    #[cfg(unix)]
    #[test]
    fn wal_certificate_failure_preserves_family_and_gives_actionable_triage() {
        use std::io::Write as _;

        let _guard = DOCTOR_HEALTH_STDIO_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let source_root = tempfile::tempdir().expect("source mailbox");
        let source = source_root.path().join("storage.sqlite3");
        let writer = seed_native_wal_certificate_mailbox(&source);

        for mixed_with_zeros in [false, true] {
            let family = mcp_agent_mail_db::pool::stage_sqlite_family_for_health_probe(&source)
                .unwrap()
                .expect("stage crash image");
            let db_path = family.path();
            let storage_root = db_path.parent().unwrap();
            let cert_path = crate::sqlite_sidecar_path(db_path, "-wal-cert");
            let certificate = fs::read(&cert_path).expect("native commit certificate");
            let record_len =
                u32::from_le_bytes(certificate[certificate.len() - 4..].try_into().unwrap())
                    as usize;
            assert!(record_len >= 8 && record_len <= certificate.len());
            let wal_path = crate::sqlite_sidecar_path(db_path, "-wal");
            assert!(
                fs::metadata(wal_path).unwrap().len()
                    > mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES
            );
            // Unlike unwritten all-zero space, arbitrary nonzero bytes must
            // still fail closed, including a single nonzero byte amid zeros.
            let mut suffix = vec![0xa5; record_len];
            if mixed_with_zeros {
                suffix.fill(0);
                suffix[record_len / 2] = 0xa5;
            }
            std::fs::OpenOptions::new()
                .append(true)
                .open(&cert_path)
                .unwrap()
                .write_all(&suffix)
                .expect("append unrecognized certificate suffix");

            let snapshot = || {
                [
                    "",
                    "-journal",
                    "-wal",
                    "-shm",
                    "-wal-cert",
                    "-wal-cert-head",
                    "-fsqlite-ns-gate",
                    "-fsqlite-ns-use",
                ]
                .into_iter()
                .map(|suffix| fs::read(crate::sqlite_sidecar_path(db_path, suffix)).ok())
                .collect::<Vec<_>>()
            };
            let entries = || {
                let mut names = fs::read_dir(storage_root)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>();
                names.sort();
                names
            };
            let before = snapshot();
            let entries_before = entries();
            let breaker = mcp_agent_mail_db::recovery_breaker::breaker_sidecar_path(db_path);
            assert!(!breaker.exists());
            let repairs = std::cell::Cell::new(0);
            let reconstructs = std::cell::Cell::new(0);
            let database_url = format!("sqlite:///{}", db_path.display());
            let storage_root_s = storage_root.display().to_string();
            let target = tempfile::tempdir().unwrap();
            let report = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[
                    ("DATABASE_URL", &database_url),
                    ("STORAGE_ROOT", &storage_root_s),
                    ("HTTP_PORT", "47351"),
                ],
                || {
                    for _ in 0..2 {
                        let error = crate::run_startup_database_self_heal_with(
                            &database_url,
                            storage_root,
                            || {
                                repairs.set(repairs.get() + 1);
                                Ok(())
                            },
                            |_| {
                                reconstructs.set(reconstructs.get() + 1);
                                Ok(())
                            },
                        )
                        .expect_err("certificate failure must refuse automatic startup recovery");
                        let detail = error.to_string();
                        assert!(
                            detail
                                .contains("certificate suffix does not start at a record boundary"),
                            "{detail}"
                        );
                        assert!(
                            detail.contains(
                                mcp_agent_mail_db::error::WAL_CERTIFICATE_RECOVERY_GUIDANCE
                            ),
                            "{detail}"
                        );
                        assert!(!crate::is_sqlite_recovery_error_message(&detail));
                        let refusal = crate::doctor_require_recoverable_probe_error(&error)
                            .expect_err("a certificate refusal does not authorize reconstruction");
                        assert!(refusal.to_string().contains("not authorized"));
                    }
                    triage_envelope(target.path(), false).expect("triage still produces a report")
                },
            );
            assert_eq!(repairs.get(), 0);
            assert_eq!(reconstructs.get(), 0);
            assert_eq!(report["live_health"]["class"], "wal_certificate_corruption");
            assert_eq!(report["live_health"]["policy"]["repairable"], false);
            assert_eq!(report["live_health"]["policy"]["safe_to_retry"], false);
            assert_eq!(
                report["live_health"]["policy"]["safe_to_continue_read_only"],
                false
            );
            assert_eq!(report["live_health"]["policy"]["blocks_edits"], true);
            assert_eq!(report["recommended_command"], "am doctor backups --json");
            assert_doctor_command_parses(report["recommended_command"].as_str().unwrap());
            assert!(report["actions_planned"][0]["fix_command"].is_null());
            assert_eq!(
                report["actions_planned"][0]["diagnostic_command"],
                "am doctor backups --json"
            );
            assert_eq!(report["actions_planned"][0]["blocked"], true);
            assert_eq!(
                snapshot(),
                before,
                "all source family bytes must be preserved"
            );
            assert_eq!(
                entries(),
                entries_before,
                "no live recovery artifacts may be published"
            );
            assert!(
                !breaker.exists(),
                "read-only refusal must not enter recovery admission"
            );
        }
        mcp_agent_mail_db::close_db_conn(writer, "close source certificate fixture");
    }

    #[test]
    fn triage_findings_command_targets_a_registered_fm_and_parses() {
        let p0 = fixers::registry()
            .into_iter()
            .find(|spec| spec.severity == "P0")
            .expect("registry has a P0 FM")
            .id;
        let p2 = "fm-db-state-files-legacy-fts-residue";
        // A P0 anywhere wins and is applied; otherwise the first FM is only
        // rehearsed.
        let mixed = serde_json::json!([
            {"id": p2, "severity": "P2"},
            {"id": p0, "severity": "P0"},
        ]);
        assert_eq!(
            triage_findings_command(&mixed),
            fixers::fix_only_command(p0)
        );
        let minor = serde_json::json!([{"id": p2, "severity": "P2"}]);
        assert_eq!(
            triage_findings_command(&minor),
            format!("am doctor fix --only {p2} --dry-run")
        );
        // Per-FM run envelopes carry counts, not findings: re-detect.
        assert_eq!(
            triage_findings_command(&serde_json::json!([])),
            TRIAGE_SCAN_COMMAND
        );
        for command in [
            triage_findings_command(&mixed),
            triage_findings_command(&minor),
            triage_findings_command(&serde_json::Value::Null),
        ] {
            assert_doctor_command_parses(&command);
        }
    }

    #[cfg(unix)]
    #[test]
    fn doctor_health_fails_live_mailbox_before_trusting_latest_report() {
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
            .expect("open incomplete live db");
        conn.execute_raw("CREATE TABLE placeholder(value TEXT)")
            .expect("create non-mailbox table");
        drop(conn);

        let doctor_root = target.path().join(".doctor");
        let run_id = "2026-05-14T00-00-00Z__healthy";
        let run_dir = doctor_root.join("runs").join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("report.json"),
            r#"{"ok":true,"summary":{"total_findings":0},"exit_code":0}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(Path::new("runs").join(run_id), doctor_root.join("latest"))
            .unwrap();

        let storage_root_s = storage_root.path().display().to_string();
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                // Pin to an unused port so the I2 TUI-liveness probe sees
                // "unreachable" (stays silent) rather than contacting a real
                // server bound on the default 8765 during the test.
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target.path()),
        );

        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "live mailbox repair need must beat stale healthy report: {result:?}"
        );
    }

    #[test]
    fn doctor_health_reports_truncated_wal_without_quarantine() {
        let target = tempfile::tempdir().unwrap();
        let storage_root = tempfile::tempdir().unwrap();
        let db_path = storage_root.path().join("storage.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        let conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
            .expect("open live db");
        conn.execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
            .expect("apply pragmas");
        conn.execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize schema");
        drop(conn);

        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        fs::write(
            &wal_path,
            vec![0_u8; mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize],
        )
        .expect("write header-only wal");

        let storage_root_s = storage_root.path().display().to_string();
        let result = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("DATABASE_URL", &db_url),
                ("STORAGE_ROOT", &storage_root_s),
                // Pin to an unused port so the I2 TUI-liveness probe sees
                // "unreachable" (stays silent) rather than contacting a real
                // server bound on the default 8765 during the test.
                ("HTTP_PORT", "47351"),
            ],
            || handle_health(target.path()),
        );

        assert!(
            matches!(result, Err(CliError::ExitCode(1))),
            "truncated WAL should fail health without cleanup: {result:?}"
        );
        assert!(wal_path.exists(), "health must not quarantine WAL sidecars");
    }

    #[cfg(unix)]
    #[test]
    fn latest_doctor_report_path_accepts_canonical_relative_latest_symlink() {
        let root = tempfile::tempdir().unwrap();
        let doctor_root = root.path().join(".doctor");
        let run_dir = doctor_root.join("runs/2026-05-13T00-00-00Z__abc123");
        fs::create_dir_all(&run_dir).unwrap();
        let report_path = run_dir.join("report.json");
        fs::write(&report_path, "{}").unwrap();
        std::os::unix::fs::symlink(
            Path::new("runs/2026-05-13T00-00-00Z__abc123"),
            doctor_root.join("latest"),
        )
        .unwrap();

        assert_eq!(
            latest_doctor_report_path_for_root(&doctor_root).as_deref(),
            Some(report_path.as_path())
        );
    }

    #[cfg(unix)]
    #[test]
    fn latest_doctor_report_path_rejects_absolute_latest_symlink() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let doctor_root = root.path().join(".doctor");
        let outside_run = outside.path().join("runs/2026-05-13T00-00-00Z__abc123");
        fs::create_dir_all(&doctor_root).unwrap();
        fs::create_dir_all(&outside_run).unwrap();
        fs::write(outside_run.join("report.json"), r#"{"ok":true}"#).unwrap();
        std::os::unix::fs::symlink(&outside_run, doctor_root.join("latest")).unwrap();

        assert_eq!(latest_doctor_report_path_for_root(&doctor_root), None);
    }

    #[cfg(unix)]
    #[test]
    fn latest_doctor_report_path_rejects_parent_traversal_latest_symlink() {
        let root = tempfile::tempdir().unwrap();
        let doctor_root = root.path().join(".doctor");
        let outside_run = root.path().join("outside-run");
        fs::create_dir_all(&doctor_root).unwrap();
        fs::create_dir_all(&outside_run).unwrap();
        fs::write(outside_run.join("report.json"), r#"{"ok":true}"#).unwrap();
        std::os::unix::fs::symlink(Path::new("../outside-run"), doctor_root.join("latest"))
            .unwrap();

        assert_eq!(latest_doctor_report_path_for_root(&doctor_root), None);
    }

    #[cfg(unix)]
    #[test]
    fn path_absent_without_following_symlink_treats_dangling_symlink_as_present() {
        let root = tempfile::tempdir().unwrap();
        let dangling = root.path().join("dangling");
        let missing = root.path().join("missing");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();

        assert!(path_absent_without_following_symlink(&missing));
        assert!(
            !path_absent_without_following_symlink(&dangling),
            "dangling symlink should count as present doctor state"
        );
    }

    #[test]
    fn canonical_mcp_url_uses_client_connect_host_for_wildcard_bind() {
        let config = Config {
            http_host: "0.0.0.0".to_string(),
            http_port: 7777,
            http_path: "/api/".to_string(),
            ..Default::default()
        };

        assert_eq!(
            canonical_mcp_url_for_config(&config),
            "http://127.0.0.1:7777/api/"
        );
    }

    #[test]
    fn canonical_mcp_url_normalizes_unbracketed_ipv6_and_path() {
        let config = Config {
            http_host: "2001:db8::42".to_string(),
            http_port: 7777,
            http_path: "api".to_string(),
            ..Default::default()
        };

        assert_eq!(
            canonical_mcp_url_for_config(&config),
            "http://[2001:db8::42]:7777/api/"
        );
    }

    #[test]
    fn token_backup_candidates_references_canonical_suffix_list() {
        // Pass-18: the handler must enumerate via the module's canonical
        // `BACKUP_SUFFIX_HINTS` so widening the detector's accept-set
        // automatically widens the enumeration. Plant one file per
        // canonical suffix; assert every one is returned.
        let root = tempfile::tempdir().unwrap();
        for suffix in fixers::world_readable_token_bak::BACKUP_SUFFIX_HINTS {
            // Strip the leading dot for the filename stem.
            let name = format!("config.toml{suffix}");
            fs::write(root.path().join(&name), "HTTP_BEARER_TOKEN=secret").unwrap();
        }
        let candidates = token_backup_candidates(root.path(), None);
        let names = candidates
            .iter()
            .filter(|p| p.starts_with(root.path()))
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect::<std::collections::BTreeSet<_>>();
        for suffix in fixers::world_readable_token_bak::BACKUP_SUFFIX_HINTS {
            let expected = format!("config.toml{suffix}");
            assert!(
                names.contains(expected.as_str()),
                "handler enumeration must cover canonical suffix `{suffix}` (got: {names:?})"
            );
        }
    }

    #[test]
    fn default_token_backup_candidates_covers_detector_suffixes() {
        let root = tempfile::tempdir().unwrap();
        for name in [
            "config.toml.bak",
            "config.toml.tmp",
            "config.toml.backup",
            "config.toml.orig",
            "config.toml.old",
        ] {
            fs::write(root.path().join(name), "HTTP_BEARER_TOKEN=secret").unwrap();
        }
        fs::write(root.path().join("config.toml"), "HTTP_BEARER_TOKEN=secret").unwrap();

        let candidates = token_backup_candidates(root.path(), None);
        let names = candidates
            .iter()
            .filter(|path| path.starts_with(root.path()))
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect::<std::collections::BTreeSet<_>>();

        for expected in [
            "config.toml.bak",
            "config.toml.tmp",
            "config.toml.backup",
            "config.toml.orig",
            "config.toml.old",
        ] {
            assert!(
                names.contains(expected),
                "missing backup candidate {expected}: {names:?}"
            );
        }
        assert!(!names.contains("config.toml"));
    }

    #[test]
    fn default_token_backup_candidates_scans_common_client_config_dirs() {
        let storage_root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let client_dirs = [".codex", ".claude", ".cursor", ".windsurf", ".gemini"];
        for dir in client_dirs {
            let root = home.path().join(dir);
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("mcp.json.bak"), "HTTP_BEARER_TOKEN=secret").unwrap();
        }

        let candidates = token_backup_candidates(storage_root.path(), Some(home.path()));
        let candidate_strings = candidates
            .iter()
            .map(|path| path.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("\n");

        for dir in client_dirs {
            let expected = home.path().join(dir).join("mcp.json.bak");
            assert!(
                candidates.contains(&expected),
                "missing backup candidate {} in:\n{}",
                expected.display(),
                candidate_strings
            );
        }
    }

    #[test]
    fn support_bundle_redacts_sensitive_text_classes() {
        let ctx = SupportRedactionContext {
            storage_root: PathBuf::from("/home/ubuntu/.mcp_agent_mail_git_mailbox_repo"),
            database_path: PathBuf::from(
                "/home/ubuntu/.mcp_agent_mail_git_mailbox_repo/storage.sqlite3",
            ),
            redact_subjects: true,
        };
        let input = r#"HTTP_BEARER_TOKEN=abc123
Authorization: Bearer secret.jwt.token
OPENAI_API_KEY=sk-test
DATABASE_URL=sqlite://user:pass@example.invalid/mail
subject=Sensitive incident title
body_md=private message body phrase
attachments=screenshot-secret.png
path=/home/ubuntu/.mcp_agent_mail_git_mailbox_repo/storage.sqlite3
"#;

        let redacted = redact_support_text(input, &ctx);
        for forbidden in [
            "abc123",
            "secret.jwt.token",
            "sk-test",
            "user:pass",
            "Sensitive",
            "private message body phrase",
            "screenshot-secret.png",
            "/home/ubuntu/.mcp_agent_mail_git_mailbox_repo",
        ] {
            assert!(
                !redacted.contains(forbidden),
                "support bundle text leaked {forbidden}: {redacted}"
            );
        }
        assert!(redacted.contains("<redacted-secret>"));
        assert!(redacted.contains("<redacted-message-body>"));
        assert!(redacted.contains("<redacted-attachment-metadata>"));
        assert!(redacted.contains("<redacted-path>"));
    }

    #[test]
    fn support_bundle_redaction_corpus_covers_field_and_content_variants() {
        let ctx = SupportRedactionContext {
            storage_root: PathBuf::from("/tmp/mail-storage"),
            database_path: PathBuf::from("/tmp/mail-storage/storage.sqlite3"),
            redact_subjects: true,
        };
        struct CorpusCase {
            name: &'static str,
            value: serde_json::Value,
            forbidden: &'static [&'static str],
            retained: &'static [&'static str],
        }
        let cases = vec![
            CorpusCase {
                name: "field-name secrets inside nested JSON",
                value: serde_json::json!({
                    "OPENAI_API_KEY": "sk-field-secret",
                    "bearer_header": "Bearer field-token",
                    "nested": {
                        "password": "hunter2",
                        "reason_code": "foreign_key_integrity",
                        "artifact_path_kind": "doctor_forensic_manifest"
                    }
                }),
                forbidden: &["sk-field-secret", "field-token", "hunter2"],
                retained: &["foreign_key_integrity", "doctor_forensic_manifest"],
            },
            CorpusCase {
                name: "safe command and query params redact values but keep command shape",
                value: serde_json::json!({
                    "safe_command": "am doctor support-bundle --bearer-token=command-secret --database-url sqlite://user:pass@example.invalid/mail?token=url-secret",
                    "category": "recovery",
                    "reason": "operator asked for sanitized bundle"
                }),
                forbidden: &["command-secret", "user:pass", "url-secret"],
                retained: &["am doctor support-bundle", "recovery", "sanitized bundle"],
            },
            CorpusCase {
                name: "free text logs with mixed separators",
                value: serde_json::Value::String(
                    "TOKEN\u{ff1a}unicode-secret\nDATABASE_URL: sqlite://user:pass@example.invalid/mail\nAuthorization: Bearer log-secret\nsubject=Sensitive title\nbody_md=Private body\nattachments=secret.png\npath=/tmp/mail-storage/storage.sqlite3\nsource_path_class=operator_supplied_log"
                        .to_string(),
                ),
                forbidden: &[
                    "unicode-secret",
                    "user:pass",
                    "log-secret",
                    "Sensitive title",
                    "Private body",
                    "secret.png",
                    "/tmp/mail-storage",
                ],
                retained: &["source_path_class=operator_supplied_log"],
            },
        ];

        for case in cases {
            let redacted = redact_support_json(case.value, &ctx, None);
            let encoded = serde_json::to_string(&redacted).unwrap();
            for forbidden in case.forbidden {
                assert!(
                    !encoded.contains(forbidden),
                    "{} leaked forbidden value {forbidden}: {encoded}",
                    case.name
                );
            }
            for retained in case.retained {
                assert!(
                    encoded.contains(retained),
                    "{} lost non-sensitive detail {retained}: {encoded}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn support_bundle_redacts_json_bodies_subjects_and_attachments() {
        let ctx = SupportRedactionContext {
            storage_root: PathBuf::from("/tmp/mail-storage"),
            database_path: PathBuf::from("/tmp/mail-storage/storage.sqlite3"),
            redact_subjects: true,
        };
        let value = serde_json::json!({
            "subject": "Sensitive subject",
            "body_md": "Private body text",
            "attachments": ["secret-attachment.png"],
            "database_url": "sqlite://user:pass@example.invalid/mail",
            "nested": {
                "authorization": "Bearer abc123"
            }
        });

        let redacted = redact_support_json(value, &ctx, None);
        let encoded = serde_json::to_string(&redacted).unwrap();
        for forbidden in [
            "Sensitive subject",
            "Private body text",
            "secret-attachment.png",
            "user:pass",
            "abc123",
        ] {
            assert!(
                !encoded.contains(forbidden),
                "support bundle JSON leaked {forbidden}: {encoded}"
            );
        }
        assert!(encoded.contains("<redacted-subject>"));
        assert!(encoded.contains("<redacted-message-body>"));
        assert!(encoded.contains("<redacted-attachment-metadata>"));
    }

    #[test]
    fn support_bundle_manifest_lists_inclusions_and_omissions() {
        let root = tempfile::tempdir().unwrap();
        let storage_root = root.path().join("storage");
        let forensics = storage_root
            .join("doctor")
            .join("forensics")
            .join("storage")
            .join("repair-20260511");
        fs::create_dir_all(&forensics).unwrap();
        fs::write(
            forensics.join("manifest.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "command": "repair",
                "source": {
                    "database_url": "sqlite://user:pass@example.invalid/mail",
                    "db_path": storage_root.join("storage.sqlite3").display().to_string()
                },
                "subject": "Sensitive support subject",
                "body_md": "Private support body",
                "attachments": ["private-evidence.png"]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            forensics.join("summary.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "command": "repair",
                "body": "Private summary body"
            }))
            .unwrap(),
        )
        .unwrap();
        let stdout_log = root.path().join("stdout.log");
        fs::write(
            &stdout_log,
            "Bearer abc123\nsubject=Sensitive log subject\nbody=Private log body\n",
        )
        .unwrap();

        let mut config = Config {
            storage_root: storage_root.clone(),
            // Pin an unused port so the bundle's live liveness/port probes
            // (I1/I4) fail fast and deterministically instead of contacting a
            // real server that may be listening on the default 8765.
            http_port: 1,
            ..Default::default()
        };
        config.http_bearer_token = Some("not-written".to_string());
        let result = create_support_bundle(
            &config,
            &format!("sqlite:///{}/storage.sqlite3", storage_root.display()),
            SupportBundleOptions {
                output_dir: Some(root.path().join("bundles")),
                stdout_log: Some(stdout_log),
                stderr_log: None,
                redact_subjects: true,
            },
        )
        .unwrap();

        assert_eq!(result.observed_recovery_command.as_deref(), Some("repair"));
        let manifest = fs::read_to_string(&result.manifest_path).unwrap();
        for required in [
            "\"manifest.json\"",
            "\"summary.json\"",
            "\"reports/latest-forensic-manifest.json\"",
            "\"logs/stdout.log\"",
            "\"redaction_mode\"",
            "\"source_path_class\"",
            "\"SQLite database and sidecars\"",
            "\"message bodies and canonical message files\"",
            "\"attachment contents and attachment filenames\"",
        ] {
            assert!(
                manifest.contains(required),
                "support bundle manifest missing {required}: {manifest}"
            );
        }
        for forbidden in [
            "user:pass",
            "abc123",
            "Sensitive support subject",
            "Private support body",
            "private-evidence.png",
            storage_root.to_string_lossy().as_ref(),
        ] {
            assert!(
                !manifest.contains(forbidden),
                "support bundle manifest leaked {forbidden}: {manifest}"
            );
        }
    }

    #[test]
    fn support_bundle_includes_reliability_snapshot() {
        // N2 (br-bvq1x.14.2): the bundle must inline the reliability snapshot —
        // runtime identity (binary/version + offline am_version verdict, J2/J3),
        // the host-pressure section (J1), TUI/runtime loop heartbeats (I1/I2),
        // the unified process-owner model (I4), and the fs-based
        // mailbox-ownership/lock state (D1) — redaction-safe, with the field
        // schema documented inline and an at-a-glance summary pointer.
        let root = tempfile::tempdir().unwrap();
        let storage_root = root.path().join("storage");
        fs::create_dir_all(&storage_root).unwrap();
        let config = Config {
            storage_root: storage_root.clone(),
            // Pin an unused port so the bundle's live liveness/port probes
            // (I1/I4) fail fast and deterministically instead of contacting a
            // real server that may be listening on the default 8765.
            http_port: 1,
            ..Default::default()
        };
        let result = create_support_bundle(
            &config,
            &format!("sqlite:///{}/storage.sqlite3", storage_root.display()),
            SupportBundleOptions {
                output_dir: Some(root.path().join("bundles")),
                stdout_log: None,
                stderr_log: None,
                redact_subjects: true,
            },
        )
        .unwrap();

        let snap_path = Path::new(&result.bundle_path)
            .join("reports")
            .join("reliability-snapshot.json");
        let snap_text = fs::read_to_string(&snap_path).expect("reliability-snapshot.json present");
        let snap: serde_json::Value = serde_json::from_str(&snap_text).unwrap();
        assert_eq!(snap["section"], "reliability_snapshot");
        // Runtime identity names the binary/version + the offline am_version verdict.
        assert!(
            snap.pointer("/runtime_identity/version").is_some(),
            "snapshot must carry runtime_identity.version: {snap}"
        );
        assert!(
            snap.pointer("/runtime_identity/am_version/state").is_some(),
            "snapshot must carry the am_version self-check: {snap}"
        );
        // Host-pressure section (J1) present with its verdict field.
        assert!(
            snap.pointer("/host/host_pressure_likely").is_some(),
            "snapshot must carry the host-pressure section: {snap}"
        );
        // I1/I2: TUI/runtime loop heartbeats. The probe is pinned to an unused
        // port above, so it records an honest `unreachable` source.
        assert_eq!(
            snap.pointer("/tui_liveness/source")
                .and_then(serde_json::Value::as_str),
            Some("unreachable"),
            "tui_liveness must report unreachable with no server up: {snap}"
        );
        // I4: the five process-owner dimensions are all present.
        for dim in ["expected_service", "actual_processes", "port", "db_path"] {
            assert!(
                snap.pointer(&format!("/process_owner/{dim}")).is_some(),
                "snapshot process_owner missing `{dim}`: {snap}"
            );
        }
        assert!(
            snap.pointer("/process_owner_divergences")
                .and_then(serde_json::Value::as_array)
                .is_some(),
            "process_owner_divergences must be an array: {snap}"
        );
        // D1: fs-based mailbox-ownership/lock state.
        assert!(
            snap.pointer("/mailbox_ownership/disposition").is_some(),
            "snapshot must carry mailbox_ownership.disposition: {snap}"
        );
        // Field schema is documented inline (no out-of-band lookup needed) for
        // every section.
        for section in [
            "runtime_identity",
            "host",
            "tui_liveness",
            "process_owner",
            "process_owner_divergences",
            "mailbox_ownership",
        ] {
            assert!(
                snap.pointer(&format!("/field_schema/{section}")).is_some(),
                "field_schema does not document `{section}`: {snap}"
            );
        }

        // The summary surfaces an at-a-glance reliability pointer.
        let summary: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&result.summary_path).unwrap()).unwrap();
        assert_eq!(
            summary
                .pointer("/reliability_snapshot/file")
                .and_then(serde_json::Value::as_str),
            Some("reports/reliability-snapshot.json")
        );
        for quick_field in [
            "am_version_state",
            "tui_liveness_overall",
            "process_owner_divergence_count",
            "supervisor_respawn_loop",
            "mailbox_ownership_disposition",
        ] {
            assert!(
                summary
                    .pointer(&format!("/reliability_snapshot/{quick_field}"))
                    .is_some(),
                "summary.reliability_snapshot missing quick-triage field `{quick_field}`: {summary}"
            );
        }

        // Redaction-safe: the absolute storage_root must not leak into the snapshot.
        assert!(
            !snap_text.contains(storage_root.to_string_lossy().as_ref()),
            "reliability snapshot leaked storage_root: {snap_text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn support_bundle_refuses_symlink_output_root() {
        let root = tempfile::tempdir().unwrap();
        let storage_root = root.path().join("storage");
        fs::create_dir_all(&storage_root).unwrap();
        let real_output = root.path().join("real-output");
        fs::create_dir_all(&real_output).unwrap();
        let symlink_output = root.path().join("linked-output");
        std::os::unix::fs::symlink(&real_output, &symlink_output).unwrap();

        let config = Config {
            storage_root,
            // Pin an unused port (the symlink check errors out before any
            // probe, but keep it hermetic regardless).
            http_port: 1,
            ..Default::default()
        };
        let err = create_support_bundle(
            &config,
            "sqlite:///missing.sqlite3",
            SupportBundleOptions {
                output_dir: Some(symlink_output),
                stdout_log: None,
                stderr_log: None,
                redact_subjects: false,
            },
        )
        .expect_err("support bundle should refuse symlinked output roots");
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal, got: {err}"
        );
    }
}
