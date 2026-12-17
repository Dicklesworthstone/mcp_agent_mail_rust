//! Project-scoped `am doctor repair <PROJECT>` planning, generation-bound
//! application, journaled publication recovery, and machine-readable limits.
//!
//! Safety invariants:
//! - Strictly confined to the resolved canonical project identity.
//! - Never widens scope automatically and never falls back to unscoped repair,
//!   store-wide `VACUUM`/`REINDEX`, global `fts_messages('rebuild')`, or archive
//!   reconstruction.
//! - Empty, whitespace, unknown, or ambiguous selectors fail closed before any
//!   mutation.
//! - Plans bind to the observed store generation (`db_identity.generation_id`,
//!   `PRAGMA schema_version`, and a SHA-256 digest of the selected project's
//!   observed rows). Any intervening mutation before `BEGIN IMMEDIATE` fails
//!   closed with an explicit conflict.
//! - Preserves pre-repair backups, recovery outbox tables, archive files, and
//!   unrelated projects' messages, leases, stats, and FTS rows.
//! - Never deletes files or directories (RULE 1); journal records and backups
//!   are written atomically via temp-file + sync + rename.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use mcp_agent_mail_core::resolve_project_identity;
use mcp_agent_mail_db::sqlmodel_core::Value;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CliError, CliResult, DoctorRepairOptions};

const SCOPED_REPAIR_SCHEMA_VERSION: &str = "doctor_scoped_repair.v1";
const SCOPED_REPAIR_JOURNAL_SCHEMA_VERSION: &str = "doctor_scoped_repair_journal.v1";

const NON_WIDENING_BOUNDARIES: [&str; 6] = [
    "other_projects_untouched",
    "no_global_vacuum",
    "no_global_reindex",
    "no_global_fts_rebuild",
    "no_archive_reconstruct",
    "no_implicit_unscoped_retry",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScopedRepairStatus {
    Ok,
    Refused,
    Conflict,
    Recoverable,
}

impl ScopedRepairStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Refused => "refused",
            Self::Conflict => "conflict",
            Self::Recoverable => "recoverable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScopedRepairLimitKind {
    EmptyProjectSelector,
    UnknownProjectSelector,
    AmbiguousProjectSelector,
    DeniedAuthority,
    GlobalLockRequired,
    SnapshotConflict,
    InterruptedPublication,
}

impl ScopedRepairLimitKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::EmptyProjectSelector => "empty_project_selector",
            Self::UnknownProjectSelector => "unknown_project_selector",
            Self::AmbiguousProjectSelector => "ambiguous_project_selector",
            Self::DeniedAuthority => "denied_authority",
            Self::GlobalLockRequired => "global_lock_required",
            Self::SnapshotConflict => "snapshot_conflict",
            Self::InterruptedPublication => "interrupted_publication",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRepairLimit {
    pub kind: ScopedRepairLimitKind,
    pub code: String,
    pub message: String,
    pub requires_global_lock: bool,
    pub requires_unscoped_repair: bool,
    /// Project-scoped repair never retries unscoped automatically.
    pub implicit_unscoped_retry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_contended: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub candidate_projects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CanonicalProjectTarget {
    pub selector: String,
    pub resolved_via: String,
    pub project_id: i64,
    pub slug: String,
    pub human_key: String,
    pub canonical_path: String,
    pub project_uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ObservedStoreGeneration {
    pub db_generation_id: Option<String>,
    pub schema_version: i64,
    pub project_snapshot_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRecipientTarget {
    pub rowid: i64,
    pub message_id: i64,
    pub agent_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutOfScopeUntouchedSummary {
    pub other_project_dangling_recipients: usize,
    pub other_project_missing_agent_recipients: usize,
    pub unattributable_orphan_recipients: usize,
    pub unattributable_orphan_messages: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRepairActionSummary {
    pub deleted_dangling_recipients: usize,
    pub pruned_missing_agent_recipients: usize,
    pub preserved_missing_agent_recipients: usize,
    pub deleted_dangling_deliveries: usize,
    pub deleted_dangling_receipts: usize,
    pub rebuilt_inbox_stats_agents: usize,
    pub repaired_fts_messages: usize,
}

impl ScopedRepairActionSummary {
    const fn total_mutating_actions(&self) -> usize {
        self.deleted_dangling_recipients
            + self.pruned_missing_agent_recipients
            + self.deleted_dangling_deliveries
            + self.deleted_dangling_receipts
            + self.rebuilt_inbox_stats_agents
            + self.repaired_fts_messages
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRepairPlan {
    pub plan_id: String,
    pub project: CanonicalProjectTarget,
    pub observed_generation: ObservedStoreGeneration,
    pub prune_orphan_recipients: bool,
    pub dangling_recipients: Vec<ScopedRecipientTarget>,
    pub missing_agent_recipients_to_prune: Vec<ScopedRecipientTarget>,
    pub preserved_missing_agent_recipients: usize,
    pub dangling_project_deliveries: Vec<i64>,
    pub dangling_project_receipts: Vec<ScopedRecipientTarget>,
    pub drifted_inbox_stats_agents: Vec<i64>,
    pub fts_repair_messages: Vec<i64>,
    pub out_of_scope_untouched: OutOfScopeUntouchedSummary,
}

impl ScopedRepairPlan {
    pub(crate) fn planned_summary(&self) -> ScopedRepairActionSummary {
        ScopedRepairActionSummary {
            deleted_dangling_recipients: self.dangling_recipients.len(),
            pruned_missing_agent_recipients: self.missing_agent_recipients_to_prune.len(),
            preserved_missing_agent_recipients: self.preserved_missing_agent_recipients,
            deleted_dangling_deliveries: self.dangling_project_deliveries.len(),
            deleted_dangling_receipts: self.dangling_project_receipts.len(),
            rebuilt_inbox_stats_agents: self.drifted_inbox_stats_agents.len(),
            repaired_fts_messages: self.fts_repair_messages.len(),
        }
    }

    pub(crate) fn total_planned_actions(&self) -> usize {
        self.planned_summary().total_mutating_actions()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScopedRepairJournalState {
    Committing,
    Published,
    Conflict,
    Reconciled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRepairJournal {
    pub schema_version: String,
    pub plan_id: String,
    pub project: CanonicalProjectTarget,
    pub pre_generation: ObservedStoreGeneration,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_post_generation: Option<ObservedStoreGeneration>,
    pub state: ScopedRepairJournalState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub planned_action_count: usize,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PriorJournalStatus {
    CommittedPendingReceipt,
    UncommittedRecoverable,
    DivergedAfterInterrupt,
}

impl PriorJournalStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::CommittedPendingReceipt => "committed_pending_receipt",
            Self::UncommittedRecoverable => "uncommitted_recoverable",
            Self::DivergedAfterInterrupt => "diverged_after_interrupt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PriorJournalReconciliation {
    pub status: PriorJournalStatus,
    pub plan_id: String,
    pub journal_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScopedRepairReport {
    pub schema_version: String,
    pub scope: String,
    pub dry_run: bool,
    pub status: ScopedRepairStatus,
    pub widened_scope: bool,
    pub implicit_unscoped_retry: bool,
    pub exit_code: i32,
    pub selector: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<CanonicalProjectTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<ObservedStoreGeneration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_generation: Option<ObservedStoreGeneration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub actions_planned: usize,
    pub actions_applied: usize,
    pub summary: ScopedRepairActionSummary,
    pub out_of_scope_untouched: OutOfScopeUntouchedSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journal_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_interrupted_journal: Option<PriorJournalReconciliation>,
    pub reconciled_interrupted_publication: bool,
    pub already_repaired: bool,
    pub limits: Vec<ScopedRepairLimit>,
    pub non_widening_boundaries: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recheck_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revert_command: Option<String>,
}

impl ScopedRepairReport {
    fn base(selector: &str, dry_run: bool, status: ScopedRepairStatus, exit_code: i32) -> Self {
        Self {
            schema_version: SCOPED_REPAIR_SCHEMA_VERSION.to_string(),
            scope: "project".to_string(),
            dry_run,
            status,
            widened_scope: false,
            implicit_unscoped_retry: false,
            exit_code,
            selector: selector.to_string(),
            project: None,
            observed_generation: None,
            post_generation: None,
            plan_id: None,
            actions_planned: 0,
            actions_applied: 0,
            summary: ScopedRepairActionSummary::default(),
            out_of_scope_untouched: OutOfScopeUntouchedSummary::default(),
            backup_path: None,
            journal_path: None,
            prior_interrupted_journal: None,
            reconciled_interrupted_publication: false,
            already_repaired: false,
            limits: Vec::new(),
            non_widening_boundaries: NON_WIDENING_BOUNDARIES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            next_action: None,
            resume_command: None,
            recheck_command: None,
            revert_command: None,
        }
    }
}

#[cfg(test)]
pub(crate) enum ScopedRepairTestFault {
    AfterPlanBeforeApply(Box<dyn FnOnce() + Send>),
    InterruptBeforeCommit,
    InterruptAfterCommitBeforeReceipt,
}

#[cfg(test)]
thread_local! {
    static SCOPED_REPAIR_TEST_FAULT: std::cell::RefCell<Option<ScopedRepairTestFault>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_scoped_repair_test_fault(fault: Option<ScopedRepairTestFault>) {
    SCOPED_REPAIR_TEST_FAULT.with(|cell| {
        *cell.borrow_mut() = fault;
    });
}

#[cfg(test)]
fn take_after_plan_hook() -> Option<Box<dyn FnOnce() + Send>> {
    SCOPED_REPAIR_TEST_FAULT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if matches!(
            &*borrow,
            Some(ScopedRepairTestFault::AfterPlanBeforeApply(_))
        ) {
            match borrow.take() {
                Some(ScopedRepairTestFault::AfterPlanBeforeApply(f)) => Some(f),
                _ => None,
            }
        } else {
            None
        }
    })
}

#[cfg(test)]
fn should_interrupt_before_commit() -> bool {
    SCOPED_REPAIR_TEST_FAULT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if matches!(&*borrow, Some(ScopedRepairTestFault::InterruptBeforeCommit)) {
            *borrow = None;
            true
        } else {
            false
        }
    })
}

#[cfg(test)]
fn should_interrupt_after_commit_before_receipt() -> bool {
    SCOPED_REPAIR_TEST_FAULT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if matches!(
            &*borrow,
            Some(ScopedRepairTestFault::InterruptAfterCommitBeforeReceipt)
        ) {
            *borrow = None;
            true
        } else {
            false
        }
    })
}

#[cfg(not(test))]
fn take_after_plan_hook() -> Option<Box<dyn FnOnce() + Send>> {
    None
}

#[cfg(not(test))]
const fn should_interrupt_before_commit() -> bool {
    false
}

#[cfg(not(test))]
const fn should_interrupt_after_commit_before_receipt() -> bool {
    false
}

fn emit_report(report: &ScopedRepairReport, json: bool) {
    if json {
        if let Ok(rendered) = serde_json::to_string_pretty(report) {
            ftui_runtime::ftui_println!("{rendered}");
        }
        return;
    }

    ftui_runtime::ftui_println!("Project-scoped doctor repair");
    ftui_runtime::ftui_println!("  scope: {}", report.scope);
    ftui_runtime::ftui_println!("  dry_run: {}", report.dry_run);
    ftui_runtime::ftui_println!("  status: {}", report.status.as_str());
    ftui_runtime::ftui_println!("  widened_scope: {}", report.widened_scope);
    ftui_runtime::ftui_println!(
        "  implicit_unscoped_retry: {}",
        report.implicit_unscoped_retry
    );
    ftui_runtime::ftui_println!("  selector: {:?}", report.selector);
    if let Some(project) = &report.project {
        ftui_runtime::ftui_println!(
            "  project: id={} slug={} human_key={} canonical_path={} resolved_via={}",
            project.project_id,
            project.slug,
            project.human_key,
            project.canonical_path,
            project.resolved_via
        );
    }
    if let Some(observed_gen) = &report.observed_generation {
        ftui_runtime::ftui_println!(
            "  observed_store_generation: db_generation_id={} schema_version={} project_snapshot_digest={}",
            observed_gen
                .db_generation_id
                .as_deref()
                .unwrap_or("<absent>"),
            observed_gen.schema_version,
            observed_gen.project_snapshot_digest
        );
    }
    if let Some(post) = &report.post_generation {
        ftui_runtime::ftui_println!(
            "  post_store_generation: db_generation_id={} schema_version={} project_snapshot_digest={}",
            post.db_generation_id.as_deref().unwrap_or("<absent>"),
            post.schema_version,
            post.project_snapshot_digest
        );
    }
    if let Some(plan_id) = &report.plan_id {
        ftui_runtime::ftui_println!("  plan_id: {plan_id}");
    }
    ftui_runtime::ftui_println!(
        "  actions: planned={} applied={}",
        report.actions_planned,
        report.actions_applied
    );
    if report.already_repaired {
        ftui_runtime::ftui_println!("  already_repaired: true");
    }
    if report.reconciled_interrupted_publication {
        ftui_runtime::ftui_println!("  reconciled_interrupted_publication: true");
    }
    if let Some(prior) = &report.prior_interrupted_journal {
        ftui_runtime::ftui_println!(
            "  prior_interrupted_journal: status={} plan_id={} path={}",
            prior.status.as_str(),
            prior.plan_id,
            prior.journal_path
        );
    }
    if let Some(backup) = &report.backup_path {
        ftui_runtime::ftui_println!("  backup_path: {backup}");
    }
    if let Some(journal) = &report.journal_path {
        ftui_runtime::ftui_println!("  journal_path: {journal}");
    }
    if report.summary.preserved_missing_agent_recipients > 0 {
        ftui_runtime::ftui_println!(
            "  preserved_missing_agent_recipients: {} (pass --prune-orphan-recipients to delete within this project)",
            report.summary.preserved_missing_agent_recipients
        );
    }
    for limit in &report.limits {
        ftui_runtime::ftui_println!(
            "  limit: kind={} code={} requires_global_lock={} requires_unscoped_repair={} implicit_unscoped_retry={} message={}",
            limit.kind.as_str(),
            limit.code,
            limit.requires_global_lock,
            limit.requires_unscoped_repair,
            limit.implicit_unscoped_retry,
            limit.message
        );
        if let Some(reason) = &limit.authority_reason {
            ftui_runtime::ftui_println!("  authority_reason: {reason}");
        }
        if let Some(op) = &limit.global_operation {
            ftui_runtime::ftui_println!("  global_operation: {op}");
        }
        if !limit.candidate_projects.is_empty() {
            ftui_runtime::ftui_println!(
                "  candidate_projects: {}",
                limit.candidate_projects.join(", ")
            );
        }
    }
    if let Some(next_action) = &report.next_action {
        ftui_runtime::ftui_println!("  next_action: {next_action}");
    }
    if let Some(resume_cmd) = &report.resume_command {
        ftui_runtime::ftui_println!("  resume_command: {resume_cmd}");
    }
    if let Some(recheck_cmd) = &report.recheck_command {
        ftui_runtime::ftui_println!("  recheck_command: {recheck_cmd}");
    }
    if let Some(revert_cmd) = &report.revert_command {
        ftui_runtime::ftui_println!("  revert_command: {revert_cmd}");
    }
}

fn finish_report(report: &ScopedRepairReport, json: bool) -> CliResult<()> {
    emit_report(report, json);
    if report.exit_code == 0 {
        Ok(())
    } else {
        Err(CliError::ExitCode(report.exit_code))
    }
}

fn refusal_report(
    selector: &str,
    dry_run: bool,
    exit_code: i32,
    limit: ScopedRepairLimit,
    next_action: Option<String>,
) -> ScopedRepairReport {
    let mut report =
        ScopedRepairReport::base(selector, dry_run, ScopedRepairStatus::Refused, exit_code);
    report.limits.push(limit);
    report.next_action = next_action;
    report
}

/// Top-level supervised-owner gate for project-scoped `am doctor repair`.
///
/// Emits structured machine-readable limits (including JSON when `--json` is set)
/// instead of plain unscoped refusal text, and never widens scope automatically.
pub(crate) fn enforce_scoped_supervised_owner_guard(
    database_url: &str,
    storage_root: &Path,
    project_selector: &str,
    dry_run: bool,
    json: bool,
    allow_live_owner: bool,
    take_ownership: bool,
) -> CliResult<()> {
    if project_selector.trim().is_empty() {
        let report = refusal_report(
            project_selector,
            dry_run,
            2,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::EmptyProjectSelector,
                code: "empty_project_selector".to_string(),
                message: "project selector is empty or whitespace; refusing rather than widening to all projects".to_string(),
                requires_global_lock: false,
                requires_unscoped_repair: false,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: None,
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some("Pass a non-empty project slug, path, or human key, or run unscoped `am doctor repair` explicitly.".to_string()),
        );
        return finish_report(&report, json);
    }

    if dry_run || allow_live_owner {
        return Ok(());
    }

    let locks_report = super::build_doctor_locks_report_for(database_url, storage_root)?;
    if !super::doctor_mutation_blocked_by_owner(locks_report.owner_state.class, allow_live_owner) {
        return Ok(());
    }

    if take_ownership {
        match super::perform_supervised_takeover(
            database_url,
            storage_root,
            "repair",
            &locks_report,
        ) {
            Ok(()) => return Ok(()),
            Err(_) => {
                let report = refusal_report(
                    project_selector,
                    dry_run,
                    3,
                    ScopedRepairLimit {
                        kind: ScopedRepairLimitKind::DeniedAuthority,
                        code: "takeover_refused".to_string(),
                        message: format!(
                            "supervised takeover refused for owner class '{}' ({})",
                            locks_report.owner_state.class.as_str(),
                            locks_report.owner_state.reason
                        ),
                        requires_global_lock: true,
                        requires_unscoped_repair: false,
                        implicit_unscoped_retry: false,
                        authority_reason: Some("owner_not_reclaimable".to_string()),
                        global_operation: Some("mailbox_owner_takeover".to_string()),
                        lock_contended: Some(true),
                        candidate_projects: Vec::new(),
                    },
                    Some(locks_report.recommended_next_action),
                );
                return finish_report(&report, json);
            }
        }
    }

    let report = refusal_report(
        project_selector,
        dry_run,
        3,
        ScopedRepairLimit {
            kind: ScopedRepairLimitKind::DeniedAuthority,
            code: "live_mailbox_owner".to_string(),
            message: format!(
                "refusing project-scoped repair while mailbox owner class '{}' holds the store ({})",
                locks_report.owner_state.class.as_str(),
                locks_report.owner_state.reason
            ),
            requires_global_lock: true,
            requires_unscoped_repair: false,
            implicit_unscoped_retry: false,
            authority_reason: Some("live_mailbox_owner".to_string()),
            global_operation: Some("mailbox_activity_exclusive_lock".to_string()),
            lock_contended: Some(true),
            candidate_projects: Vec::new(),
        },
        Some(locks_report.recommended_next_action),
    );
    finish_report(&report, json)
}

/// Entrypoint for `am doctor repair <PROJECT>` (both `--dry-run` and mutating apply).
pub(crate) fn run_project_scoped_doctor_repair(
    database_url: &str,
    storage_root: &Path,
    backup_dir: &Path,
    project_selector: &str,
    dry_run: bool,
    yes: bool,
    options: &DoctorRepairOptions,
) -> CliResult<()> {
    let json = options.json;

    // 1. Fail closed on empty / whitespace selector before touching anything.
    if project_selector.trim().is_empty() {
        let report = refusal_report(
            project_selector,
            dry_run,
            2,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::EmptyProjectSelector,
                code: "empty_project_selector".to_string(),
                message: "project selector is empty or whitespace; refusing rather than widening to all projects".to_string(),
                requires_global_lock: false,
                requires_unscoped_repair: false,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: None,
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some("Pass a non-empty project slug, path, or human key, or run unscoped `am doctor repair` explicitly.".to_string()),
        );
        return finish_report(&report, json);
    }

    // 2. Resolve physical SQLite path.
    let repair_cfg = mcp_agent_mail_db::DbPoolConfig {
        database_url: database_url.to_string(),
        ..Default::default()
    };
    let original_db_path = repair_cfg
        .sqlite_path()
        .map(|path| PathBuf::from(super::resolve_sqlite_runtime_path(&path)))
        .map_err(|e| CliError::Other(format!("bad database URL: {e}")))?;

    if original_db_path.as_os_str() == ":memory:" {
        let report = refusal_report(
            project_selector,
            dry_run,
            2,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "in_memory_database_unsupported".to_string(),
                message: "project-scoped doctor repair requires a file-backed SQLite store"
                    .to_string(),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("file_backed_store_required".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            None,
        );
        return finish_report(&report, json);
    }

    // 3. Authority checks for mutating runs BEFORE opening DB or acquiring write locks.
    if !dry_run {
        if let Err(err) =
            super::validate_real_file_target_path(&original_db_path, "scoped doctor repair")
        {
            let report = refusal_report(
                project_selector,
                dry_run,
                3,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::DeniedAuthority,
                    code: "unsafe_target_path".to_string(),
                    message: format!("refusing scoped repair on unsafe target path: {err}"),
                    requires_global_lock: false,
                    requires_unscoped_repair: false,
                    implicit_unscoped_retry: false,
                    authority_reason: Some("unsafe_target_path".to_string()),
                    global_operation: None,
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                None,
            );
            return finish_report(&report, json);
        }

        if !yes {
            if !crate::output::is_stdin_tty() {
                let report = refusal_report(
                    project_selector,
                    dry_run,
                    3,
                    ScopedRepairLimit {
                        kind: ScopedRepairLimitKind::DeniedAuthority,
                        code: "confirmation_required".to_string(),
                        message: "refusing mutating project-scoped repair on non-interactive stdin without --yes".to_string(),
                        requires_global_lock: false,
                        requires_unscoped_repair: false,
                        implicit_unscoped_retry: false,
                        authority_reason: Some("confirmation_required".to_string()),
                        global_operation: None,
                        lock_contended: None,
                        candidate_projects: Vec::new(),
                    },
                    Some(format!(
                        "Re-run with `--yes` to apply, or `--dry-run` to preview: `am doctor repair {} --dry-run`",
                        project_selector.trim()
                    )),
                );
                return finish_report(&report, json);
            }
            if !super::confirm(
                &format!(
                    "Proceed with project-scoped repair for '{}'?",
                    project_selector.trim()
                ),
                false,
            )? {
                let report = refusal_report(
                    project_selector,
                    dry_run,
                    3,
                    ScopedRepairLimit {
                        kind: ScopedRepairLimitKind::DeniedAuthority,
                        code: "operator_declined".to_string(),
                        message: "operator declined confirmation for project-scoped repair"
                            .to_string(),
                        requires_global_lock: false,
                        requires_unscoped_repair: false,
                        implicit_unscoped_retry: false,
                        authority_reason: Some("operator_declined".to_string()),
                        global_operation: None,
                        lock_contended: None,
                        candidate_projects: Vec::new(),
                    },
                    None,
                );
                return finish_report(&report, json);
            }
        }

        if let Err(reason) =
            probe_scoped_write_authority(&original_db_path, storage_root, backup_dir)
        {
            let report = refusal_report(
                project_selector,
                dry_run,
                3,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::DeniedAuthority,
                    code: "write_permission_denied".to_string(),
                    message: reason,
                    requires_global_lock: false,
                    requires_unscoped_repair: false,
                    implicit_unscoped_retry: false,
                    authority_reason: Some("write_permission_denied".to_string()),
                    global_operation: None,
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                Some(
                    "Grant write permissions on the database, backup directory, and storage root, or run `--dry-run`."
                        .to_string(),
                ),
            );
            return finish_report(&report, json);
        }
    }

    // 4. Plan against an isolated forensic probe copy (for dry-run) or the live store.
    // Note: we acquire exclusive mailbox locks only around mutating apply (after planning
    // validates selector & global invariants), OR wait: check if a global recovery/activity
    // lock is held before mutating!
    let plan_outcome = plan_project_scoped_repair(
        &original_db_path,
        storage_root,
        project_selector,
        dry_run,
        options.prune_orphan_recipients,
    )?;

    let planned = match plan_outcome {
        ScopedPlanOutcome::Refused(report) => return finish_report(&report, json),
        ScopedPlanOutcome::Ready(planned) => planned,
    };

    if dry_run {
        let report = report_from_dry_run_plan(&planned);
        return finish_report(&report, json);
    }

    // Test-only hook: lets acceptance tests mutate the selected snapshot between
    // planning and apply to verify generation-bound conflict refusal.
    if let Some(hook) = take_after_plan_hook() {
        hook();
    }

    // 5. Apply the planned project-scoped repair with generation verification and
    // two-phase journaled publication.
    let report = apply_project_scoped_repair_plan(
        database_url,
        &original_db_path,
        storage_root,
        backup_dir,
        &planned,
    )?;
    finish_report(&report, json)
}

#[derive(Debug, Clone)]
pub(crate) struct ReadyScopedPlan {
    pub plan: ScopedRepairPlan,
    pub prior_interrupted_journal: Option<PriorJournalReconciliation>,
}

pub(crate) enum ScopedPlanOutcome {
    Ready(Box<ReadyScopedPlan>),
    Refused(Box<ScopedRepairReport>),
}

impl ScopedPlanOutcome {
    fn refused(report: ScopedRepairReport) -> Self {
        Self::Refused(Box::new(report))
    }
}

/// Build a project-scoped repair plan bound to canonical project identity and the
/// observed store generation.
///
/// Always probes a private temporary copy of the DB + WAL/SHM sidecars so planning
/// itself is forensically non-mutating and leaves live database and WAL bytes exact.
pub(crate) fn plan_project_scoped_repair(
    original_db_path: &Path,
    storage_root: &Path,
    project_selector: &str,
    dry_run: bool,
    prune_orphan_recipients: bool,
) -> CliResult<ScopedPlanOutcome> {
    if project_selector.trim().is_empty() {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            2,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::EmptyProjectSelector,
                code: "empty_project_selector".to_string(),
                message: "project selector is empty or whitespace; refusing rather than widening to all projects".to_string(),
                requires_global_lock: false,
                requires_unscoped_repair: false,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: None,
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some("Pass a non-empty project slug, path, or human key, or run unscoped `am doctor repair` explicitly.".to_string()),
        )));
    }

    if !original_db_path.exists() {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "database_missing".to_string(),
                message: format!(
                    "database file does not exist at {}; initializing or reconstructing a missing store requires unscoped recovery under a global lock",
                    original_db_path.display()
                ),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("store_initialization_or_reconstruct".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some(
                "Run unscoped `am doctor repair` or `am doctor reconstruct` explicitly."
                    .to_string(),
            ),
        )));
    }

    // Check global WAL sidecar invariant first: quarantining a shared WAL affects
    // every project in the SQLite file and cannot be performed per-project.
    if let Some(detail) = super::doctor_truncated_wal_sidecar_detail(original_db_path) {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "sqlite_wal_sidecar_quarantine_required".to_string(),
                message: format!(
                    "shared WAL sidecar is damaged ({detail}); quarantining WAL sidecars affects all projects and requires an unscoped repair under a global lock"
                ),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("sqlite_wal_sidecar_quarantine".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some(
                "Drain the mailbox owner and run unscoped `am doctor repair --dry-run`."
                    .to_string(),
            ),
        )));
    }

    // Refuse incomplete FrankenSQLite namespace sidecars (store-wide global invariant).
    let ns_gate = super::sqlite_sidecar_path(original_db_path, "-fsqlite-ns-gate");
    let ns_use = super::sqlite_sidecar_path(original_db_path, "-fsqlite-ns-use");
    if ns_gate.exists() ^ ns_use.exists() {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "incomplete_namespace_sidecars".to_string(),
                message: "incomplete FrankenSQLite namespace sidecar pair is a store-wide invariant that requires unscoped repair under a global lock".to_string(),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("sqlite_namespace_sidecars".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some("Run unscoped `am doctor repair --dry-run` after draining the owner.".to_string()),
        )));
    }

    // Copy DB + WAL + SHM into a private probe directory so planning never opens
    // or checkpoints the live WAL (GH#215).
    let (probe_dir, probe_db_path) = copy_db_to_private_probe(original_db_path)?;
    let _keep_probe_dir = probe_dir;

    // Store-wide file sanity + full PRAGMA integrity_check: physical page/B-tree
    // corruption cannot be repaired independently for one project.
    let file_sanity =
        super::sqlite_doctor_file_sanity_read_only(&probe_db_path.display().to_string())?;
    if !file_sanity.healthy {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "sqlite_store_integrity_failed".to_string(),
                message: format!(
                    "SQLite quick_check failed ({}); physical store corruption requires unscoped repair or archive reconstruction under a global lock",
                    super::truncate_doctor_command(&file_sanity.detail)
                ),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("sqlite_store_integrity".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some(
                "Run unscoped `am doctor repair --dry-run` or `am doctor reconstruct --dry-run`."
                    .to_string(),
            ),
        )));
    }

    let probe_conn = match mcp_agent_mail_db::CanonicalDbConn::open_file(
        probe_db_path.display().to_string(),
    ) {
        Ok(conn) => conn,
        Err(err) => {
            return Ok(ScopedPlanOutcome::refused(refusal_report(
                project_selector,
                dry_run,
                4,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::GlobalLockRequired,
                    code: "sqlite_open_failed".to_string(),
                    message: format!(
                        "cannot open SQLite store for scoped planning ({err}); store-wide recovery requires an unscoped repair under a global lock"
                    ),
                    requires_global_lock: true,
                    requires_unscoped_repair: true,
                    implicit_unscoped_retry: false,
                    authority_reason: None,
                    global_operation: Some("sqlite_store_integrity".to_string()),
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                Some("Run unscoped `am doctor repair --dry-run`.".to_string()),
            )));
        }
    };

    if let Err(detail) = verify_canonical_full_integrity(&probe_conn) {
        return Ok(ScopedPlanOutcome::refused(refusal_report(
            project_selector,
            dry_run,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "sqlite_full_integrity_check_failed".to_string(),
                message: format!(
                    "SQLite full integrity_check failed ({detail}); corrupt pages or indexes require unscoped repair/REINDEX/reconstruct under a global lock"
                ),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("sqlite_store_integrity".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some(
                "Run unscoped `am doctor repair --dry-run` or `am doctor reconstruct --dry-run`."
                    .to_string(),
            ),
        )));
    }

    // Verify core schema tables exist (missing core tables is a global schema invariant).
    for required_table in ["projects", "agents", "messages", "message_recipients"] {
        if !table_exists(&probe_conn, required_table)? {
            return Ok(ScopedPlanOutcome::refused(refusal_report(
                project_selector,
                dry_run,
                4,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::GlobalLockRequired,
                    code: "store_schema_incomplete".to_string(),
                    message: format!(
                        "core table '{required_table}' is missing; schema initialization requires unscoped migration/repair under a global lock"
                    ),
                    requires_global_lock: true,
                    requires_unscoped_repair: true,
                    implicit_unscoped_retry: false,
                    authority_reason: None,
                    global_operation: Some("store_schema_migration".to_string()),
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                Some("Run `am migrate` or unscoped `am doctor repair` explicitly.".to_string()),
            )));
        }
    }

    // Resolve selector to canonical project identity (rejecting unknown & ambiguous aliases).
    let target = match resolve_scoped_project_canonical(&probe_conn, project_selector)? {
        ProjectResolution::Matched(target) => target,
        ProjectResolution::Unknown => {
            return Ok(ScopedPlanOutcome::refused(refusal_report(
                project_selector,
                dry_run,
                2,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::UnknownProjectSelector,
                    code: "unknown_project_selector".to_string(),
                    message: format!(
                        "no project matches selector '{}'; refusing without widening to other projects",
                        project_selector.trim()
                    ),
                    requires_global_lock: false,
                    requires_unscoped_repair: false,
                    implicit_unscoped_retry: false,
                    authority_reason: None,
                    global_operation: None,
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                Some("Inspect projects with `am list-projects` and pass a valid slug, canonical path, or human key.".to_string()),
            )));
        }
        ProjectResolution::Ambiguous(candidates) => {
            return Ok(ScopedPlanOutcome::refused(refusal_report(
                project_selector,
                dry_run,
                2,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::AmbiguousProjectSelector,
                    code: "ambiguous_project_selector".to_string(),
                    message: format!(
                        "selector '{}' matches multiple projects ({}); refusing rather than guessing or widening scope",
                        project_selector.trim(),
                        candidates.join(", ")
                    ),
                    requires_global_lock: false,
                    requires_unscoped_repair: false,
                    implicit_unscoped_retry: false,
                    authority_reason: None,
                    global_operation: None,
                    lock_contended: None,
                    candidate_projects: candidates,
                },
                Some("Specify the exact canonical project slug or canonical path.".to_string()),
            )));
        }
    };

    // Compute observed store generation + selected project snapshot digest.
    let observed_generation =
        match compute_observed_store_generation(&probe_conn, target.project_id) {
            Ok(observed_gen) => observed_gen,
            Err(GlobalInvariantError {
                code,
                operation,
                detail,
            }) => {
                let mut report = refusal_report(
                    project_selector,
                    dry_run,
                    4,
                    ScopedRepairLimit {
                        kind: ScopedRepairLimitKind::GlobalLockRequired,
                        code: code.to_string(),
                        message: detail,
                        requires_global_lock: true,
                        requires_unscoped_repair: true,
                        implicit_unscoped_retry: false,
                        authority_reason: None,
                        global_operation: Some(operation.to_string()),
                        lock_contended: None,
                        candidate_projects: Vec::new(),
                    },
                    Some(
                        "Run unscoped `am doctor repair --dry-run` under a global lock."
                            .to_string(),
                    ),
                );
                report.project = Some(target);
                return Ok(ScopedPlanOutcome::refused(report));
            }
        };

    // Inspect any unfinished/interrupted journal for this project.
    let prior_interrupted_journal =
        inspect_prior_interrupted_journal(storage_root, &target, &observed_generation)?;

    // Build exact per-project repair plan (never touching other projects).
    let plan = match build_scoped_plan(
        &probe_conn,
        target.clone(),
        observed_generation.clone(),
        prune_orphan_recipients,
    ) {
        Ok(plan) => plan,
        Err(GlobalInvariantError {
            code,
            operation,
            detail,
        }) => {
            let mut report = refusal_report(
                project_selector,
                dry_run,
                4,
                ScopedRepairLimit {
                    kind: ScopedRepairLimitKind::GlobalLockRequired,
                    code: code.to_string(),
                    message: detail,
                    requires_global_lock: true,
                    requires_unscoped_repair: true,
                    implicit_unscoped_retry: false,
                    authority_reason: None,
                    global_operation: Some(operation.to_string()),
                    lock_contended: None,
                    candidate_projects: Vec::new(),
                },
                Some("Run unscoped `am doctor repair --dry-run` under a global lock.".to_string()),
            );
            report.project = Some(target);
            report.observed_generation = Some(observed_generation);
            return Ok(ScopedPlanOutcome::refused(report));
        }
    };

    Ok(ScopedPlanOutcome::Ready(Box::new(ReadyScopedPlan {
        plan,
        prior_interrupted_journal,
    })))
}

fn report_from_dry_run_plan(ready: &ReadyScopedPlan) -> ScopedRepairReport {
    let plan = &ready.plan;
    let summary = plan.planned_summary();
    let total_planned = summary.total_mutating_actions();
    let mut report =
        ScopedRepairReport::base(&plan.project.selector, true, ScopedRepairStatus::Ok, 0);
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.plan_id = Some(plan.plan_id.clone());
    report.actions_planned = total_planned;
    report.actions_applied = 0;
    report.summary = summary;
    report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
    report.prior_interrupted_journal = ready.prior_interrupted_journal.clone();
    if let Some(prior) = &ready.prior_interrupted_journal {
        if prior.status == PriorJournalStatus::CommittedPendingReceipt && total_planned == 0 {
            report.already_repaired = true;
            report.resume_command = Some(format!("am doctor repair {} --yes", plan.project.slug));
            report.next_action = Some(format!(
                "Prior publication committed SQLite changes before receipt finalization; run `am doctor repair {} --yes` to reconcile the receipt idempotently.",
                plan.project.slug
            ));
        } else if prior.status == PriorJournalStatus::UncommittedRecoverable {
            report.resume_command = Some(format!("am doctor repair {} --yes", plan.project.slug));
            report.next_action = Some(format!(
                "Prior publication was interrupted before SQLite commit; run `am doctor repair {} --yes` to apply the planned repair.",
                plan.project.slug
            ));
        }
    } else if total_planned > 0 {
        report.next_action = Some(format!(
            "Run `am doctor repair {} --yes` to apply {} project-scoped repair action(s).",
            plan.project.slug, total_planned
        ));
    }
    report.recheck_command = Some(format!("am doctor repair {} --dry-run", plan.project.slug));
    report
}

/// Apply a previously computed project-scoped repair plan with:
/// - Exclusive mailbox activity locks (refusing with `global_lock_required` if contended)
/// - Pre-repair SQLite backup preserving recovery data
/// - `BEGIN IMMEDIATE` generation & project snapshot verification (failing closed on conflict)
/// - Two-phase journaled publication (`committing` -> SQLite `COMMIT` -> `published`)
pub(crate) fn apply_project_scoped_repair_plan(
    database_url: &str,
    original_db_path: &Path,
    storage_root: &Path,
    backup_dir: &Path,
    ready: &ReadyScopedPlan,
) -> CliResult<ScopedRepairReport> {
    let plan = &ready.plan;
    let slug = &plan.project.slug;

    // 1. Acquire exclusive mailbox activity locks so concurrent global writers cannot race.
    // If contended, refuse cleanly with machine-readable `global_lock_required` (never bypass,
    // never widen).
    let _storage_lock =
        match super::acquire_doctor_mailbox_activity_lock_for_storage_root(storage_root, false) {
            Ok(guard) => guard,
            Err(err) => {
                return Ok(contended_global_lock_report(
                    plan,
                    "storage_root_activity_lock",
                    &err.to_string(),
                ));
            }
        };
    let _sqlite_lock =
        match super::acquire_doctor_mailbox_activity_lock_for_database_url(database_url, false) {
            Ok(guard) => guard,
            Err(err) => {
                return Ok(contended_global_lock_report(
                    plan,
                    "sqlite_activity_lock",
                    &err.to_string(),
                ));
            }
        };

    let recovery_lock = mcp_agent_mail_db::inspect_mailbox_recovery_lock(original_db_path);
    if recovery_lock.active {
        return Ok(contended_global_lock_report(
            plan,
            "mailbox_recovery_lock",
            &recovery_lock.detail,
        ));
    }

    // 2. Re-check shared WAL sidecar & integrity before touching the live DB.
    if let Some(detail) = super::doctor_truncated_wal_sidecar_detail(original_db_path) {
        let mut report = refusal_report(
            &plan.project.selector,
            false,
            4,
            ScopedRepairLimit {
                kind: ScopedRepairLimitKind::GlobalLockRequired,
                code: "sqlite_wal_sidecar_quarantine_required".to_string(),
                message: format!(
                    "shared WAL sidecar became damaged before apply ({detail}); refusing project-scoped mutation"
                ),
                requires_global_lock: true,
                requires_unscoped_repair: true,
                implicit_unscoped_retry: false,
                authority_reason: None,
                global_operation: Some("sqlite_wal_sidecar_quarantine".to_string()),
                lock_contended: None,
                candidate_projects: Vec::new(),
            },
            Some("Run unscoped `am doctor repair --dry-run` under a global lock.".to_string()),
        );
        report.project = Some(plan.project.clone());
        report.observed_generation = Some(plan.observed_generation.clone());
        return Ok(report);
    }

    // 3. Open live canonical connection and enter `BEGIN IMMEDIATE` to verify generation
    // atomically before creating backups or mutating rows.
    let conn =
        mcp_agent_mail_db::CanonicalDbConn::open_file(original_db_path.display().to_string())
            .map_err(|e| {
                CliError::Other(format!("failed to open DB for project-scoped repair: {e}"))
            })?;

    // If a prior interrupted run left a `committing` journal and zero scoped actions
    // remain (either exact post-digest match or clean divergence with no remaining
    // scoped damage), reconcile the receipt idempotently with zero SQLite mutations.
    if let Some(prior) = &ready.prior_interrupted_journal
        && matches!(
            prior.status,
            PriorJournalStatus::CommittedPendingReceipt
                | PriorJournalStatus::DivergedAfterInterrupt
        )
        && plan.total_planned_actions() == 0
    {
        let current_gen = match compute_observed_store_generation(&conn, plan.project.project_id) {
            Ok(observed_gen) => observed_gen,
            Err(err) => {
                return Ok(global_invariant_refusal_from_plan(plan, err));
            }
        };
        if current_gen != plan.observed_generation {
            let journal_path = write_conflict_journal(storage_root, plan, &current_gen)?;
            return Ok(snapshot_conflict_report(
                plan,
                &current_gen,
                Some(journal_path),
                "selected project snapshot changed before reconciling interrupted receipt",
            ));
        }
        let reconcile_note = match prior.status {
            PriorJournalStatus::CommittedPendingReceipt => {
                "reconciled after restart: SQLite commit had already published cleanly"
            }
            PriorJournalStatus::DivergedAfterInterrupt => {
                "reconciled after restart: snapshot moved after interrupt with zero remaining scoped damage"
            }
            PriorJournalStatus::UncommittedRecoverable => {
                "reconciled after restart: prior uncommitted journal cleared cleanly"
            }
        };
        reconcile_interrupted_journal_file(
            Path::new(&prior.journal_path),
            ScopedRepairJournalState::Reconciled,
            reconcile_note,
        )?;
        let mut report =
            ScopedRepairReport::base(&plan.project.selector, false, ScopedRepairStatus::Ok, 0);
        report.project = Some(plan.project.clone());
        report.observed_generation = Some(plan.observed_generation.clone());
        report.post_generation = Some(current_gen);
        report.plan_id = Some(plan.plan_id.clone());
        report.actions_planned = 0;
        report.actions_applied = 0;
        report.summary = plan.planned_summary();
        report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
        report.backup_path = prior.backup_path.clone();
        report.journal_path = Some(prior.journal_path.clone());
        report.prior_interrupted_journal = Some(prior.clone());
        report.reconciled_interrupted_publication = true;
        report.already_repaired = true;
        report.recheck_command = Some(format!("am doctor repair {slug} --dry-run"));
        return Ok(report);
    }

    // Check if the snapshot already changed before taking a backup (avoids wasted backup on conflict).
    let pre_check_gen = match compute_observed_store_generation(&conn, plan.project.project_id) {
        Ok(observed_gen) => observed_gen,
        Err(err) => return Ok(global_invariant_refusal_from_plan(plan, err)),
    };
    if pre_check_gen != plan.observed_generation {
        let journal_path = write_conflict_journal(storage_root, plan, &pre_check_gen)?;
        return Ok(snapshot_conflict_report(
            plan,
            &pre_check_gen,
            Some(journal_path),
            "selected project snapshot or store generation changed after planning",
        ));
    }

    // If zero mutating actions are needed and there is no pending interrupted receipt,
    // return cleanly without mutating the DB or creating unnecessary backups.
    let planned_total = plan.total_planned_actions();
    if planned_total == 0 {
        let mut report =
            ScopedRepairReport::base(&plan.project.selector, false, ScopedRepairStatus::Ok, 0);
        report.project = Some(plan.project.clone());
        report.observed_generation = Some(plan.observed_generation.clone());
        report.post_generation = Some(pre_check_gen);
        report.plan_id = Some(plan.plan_id.clone());
        report.actions_planned = 0;
        report.actions_applied = 0;
        report.summary = plan.planned_summary();
        report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
        report.already_repaired = true;
        report.recheck_command = Some(format!("am doctor repair {slug} --dry-run"));
        return Ok(report);
    }

    // 4. Preserve recovery data: capture a verified pre-repair SQLite backup before mutating.
    std::fs::create_dir_all(backup_dir)?;
    let timestamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    let backup_stem = format!("pre_repair_project_{}", sanitize_filename_component(slug));
    let backup_path =
        super::next_timestamped_sqlite_backup_path_in_dir(backup_dir, &backup_stem, &timestamp);
    super::copy_sqlite_backup_consistently(original_db_path, &backup_path)?;
    let backup_path_str = backup_path.display().to_string();

    // 5. Enter `BEGIN IMMEDIATE` and re-verify observed store generation inside the write lock.
    if let Err(err) = conn.execute_raw("BEGIN IMMEDIATE") {
        let detail = err.to_string();
        if mcp_agent_mail_db::is_lock_error(&detail) {
            return Ok(contended_global_lock_report(
                plan,
                "sqlite_write_lock",
                &detail,
            ));
        }
        return Err(CliError::Other(format!(
            "failed to begin project-scoped repair transaction: {detail}"
        )));
    }

    let in_tx_gen = match compute_observed_store_generation(&conn, plan.project.project_id) {
        Ok(observed_gen) => observed_gen,
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            return Ok(global_invariant_refusal_from_plan(plan, err));
        }
    };
    if in_tx_gen != plan.observed_generation {
        let _ = conn.execute_raw("ROLLBACK");
        let journal_path = write_conflict_journal(storage_root, plan, &in_tx_gen)?;
        return Ok(snapshot_conflict_report(
            plan,
            &in_tx_gen,
            Some(journal_path),
            "selected project snapshot or store generation changed before transaction lock acquisition",
        ));
    }

    // 6. Execute ONLY the planned project-scoped SQLite mutations inside `BEGIN IMMEDIATE`.
    let applied_summary = match execute_scoped_mutations_in_tx(&conn, plan) {
        Ok(summary) => summary,
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            return Err(err);
        }
    };

    // Compute exact post-apply digest inside the transaction BEFORE COMMIT so
    // recovery can distinguish committed-pending-receipt vs uncommitted-before-commit
    // with cryptographic precision.
    let expected_post_gen = match compute_observed_store_generation(&conn, plan.project.project_id)
    {
        Ok(observed_gen) => observed_gen,
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            return Ok(global_invariant_refusal_from_plan(plan, err));
        }
    };

    // 7. Two-phase journaled publication: persist `"committing"` journal with BOTH
    // `pre_generation` and `expected_post_generation` BEFORE SQLite `COMMIT`.
    let journal_path = scoped_repair_journal_path(storage_root, slug, &plan.plan_id);
    let mut journal = ScopedRepairJournal {
        schema_version: SCOPED_REPAIR_JOURNAL_SCHEMA_VERSION.to_string(),
        plan_id: plan.plan_id.clone(),
        project: plan.project.clone(),
        pre_generation: plan.observed_generation.clone(),
        expected_post_generation: Some(expected_post_gen.clone()),
        state: ScopedRepairJournalState::Committing,
        backup_path: Some(backup_path_str.clone()),
        planned_action_count: planned_total,
        updated_at: Utc::now().to_rfc3339(),
        detail: Some("committing project-scoped repair transaction".to_string()),
    };
    if let Err(err) = write_journal_atomic(&journal_path, &journal) {
        let _ = conn.execute_raw("ROLLBACK");
        return Err(err);
    }

    // Fault-injection point 1: interrupt publication BEFORE SQLite COMMIT.
    if should_interrupt_before_commit() {
        let _ = conn.execute_raw("ROLLBACK");
        return Ok(interrupted_publication_report(
            plan,
            &backup_path_str,
            &journal_path.display().to_string(),
            "before_commit",
            false,
            "publication interrupted before SQLite commit; transaction rolled back cleanly",
        ));
    }

    // Commit SQLite transaction atomically.
    if let Err(err) = conn.execute_raw("COMMIT") {
        let _ = conn.execute_raw("ROLLBACK");
        return Ok(interrupted_publication_report(
            plan,
            &backup_path_str,
            &journal_path.display().to_string(),
            "commit_failed",
            false,
            &format!("SQLite commit failed during publication: {err}"),
        ));
    }

    // Fault-injection point 2: interrupt publication AFTER SQLite COMMIT, BEFORE
    // finalizing the `"published"` receipt.
    if should_interrupt_after_commit_before_receipt() {
        return Ok(interrupted_publication_report(
            plan,
            &backup_path_str,
            &journal_path.display().to_string(),
            "after_commit_before_receipt",
            true,
            "publication interrupted after SQLite commit and before receipt finalization; re-run to reconcile idempotently",
        ));
    }

    // Finalize `"published"` receipt atomically.
    journal.state = ScopedRepairJournalState::Published;
    journal.updated_at = Utc::now().to_rfc3339();
    journal.detail = Some("project-scoped repair committed and published".to_string());
    if let Err(err) = write_journal_atomic(&journal_path, &journal) {
        return Ok(interrupted_publication_report(
            plan,
            &backup_path_str,
            &journal_path.display().to_string(),
            "after_commit_before_receipt",
            true,
            &format!("SQLite transaction committed, but journal receipt publication failed: {err}"),
        ));
    }

    // If there was a prior uncommitted interrupted journal for this project, mark it
    // reconciled now that the new plan has published cleanly.
    if let Some(prior) = &ready.prior_interrupted_journal
        && prior.journal_path != journal_path.display().to_string()
    {
        let _ = reconcile_interrupted_journal_file(
            Path::new(&prior.journal_path),
            ScopedRepairJournalState::Reconciled,
            &format!("superseded by published plan {}", plan.plan_id),
        );
    }

    let actions_applied = applied_summary.total_mutating_actions();
    let mut report =
        ScopedRepairReport::base(&plan.project.selector, false, ScopedRepairStatus::Ok, 0);
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.post_generation = Some(expected_post_gen);
    report.plan_id = Some(plan.plan_id.clone());
    report.actions_planned = planned_total;
    report.actions_applied = actions_applied;
    report.summary = applied_summary;
    report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
    report.backup_path = Some(backup_path_str.clone());
    report.journal_path = Some(journal_path.display().to_string());
    report.prior_interrupted_journal = ready.prior_interrupted_journal.clone();
    report.reconciled_interrupted_publication = ready.prior_interrupted_journal.is_some();
    report.recheck_command = Some(format!("am doctor repair {slug} --dry-run"));
    report.revert_command = Some(format!("am doctor restore {backup_path_str}"));
    Ok(report)
}

fn contended_global_lock_report(
    plan: &ScopedRepairPlan,
    lock_name: &str,
    detail: &str,
) -> ScopedRepairReport {
    let mut report = refusal_report(
        &plan.project.selector,
        false,
        3,
        ScopedRepairLimit {
            kind: ScopedRepairLimitKind::GlobalLockRequired,
            code: "global_lock_contended".to_string(),
            message: format!(
                "cannot acquire required global lock ({lock_name}): {}",
                super::truncate_doctor_command(detail)
            ),
            requires_global_lock: true,
            requires_unscoped_repair: false,
            implicit_unscoped_retry: false,
            authority_reason: None,
            global_operation: Some(lock_name.to_string()),
            lock_contended: Some(true),
            candidate_projects: Vec::new(),
        },
        Some(format!(
            "Wait for the active lock holder to release or inspect `am doctor locks --json`, then re-run `am doctor repair {} --yes`.",
            plan.project.slug
        )),
    );
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.plan_id = Some(plan.plan_id.clone());
    report.actions_planned = plan.total_planned_actions();
    report
}

fn global_invariant_refusal_from_plan(
    plan: &ScopedRepairPlan,
    err: GlobalInvariantError,
) -> ScopedRepairReport {
    let mut report = refusal_report(
        &plan.project.selector,
        false,
        4,
        ScopedRepairLimit {
            kind: ScopedRepairLimitKind::GlobalLockRequired,
            code: err.code.to_string(),
            message: err.detail,
            requires_global_lock: true,
            requires_unscoped_repair: true,
            implicit_unscoped_retry: false,
            authority_reason: None,
            global_operation: Some(err.operation.to_string()),
            lock_contended: None,
            candidate_projects: Vec::new(),
        },
        Some("Run unscoped `am doctor repair --dry-run` under a global lock.".to_string()),
    );
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.plan_id = Some(plan.plan_id.clone());
    report
}

fn snapshot_conflict_report(
    plan: &ScopedRepairPlan,
    current_gen: &ObservedStoreGeneration,
    journal_path: Option<PathBuf>,
    message: &str,
) -> ScopedRepairReport {
    let slug = &plan.project.slug;
    let mut report = ScopedRepairReport::base(
        &plan.project.selector,
        false,
        ScopedRepairStatus::Conflict,
        4,
    );
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.post_generation = Some(current_gen.clone());
    report.plan_id = Some(plan.plan_id.clone());
    report.actions_planned = plan.total_planned_actions();
    report.actions_applied = 0;
    report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
    report.journal_path = journal_path.map(|p| p.display().to_string());
    report.limits.push(ScopedRepairLimit {
        kind: ScopedRepairLimitKind::SnapshotConflict,
        code: "store_generation_or_snapshot_changed".to_string(),
        message: format!(
            "{message}: expected (db_gen={:?}, digest={}) but observed (db_gen={:?}, digest={})",
            plan.observed_generation.db_generation_id,
            plan.observed_generation.project_snapshot_digest,
            current_gen.db_generation_id,
            current_gen.project_snapshot_digest
        ),
        requires_global_lock: false,
        requires_unscoped_repair: false,
        implicit_unscoped_retry: false,
        authority_reason: None,
        global_operation: None,
        lock_contended: None,
        candidate_projects: Vec::new(),
    });
    report.recheck_command = Some(format!("am doctor repair {slug} --dry-run"));
    report.resume_command = Some(format!("am doctor repair {slug} --yes"));
    report.next_action = Some(format!(
        "Re-plan against the current snapshot with `am doctor repair {slug} --dry-run` before re-applying."
    ));
    report
}

fn interrupted_publication_report(
    plan: &ScopedRepairPlan,
    backup_path: &str,
    journal_path: &str,
    stage: &str,
    committed: bool,
    message: &str,
) -> ScopedRepairReport {
    let slug = &plan.project.slug;
    let mut report = ScopedRepairReport::base(
        &plan.project.selector,
        false,
        ScopedRepairStatus::Recoverable,
        1,
    );
    report.project = Some(plan.project.clone());
    report.observed_generation = Some(plan.observed_generation.clone());
    report.plan_id = Some(plan.plan_id.clone());
    report.actions_planned = plan.total_planned_actions();
    report.actions_applied = if committed {
        plan.total_planned_actions()
    } else {
        0
    };
    report.out_of_scope_untouched = plan.out_of_scope_untouched.clone();
    report.backup_path = Some(backup_path.to_string());
    report.journal_path = Some(journal_path.to_string());
    report.limits.push(ScopedRepairLimit {
        kind: ScopedRepairLimitKind::InterruptedPublication,
        code: format!("interrupted_publication_{stage}"),
        message: message.to_string(),
        requires_global_lock: false,
        requires_unscoped_repair: false,
        implicit_unscoped_retry: false,
        authority_reason: None,
        global_operation: None,
        lock_contended: None,
        candidate_projects: Vec::new(),
    });
    report.recheck_command = Some(format!("am doctor repair {slug} --dry-run"));
    report.resume_command = Some(format!("am doctor repair {slug} --yes"));
    report.revert_command = Some(format!("am doctor restore {backup_path}"));
    report.next_action = Some(format!(
        "Run `am doctor repair {slug} --dry-run` to inspect state after restart, or `am doctor repair {slug} --yes` to resume/reconcile idempotently."
    ));
    report
}

fn execute_scoped_mutations_in_tx(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
    plan: &ScopedRepairPlan,
) -> CliResult<ScopedRepairActionSummary> {
    let mut summary = ScopedRepairActionSummary {
        preserved_missing_agent_recipients: plan.preserved_missing_agent_recipients,
        ..Default::default()
    };

    // 1. Delete dangling message_recipients strictly belonging to agents in this project.
    for target in &plan.dangling_recipients {
        let deleted = conn
            .execute_sync(
                "DELETE FROM message_recipients \
                 WHERE rowid = ? \
                   AND message_id = ? \
                   AND agent_id = ? \
                   AND EXISTS (SELECT 1 FROM agents a WHERE a.id = message_recipients.agent_id AND a.project_id = ?) \
                   AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = message_recipients.message_id)",
                &[
                    Value::BigInt(target.rowid),
                    Value::BigInt(target.message_id),
                    Value::BigInt(target.agent_id),
                    Value::BigInt(plan.project.project_id),
                ],
            )
            .map_err(|e| {
                CliError::Other(format!(
                    "failed to delete project-scoped dangling recipient (rowid={}, msg={}, agent={}): {e}",
                    target.rowid, target.message_id, target.agent_id
                ))
            })?;
        if deleted != 1 {
            return Err(CliError::Other(format!(
                "refusing mis-scoped or stale dangling recipient target (rowid={}, msg={}, agent={}, project_id={}): expected 1 row, matched {deleted}",
                target.rowid, target.message_id, target.agent_id, plan.project.project_id
            )));
        }
        summary.deleted_dangling_recipients += 1;
    }

    // 2. Opt-in prune of missing-agent recipients strictly belonging to messages in this project.
    if plan.prune_orphan_recipients {
        for target in &plan.missing_agent_recipients_to_prune {
            let deleted = conn
                .execute_sync(
                    "DELETE FROM message_recipients \
                     WHERE rowid = ? \
                       AND message_id = ? \
                       AND agent_id = ? \
                       AND EXISTS (SELECT 1 FROM messages m WHERE m.id = message_recipients.message_id AND m.project_id = ?) \
                       AND NOT EXISTS (SELECT 1 FROM agents a WHERE a.id = message_recipients.agent_id)",
                    &[
                        Value::BigInt(target.rowid),
                        Value::BigInt(target.message_id),
                        Value::BigInt(target.agent_id),
                        Value::BigInt(plan.project.project_id),
                    ],
                )
                .map_err(|e| {
                    CliError::Other(format!(
                        "failed to prune project-scoped missing-agent recipient (rowid={}, msg={}, agent={}): {e}",
                        target.rowid, target.message_id, target.agent_id
                    ))
                })?;
            if deleted != 1 {
                return Err(CliError::Other(format!(
                    "refusing mis-scoped or stale missing-agent recipient target (rowid={}, msg={}, agent={}, project_id={}): expected 1 row, matched {deleted}",
                    target.rowid, target.message_id, target.agent_id, plan.project.project_id
                )));
            }
            summary.pruned_missing_agent_recipients += 1;
        }
    }

    // 3. Delete dangling project_mailbox_deliveries strictly for this project.
    for message_id in &plan.dangling_project_deliveries {
        let deleted = conn
            .execute_sync(
                "DELETE FROM project_mailbox_deliveries \
                 WHERE message_id = ? \
                   AND project_id = ? \
                   AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = project_mailbox_deliveries.message_id)",
                &[
                    Value::BigInt(*message_id),
                    Value::BigInt(plan.project.project_id),
                ],
            )
            .map_err(|e| {
                CliError::Other(format!(
                    "failed to delete project-scoped dangling delivery (msg={message_id}): {e}"
                ))
            })?;
        if deleted != 1 {
            return Err(CliError::Other(format!(
                "refusing mis-scoped or stale dangling delivery target (msg={message_id}, project_id={}): expected 1 row, matched {deleted}",
                plan.project.project_id
            )));
        }
        summary.deleted_dangling_deliveries += 1;
    }

    // 4. Delete dangling project_mailbox_receipts strictly for agents of this project.
    for target in &plan.dangling_project_receipts {
        let deleted = conn
            .execute_sync(
                "DELETE FROM project_mailbox_receipts \
                 WHERE rowid = ? \
                   AND message_id = ? \
                   AND agent_id = ? \
                   AND EXISTS (SELECT 1 FROM agents a WHERE a.id = project_mailbox_receipts.agent_id AND a.project_id = ?) \
                   AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = project_mailbox_receipts.message_id)",
                &[
                    Value::BigInt(target.rowid),
                    Value::BigInt(target.message_id),
                    Value::BigInt(target.agent_id),
                    Value::BigInt(plan.project.project_id),
                ],
            )
            .map_err(|e| {
                CliError::Other(format!(
                    "failed to delete project-scoped dangling receipt (rowid={}, msg={}, agent={}): {e}",
                    target.rowid, target.message_id, target.agent_id
                ))
            })?;
        if deleted != 1 {
            return Err(CliError::Other(format!(
                "refusing mis-scoped or stale dangling receipt target (rowid={}, msg={}, agent={}, project_id={}): expected 1 row, matched {deleted}",
                target.rowid, target.message_id, target.agent_id, plan.project.project_id
            )));
        }
        summary.deleted_dangling_receipts += 1;
    }

    // 5. Rebuild inbox_stats strictly for verified agents of this project.
    if !plan.drifted_inbox_stats_agents.is_empty() {
        for agent_id in &plan.drifted_inbox_stats_agents {
            let owned = conn
                .query_sync(
                    "SELECT 1 FROM agents WHERE id = ? AND project_id = ? LIMIT 1",
                    &[
                        Value::BigInt(*agent_id),
                        Value::BigInt(plan.project.project_id),
                    ],
                )
                .map_err(|e| {
                    CliError::Other(format!(
                        "failed to verify agent {agent_id} ownership before inbox_stats rebuild: {e}"
                    ))
                })?;
            if owned.is_empty() {
                return Err(CliError::Other(format!(
                    "refusing mis-scoped inbox_stats target agent_id={agent_id} outside project_id={}",
                    plan.project.project_id
                )));
            }
        }
        super::doctor_rebuild_inbox_stats_for_agents_canonical(
            conn,
            &plan.drifted_inbox_stats_agents,
        )?;
        summary.rebuilt_inbox_stats_agents = plan.drifted_inbox_stats_agents.len();
    }

    // 6. Repair fts_messages rows strictly for messages of this project (never global rebuild).
    for message_id in &plan.fts_repair_messages {
        let rows = conn
            .query_sync(
                "SELECT subject, body_md FROM messages WHERE id = ? AND project_id = ?",
                &[
                    Value::BigInt(*message_id),
                    Value::BigInt(plan.project.project_id),
                ],
            )
            .map_err(|e| {
                CliError::Other(format!(
                    "failed to load message {message_id} for scoped FTS repair: {e}"
                ))
            })?;
        let Some(row) = rows.first() else {
            return Err(CliError::Other(format!(
                "refusing mis-scoped FTS target message_id={message_id} outside project_id={}",
                plan.project.project_id
            )));
        };
        let subject: String = row.get_named("subject").unwrap_or_default();
        let body: String = row.get_named("body_md").unwrap_or_default();
        conn.execute_sync(
            "DELETE FROM fts_messages WHERE message_id = ?",
            &[Value::BigInt(*message_id)],
        )
        .map_err(|e| {
            CliError::Other(format!(
                "failed to clear stale FTS row for message {message_id}: {e}"
            ))
        })?;
        conn.execute_sync(
            "INSERT INTO fts_messages (message_id, subject, body) VALUES (?, ?, ?)",
            &[
                Value::BigInt(*message_id),
                Value::Text(subject),
                Value::Text(body),
            ],
        )
        .map_err(|e| {
            CliError::Other(format!(
                "failed to insert repaired FTS row for message {message_id}: {e}"
            ))
        })?;
        summary.repaired_fts_messages += 1;
    }

    Ok(summary)
}

struct GlobalInvariantError {
    code: &'static str,
    operation: &'static str,
    detail: String,
}

fn copy_db_to_private_probe(original_db_path: &Path) -> CliResult<(tempfile::TempDir, PathBuf)> {
    let probe_dir = tempfile::Builder::new()
        .prefix("am-doctor-scoped-probe-")
        .tempdir()
        .map_err(|e| CliError::Other(format!("cannot create scoped probe directory: {e}")))?;
    let file_name = original_db_path.file_name().map_or_else(
        || std::ffi::OsString::from("storage.sqlite3"),
        std::ffi::OsStr::to_os_string,
    );
    let probe_db_path = probe_dir.path().join(file_name);
    std::fs::copy(original_db_path, &probe_db_path).map_err(|e| {
        CliError::Other(format!(
            "cannot copy database for scoped probe ({} -> {}): {e}",
            original_db_path.display(),
            probe_db_path.display()
        ))
    })?;
    for suffix in ["-wal", "-shm"] {
        let sidecar = super::sqlite_sidecar_path(original_db_path, suffix);
        if sidecar.exists() {
            let probe_sidecar = super::sqlite_sidecar_path(&probe_db_path, suffix);
            std::fs::copy(&sidecar, &probe_sidecar).map_err(|e| {
                CliError::Other(format!(
                    "cannot copy {suffix} sidecar for scoped probe: {e}"
                ))
            })?;
        }
    }
    Ok((probe_dir, probe_db_path))
}

fn verify_canonical_full_integrity(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
) -> Result<(), String> {
    let rows = conn
        .query_sync("PRAGMA integrity_check", &[])
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Err("PRAGMA integrity_check returned no rows".to_string());
    }
    let mut errors = Vec::new();
    for row in &rows {
        let line: String = row.get_as(0).unwrap_or_default();
        if !line.eq_ignore_ascii_case("ok") {
            errors.push(line);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn table_exists(conn: &mcp_agent_mail_db::CanonicalDbConn, name: &str) -> CliResult<bool> {
    let rows = conn
        .query_sync(
            "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
            &[Value::Text(name.to_string())],
        )
        .map_err(|e| CliError::Other(format!("sqlite_master lookup failed for {name}: {e}")))?;
    Ok(!rows.is_empty())
}

#[derive(Debug, Clone)]
struct ProjectRowRecord {
    id: i64,
    slug: String,
    human_key: String,
    identity: mcp_agent_mail_core::ProjectIdentity,
    canonical_fs: Option<PathBuf>,
}

enum ProjectResolution {
    Matched(CanonicalProjectTarget),
    Unknown,
    Ambiguous(Vec<String>),
}

fn normalize_lexical_path(raw: &str) -> String {
    let path = Path::new(raw);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    let rendered = out.to_string_lossy().into_owned();
    if rendered.len() > 1 {
        rendered.trim_end_matches('/').to_string()
    } else {
        rendered
    }
}

fn format_candidate(row: &ProjectRowRecord) -> String {
    format!("{} (id={}, human_key={})", row.slug, row.id, row.human_key)
}

fn to_canonical_target(
    selector: &str,
    resolved_via: &str,
    row: &ProjectRowRecord,
) -> CanonicalProjectTarget {
    let canonical_path = row
        .canonical_fs
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| row.identity.canonical_path.clone());
    CanonicalProjectTarget {
        selector: selector.to_string(),
        resolved_via: resolved_via.to_string(),
        project_id: row.id,
        slug: row.slug.clone(),
        human_key: row.human_key.clone(),
        canonical_path,
        project_uid: row.identity.project_uid.clone(),
    }
}

fn resolve_scoped_project_canonical(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
    raw_selector: &str,
) -> CliResult<ProjectResolution> {
    let trimmed = raw_selector.trim();
    let rows = conn
        .query_sync(
            "SELECT id, slug, human_key FROM projects ORDER BY id ASC",
            &[],
        )
        .map_err(|e| CliError::Other(format!("failed to list projects: {e}")))?;

    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let id: i64 = row
            .get_named("id")
            .map_err(|e| CliError::Other(format!("projects.id decode failed: {e}")))?;
        let slug: String = row
            .get_named("slug")
            .map_err(|e| CliError::Other(format!("projects.slug decode failed: {e}")))?;
        let human_key: String = row
            .get_named("human_key")
            .map_err(|e| CliError::Other(format!("projects.human_key decode failed: {e}")))?;
        let identity = resolve_project_identity(&human_key);
        let canonical_fs = std::fs::canonicalize(&human_key).ok();
        records.push(ProjectRowRecord {
            id,
            slug,
            human_key,
            identity,
            canonical_fs,
        });
    }

    // Tier 1: Exact slug or exact human_key match (checking all rows for ambiguity).
    let exact_matches: Vec<&ProjectRowRecord> = records
        .iter()
        .filter(|r| r.slug == trimmed || r.human_key == trimmed)
        .collect();
    if exact_matches.len() == 1 {
        let m = exact_matches[0];
        let via = if m.slug == trimmed {
            "exact_slug"
        } else {
            "exact_human_key"
        };
        return Ok(ProjectResolution::Matched(to_canonical_target(
            raw_selector,
            via,
            m,
        )));
    }
    if exact_matches.len() > 1 {
        return Ok(ProjectResolution::Ambiguous(
            exact_matches.into_iter().map(format_candidate).collect(),
        ));
    }

    // Tier 2: `project:<slug>` address alias.
    if let Some(rest) = trimmed.strip_prefix("project:") {
        let slug_part = rest.trim();
        if slug_part.is_empty() {
            return Ok(ProjectResolution::Unknown);
        }
        let matches: Vec<&ProjectRowRecord> = records
            .iter()
            .filter(|r| r.slug.eq_ignore_ascii_case(slug_part))
            .collect();
        return match matches.as_slice() {
            [single] => Ok(ProjectResolution::Matched(to_canonical_target(
                raw_selector,
                "project_prefix_alias",
                single,
            ))),
            [] => Ok(ProjectResolution::Unknown),
            many => Ok(ProjectResolution::Ambiguous(
                many.iter().copied().map(format_candidate).collect(),
            )),
        };
    }

    // Tier 3: Canonical filesystem / ProjectIdentity path alias (symlinks, dot segments,
    // trailing slashes, worktrees).
    let looks_like_path = Path::new(trimmed).is_absolute()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || Path::new(trimmed).exists();
    if looks_like_path {
        let req_ident = resolve_project_identity(trimmed);
        let req_canon_fs = std::fs::canonicalize(trimmed).ok();
        let req_lexical = normalize_lexical_path(trimmed);
        let path_matches: Vec<&ProjectRowRecord> = records
            .iter()
            .filter(|r| {
                r.identity.human_key == req_ident.human_key
                    || r.identity.canonical_path == req_ident.canonical_path
                    || (!r.identity.project_uid.is_empty()
                        && r.identity.project_uid == req_ident.project_uid)
                    || (req_canon_fs.is_some() && r.canonical_fs == req_canon_fs)
                    || normalize_lexical_path(&r.human_key) == req_lexical
            })
            .collect();
        if path_matches.len() == 1 {
            return Ok(ProjectResolution::Matched(to_canonical_target(
                raw_selector,
                "canonical_path_alias",
                path_matches[0],
            )));
        }
        if path_matches.len() > 1 {
            return Ok(ProjectResolution::Ambiguous(
                path_matches.into_iter().map(format_candidate).collect(),
            ));
        }
        return Ok(ProjectResolution::Unknown);
    }

    // Tier 4: Case-insensitive slug alias.
    let nocase_matches: Vec<&ProjectRowRecord> = records
        .iter()
        .filter(|r| r.slug.eq_ignore_ascii_case(trimmed))
        .collect();
    if nocase_matches.len() == 1 {
        return Ok(ProjectResolution::Matched(to_canonical_target(
            raw_selector,
            "case_insensitive_slug_alias",
            nocase_matches[0],
        )));
    }
    if nocase_matches.len() > 1 {
        return Ok(ProjectResolution::Ambiguous(
            nocase_matches.into_iter().map(format_candidate).collect(),
        ));
    }

    // Tier 5: Normalized slug alias (e.g. `Alpha_Repo` -> `alpha-repo`).
    let normalized = mcp_agent_mail_core::slugify(trimmed);
    if !normalized.is_empty() && !normalized.eq_ignore_ascii_case(trimmed) {
        let slug_matches: Vec<&ProjectRowRecord> = records
            .iter()
            .filter(|r| r.slug.eq_ignore_ascii_case(&normalized))
            .collect();
        if slug_matches.len() == 1 {
            return Ok(ProjectResolution::Matched(to_canonical_target(
                raw_selector,
                "normalized_slug_alias",
                slug_matches[0],
            )));
        }
        if slug_matches.len() > 1 {
            return Ok(ProjectResolution::Ambiguous(
                slug_matches.into_iter().map(format_candidate).collect(),
            ));
        }
    }

    Ok(ProjectResolution::Unknown)
}

fn read_validated_db_generation(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
) -> Result<Option<String>, GlobalInvariantError> {
    let has_table = table_exists(conn, "db_identity").map_err(|e| GlobalInvariantError {
        code: "db_identity_probe_failed",
        operation: "sqlite_store_integrity",
        detail: format!("failed to probe db_identity table: {e}"),
    })?;
    if !has_table {
        return Ok(None);
    }
    let rows = conn
        .query_sync(
            "SELECT generation_id FROM db_identity WHERE singleton = 0",
            &[],
        )
        .map_err(|e| GlobalInvariantError {
            code: "db_identity_query_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read db_identity.generation_id: {e}"),
        })?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let generation: String = row
        .get_named("generation_id")
        .map_err(|e| GlobalInvariantError {
            code: "db_identity_malformed",
            operation: "db_identity_repair",
            detail: format!("malformed db_identity.generation_id: {e}"),
        })?;
    if generation.is_empty()
        || generation.len() > 256
        || !generation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(GlobalInvariantError {
            code: "db_identity_malformed",
            operation: "db_identity_repair",
            detail: format!(
                "db_identity.generation_id is malformed ({generation:?}); store identity repair requires unscoped recovery under a global lock"
            ),
        });
    }
    Ok(Some(generation))
}

fn hash_tag_str(hasher: &mut Sha256, tag: &str, value: &str) {
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\n");
}

fn hash_tag_i64(hasher: &mut Sha256, tag: &str, value: i64) {
    hasher.update(tag.as_bytes());
    hasher.update(b"=");
    hasher.update(value.to_le_bytes());
    hasher.update(b";");
}

fn hash_tag_opt_i64(hasher: &mut Sha256, tag: &str, value: Option<i64>) {
    hasher.update(tag.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            hasher.update(v.to_le_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b";");
}

fn hash_tag_opt_str(hasher: &mut Sha256, tag: &str, value: Option<&str>) {
    hasher.update(tag.as_bytes());
    match value {
        Some(s) => {
            hasher.update(b"=1:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b";");
}

fn compute_observed_store_generation(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
    project_id: i64,
) -> Result<ObservedStoreGeneration, GlobalInvariantError> {
    let db_generation_id = read_validated_db_generation(conn)?;
    let schema_version: i64 = conn
        .query_sync("PRAGMA schema_version", &[])
        .map_err(|e| GlobalInvariantError {
            code: "schema_version_probe_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read PRAGMA schema_version: {e}"),
        })?
        .first()
        .and_then(|row| row.get_as::<i64>(0).ok())
        .unwrap_or(0);

    let mut hasher = Sha256::new();
    hash_tag_opt_str(&mut hasher, "db_gen", db_generation_id.as_deref());
    hash_tag_i64(&mut hasher, "schema_version", schema_version);
    hash_tag_i64(&mut hasher, "project_id", project_id);

    // Project metadata row.
    let project_rows = conn
        .query_sync(
            "SELECT id, slug, human_key, created_at FROM projects WHERE id = ?",
            &[Value::BigInt(project_id)],
        )
        .map_err(|e| GlobalInvariantError {
            code: "project_snapshot_read_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read project row {project_id}: {e}"),
        })?;
    hash_tag_i64(&mut hasher, "projects_len", project_rows.len() as i64);
    for row in &project_rows {
        hash_tag_i64(&mut hasher, "p.id", row.get_named("id").unwrap_or(-1));
        hash_tag_str(
            &mut hasher,
            "p.slug",
            &row.get_named::<String>("slug").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "p.human_key",
            &row.get_named::<String>("human_key").unwrap_or_default(),
        );
        hash_tag_i64(
            &mut hasher,
            "p.created_at",
            row.get_named("created_at").unwrap_or(0),
        );
    }

    // Agents in project.
    let agent_rows = conn
        .query_sync(
            "SELECT id, name, program, model, task_description, inception_ts, last_active_ts, \
                    attachments_policy, contact_policy \
             FROM agents WHERE project_id = ? ORDER BY id ASC",
            &[Value::BigInt(project_id)],
        )
        .map_err(|e| GlobalInvariantError {
            code: "agents_snapshot_read_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read agents for project {project_id}: {e}"),
        })?;
    hash_tag_i64(&mut hasher, "agents_len", agent_rows.len() as i64);
    for row in &agent_rows {
        hash_tag_i64(&mut hasher, "a.id", row.get_named("id").unwrap_or(-1));
        hash_tag_str(
            &mut hasher,
            "a.name",
            &row.get_named::<String>("name").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "a.program",
            &row.get_named::<String>("program").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "a.model",
            &row.get_named::<String>("model").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "a.task",
            &row.get_named::<String>("task_description")
                .unwrap_or_default(),
        );
        hash_tag_i64(
            &mut hasher,
            "a.inception_ts",
            row.get_named("inception_ts").unwrap_or(0),
        );
        hash_tag_i64(
            &mut hasher,
            "a.last_active_ts",
            row.get_named("last_active_ts").unwrap_or(0),
        );
    }

    // Messages in project.
    let message_rows = conn
        .query_sync(
            "SELECT id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments \
             FROM messages WHERE project_id = ? ORDER BY id ASC",
            &[Value::BigInt(project_id)],
        )
        .map_err(|e| GlobalInvariantError {
            code: "messages_snapshot_read_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read messages for project {project_id}: {e}"),
        })?;
    hash_tag_i64(&mut hasher, "messages_len", message_rows.len() as i64);
    for row in &message_rows {
        hash_tag_i64(&mut hasher, "m.id", row.get_named("id").unwrap_or(-1));
        hash_tag_i64(
            &mut hasher,
            "m.sender_id",
            row.get_named("sender_id").unwrap_or(-1),
        );
        hash_tag_opt_str(
            &mut hasher,
            "m.thread_id",
            row.get_named::<Option<String>>("thread_id")
                .ok()
                .flatten()
                .as_deref(),
        );
        hash_tag_str(
            &mut hasher,
            "m.subject",
            &row.get_named::<String>("subject").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "m.body_md",
            &row.get_named::<String>("body_md").unwrap_or_default(),
        );
        hash_tag_str(
            &mut hasher,
            "m.importance",
            &row.get_named::<String>("importance").unwrap_or_default(),
        );
        hash_tag_i64(
            &mut hasher,
            "m.ack_required",
            row.get_named("ack_required").unwrap_or(0),
        );
        hash_tag_i64(
            &mut hasher,
            "m.created_ts",
            row.get_named("created_ts").unwrap_or(0),
        );
        hash_tag_str(
            &mut hasher,
            "m.attachments",
            &row.get_named::<String>("attachments").unwrap_or_default(),
        );
    }

    // Message recipients belonging to this project's messages or agents.
    let recipient_rows = conn
        .query_sync(
            "SELECT mr.rowid, mr.message_id, mr.agent_id, mr.kind, mr.read_ts, mr.ack_ts \
             FROM message_recipients mr \
             WHERE mr.message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                OR mr.agent_id IN (SELECT id FROM agents WHERE project_id = ?) \
             ORDER BY mr.rowid ASC",
            &[Value::BigInt(project_id), Value::BigInt(project_id)],
        )
        .map_err(|e| GlobalInvariantError {
            code: "recipients_snapshot_read_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to read message_recipients for project {project_id}: {e}"),
        })?;
    hash_tag_i64(&mut hasher, "recipients_len", recipient_rows.len() as i64);
    for row in &recipient_rows {
        hash_tag_i64(&mut hasher, "mr.rowid", row.get_as(0).unwrap_or(-1));
        hash_tag_i64(&mut hasher, "mr.message_id", row.get_as(1).unwrap_or(-1));
        hash_tag_i64(&mut hasher, "mr.agent_id", row.get_as(2).unwrap_or(-1));
        hash_tag_str(
            &mut hasher,
            "mr.kind",
            &row.get_as::<String>(3).unwrap_or_default(),
        );
        hash_tag_opt_i64(
            &mut hasher,
            "mr.read_ts",
            row.get_as::<Option<i64>>(4).ok().flatten(),
        );
        hash_tag_opt_i64(
            &mut hasher,
            "mr.ack_ts",
            row.get_as::<Option<i64>>(5).ok().flatten(),
        );
    }

    // File reservations (leases) for this project.
    if table_exists(conn, "file_reservations").unwrap_or(false) {
        let lease_rows = conn
            .query_sync(
                "SELECT id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts \
                 FROM file_reservations WHERE project_id = ? ORDER BY id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "leases_snapshot_read_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to read file_reservations for project {project_id}: {e}"),
            })?;
        hash_tag_i64(&mut hasher, "leases_len", lease_rows.len() as i64);
        for row in &lease_rows {
            hash_tag_i64(&mut hasher, "fr.id", row.get_named("id").unwrap_or(-1));
            hash_tag_i64(
                &mut hasher,
                "fr.agent_id",
                row.get_named("agent_id").unwrap_or(-1),
            );
            hash_tag_str(
                &mut hasher,
                "fr.path",
                &row.get_named::<String>("path_pattern").unwrap_or_default(),
            );
            hash_tag_i64(
                &mut hasher,
                "fr.exclusive",
                row.get_named("exclusive").unwrap_or(0),
            );
            hash_tag_str(
                &mut hasher,
                "fr.reason",
                &row.get_named::<String>("reason").unwrap_or_default(),
            );
            hash_tag_i64(
                &mut hasher,
                "fr.created_ts",
                row.get_named("created_ts").unwrap_or(0),
            );
            hash_tag_i64(
                &mut hasher,
                "fr.expires_ts",
                row.get_named("expires_ts").unwrap_or(0),
            );
            hash_tag_opt_i64(
                &mut hasher,
                "fr.released_ts",
                row.get_named::<Option<i64>>("released_ts").ok().flatten(),
            );
        }
        if table_exists(conn, "file_reservation_releases").unwrap_or(false) {
            let release_rows = conn
                .query_sync(
                    "SELECT r.reservation_id, r.released_ts \
                     FROM file_reservation_releases r \
                     JOIN file_reservations fr ON fr.id = r.reservation_id \
                     WHERE fr.project_id = ? \
                     ORDER BY r.reservation_id ASC",
                    &[Value::BigInt(project_id)],
                )
                .map_err(|e| GlobalInvariantError {
                    code: "lease_releases_snapshot_read_failed",
                    operation: "sqlite_store_integrity",
                    detail: format!(
                        "failed to read file_reservation_releases for project {project_id}: {e}"
                    ),
                })?;
            hash_tag_i64(&mut hasher, "lease_releases_len", release_rows.len() as i64);
            for row in &release_rows {
                hash_tag_i64(
                    &mut hasher,
                    "frr.reservation_id",
                    row.get_named("reservation_id").unwrap_or(-1),
                );
                hash_tag_i64(
                    &mut hasher,
                    "frr.released_ts",
                    row.get_named("released_ts").unwrap_or(0),
                );
            }
        }
    }

    // inbox_stats for this project's agents.
    if table_exists(conn, "inbox_stats").unwrap_or(false) {
        let stat_rows = conn
            .query_sync(
                "SELECT s.agent_id, s.total_count, s.unread_count, s.ack_pending_count, s.last_message_ts \
                 FROM inbox_stats s \
                 JOIN agents a ON a.id = s.agent_id \
                 WHERE a.project_id = ? \
                 ORDER BY s.agent_id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "inbox_stats_snapshot_read_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to read inbox_stats for project {project_id}: {e}"),
            })?;
        hash_tag_i64(&mut hasher, "inbox_stats_len", stat_rows.len() as i64);
        for row in &stat_rows {
            hash_tag_i64(
                &mut hasher,
                "is.agent_id",
                row.get_named("agent_id").unwrap_or(-1),
            );
            hash_tag_i64(
                &mut hasher,
                "is.total",
                row.get_named("total_count").unwrap_or(0),
            );
            hash_tag_i64(
                &mut hasher,
                "is.unread",
                row.get_named("unread_count").unwrap_or(0),
            );
            hash_tag_i64(
                &mut hasher,
                "is.ack_pending",
                row.get_named("ack_pending_count").unwrap_or(0),
            );
            hash_tag_opt_i64(
                &mut hasher,
                "is.last_ts",
                row.get_named::<Option<i64>>("last_message_ts")
                    .ok()
                    .flatten(),
            );
        }
    }

    // project_mailbox_deliveries and project_mailbox_receipts for this project.
    if table_exists(conn, "project_mailbox_deliveries").unwrap_or(false) {
        let delivery_rows = conn
            .query_sync(
                "SELECT message_id, kind, delivered_ts FROM project_mailbox_deliveries \
                 WHERE project_id = ? ORDER BY message_id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "deliveries_snapshot_read_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to read project_mailbox_deliveries: {e}"),
            })?;
        hash_tag_i64(&mut hasher, "deliveries_len", delivery_rows.len() as i64);
        for row in &delivery_rows {
            hash_tag_i64(
                &mut hasher,
                "pmd.msg_id",
                row.get_named("message_id").unwrap_or(-1),
            );
            hash_tag_str(
                &mut hasher,
                "pmd.kind",
                &row.get_named::<String>("kind").unwrap_or_default(),
            );
            hash_tag_i64(
                &mut hasher,
                "pmd.ts",
                row.get_named("delivered_ts").unwrap_or(0),
            );
        }
    }

    if table_exists(conn, "project_mailbox_receipts").unwrap_or(false) {
        let receipt_rows = conn
            .query_sync(
                "SELECT r.rowid, r.message_id, r.agent_id, r.read_ts, r.ack_ts \
                 FROM project_mailbox_receipts r \
                 WHERE r.message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                    OR r.agent_id IN (SELECT id FROM agents WHERE project_id = ?) \
                 ORDER BY r.rowid ASC",
                &[Value::BigInt(project_id), Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "receipts_snapshot_read_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to read project_mailbox_receipts: {e}"),
            })?;
        hash_tag_i64(&mut hasher, "receipts_len", receipt_rows.len() as i64);
        for row in &receipt_rows {
            hash_tag_i64(&mut hasher, "pmr.rowid", row.get_as(0).unwrap_or(-1));
            hash_tag_i64(&mut hasher, "pmr.msg_id", row.get_as(1).unwrap_or(-1));
            hash_tag_i64(&mut hasher, "pmr.agent_id", row.get_as(2).unwrap_or(-1));
            hash_tag_opt_i64(
                &mut hasher,
                "pmr.read_ts",
                row.get_as::<Option<i64>>(3).ok().flatten(),
            );
            hash_tag_opt_i64(
                &mut hasher,
                "pmr.ack_ts",
                row.get_as::<Option<i64>>(4).ok().flatten(),
            );
        }
    }

    // Legacy fts_messages rows for this project's messages (if table exists).
    if table_exists(conn, "fts_messages").unwrap_or(false) {
        let fts_rows = conn
            .query_sync(
                "SELECT f.message_id, f.subject, f.body \
                 FROM fts_messages f \
                 WHERE f.message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                 ORDER BY f.rowid ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "fts_global_rebuild_required",
                operation: "fts_global_rebuild",
                detail: format!(
                    "fts_messages virtual table probe failed ({e}); rebuilding a damaged FTS index requires unscoped repair under a global lock"
                ),
            })?;
        hash_tag_i64(&mut hasher, "fts_len", fts_rows.len() as i64);
        for row in &fts_rows {
            hash_tag_i64(&mut hasher, "fts.msg_id", row.get_as(0).unwrap_or(-1));
            hash_tag_str(
                &mut hasher,
                "fts.subject",
                &row.get_as::<String>(1).unwrap_or_default(),
            );
            hash_tag_str(
                &mut hasher,
                "fts.body",
                &row.get_as::<String>(2).unwrap_or_default(),
            );
        }
    }

    let digest = hex_lower(&hasher.finalize());
    Ok(ObservedStoreGeneration {
        db_generation_id,
        schema_version,
        project_snapshot_digest: digest,
    })
}

fn build_scoped_plan(
    conn: &mcp_agent_mail_db::CanonicalDbConn,
    project: CanonicalProjectTarget,
    observed_generation: ObservedStoreGeneration,
    prune_orphan_recipients: bool,
) -> Result<ScopedRepairPlan, GlobalInvariantError> {
    let project_id = project.project_id;
    let mut dangling_recipients = Vec::new();
    let mut missing_agent_recipients_to_prune = Vec::new();
    let mut preserved_missing_agent_recipients = 0usize;
    let mut out_of_scope = OutOfScopeUntouchedSummary::default();
    let mut affected_project_agents = BTreeSet::new();

    // 1. Classify all orphaned message_recipients strictly by project ownership.
    let orphan_rows = conn
        .query_sync(
            "SELECT mr.rowid, mr.message_id, mr.agent_id, \
                    m.project_id AS msg_project_id, \
                    a.project_id AS agent_project_id \
             FROM message_recipients mr \
             LEFT JOIN messages m ON m.id = mr.message_id \
             LEFT JOIN agents a ON a.id = mr.agent_id \
             WHERE m.id IS NULL OR a.id IS NULL \
             ORDER BY mr.rowid ASC",
            &[],
        )
        .map_err(|e| GlobalInvariantError {
            code: "orphan_recipient_scan_failed",
            operation: "sqlite_store_integrity",
            detail: format!("failed to scan orphaned message_recipients: {e}"),
        })?;

    for row in &orphan_rows {
        let rowid: i64 = row.get_as(0).unwrap_or(-1);
        let message_id: i64 = row.get_as(1).unwrap_or(-1);
        let agent_id: i64 = row.get_as(2).unwrap_or(-1);
        let msg_project_id: Option<i64> = row.get_as(3).ok().flatten();
        let agent_project_id: Option<i64> = row.get_as(4).ok().flatten();

        match (msg_project_id, agent_project_id) {
            (None, Some(ap)) if ap == project_id => {
                dangling_recipients.push(ScopedRecipientTarget {
                    rowid,
                    message_id,
                    agent_id,
                });
                affected_project_agents.insert(agent_id);
            }
            (None, Some(_other)) => {
                out_of_scope.other_project_dangling_recipients += 1;
            }
            (Some(mp), None) if mp == project_id => {
                if prune_orphan_recipients {
                    missing_agent_recipients_to_prune.push(ScopedRecipientTarget {
                        rowid,
                        message_id,
                        agent_id,
                    });
                } else {
                    preserved_missing_agent_recipients += 1;
                }
            }
            (Some(_other), None) => {
                out_of_scope.other_project_missing_agent_recipients += 1;
            }
            (None, None) => {
                out_of_scope.unattributable_orphan_recipients += 1;
            }
            (Some(_), Some(_)) => {}
        }
    }

    // Count unattributable orphan messages (missing project metadata row) purely for visibility.
    if let Ok(rows) = conn.query_sync(
        "SELECT COUNT(*) AS cnt FROM messages m LEFT JOIN projects p ON p.id = m.project_id WHERE p.id IS NULL",
        &[],
    ) {
        let count = rows
            .first()
            .and_then(|r| r.get_named::<i64>("cnt").ok())
            .unwrap_or(0);
        out_of_scope.unattributable_orphan_messages = usize::try_from(count).unwrap_or(0);
    }

    // 2. Dangling project_mailbox_deliveries strictly for this project.
    let mut dangling_project_deliveries = Vec::new();
    if table_exists(conn, "project_mailbox_deliveries").unwrap_or(false) {
        let rows = conn
            .query_sync(
                "SELECT d.message_id \
                 FROM project_mailbox_deliveries d \
                 LEFT JOIN messages m ON m.id = d.message_id \
                 WHERE d.project_id = ? AND m.id IS NULL \
                 ORDER BY d.message_id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "dangling_delivery_scan_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to scan project_mailbox_deliveries: {e}"),
            })?;
        for row in &rows {
            if let Ok(msg_id) = row.get_as::<i64>(0) {
                dangling_project_deliveries.push(msg_id);
            }
        }
    }

    // 3. Dangling project_mailbox_receipts strictly for agents of this project.
    let mut dangling_project_receipts = Vec::new();
    if table_exists(conn, "project_mailbox_receipts").unwrap_or(false) {
        let rows = conn
            .query_sync(
                "SELECT r.rowid, r.message_id, r.agent_id \
                 FROM project_mailbox_receipts r \
                 JOIN agents a ON a.id = r.agent_id \
                 LEFT JOIN messages m ON m.id = r.message_id \
                 WHERE a.project_id = ? AND m.id IS NULL \
                 ORDER BY r.rowid ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "dangling_receipt_scan_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to scan project_mailbox_receipts: {e}"),
            })?;
        for row in &rows {
            dangling_project_receipts.push(ScopedRecipientTarget {
                rowid: row.get_as(0).unwrap_or(-1),
                message_id: row.get_as(1).unwrap_or(-1),
                agent_id: row.get_as(2).unwrap_or(-1),
            });
        }
    }

    // 4. Drifted inbox_stats strictly for agents of this project.
    let mut drifted_inbox_stats_agents = BTreeSet::new();
    if table_exists(conn, "inbox_stats").unwrap_or(false) {
        let expected_rows = conn
            .query_sync(
                "SELECT \
                     a.id AS agent_id, \
                     COALESCE(SUM(CASE WHEN m.id IS NOT NULL THEN 1 ELSE 0 END), 0) AS total_count, \
                     COALESCE(SUM(CASE WHEN m.id IS NOT NULL AND r.read_ts IS NULL THEN 1 ELSE 0 END), 0) AS unread_count, \
                     COALESCE(SUM(CASE WHEN m.id IS NOT NULL AND m.ack_required = 1 AND r.ack_ts IS NULL THEN 1 ELSE 0 END), 0) AS ack_pending_count, \
                     MAX(CASE WHEN m.id IS NOT NULL THEN m.created_ts ELSE NULL END) AS last_message_ts \
                 FROM agents a \
                 LEFT JOIN message_recipients r ON r.agent_id = a.id \
                 LEFT JOIN messages m ON m.id = r.message_id \
                 WHERE a.project_id = ? \
                 GROUP BY a.id \
                 ORDER BY a.id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "inbox_stats_plan_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to compute expected inbox_stats: {e}"),
            })?;

        let actual_rows = conn
            .query_sync(
                "SELECT s.agent_id, s.total_count, s.unread_count, s.ack_pending_count, s.last_message_ts \
                 FROM inbox_stats s \
                 JOIN agents a ON a.id = s.agent_id \
                 WHERE a.project_id = ?",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "inbox_stats_read_failed",
                operation: "sqlite_store_integrity",
                detail: format!("failed to read current inbox_stats: {e}"),
            })?;

        type StatsTuple = (i64, i64, i64, Option<i64>);
        let mut actual_map: BTreeMap<i64, StatsTuple> = BTreeMap::new();
        for row in &actual_rows {
            if let Ok(aid) = row.get_named::<i64>("agent_id") {
                actual_map.insert(
                    aid,
                    (
                        row.get_named("total_count").unwrap_or(0),
                        row.get_named("unread_count").unwrap_or(0),
                        row.get_named("ack_pending_count").unwrap_or(0),
                        row.get_named::<Option<i64>>("last_message_ts")
                            .ok()
                            .flatten(),
                    ),
                );
            }
        }

        for row in &expected_rows {
            let aid: i64 = row.get_named("agent_id").unwrap_or(-1);
            let expected: StatsTuple = (
                row.get_named("total_count").unwrap_or(0),
                row.get_named("unread_count").unwrap_or(0),
                row.get_named("ack_pending_count").unwrap_or(0),
                row.get_named::<Option<i64>>("last_message_ts")
                    .ok()
                    .flatten(),
            );
            let actual = actual_map.get(&aid).copied();
            let drifted = if expected.0 == 0 {
                // Zero valid messages: clean when row is absent or all-zero.
                matches!(actual, Some((t, u, ap, ts)) if t != 0 || u != 0 || ap != 0 || ts.is_some())
            } else {
                actual != Some(expected)
            };
            if drifted || affected_project_agents.contains(&aid) {
                drifted_inbox_stats_agents.insert(aid);
            }
        }
    }

    // 5. Legacy fts_messages drift strictly for messages of this project.
    let mut fts_repair_messages = Vec::new();
    if table_exists(conn, "fts_messages").unwrap_or(false) {
        let project_messages = conn
            .query_sync(
                "SELECT id, subject, body_md FROM messages WHERE project_id = ? ORDER BY id ASC",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| GlobalInvariantError {
                code: "fts_message_scan_failed",
                operation: "fts_global_rebuild",
                detail: format!("failed to scan project messages for FTS check: {e}"),
            })?;
        for row in &project_messages {
            let msg_id: i64 = row.get_named("id").unwrap_or(-1);
            let subject: String = row.get_named("subject").unwrap_or_default();
            let body: String = row.get_named("body_md").unwrap_or_default();
            let fts_rows = conn
                .query_sync(
                    "SELECT subject, body FROM fts_messages WHERE message_id = ?",
                    &[Value::BigInt(msg_id)],
                )
                .map_err(|e| GlobalInvariantError {
                    code: "fts_global_rebuild_required",
                    operation: "fts_global_rebuild",
                    detail: format!(
                        "fts_messages lookup failed for message {msg_id} ({e}); global FTS rebuild requires unscoped repair under a global lock"
                    ),
                })?;
            let matches_exactly = fts_rows.len() == 1
                && fts_rows[0].get_as::<String>(0).ok().as_deref() == Some(subject.as_str())
                && fts_rows[0].get_as::<String>(1).ok().as_deref() == Some(body.as_str());
            if !matches_exactly {
                fts_repair_messages.push(msg_id);
            }
        }
    }

    // Compute deterministic plan_id bound to canonical identity, observed generation, and options.
    let mut id_hasher = Sha256::new();
    hash_tag_i64(&mut id_hasher, "project_id", project.project_id);
    hash_tag_str(&mut id_hasher, "slug", &project.slug);
    hash_tag_opt_str(
        &mut id_hasher,
        "db_gen",
        observed_generation.db_generation_id.as_deref(),
    );
    hash_tag_str(
        &mut id_hasher,
        "snap",
        &observed_generation.project_snapshot_digest,
    );
    hash_tag_i64(&mut id_hasher, "prune", i64::from(prune_orphan_recipients));
    let plan_id = hex_lower(&id_hasher.finalize())[..16].to_string();

    Ok(ScopedRepairPlan {
        plan_id,
        project,
        observed_generation,
        prune_orphan_recipients,
        dangling_recipients,
        missing_agent_recipients_to_prune,
        preserved_missing_agent_recipients,
        dangling_project_deliveries,
        dangling_project_receipts,
        drifted_inbox_stats_agents: drifted_inbox_stats_agents.into_iter().collect(),
        fts_repair_messages,
        out_of_scope_untouched: out_of_scope,
    })
}

fn scoped_repair_journal_dir(storage_root: &Path, slug: &str) -> PathBuf {
    storage_root
        .join("doctor")
        .join("scoped-repairs")
        .join(sanitize_filename_component(slug))
}

fn scoped_repair_journal_path(storage_root: &Path, slug: &str, plan_id: &str) -> PathBuf {
    scoped_repair_journal_dir(storage_root, slug).join(format!("journal-{plan_id}.json"))
}

fn sanitize_filename_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "project".to_string()
    } else {
        cleaned
    }
}

fn write_journal_atomic(path: &Path, journal: &ScopedRepairJournal) -> CliResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_vec_pretty(journal)
        .map_err(|e| CliError::Other(format!("failed to serialize scoped repair journal: {e}")))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".scoped-journal-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| CliError::Other(format!("failed to create scoped journal tempfile: {e}")))?;
    tmp.write_all(&payload)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| {
        CliError::Other(format!(
            "failed to atomically publish scoped repair journal {}: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

fn write_conflict_journal(
    storage_root: &Path,
    plan: &ScopedRepairPlan,
    observed: &ObservedStoreGeneration,
) -> CliResult<PathBuf> {
    let ts = Utc::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    let path = scoped_repair_journal_dir(storage_root, &plan.project.slug)
        .join(format!("conflict-{}-{ts}.json", plan.plan_id));
    let journal = ScopedRepairJournal {
        schema_version: SCOPED_REPAIR_JOURNAL_SCHEMA_VERSION.to_string(),
        plan_id: plan.plan_id.clone(),
        project: plan.project.clone(),
        pre_generation: plan.observed_generation.clone(),
        expected_post_generation: Some(observed.clone()),
        state: ScopedRepairJournalState::Conflict,
        backup_path: None,
        planned_action_count: plan.total_planned_actions(),
        updated_at: Utc::now().to_rfc3339(),
        detail: Some(
            "selected project snapshot or store generation changed between plan and apply"
                .to_string(),
        ),
    };
    write_journal_atomic(&path, &journal)?;
    Ok(path)
}

fn inspect_prior_interrupted_journal(
    storage_root: &Path,
    target: &CanonicalProjectTarget,
    current_gen: &ObservedStoreGeneration,
) -> CliResult<Option<PriorJournalReconciliation>> {
    let dir = scoped_repair_journal_dir(storage_root, &target.slug);
    if !dir.is_dir() {
        return Ok(None);
    }
    let mut candidates: Vec<(String, PathBuf, ScopedRepairJournal)> = Vec::new();
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("journal-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(journal) = serde_json::from_slice::<ScopedRepairJournal>(&bytes) else {
            continue;
        };
        if journal.project.project_id == target.project_id
            && journal.state == ScopedRepairJournalState::Committing
        {
            candidates.push((journal.updated_at.clone(), path, journal));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let Some((_ts, path, journal)) = candidates.into_iter().next() else {
        return Ok(None);
    };

    let status = if journal.expected_post_generation.as_ref() == Some(current_gen) {
        PriorJournalStatus::CommittedPendingReceipt
    } else if &journal.pre_generation == current_gen {
        PriorJournalStatus::UncommittedRecoverable
    } else {
        PriorJournalStatus::DivergedAfterInterrupt
    };

    Ok(Some(PriorJournalReconciliation {
        status,
        plan_id: journal.plan_id,
        journal_path: path.display().to_string(),
        backup_path: journal.backup_path,
    }))
}

fn reconcile_interrupted_journal_file(
    journal_path: &Path,
    new_state: ScopedRepairJournalState,
    detail: &str,
) -> CliResult<()> {
    let bytes = std::fs::read(journal_path).map_err(|e| {
        CliError::Other(format!(
            "failed to read interrupted scoped journal {}: {e}",
            journal_path.display()
        ))
    })?;
    let mut journal: ScopedRepairJournal = serde_json::from_slice(&bytes).map_err(|e| {
        CliError::Other(format!(
            "failed to parse interrupted scoped journal {}: {e}",
            journal_path.display()
        ))
    })?;
    journal.state = new_state;
    journal.updated_at = Utc::now().to_rfc3339();
    journal.detail = Some(detail.to_string());
    write_journal_atomic(journal_path, &journal)
}

fn probe_scoped_write_authority(
    db_path: &Path,
    storage_root: &Path,
    backup_dir: &Path,
) -> Result<(), String> {
    if db_path.exists() {
        let meta = std::fs::metadata(db_path).map_err(|e| {
            format!(
                "write authority denied on SQLite database {}: {e}",
                db_path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if meta.permissions().mode() & 0o222 == 0 {
                return Err(format!(
                    "write authority denied on SQLite database {}: file has no write permission bits set (permissions: {})",
                    db_path.display(),
                    super::storage_root_permissions_hint(db_path)
                ));
            }
        }
        #[cfg(not(unix))]
        if meta.permissions().readonly() {
            return Err(format!(
                "write authority denied on SQLite database {}: file is read-only",
                db_path.display()
            ));
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(db_path)
            .map_err(|e| {
                format!(
                    "write authority denied on SQLite database {}: {e}",
                    db_path.display()
                )
            })?;
    }
    if let Some(db_parent) = db_path.parent()
        && db_parent.exists()
    {
        probe_dir_writable(db_parent, "database directory")?;
    }
    probe_dir_or_ancestor_writable(backup_dir, "backup directory")?;
    probe_dir_or_ancestor_writable(storage_root, "storage root")?;
    Ok(())
}

fn probe_dir_or_ancestor_writable(path: &Path, label: &str) -> Result<(), String> {
    let mut cursor = Some(path);
    while let Some(dir) = cursor {
        if dir.exists() {
            return probe_dir_writable(dir, label);
        }
        cursor = dir.parent();
    }
    Err(format!(
        "write authority denied on {label} {}: no existing ancestor directory",
        path.display()
    ))
}

fn probe_dir_writable(dir: &Path, label: &str) -> Result<(), String> {
    super::storage_root_write_probe(dir).map_err(|e| {
        format!(
            "write authority denied on {label} {}: {e} (permissions: {})",
            dir.display(),
            super::storage_root_permissions_hint(dir)
        )
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Reversible, hash-verified project-scoped undo from a published scoped-repair
/// journal and its pre-repair SQLite backup.
///
/// - Verifies the live project's current observed generation matches the
///   journal's `expected_post_generation` BEFORE mutating anything. If a user
///   or writer edited the repaired project afterward, refuses with an explicit
///   `SnapshotConflict` (exit code 4) rather than overwriting later edits.
/// - Restores ONLY the selected project's repaired tables (`message_recipients`,
///   `project_mailbox_deliveries`, `project_mailbox_receipts`, `inbox_stats`,
///   `fts_messages`) from the pre-repair backup inside a single `BEGIN IMMEDIATE`
///   transaction, leaving all unrelated projects untouched.
/// - Verifies the post-undo snapshot digest equals `journal.pre_generation`
///   before committing.
#[cfg(test)]
pub(crate) fn undo_project_scoped_repair(
    database_url: &str,
    original_db_path: &Path,
    storage_root: &Path,
    journal_path: &Path,
) -> CliResult<ScopedRepairReport> {
    let journal_bytes = std::fs::read(journal_path).map_err(|e| {
        CliError::Other(format!(
            "failed to read scoped repair journal {}: {e}",
            journal_path.display()
        ))
    })?;
    let journal: ScopedRepairJournal = serde_json::from_slice(&journal_bytes).map_err(|e| {
        CliError::Other(format!(
            "failed to parse scoped repair journal {}: {e}",
            journal_path.display()
        ))
    })?;
    let expected_post = journal.expected_post_generation.as_ref().ok_or_else(|| {
        CliError::Other("scoped repair journal has no expected_post_generation".to_string())
    })?;
    let backup_path = PathBuf::from(journal.backup_path.as_ref().ok_or_else(|| {
        CliError::Other("scoped repair journal has no backup_path for undo".to_string())
    })?);
    if !backup_path.is_file() {
        return Err(CliError::Other(format!(
            "pre-repair backup missing for undo: {}",
            backup_path.display()
        )));
    }

    let _storage_lock =
        super::acquire_doctor_mailbox_activity_lock_for_storage_root(storage_root, false)?;
    let _sqlite_lock =
        super::acquire_doctor_mailbox_activity_lock_for_database_url(database_url, false)?;

    let project_id = journal.project.project_id;
    let backup_conn =
        mcp_agent_mail_db::CanonicalDbConn::open_file(backup_path.display().to_string())
            .map_err(|e| CliError::Other(format!("failed to open backup for undo: {e}")))?;
    let backup_gen = compute_observed_store_generation(&backup_conn, project_id)
        .map_err(|e| CliError::Other(e.detail))?;
    if backup_gen != journal.pre_generation {
        return Err(CliError::Other(
            "pre-repair backup digest does not match journal.pre_generation".to_string(),
        ));
    }

    let conn =
        mcp_agent_mail_db::CanonicalDbConn::open_file(original_db_path.display().to_string())
            .map_err(|e| CliError::Other(format!("failed to open live DB for undo: {e}")))?;
    conn.execute_raw("PRAGMA foreign_keys = OFF;")
        .map_err(|e| CliError::Other(format!("undo fk setup failed: {e}")))?;
    conn.execute_raw("BEGIN IMMEDIATE")
        .map_err(|e| CliError::Other(format!("failed to begin undo tx: {e}")))?;

    let current_gen = match compute_observed_store_generation(&conn, project_id) {
        Ok(observed_gen) => observed_gen,
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            return Err(CliError::Other(err.detail));
        }
    };
    if &current_gen != expected_post {
        let _ = conn.execute_raw("ROLLBACK");
        let mut report = ScopedRepairReport::base(
            &journal.project.selector,
            false,
            ScopedRepairStatus::Conflict,
            4,
        );
        report.project = Some(journal.project.clone());
        report.observed_generation = Some(expected_post.clone());
        report.post_generation = Some(current_gen);
        report.plan_id = Some(journal.plan_id.clone());
        report.journal_path = Some(journal_path.display().to_string());
        report.backup_path = journal.backup_path.clone();
        report.limits.push(ScopedRepairLimit {
            kind: ScopedRepairLimitKind::SnapshotConflict,
            code: "undo_refused_post_repair_edit".to_string(),
            message:
                "refusing project-scoped undo because the selected project changed after repair"
                    .to_string(),
            requires_global_lock: false,
            requires_unscoped_repair: false,
            implicit_unscoped_retry: false,
            authority_reason: None,
            global_operation: None,
            lock_contended: None,
            candidate_projects: Vec::new(),
        });
        return Ok(report);
    }

    // Restore ONLY the selected project's rows from the verified pre-repair backup.
    let restore_res: CliResult<()> = (|| {
        // 1. message_recipients owned by project's messages or agents.
        conn.execute_sync(
            "DELETE FROM message_recipients \
             WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                OR agent_id IN (SELECT id FROM agents WHERE project_id = ?)",
            &[Value::BigInt(project_id), Value::BigInt(project_id)],
        )
        .map_err(|e| CliError::Other(format!("undo clear recipients failed: {e}")))?;
        let orig_recipients = backup_conn
            .query_sync(
                "SELECT rowid, message_id, agent_id, kind, read_ts, ack_ts \
                 FROM message_recipients \
                 WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                    OR agent_id IN (SELECT id FROM agents WHERE project_id = ?) \
                 ORDER BY rowid ASC",
                &[Value::BigInt(project_id), Value::BigInt(project_id)],
            )
            .map_err(|e| CliError::Other(format!("undo read backup recipients failed: {e}")))?;
        for row in orig_recipients {
            conn.execute_sync(
                "INSERT INTO message_recipients (rowid, message_id, agent_id, kind, read_ts, ack_ts) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                &[
                    Value::BigInt(row.get_as(0).unwrap_or(-1)),
                    Value::BigInt(row.get_as(1).unwrap_or(-1)),
                    Value::BigInt(row.get_as(2).unwrap_or(-1)),
                    Value::Text(row.get_as::<String>(3).unwrap_or_default()),
                    match row.get_as::<Option<i64>>(4).ok().flatten() {
                        Some(v) => Value::BigInt(v),
                        None => Value::Null,
                    },
                    match row.get_as::<Option<i64>>(5).ok().flatten() {
                        Some(v) => Value::BigInt(v),
                        None => Value::Null,
                    },
                ],
            )
            .map_err(|e| CliError::Other(format!("undo restore recipient failed: {e}")))?;
        }

        // 2. project_mailbox_deliveries for this project.
        if table_exists(&conn, "project_mailbox_deliveries").unwrap_or(false) {
            conn.execute_sync(
                "DELETE FROM project_mailbox_deliveries WHERE project_id = ?",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| CliError::Other(format!("undo clear deliveries failed: {e}")))?;
            let orig_deliv = backup_conn
                .query_sync(
                    "SELECT message_id, project_id, kind, delivered_ts \
                     FROM project_mailbox_deliveries WHERE project_id = ? ORDER BY message_id ASC",
                    &[Value::BigInt(project_id)],
                )
                .map_err(|e| CliError::Other(format!("undo read backup deliveries failed: {e}")))?;
            for row in orig_deliv {
                conn.execute_sync(
                    "INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts) \
                     VALUES (?, ?, ?, ?)",
                    &[
                        Value::BigInt(row.get_as(0).unwrap_or(-1)),
                        Value::BigInt(row.get_as(1).unwrap_or(-1)),
                        Value::Text(row.get_as::<String>(2).unwrap_or_default()),
                        Value::BigInt(row.get_as(3).unwrap_or(0)),
                    ],
                )
                .map_err(|e| CliError::Other(format!("undo restore delivery failed: {e}")))?;
            }
        }

        // 3. project_mailbox_receipts for this project.
        if table_exists(&conn, "project_mailbox_receipts").unwrap_or(false) {
            conn.execute_sync(
                "DELETE FROM project_mailbox_receipts \
                 WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                    OR agent_id IN (SELECT id FROM agents WHERE project_id = ?)",
                &[Value::BigInt(project_id), Value::BigInt(project_id)],
            )
            .map_err(|e| CliError::Other(format!("undo clear receipts failed: {e}")))?;
            let orig_rec = backup_conn
                .query_sync(
                    "SELECT rowid, message_id, agent_id, read_ts, ack_ts \
                     FROM project_mailbox_receipts \
                     WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                        OR agent_id IN (SELECT id FROM agents WHERE project_id = ?) \
                     ORDER BY rowid ASC",
                    &[Value::BigInt(project_id), Value::BigInt(project_id)],
                )
                .map_err(|e| CliError::Other(format!("undo read backup receipts failed: {e}")))?;
            for row in orig_rec {
                conn.execute_sync(
                    "INSERT INTO project_mailbox_receipts (rowid, message_id, agent_id, read_ts, ack_ts) \
                     VALUES (?, ?, ?, ?, ?)",
                    &[
                        Value::BigInt(row.get_as(0).unwrap_or(-1)),
                        Value::BigInt(row.get_as(1).unwrap_or(-1)),
                        Value::BigInt(row.get_as(2).unwrap_or(-1)),
                        match row.get_as::<Option<i64>>(3).ok().flatten() {
                            Some(v) => Value::BigInt(v),
                            None => Value::Null,
                        },
                        match row.get_as::<Option<i64>>(4).ok().flatten() {
                            Some(v) => Value::BigInt(v),
                            None => Value::Null,
                        },
                    ],
                )
                .map_err(|e| CliError::Other(format!("undo restore receipt failed: {e}")))?;
            }
        }

        // 4. inbox_stats for this project's agents.
        if table_exists(&conn, "inbox_stats").unwrap_or(false) {
            conn.execute_sync(
                "DELETE FROM inbox_stats WHERE agent_id IN (SELECT id FROM agents WHERE project_id = ?)",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| CliError::Other(format!("undo clear inbox_stats failed: {e}")))?;
            let orig_stats = backup_conn
                .query_sync(
                    "SELECT s.agent_id, s.total_count, s.unread_count, s.ack_pending_count, s.last_message_ts \
                     FROM inbox_stats s JOIN agents a ON a.id = s.agent_id \
                     WHERE a.project_id = ? ORDER BY s.agent_id ASC",
                    &[Value::BigInt(project_id)],
                )
                .map_err(|e| CliError::Other(format!("undo read backup inbox_stats failed: {e}")))?;
            for row in orig_stats {
                conn.execute_sync(
                    "INSERT INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) \
                     VALUES (?, ?, ?, ?, ?)",
                    &[
                        Value::BigInt(row.get_as(0).unwrap_or(-1)),
                        Value::BigInt(row.get_as(1).unwrap_or(0)),
                        Value::BigInt(row.get_as(2).unwrap_or(0)),
                        Value::BigInt(row.get_as(3).unwrap_or(0)),
                        match row.get_as::<Option<i64>>(4).ok().flatten() {
                            Some(v) => Value::BigInt(v),
                            None => Value::Null,
                        },
                    ],
                )
                .map_err(|e| CliError::Other(format!("undo restore inbox_stats failed: {e}")))?;
            }
        }

        // 5. fts_messages for this project's messages.
        if table_exists(&conn, "fts_messages").unwrap_or(false) {
            conn.execute_sync(
                "DELETE FROM fts_messages WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?)",
                &[Value::BigInt(project_id)],
            )
            .map_err(|e| CliError::Other(format!("undo clear fts_messages failed: {e}")))?;
            let orig_fts = backup_conn
                .query_sync(
                    "SELECT message_id, subject, body FROM fts_messages \
                     WHERE message_id IN (SELECT id FROM messages WHERE project_id = ?) \
                     ORDER BY rowid ASC",
                    &[Value::BigInt(project_id)],
                )
                .map_err(|e| {
                    CliError::Other(format!("undo read backup fts_messages failed: {e}"))
                })?;
            for row in orig_fts {
                conn.execute_sync(
                    "INSERT INTO fts_messages (message_id, subject, body) VALUES (?, ?, ?)",
                    &[
                        Value::BigInt(row.get_as(0).unwrap_or(-1)),
                        Value::Text(row.get_as::<String>(1).unwrap_or_default()),
                        Value::Text(row.get_as::<String>(2).unwrap_or_default()),
                    ],
                )
                .map_err(|e| CliError::Other(format!("undo restore fts_messages failed: {e}")))?;
            }
        }

        Ok(())
    })();

    if let Err(err) = restore_res {
        let _ = conn.execute_raw("ROLLBACK");
        return Err(err);
    }

    let restored_gen = match compute_observed_store_generation(&conn, project_id) {
        Ok(observed_gen) => observed_gen,
        Err(err) => {
            let _ = conn.execute_raw("ROLLBACK");
            return Err(CliError::Other(err.detail));
        }
    };
    if restored_gen != journal.pre_generation {
        let _ = conn.execute_raw("ROLLBACK");
        return Err(CliError::Other(format!(
            "undo post-check failed: expected pre_generation {} but got {}",
            journal.pre_generation.project_snapshot_digest, restored_gen.project_snapshot_digest
        )));
    }
    conn.execute_raw("COMMIT")
        .map_err(|e| CliError::Other(format!("failed to commit undo tx: {e}")))?;

    let mut report =
        ScopedRepairReport::base(&journal.project.selector, false, ScopedRepairStatus::Ok, 0);
    report.project = Some(journal.project);
    report.observed_generation = Some(expected_post.clone());
    report.post_generation = Some(restored_gen);
    report.plan_id = Some(journal.plan_id);
    report.backup_path = journal.backup_path;
    report.journal_path = Some(journal_path.display().to_string());
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot_tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path.is_file() {
                    let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
                    let bytes = std::fs::read(&path).expect("read archive file");
                    out.insert(rel, bytes);
                }
            }
        }
        walk(root, root, &mut out);
        out
    }

    struct TwoProjectFixture {
        _tmp: tempfile::TempDir,
        db_path: PathBuf,
        db_url: String,
        storage_root: PathBuf,
        backup_dir: PathBuf,
        alpha_dir: PathBuf,
        alpha_archive: PathBuf,
        beta_archive: PathBuf,
    }

    fn seed_two_project_damaged_fixture() -> TwoProjectFixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("two-projects.sqlite3");
        let db_url = format!("sqlite:///{}", db_path.display());
        let storage_root = tmp.path().join("storage");
        let backup_dir = tmp.path().join("backups");
        let alpha_dir = tmp.path().join("repos").join("alpha-repo");
        let beta_dir = tmp.path().join("repos").join("beta-repo");
        let alpha_archive = storage_root.join("projects").join("alpha-repo");
        let beta_archive = storage_root.join("projects").join("beta-repo");

        std::fs::create_dir_all(&alpha_dir).expect("mkdir alpha repo");
        std::fs::create_dir_all(&beta_dir).expect("mkdir beta repo");
        std::fs::create_dir_all(alpha_archive.join("messages/2026/12"))
            .expect("mkdir alpha archive");
        std::fs::create_dir_all(beta_archive.join("messages/2026/12")).expect("mkdir beta archive");
        std::fs::write(
            alpha_archive.join("project.json"),
            format!(r#"{{"human_key":"{}"}}"#, alpha_dir.display()),
        )
        .expect("write alpha project.json");
        std::fs::write(
            alpha_archive.join("messages/2026/12/2026-12-17T00-00-00Z__1.md"),
            "alpha archive message bytes\n",
        )
        .expect("write alpha archive msg");
        std::fs::write(
            beta_archive.join("project.json"),
            format!(r#"{{"human_key":"{}"}}"#, beta_dir.display()),
        )
        .expect("write beta project.json");
        std::fs::write(
            beta_archive.join("messages/2026/12/2026-12-17T00-00-00Z__2.md"),
            "beta archive message bytes MUST NEVER CHANGE\n",
        )
        .expect("write beta archive msg");

        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(db_path.display().to_string())
            .expect("open canonical db");
        conn.execute_raw("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF;")
            .expect("pragmas");
        conn.execute_raw(mcp_agent_mail_db::schema::CREATE_TABLES_SQL)
            .expect("create base tables");
        conn.execute_raw(
            "CREATE TABLE IF NOT EXISTS inbox_stats ( \
                 agent_id INTEGER PRIMARY KEY, \
                 total_count INTEGER NOT NULL DEFAULT 0, \
                 unread_count INTEGER NOT NULL DEFAULT 0, \
                 ack_pending_count INTEGER NOT NULL DEFAULT 0, \
                 last_message_ts INTEGER \
             );",
        )
        .expect("create inbox_stats");
        conn.execute_raw(
            "INSERT INTO db_identity (singleton, generation_id) VALUES (0, 'gen-gh432-initial')",
        )
        .expect("seed db_identity");

        // Seed projects alpha (id=1) and beta (id=2).
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (1, 'alpha-repo', ?, 100)",
            &[Value::Text(alpha_dir.display().to_string())],
        )
        .expect("insert alpha");
        conn.execute_sync(
            "INSERT INTO projects (id, slug, human_key, created_at) VALUES (2, 'beta-repo', ?, 200)",
            &[Value::Text(beta_dir.display().to_string())],
        )
        .expect("insert beta");

        // Agents: AlphaAlice (1), AlphaBob (2), BetaCarol (3), BetaDave (4).
        conn.execute_raw(
            "INSERT INTO agents (id, project_id, name, program, model, task_description, inception_ts, last_active_ts) VALUES \
             (1, 1, 'AlphaAlice', 'codex', 'gpt-5', 'alpha sender', 100, 100), \
             (2, 1, 'AlphaBob', 'codex', 'gpt-5', 'alpha receiver', 100, 100), \
             (3, 2, 'BetaCarol', 'codex', 'gpt-5', 'beta sender', 200, 200), \
             (4, 2, 'BetaDave', 'codex', 'gpt-5', 'beta receiver', 200, 200);",
        )
        .expect("insert agents");

        // Valid messages: id=10 in alpha, id=20 in beta.
        conn.execute_raw(
            "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) VALUES \
             (10, 1, 1, 'ALPHA-T1', 'Alpha Hello', 'Alpha Body', 'normal', 1, 1000, '[]'), \
             (20, 2, 3, 'BETA-T1', 'Beta Hello', 'Beta Body', 'high', 1, 2000, '[]');",
        )
        .expect("insert messages");

        // Active leases (file_reservations) for both alpha and beta.
        conn.execute_raw(
            "INSERT INTO file_reservations (id, project_id, agent_id, path_pattern, exclusive, reason, created_ts, expires_ts, released_ts, revision) VALUES \
             (100, 1, 1, 'src/alpha/**', 1, 'alpha work', 1000, 9999999999, NULL, 1), \
             (200, 2, 3, 'src/beta/**', 1, 'beta work', 2000, 9999999999, NULL, 3);",
        )
        .expect("insert leases");

        // Recovery outbox row (must be preserved untouched).
        conn.execute_raw(
            "INSERT INTO recovery_receipt_outbox \
             (message_id, agent_id, shared, read_ts, ack_ts, message_created_ts, message_subject, \
              message_project_id, message_project_slug, message_project_human_key, agent_name, \
              project_id, project_slug, project_human_key) \
             VALUES (20, 4, 0, 2500, NULL, 2000, 'Beta Hello', 2, 'beta-repo', '/beta', 'BetaDave', 2, 'beta-repo', '/beta');",
        )
        .expect("insert recovery outbox");

        // Valid recipients + independent damage in BOTH alpha and beta + unattributable orphan.
        conn.execute_raw(
            "INSERT INTO message_recipients (message_id, agent_id, kind, read_ts, ack_ts) VALUES \
             (10, 2, 'to', NULL, NULL), \
             (99901, 2, 'to', NULL, NULL), \
             (10, 88801, 'cc', NULL, NULL), \
             (20, 4, 'to', NULL, NULL), \
             (99902, 4, 'to', NULL, NULL), \
             (20, 88802, 'cc', NULL, NULL), \
             (99999, 88899, 'to', NULL, NULL);",
        )
        .expect("insert recipients");

        // Dangling project_mailbox_deliveries and project_mailbox_receipts in BOTH projects.
        conn.execute_raw(
            "INSERT INTO project_mailbox_deliveries (message_id, project_id, kind, delivered_ts) VALUES \
             (99911, 1, 'to', 1111), \
             (99912, 2, 'to', 2222);",
        )
        .expect("insert dangling deliveries");
        conn.execute_raw(
            "INSERT INTO project_mailbox_receipts (message_id, agent_id, read_ts, ack_ts) VALUES \
             (99911, 2, 1200, NULL), \
             (99912, 4, 2300, NULL);",
        )
        .expect("insert dangling receipts");

        // Corrupted/drifted inbox_stats in BOTH projects.
        conn.execute_raw(
            "INSERT INTO inbox_stats (agent_id, total_count, unread_count, ack_pending_count, last_message_ts) VALUES \
             (2, 999, 888, 777, 123), \
             (4, 555, 444, 333, 456);",
        )
        .expect("insert drifted inbox_stats");

        // Deliberately leave fts_messages missing/stale for BOTH alpha (msg 10) and beta (msg 20).
        conn.execute_raw(
            "INSERT INTO fts_messages (message_id, subject, body) VALUES \
             (10, 'STALE ALPHA', 'STALE BODY');",
        )
        .expect("insert stale alpha fts");
        // Beta message 20 intentionally missing from fts_messages.

        drop(conn);

        TwoProjectFixture {
            _tmp: tmp,
            db_path,
            db_url,
            storage_root,
            backup_dir,
            alpha_dir,
            alpha_archive,
            beta_archive,
        }
    }

    fn run_scoped_json(
        fixture: &TwoProjectFixture,
        selector: &str,
        dry_run: bool,
        yes: bool,
        prune_orphan_recipients: bool,
    ) -> (CliResult<()>, ScopedRepairReport) {
        let capture = ftui_runtime::StdioCapture::install().expect("capture stdio");
        let res = crate::handle_doctor_repair_with_options(
            &fixture.db_url,
            &fixture.storage_root,
            &fixture.backup_dir,
            dry_run,
            yes,
            DoctorRepairOptions {
                project: Some(selector.to_string()),
                json: true,
                prune_orphan_recipients,
            },
        );
        let raw = capture.drain_to_string();
        let report: ScopedRepairReport = serde_json::from_str(raw.trim()).unwrap_or_else(|e| {
            panic!(
                "expected valid JSON ScopedRepairReport, got parse error {e}; raw output:\n{raw}"
            )
        });
        (res, report)
    }

    fn query_i64(db_path: &Path, sql: &str) -> i64 {
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(db_path.display().to_string())
            .expect("open db for assert");
        let rows = conn.query_sync(sql, &[]).expect("query_i64");
        rows[0].get_as::<i64>(0).expect("i64 col 0")
    }

    #[test]
    fn gh432_two_project_disposable_copies_dry_run_and_repair_isolate_selected_project() {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fx = seed_two_project_damaged_fixture();

        let db_bytes_before = std::fs::read(&fx.db_path).expect("read db");
        let wal_path = crate::sqlite_sidecar_path(&fx.db_path, "-wal");
        let wal_bytes_before = wal_path
            .exists()
            .then(|| std::fs::read(&wal_path).expect("read wal"));
        let alpha_archive_before = snapshot_tree_bytes(&fx.alpha_archive);
        let beta_archive_before = snapshot_tree_bytes(&fx.beta_archive);

        // 1. Dry-run on alpha must plan ONLY alpha repairs and leave all DB/WAL/archive bytes untouched.
        let (dry_res, dry_report) = run_scoped_json(&fx, "alpha-repo", true, true, false);
        assert!(dry_res.is_ok(), "dry-run failed: {dry_report:?}");
        assert_eq!(dry_report.status, ScopedRepairStatus::Ok);
        assert!(dry_report.dry_run);
        assert!(!dry_report.widened_scope);
        assert!(!dry_report.implicit_unscoped_retry);
        assert_eq!(dry_report.project.as_ref().unwrap().project_id, 1);
        assert_eq!(
            dry_report
                .observed_generation
                .as_ref()
                .unwrap()
                .db_generation_id
                .as_deref(),
            Some("gen-gh432-initial")
        );
        assert_eq!(dry_report.summary.deleted_dangling_recipients, 1);
        assert_eq!(dry_report.summary.preserved_missing_agent_recipients, 1);
        assert_eq!(dry_report.summary.pruned_missing_agent_recipients, 0);
        assert_eq!(dry_report.summary.deleted_dangling_deliveries, 1);
        assert_eq!(dry_report.summary.deleted_dangling_receipts, 1);
        assert_eq!(dry_report.summary.rebuilt_inbox_stats_agents, 1);
        assert_eq!(dry_report.summary.repaired_fts_messages, 1);
        assert_eq!(dry_report.actions_applied, 0);
        assert_eq!(
            dry_report
                .out_of_scope_untouched
                .other_project_dangling_recipients,
            1
        );
        assert_eq!(
            dry_report
                .out_of_scope_untouched
                .other_project_missing_agent_recipients,
            1
        );
        assert_eq!(
            dry_report
                .out_of_scope_untouched
                .unattributable_orphan_recipients,
            1
        );

        assert_eq!(
            std::fs::read(&fx.db_path).expect("re-read db"),
            db_bytes_before,
            "dry-run must not modify DB bytes"
        );
        assert_eq!(
            wal_path
                .exists()
                .then(|| std::fs::read(&wal_path).expect("re-read wal")),
            wal_bytes_before,
            "dry-run must not modify WAL bytes"
        );
        assert_eq!(snapshot_tree_bytes(&fx.alpha_archive), alpha_archive_before);
        assert_eq!(snapshot_tree_bytes(&fx.beta_archive), beta_archive_before);

        // 2. Mutating repair on alpha (preserving missing-agent rows by default).
        let (apply_res, apply_report) = run_scoped_json(&fx, "alpha-repo", false, true, false);
        assert!(apply_res.is_ok(), "scoped apply failed: {apply_report:?}");
        assert_eq!(apply_report.status, ScopedRepairStatus::Ok);
        assert!(!apply_report.widened_scope);
        assert!(!apply_report.implicit_unscoped_retry);
        assert_eq!(apply_report.summary.deleted_dangling_recipients, 1);
        assert_eq!(apply_report.summary.preserved_missing_agent_recipients, 1);
        assert_eq!(apply_report.summary.deleted_dangling_deliveries, 1);
        assert_eq!(apply_report.summary.deleted_dangling_receipts, 1);
        assert_eq!(apply_report.summary.rebuilt_inbox_stats_agents, 1);
        assert_eq!(apply_report.summary.repaired_fts_messages, 1);
        let backup = PathBuf::from(apply_report.backup_path.as_ref().expect("backup path"));
        assert!(backup.is_file(), "pre-repair backup must exist");
        // Verify pre-repair backup preserved alpha's pre-repair row.
        assert_eq!(
            query_i64(
                &backup,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901 AND agent_id = 2"
            ),
            1,
            "backup must preserve pre-repair state"
        );

        // Alpha is repaired:
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
            ),
            0
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 10 AND agent_id = 88801"
            ),
            1,
            "missing-agent recipient in alpha preserved without --prune-orphan-recipients"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM project_mailbox_deliveries WHERE message_id = 99911"
            ),
            0
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM project_mailbox_receipts WHERE message_id = 99911"
            ),
            0
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT total_count FROM inbox_stats WHERE agent_id = 2"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM fts_messages WHERE message_id = 10 AND subject = 'Alpha Hello' AND body = 'Alpha Body'"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM file_reservations WHERE id = 100 AND project_id = 1 AND released_ts IS NULL"
            ),
            1,
            "alpha lease preserved"
        );

        // Beta's messages, leases, damaged rows, inbox_stats, FTS, recovery outbox, and archive bytes are 100% UNCHANGED:
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM messages WHERE id = 20 AND project_id = 2 AND subject = 'Beta Hello'"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM file_reservations WHERE id = 200 AND project_id = 2 AND path_pattern = 'src/beta/**' AND revision = 3 AND released_ts IS NULL"
            ),
            1,
            "beta lease must be untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902 AND agent_id = 4"
            ),
            1,
            "beta dangling recipient must be untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 20 AND agent_id = 88802"
            ),
            1,
            "beta missing-agent recipient must be untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM project_mailbox_deliveries WHERE message_id = 99912 AND project_id = 2"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM project_mailbox_receipts WHERE message_id = 99912 AND agent_id = 4"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT total_count FROM inbox_stats WHERE agent_id = 4"
            ),
            555,
            "beta inbox_stats must remain untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM fts_messages WHERE message_id = 20"
            ),
            0,
            "beta FTS must remain untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99999 AND agent_id = 88899"
            ),
            1,
            "unattributable orphan recipient must remain untouched"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM recovery_receipt_outbox WHERE message_id = 20 AND agent_id = 4"
            ),
            1,
            "recovery outbox data must be preserved"
        );
        assert_eq!(
            snapshot_tree_bytes(&fx.alpha_archive),
            alpha_archive_before,
            "alpha archive bytes must remain unchanged"
        );
        assert_eq!(
            snapshot_tree_bytes(&fx.beta_archive),
            beta_archive_before,
            "beta archive bytes must remain unchanged"
        );

        // 3. Opt-in `--prune-orphan-recipients` on alpha prunes ONLY alpha's missing-agent row.
        let (prune_res, prune_report) = run_scoped_json(&fx, "alpha-repo", false, true, true);
        assert!(prune_res.is_ok(), "scoped prune failed: {prune_report:?}");
        assert_eq!(prune_report.summary.pruned_missing_agent_recipients, 1);
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 10 AND agent_id = 88801"
            ),
            0
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 20 AND agent_id = 88802"
            ),
            1,
            "beta missing-agent recipient must STILL be untouched"
        );

        // 4. Idempotent recheck on alpha.
        let (recheck_res, recheck_report) = run_scoped_json(&fx, "alpha-repo", true, true, true);
        assert!(recheck_res.is_ok(), "recheck failed: {recheck_report:?}");
        assert_eq!(recheck_report.actions_planned, 0);
        assert_eq!(recheck_report.actions_applied, 0);
        assert_eq!(snapshot_tree_bytes(&fx.beta_archive), beta_archive_before);
    }

    #[test]
    fn gh432_snapshot_mutation_after_plan_conflicts_and_never_widens() {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fx = seed_two_project_damaged_fixture();

        // Subcase A: Mutate selected project snapshot between planning and apply.
        let db_for_hook = fx.db_path.clone();
        set_scoped_repair_test_fault(Some(ScopedRepairTestFault::AfterPlanBeforeApply(Box::new(
            move || {
                let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(
                    db_for_hook.display().to_string(),
                )
                .expect("open db in hook");
                conn.execute_raw(
                    "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) \
                     VALUES (11, 1, 1, 'ALPHA-T2', 'Concurrent Alpha Write', 'Must survive conflict', 'normal', 0, 1500, '[]');",
                )
                .expect("mutate selected project snapshot");
            },
        ))));
        let (res, conflict_report) = run_scoped_json(&fx, "alpha-repo", false, true, false);
        set_scoped_repair_test_fault(None);

        assert!(
            matches!(res, Err(CliError::ExitCode(4))),
            "expected conflict exit code 4, got {res:?} ({conflict_report:?})"
        );
        assert_eq!(conflict_report.status, ScopedRepairStatus::Conflict);
        assert!(!conflict_report.widened_scope);
        assert!(!conflict_report.implicit_unscoped_retry);
        assert_eq!(conflict_report.actions_applied, 0);
        assert_eq!(
            conflict_report.limits[0].kind,
            ScopedRepairLimitKind::SnapshotConflict
        );
        // Original alpha damage was NOT mutated and concurrent write survived.
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM messages WHERE id = 11 AND project_id = 1"
            ),
            1
        );

        // Subcase B: Rotate store generation (`db_identity.generation_id`) after planning.
        let planned = match plan_project_scoped_repair(
            &fx.db_path,
            &fx.storage_root,
            "alpha-repo",
            false,
            false,
        )
        .expect("plan")
        {
            ScopedPlanOutcome::Ready(ready) => ready,
            ScopedPlanOutcome::Refused(r) => panic!("unexpected refusal: {r:?}"),
        };
        {
            let conn =
                mcp_agent_mail_db::CanonicalDbConn::open_file(fx.db_path.display().to_string())
                    .expect("open db for generation rotation");
            conn.execute_raw(
                "UPDATE db_identity SET generation_id = 'gen-gh432-rotated' WHERE singleton = 0",
            )
            .expect("rotate generation");
        }
        let gen_conflict = apply_project_scoped_repair_plan(
            &fx.db_url,
            &fx.db_path,
            &fx.storage_root,
            &fx.backup_dir,
            &planned,
        )
        .expect("apply returns conflict report");
        assert_eq!(gen_conflict.status, ScopedRepairStatus::Conflict);
        assert_eq!(gen_conflict.exit_code, 4);
        assert_eq!(
            gen_conflict.limits[0].kind,
            ScopedRepairLimitKind::SnapshotConflict
        );
        assert_eq!(gen_conflict.actions_applied, 0);

        // Subcase C: Fresh re-plan + apply against rotated generation succeeds cleanly.
        let (ok_res, ok_report) = run_scoped_json(&fx, "alpha-repo", false, true, false);
        assert!(ok_res.is_ok(), "fresh apply should succeed: {ok_report:?}");
        assert_eq!(
            ok_report
                .observed_generation
                .as_ref()
                .unwrap()
                .db_generation_id
                .as_deref(),
            Some("gen-gh432-rotated")
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM messages WHERE id = 11 AND project_id = 1"
            ),
            1,
            "concurrent write preserved after fresh re-plan"
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
            ),
            1,
            "beta untouched"
        );
    }

    #[test]
    fn gh432_interrupted_publication_before_and_after_commit_recovers_idempotently() {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Subcase A: Interrupted BEFORE SQLite commit.
        {
            let fx = seed_two_project_damaged_fixture();
            set_scoped_repair_test_fault(Some(ScopedRepairTestFault::InterruptBeforeCommit));
            let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            set_scoped_repair_test_fault(None);

            assert!(matches!(res, Err(CliError::ExitCode(1))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Recoverable);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::InterruptedPublication
            );
            assert_eq!(rep.limits[0].code, "interrupted_publication_before_commit");
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
            assert_eq!(rep.actions_applied, 0);
            assert!(rep.backup_path.is_some());
            assert!(rep.journal_path.is_some());
            // Transaction rolled back cleanly.
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                1
            );

            // Restart recheck (dry-run) classifies the uncommitted journal cleanly without mutating.
            let (dry_res, dry_rep) = run_scoped_json(&fx, "alpha-repo", true, true, false);
            assert!(dry_res.is_ok(), "{dry_rep:?}");
            assert_eq!(
                dry_rep.prior_interrupted_journal.as_ref().unwrap().status,
                PriorJournalStatus::UncommittedRecoverable
            );
            assert!(dry_rep.actions_planned > 0);

            // Resume apply succeeds and marks journal published.
            let (resume_res, resume_rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(resume_res.is_ok(), "{resume_rep:?}");
            assert_eq!(resume_rep.status, ScopedRepairStatus::Ok);
            assert!(resume_rep.reconciled_interrupted_publication);
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                0
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
                ),
                1,
                "beta untouched"
            );

            // Post-restart idempotent recheck is clean.
            let (idemp_res, idemp_rep) = run_scoped_json(&fx, "alpha-repo", true, true, false);
            assert!(idemp_res.is_ok(), "{idemp_rep:?}");
            assert!(idemp_rep.prior_interrupted_journal.is_none());
            assert_eq!(idemp_rep.actions_planned, 0);
        }

        // Subcase B: Interrupted AFTER SQLite commit, BEFORE journal receipt finalization.
        {
            let fx = seed_two_project_damaged_fixture();
            set_scoped_repair_test_fault(Some(
                ScopedRepairTestFault::InterruptAfterCommitBeforeReceipt,
            ));
            let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            set_scoped_repair_test_fault(None);

            assert!(matches!(res, Err(CliError::ExitCode(1))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Recoverable);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::InterruptedPublication
            );
            assert_eq!(
                rep.limits[0].code,
                "interrupted_publication_after_commit_before_receipt"
            );
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
            // SQLite commit already took effect for alpha, while beta is untouched.
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                0
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
                ),
                1
            );

            // Restart recheck (dry-run) proves exact post-commit match and zero remaining mutations.
            let (dry_res, dry_rep) = run_scoped_json(&fx, "alpha-repo", true, true, false);
            assert!(dry_res.is_ok(), "{dry_rep:?}");
            assert_eq!(
                dry_rep.prior_interrupted_journal.as_ref().unwrap().status,
                PriorJournalStatus::CommittedPendingReceipt
            );
            assert_eq!(dry_rep.actions_planned, 0);
            assert!(dry_rep.already_repaired);

            // Restart apply reconciles the receipt with zero duplicate mutations or backups.
            let backups_before = std::fs::read_dir(&fx.backup_dir)
                .expect("read backups")
                .count();
            let (rec_res, rec_rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(rec_res.is_ok(), "{rec_rep:?}");
            assert_eq!(rec_rep.status, ScopedRepairStatus::Ok);
            assert!(rec_rep.reconciled_interrupted_publication);
            assert!(rec_rep.already_repaired);
            assert_eq!(rec_rep.actions_applied, 0);
            let backups_after = std::fs::read_dir(&fx.backup_dir)
                .expect("read backups")
                .count();
            assert_eq!(
                backups_before, backups_after,
                "post-commit reconciliation must not create duplicate backups"
            );

            // Second recheck after restart is completely clean & idempotent.
            let (idemp_res, idemp_rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(idemp_res.is_ok(), "{idemp_rep:?}");
            assert!(idemp_rep.prior_interrupted_journal.is_none());
            assert!(!idemp_rep.reconciled_interrupted_publication);
            assert!(idemp_rep.already_repaired);
            assert_eq!(idemp_rep.actions_applied, 0);
        }
    }

    #[test]
    fn gh432_aliases_unknown_ambiguous_denied_authority_and_global_lock_limits() {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fx = seed_two_project_damaged_fixture();

        // 1. Aliases: symlink path, dot/trailing-slash path, case-insensitive slug, project: prefix, normalized slug.
        #[cfg(unix)]
        {
            let symlink_alias = fx._tmp.path().join("alpha-symlink-alias");
            std::os::unix::fs::symlink(&fx.alpha_dir, &symlink_alias)
                .expect("create symlink alias");
            let (res, rep) =
                run_scoped_json(&fx, &symlink_alias.display().to_string(), true, true, false);
            assert!(res.is_ok(), "symlink alias should resolve: {rep:?}");
            let proj = rep.project.as_ref().expect("resolved project");
            assert_eq!(proj.project_id, 1);
            assert_eq!(proj.slug, "alpha-repo");
            assert_eq!(proj.resolved_via, "canonical_path_alias");
        }

        let dotted_path = format!("{}/./alpha-repo/", fx.alpha_dir.parent().unwrap().display());
        for (selector, expected_via) in [
            (dotted_path.as_str(), "canonical_path_alias"),
            ("ALPHA-REPO", "case_insensitive_slug_alias"),
            ("project:alpha-repo", "project_prefix_alias"),
            ("Alpha Repo", "normalized_slug_alias"),
        ] {
            let (res, rep) = run_scoped_json(&fx, selector, true, true, false);
            assert!(res.is_ok(), "alias {selector:?} should resolve: {rep:?}");
            let proj = rep.project.as_ref().expect("resolved project");
            assert_eq!(proj.project_id, 1, "selector={selector}");
            assert_eq!(proj.slug, "alpha-repo", "selector={selector}");
            assert_eq!(proj.resolved_via, expected_via, "selector={selector}");
        }

        // 2. Empty/whitespace & unknown selectors fail closed without widening.
        for (bad_selector, expected_kind) in [
            ("", ScopedRepairLimitKind::EmptyProjectSelector),
            (" \t ", ScopedRepairLimitKind::EmptyProjectSelector),
            (
                "no-such-project",
                ScopedRepairLimitKind::UnknownProjectSelector,
            ),
            (
                "/nonexistent/project/path",
                ScopedRepairLimitKind::UnknownProjectSelector,
            ),
        ] {
            let (res, rep) = run_scoped_json(&fx, bad_selector, false, true, false);
            assert!(
                matches!(res, Err(CliError::ExitCode(2))),
                "selector={bad_selector:?} got {res:?}"
            );
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
            assert_eq!(rep.limits[0].kind, expected_kind);
        }
        // Neither alpha nor beta was modified.
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
            ),
            1
        );

        // 3. Denied authority: (a) non-interactive confirmation required (yes=false).
        if !crate::output::is_stdin_tty() {
            let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, false, false);
            assert!(matches!(res, Err(CliError::ExitCode(3))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(rep.limits[0].kind, ScopedRepairLimitKind::DeniedAuthority);
            assert_eq!(
                rep.limits[0].authority_reason.as_deref(),
                Some("confirmation_required")
            );
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
        }

        // 3. Denied authority: (b) read-only DB file permissions (0o444).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let orig_mode = std::fs::metadata(&fx.db_path)
                .expect("stat db")
                .permissions()
                .mode();
            std::fs::set_permissions(&fx.db_path, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
            let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            std::fs::set_permissions(&fx.db_path, std::fs::Permissions::from_mode(orig_mode))
                .expect("restore db permissions");
            assert!(matches!(res, Err(CliError::ExitCode(3))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(rep.limits[0].kind, ScopedRepairLimitKind::DeniedAuthority);
            assert_eq!(
                rep.limits[0].authority_reason.as_deref(),
                Some("write_permission_denied")
            );
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
        }

        // 4. Operation needing a global lock: (a) contended global storage-root activity lock.
        {
            let _held_lock = mcp_agent_mail_server::acquire_mailbox_activity_lock_for_storage_root(
                &fx.storage_root,
                mcp_agent_mail_server::MailboxActivityLockMode::Exclusive,
            )
            .expect("acquire competing global activity lock");
            let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(matches!(res, Err(CliError::ExitCode(3))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::GlobalLockRequired
            );
            assert!(rep.limits[0].requires_global_lock);
            assert_eq!(rep.limits[0].lock_contended, Some(true));
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
        }

        // 4. Operation needing a global lock: (b) truncated shared WAL sidecar (global invariant).
        {
            let wal_fx = seed_two_project_damaged_fixture();
            mcp_agent_mail_db::pool::wal_checkpoint_truncate_path(&wal_fx.db_path)
                .expect("checkpoint before truncating wal");
            let wal_path = crate::sqlite_sidecar_path(&wal_fx.db_path, "-wal");
            std::fs::write(
                &wal_path,
                vec![0_u8; mcp_agent_mail_db::pool::SQLITE_WAL_HEADER_BYTES as usize],
            )
            .expect("write truncated wal");
            let (res, rep) = run_scoped_json(&wal_fx, "alpha-repo", false, true, false);
            assert!(matches!(res, Err(CliError::ExitCode(4))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::GlobalLockRequired
            );
            assert!(rep.limits[0].requires_global_lock);
            assert!(rep.limits[0].requires_unscoped_repair);
            assert_eq!(
                rep.limits[0].global_operation.as_deref(),
                Some("sqlite_wal_sidecar_quarantine")
            );
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
            assert!(
                wal_path.exists(),
                "scoped repair must NOT quarantine shared WAL sidecar"
            );
        }

        // 4. Operation needing a global lock: (c) physically corrupt store (global invariant, never reconstructs).
        {
            let corrupt_fx = seed_two_project_damaged_fixture();
            std::fs::write(&corrupt_fx.db_path, b"CORRUPT SQLITE HEADER BYTES")
                .expect("corrupt db");
            let (res, rep) = run_scoped_json(&corrupt_fx, "alpha-repo", false, true, false);
            assert!(matches!(res, Err(CliError::ExitCode(4))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::GlobalLockRequired
            );
            assert!(rep.limits[0].requires_global_lock);
            assert!(rep.limits[0].requires_unscoped_repair);
            assert_eq!(
                rep.limits[0].global_operation.as_deref(),
                Some("sqlite_store_integrity")
            );
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
            assert_eq!(
                std::fs::read(&corrupt_fx.db_path).expect("re-read corrupt db"),
                b"CORRUPT SQLITE HEADER BYTES",
                "scoped repair must NOT auto-fallback to archive reconstruction"
            );
        }

        // 5. Ambiguous alias fails closed with candidate list and zero mutations.
        {
            let ambig_fx = seed_two_project_damaged_fixture();
            let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(
                ambig_fx.db_path.display().to_string(),
            )
            .expect("open ambig db");
            // Second row with case-colliding slug (`Alpha-Repo` vs `alpha-repo`).
            conn.execute_sync(
                "INSERT INTO projects (id, slug, human_key, created_at) VALUES (3, 'Alpha-Repo', ?, 300)",
                &[Value::Text(ambig_fx.alpha_dir.display().to_string())],
            )
            .expect("insert case-colliding slug");
            drop(conn);

            let (res, rep) = run_scoped_json(&ambig_fx, "ALPHA-REPO", false, true, false);
            assert!(matches!(res, Err(CliError::ExitCode(2))), "got {res:?}");
            assert_eq!(rep.status, ScopedRepairStatus::Refused);
            assert_eq!(
                rep.limits[0].kind,
                ScopedRepairLimitKind::AmbiguousProjectSelector
            );
            assert_eq!(rep.limits[0].candidate_projects.len(), 2);
            assert!(!rep.widened_scope);
            assert!(!rep.implicit_unscoped_retry);
        }

        // 6. Applying via canonical symlink alias repairs ONLY alpha and leaves beta untouched.
        #[cfg(unix)]
        {
            let symlink_alias = fx._tmp.path().join("alpha-apply-link");
            std::os::unix::fs::symlink(&fx.alpha_dir, &symlink_alias)
                .expect("create apply symlink alias");
            let beta_archive_before = snapshot_tree_bytes(&fx.beta_archive);
            let (res, rep) = run_scoped_json(
                &fx,
                &symlink_alias.display().to_string(),
                false,
                true,
                false,
            );
            assert!(res.is_ok(), "apply via alias should succeed: {rep:?}");
            assert_eq!(rep.project.as_ref().unwrap().slug, "alpha-repo");
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                0
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
                ),
                1,
                "beta untouched when repairing alpha via alias"
            );
            assert_eq!(snapshot_tree_bytes(&fx.beta_archive), beta_archive_before);
        }
    }

    #[test]
    fn gh432_write_guard_triggers_prove_zero_attempted_writes_to_project_beta_and_mis_scoped_plan_fails()
     {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fx = seed_two_project_damaged_fixture();

        // Install SQLite BEFORE triggers that abort the transaction if ANY SQL statement
        // even ATTEMPTS to update or delete any row owned by project beta (project_id = 2,
        // agents 3/4, messages 20, leases 200, dangling rows 99902/99912/88802).
        {
            let conn =
                mcp_agent_mail_db::CanonicalDbConn::open_file(fx.db_path.display().to_string())
                    .expect("open db to install beta write-guard triggers");
            conn.execute_raw(
                "CREATE TRIGGER guard_beta_messages_upd BEFORE UPDATE ON messages \
                 WHEN OLD.project_id = 2 BEGIN SELECT RAISE(ABORT, 'accidental write to project B messages'); END; \
                 CREATE TRIGGER guard_beta_messages_del BEFORE DELETE ON messages \
                 WHEN OLD.project_id = 2 BEGIN SELECT RAISE(ABORT, 'accidental delete on project B messages'); END; \
                 CREATE TRIGGER guard_beta_leases_upd BEFORE UPDATE ON file_reservations \
                 WHEN OLD.project_id = 2 BEGIN SELECT RAISE(ABORT, 'accidental write to project B leases'); END; \
                 CREATE TRIGGER guard_beta_leases_del BEFORE DELETE ON file_reservations \
                 WHEN OLD.project_id = 2 BEGIN SELECT RAISE(ABORT, 'accidental delete on project B leases'); END; \
                 CREATE TRIGGER guard_beta_recipients_del BEFORE DELETE ON message_recipients \
                 WHEN OLD.agent_id IN (3, 4) OR OLD.message_id = 20 \
                 BEGIN SELECT RAISE(ABORT, 'accidental delete on project B recipients'); END; \
                 CREATE TRIGGER guard_beta_deliveries_del BEFORE DELETE ON project_mailbox_deliveries \
                 WHEN OLD.project_id = 2 BEGIN SELECT RAISE(ABORT, 'accidental delete on project B deliveries'); END; \
                 CREATE TRIGGER guard_beta_receipts_del BEFORE DELETE ON project_mailbox_receipts \
                 WHEN OLD.agent_id IN (3, 4) BEGIN SELECT RAISE(ABORT, 'accidental delete on project B receipts'); END; \
                 CREATE TRIGGER guard_beta_stats_del BEFORE DELETE ON inbox_stats \
                 WHEN OLD.agent_id IN (3, 4) BEGIN SELECT RAISE(ABORT, 'accidental delete on project B inbox_stats'); END;",
            )
            .expect("install beta write-guard triggers");
        }

        // 1. Positive proof: repairing alpha succeeds with zero attempted writes to beta!
        let (res, rep) = run_scoped_json(&fx, "alpha-repo", false, true, true);
        assert!(
            res.is_ok(),
            "alpha repair tripped beta write-guard trigger: {res:?} {rep:?}"
        );
        assert_eq!(rep.status, ScopedRepairStatus::Ok);
        assert_eq!(rep.summary.deleted_dangling_recipients, 1);
        assert_eq!(rep.summary.pruned_missing_agent_recipients, 1);

        // 2. Negative control: a deliberately mis-scoped plan targeting project beta's
        // dangling recipient inside an alpha plan MUST fail closed without touching beta.
        let fx_bad = seed_two_project_damaged_fixture();
        let mut forged = match plan_project_scoped_repair(
            &fx_bad.db_path,
            &fx_bad.storage_root,
            "alpha-repo",
            false,
            false,
        )
        .expect("plan")
        {
            ScopedPlanOutcome::Ready(ready) => ready,
            ScopedPlanOutcome::Refused(r) => panic!("unexpected refusal: {r:?}"),
        };
        let beta_rowid = query_i64(
            &fx_bad.db_path,
            "SELECT rowid FROM message_recipients WHERE message_id = 99902 AND agent_id = 4",
        );
        forged.plan.dangling_recipients.push(ScopedRecipientTarget {
            rowid: beta_rowid,
            message_id: 99902,
            agent_id: 4,
        });
        let err = apply_project_scoped_repair_plan(
            &fx_bad.db_url,
            &fx_bad.db_path,
            &fx_bad.storage_root,
            &fx_bad.backup_dir,
            &forged,
        )
        .expect_err("deliberately mis-scoped plan must fail closed");
        assert!(
            err.to_string().contains("mis-scoped"),
            "expected explicit mis-scoped error, got: {err}"
        );
        // Entire transaction rolled back: neither alpha nor beta changed!
        assert_eq!(
            query_i64(
                &fx_bad.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
            ),
            1
        );
        assert_eq!(
            query_i64(
                &fx_bad.db_path,
                "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99902"
            ),
            1
        );
    }

    #[test]
    fn gh432_scoped_undo_verifies_hashes_and_refuses_later_user_edits() {
        let _guard = crate::stdio_capture_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Subcase A: Clean undo restores exact pre-repair hash for alpha while leaving beta untouched.
        {
            let fx = seed_two_project_damaged_fixture();
            let (apply_res, apply_rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(apply_res.is_ok(), "{apply_rep:?}");
            let journal_path = PathBuf::from(apply_rep.journal_path.as_ref().expect("journal"));
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                0
            );

            let undo_rep = undo_project_scoped_repair(
                &fx.db_url,
                &fx.db_path,
                &fx.storage_root,
                &journal_path,
            )
            .expect("scoped undo should succeed when no post-repair edit occurred");
            assert_eq!(undo_rep.status, ScopedRepairStatus::Ok);
            assert_eq!(undo_rep.post_generation, apply_rep.observed_generation);
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                1,
                "alpha pre-repair state restored"
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT total_count FROM inbox_stats WHERE agent_id = 2"
                ),
                999,
                "alpha pre-repair inbox_stats restored"
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT total_count FROM inbox_stats WHERE agent_id = 4"
                ),
                555,
                "beta untouched by alpha undo"
            );
        }

        // Subcase B: A user edits alpha after repair -> undo MUST refuse with SnapshotConflict
        // rather than overwriting the later edit!
        {
            let fx = seed_two_project_damaged_fixture();
            let (apply_res, apply_rep) = run_scoped_json(&fx, "alpha-repo", false, true, false);
            assert!(apply_res.is_ok(), "{apply_rep:?}");
            let journal_path = PathBuf::from(apply_rep.journal_path.as_ref().expect("journal"));

            // User creates a new message in alpha after repair.
            {
                let conn =
                    mcp_agent_mail_db::CanonicalDbConn::open_file(fx.db_path.display().to_string())
                        .expect("open db for user edit");
                conn.execute_raw(
                    "INSERT INTO messages (id, project_id, sender_id, thread_id, subject, body_md, importance, ack_required, created_ts, attachments) \
                     VALUES (12, 1, 1, 'ALPHA-POST', 'Post-repair user edit', 'Do not overwrite', 'normal', 0, 5000, '[]');",
                )
                .expect("insert post-repair user edit");
            }

            let undo_rep = undo_project_scoped_repair(
                &fx.db_url,
                &fx.db_path,
                &fx.storage_root,
                &journal_path,
            )
            .expect("undo returns explicit conflict report");
            assert_eq!(undo_rep.status, ScopedRepairStatus::Conflict);
            assert_eq!(undo_rep.exit_code, 4);
            assert_eq!(
                undo_rep.limits[0].kind,
                ScopedRepairLimitKind::SnapshotConflict
            );
            assert_eq!(undo_rep.limits[0].code, "undo_refused_post_repair_edit");
            assert!(!undo_rep.widened_scope);
            assert!(!undo_rep.implicit_unscoped_retry);
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM messages WHERE id = 12 AND project_id = 1"
                ),
                1,
                "later user edit must NOT be overwritten"
            );
            assert_eq!(
                query_i64(
                    &fx.db_path,
                    "SELECT COUNT(*) FROM message_recipients WHERE message_id = 99901"
                ),
                0,
                "repaired state stays intact on undo conflict"
            );
        }
    }
}
