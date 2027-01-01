//! Core types, configuration, and models for MCP Agent Mail
//!
//! This crate provides:
//! - Configuration management (`Config`, environment parsing)
//! - Data models (`Agent`, `Message`, `Project`, etc.)
//! - Agent name validation and generation
//! - Common error types

#![forbid(unsafe_code)]

pub mod agent_detect;
pub mod agent_health;
pub mod am_version;
pub mod atc_adaptation;
pub mod atc_admissibility;
pub mod atc_assumptions;
pub mod atc_attribution;
pub mod atc_baseline;
pub mod atc_composition;
pub mod atc_contamination;
pub mod atc_effect_semantics;
pub mod atc_fairness;
pub mod atc_invariants;
pub mod atc_labeling;
pub mod atc_open_index;
pub mod atc_participation;
pub mod atc_policy_certificates;
pub mod atc_regime;
pub mod atc_retention;
pub mod atc_risk_budgets;
pub mod atc_shrinkage;
pub mod atc_transparency;
pub mod atc_user_surfaces;
pub mod atc_voi_control;
pub mod backpressure;
pub mod bocpd;
pub mod config;
pub mod conformal;
pub mod diagnostics;
pub mod disk;
pub mod ephemeral;
pub mod error;
pub mod evidence_ledger;
pub mod experience;
pub mod flags;
pub mod flake_triage;
pub mod git_binary;
pub mod git_cmd;
pub mod git_lock;
pub mod host_health;
pub mod identity;
pub mod intern;
pub mod journal_io;
pub mod kpi;
pub mod lock_order;
pub mod mailbox_durability;
pub mod mcp_config;
pub mod memory;
pub mod metrics;
pub mod models;
pub mod pane_identity;
pub mod pattern_overlap;
pub mod reservation_artifact;
pub mod search_types;
pub mod setup;
pub mod slo;
pub mod test_harness;
pub mod timestamps;
pub mod toon;
pub mod worker_stack;

#[cfg(test)]
pub mod proptest_generators;

// Re-export key types for convenience
pub use agent_detect::{
    AgentDetectError, AgentDetectOptions, AgentDetectRootOverride, InstalledAgentDetectionEntry,
    InstalledAgentDetectionReport, InstalledAgentDetectionSummary, detect_installed_agents,
};
pub use agent_health::{
    AgentHealthGrade, AgentHealthInputs, AgentHealthMetric, AgentHealthMetricKind,
    AgentHealthScorecard, compute_agent_health,
};
pub use atc_fairness::{
    ACCEPTABLE_ASYMMETRY_RULES, AGENT_STARVATION_WINDOW_MICROS, COHORT_STARVATION_WINDOW_MICROS,
    DEFAULT_REGIME_DISCOUNT_BP, FairnessAssessment, FairnessBudget, FairnessDisposition,
    FairnessEvent, FairnessEventKind, FairnessMetric, FairnessScope, FairnessSnapshot,
    FairnessTarget, FairnessViolationCode, ImpactedTarget, PROJECT_STARVATION_WINDOW_MICROS,
    StarvedTarget, TradeoffWinner, UtilityTradeoff,
};
pub use atc_retention::{
    ARCHIVE_DISCOVERABILITY_MIN_DAYS, ATC_RETENTION_RULES, ArchiveRetention, ArchiveTrigger,
    ArtifactRetentionRule, CompactionStrategy, ComparabilityAnchor,
    EVIDENCE_LEDGER_DROP_AFTER_DAYS, EVIDENCE_LEDGER_HOT_DAYS, FORENSIC_TRACE_DISCOVERABILITY_DAYS,
    GIT_ARCHIVE_DEFAULT_ARTIFACTS, GIT_ARCHIVE_DENYLIST, GIT_ARCHIVE_EXPLICIT_EXCLUSIONS,
    GIT_ARCHIVE_PROMOTION_ONLY_ARTIFACTS, LearningArtifactKind, OPEN_EXPERIENCE_STALE_AFTER_DAYS,
    OPEN_EXPERIENCE_TERMINALIZE_AFTER_DAYS, OPERATOR_LIFECYCLE_RULES, PERIODIC_AUDIT_CADENCE_DAYS,
    POLICY_SNAPSHOT_HOT_DAYS, REPLAY_DISCOVERABILITY_REQUIREMENTS,
    RESOLVED_EXPERIENCE_DROP_AFTER_DAYS, RESOLVED_EXPERIENCE_FULL_FIDELITY_DAYS, ROLLUP_LIVE_DAYS,
    STALE_REGIME_AFTER_DAYS, StoragePlane, retention_rule,
};
pub use atc_user_surfaces::{
    ATC_CANARY_REPORT_DIR_ENV, ATC_CANARY_REPORT_DIR_NAME, ATC_CANARY_REPORT_FILE_NAME,
    ATC_CANARY_REPORT_PATH_ENV, AtcCanaryReportSummary, load_atc_canary_report_path,
    load_latest_atc_canary_report,
};
pub use backpressure::{
    CapacityAction, CapacityGovernorDecision, HealthLevel, HealthSignals, cached_health_level,
    capacity_governor_decision, capacity_governor_decision_from_parts,
    compute_capacity_governor_decision, compute_health_level, compute_health_level_with_signals,
    is_shedable_tool, level_transitions, refresh_health_level, set_shedding_enabled,
    shedding_enabled, should_shed_tool,
};
pub use config::{
    AppEnvironment, AtcExecutorMode, AtcWriteMode, Config, InterfaceMode, ProjectIdentityMode,
    RateLimitBackend, canonical_config_env_path, compute_ephemeral_storage_root,
};
pub use diagnostics::{
    ArchiveScanDedupeRule, ArchiveScanDiagnostic, ArchiveScanScope, ArchiveScanSeverityBucket,
    ArchiveScanSummary, ArchiveScanSummaryBucket, ArchiveScanSummaryFinding, ArtifactPointer,
    ArtifactStatus, CappedWarning, DEFAULT_WARNING_CAP_PER_CATEGORY, DiagnosticFindingCounts,
    DiagnosticPayload, DiagnosticPayloadSchema, DiagnosticReport, HealthInfo,
    MAX_TAIL_LATENCY_PHASES, Recommendation, SystemInfo, TAIL_LATENCY_PHASE_LEDGER_SCHEMA,
    TailLatencyPhase, TailLatencyPhaseLedger, TailLatencyPhaseRecorder, WarningCategoryOverflow,
    WarningFloodGate, WarningFloodSummary, append_tail_latency_evidence_if_configured,
    duration_to_micros, init_process_start,
};
pub use ephemeral::{
    EphemeralClass, EphemeralMode, EphemeralSignals, EphemeralTier, classify_ephemeral,
    path_has_ephemeral_root, resolve_ephemeral_class, std_env_lookup,
};
pub use error::{Error as MailError, Result as MailResult};
pub use evidence_ledger::{
    EVIDENCE_LEDGER_PATH_ENV, EvidenceLedger, EvidenceLedgerEntry,
    append_evidence_entry_if_configured, append_evidence_entry_to_path, evidence_ledger,
};
pub use experience::{
    EffectKind, ExperienceBuilder, ExperienceOutcome, ExperienceRow, ExperienceState,
    ExperienceSubsystem, FEATURE_SCHEMA_VERSION, FEATURE_VERSION, FeatureExtension, FeatureVector,
    NonExecutionReason, ResolutionKind, contains_secret, infer_feature_schema_version, loss_to_bp,
    migrate_feature_payload, prob_to_bp, saturating_u8, saturating_u16, validate_transition,
};
pub use git_binary::{
    GitBinaryError, GitVersion, KnownBadEntry, KnownBadMatcher, KnownBadSeverity,
    ResolvedGitBinary, known_bad_git_versions, match_known_bad, resolve_git_binary,
    resolve_git_binary_with_env, resolved_git_binary_path,
};
pub use git_cmd::{DEFAULT_GIT_EXEC_TIMEOUT_SECS, GitCmd, GitRunOutcome};
pub use git_lock::{
    DEFAULT_FLOCK_TIMEOUT_SECS, GitRepoLocks, ReentrancyGuard, RepoFlock, admin_dir_for,
    canonicalize_repo, sentinel_path,
};
pub use identity::{
    ProjectIdentity, compute_project_slug, resolve_project_identity, resolve_project_path, slugify,
};
pub use intern::{InternedStr, intern, intern_count, pre_intern, pre_intern_policies};
pub use kpi::{
    AckPressureKpi, AnomalyAlert, AnomalyKind, AnomalySeverity, AnomalyThresholds, ContentionKpi,
    CorrelationPair, ForecastPoint, InsightCard, InsightFeed, KpiReport, KpiSnapshot, KpiWindow,
    LatencyKpi, Sensitivity, ThroughputKpi, TrendDirection, TrendIndicator, TrendReport,
    build_insight_feed, compute_correlations, compute_forecasts, compute_trends, detect_anomalies,
    kpi_gauges, latest_raw as kpi_latest_raw, quick_anomaly_scan, quick_insight_feed,
    quick_trend_report, record_sample as kpi_record_sample, report as kpi_report,
    reset_samples as kpi_reset_samples, sample_count as kpi_sample_count, snapshot as kpi_snapshot,
    trend_report,
};
pub use lock_order::{
    LockContentionEntry, LockLevel, OrderedMutex, OrderedRwLock, lock_contention_reset,
    lock_contention_snapshot,
};
pub use mailbox_durability::{
    MAILBOX_DURABILITY_CONTRACTS, MAILBOX_DURABILITY_INVARIANTS, MAILBOX_DURABILITY_STATES,
    MAILBOX_DURABILITY_TRANSITIONS, MailboxDurabilityContract, MailboxDurabilityInvariant,
    MailboxDurabilityState, MailboxDurabilityTransition, MailboxReadPolicy,
    MailboxRecoveryRequirement, MailboxTransitionAuthority, MailboxWritePolicy,
    mailbox_durability_invariant_by_id, validate_mailbox_durability_transition,
};
pub use mcp_config::{
    McpConfigDetectParams, McpConfigLocation, McpConfigTool, detect_mcp_config_locations,
    detect_mcp_config_locations_default,
};
pub use memory::{MemoryPressure, MemorySample};
pub use metrics::{
    CanaryMetrics, CanaryMetricsSnapshot, CorruptionDetectionSource, CorruptionMetrics,
    CorruptionMetricsSnapshot, Counter, DbMetricsSnapshot, DescriptorFloorGrowth,
    DescriptorFloorTracker, FdMetricsSnapshot, GaugeI64, GaugeU64, GlobalMetricsSnapshot,
    HistogramSnapshot, HttpMetricsSnapshot, Log2Histogram, StorageMetricsSnapshot,
    ToolsMetricsSnapshot, count_open_fds, descriptor_floor_growth, fd_metrics_snapshot,
    global_metrics, read_fd_limits, record_descriptor_sample,
};
pub use models::{
    Agent, AgentLink, ConsistencyMessageRef, ConsistencyReport, FileReservation,
    KNOWN_PROGRAM_NAMES, MODEL_NAME_PATTERNS, Message, MessageRecipient, Product,
    ProductProjectLink, Project, ProjectSiblingSuggestion, VALID_ADJECTIVES, VALID_NOUNS,
    detect_agent_name_mistake, generate_agent_name, is_valid_agent_name, looks_like_model_name,
    looks_like_program_name, looks_like_unix_username,
};
pub use pane_identity::{
    CallTransport, CallTransportError, DEFAULT_TMUX_PROBE_TIMEOUT, LifecycleAuthPolicy,
    PaneBindingLiveness, PaneBindingStatus, PaneIdentityRecord, TMUX_PROBE_TIMEOUT_CODE,
    TMUX_PROBE_TIMEOUT_ENV, TmuxProbeError, TmuxServer, TmuxSocketPathError, binding_liveness,
    binding_liveness_with, canonical_identity_path, cleanup_all_stale_identities,
    cleanup_stale_identities, get_composite_tmux_pane_id, identity_source_category,
    is_agent_pane_command, list_identities, list_identities_with_paths,
    lookup_identity_with_binding, read_identity_record, resolve_identity,
    resolve_identity_current_pane, resolve_identity_with_binding,
    resolve_identity_with_binding_on_server, resolve_identity_with_optional_pane,
    resolve_identity_with_optional_pane_on_server, resolve_identity_with_path, run_command_bounded,
    tmux_env_socket_path_validated, tmux_pane_is_known, validate_tmux_socket_path, write_identity,
    write_identity_current_pane, write_identity_on_server, write_identity_with_optional_pane,
    write_identity_with_optional_pane_on_server,
};
pub use search_types::{
    DateRange, DocChange, DocId, DocKind, Document, ExplainComposerConfig, ExplainReasonCode,
    ExplainReport, ExplainStage, ExplainVerbosity, HighlightRange, HitExplanation,
    ImportanceFilter, ScoreFactor, SearchFilter, SearchHit, SearchMode, SearchQuery, SearchResults,
    StageExplanation, StageScoreInput, compose_explain_report, compose_hit_explanation,
    factor_sort_cmp, missing_stage, redact_hit_explanation, redact_report_for_docs,
};
pub use slo::{OpClass, PoolHealth};
pub use test_harness::DeterministicClock;
pub use timestamps::{
    ClockSkewMetrics, clock_skew_metrics, clock_skew_reset, iso_to_micros, micros_to_iso,
    micros_to_naive, naive_to_micros, now_micros, now_micros_raw,
};
pub use toon::{
    EncoderError, EncoderSuccess, FormatDecision, ToonEnvelope, ToonMeta, ToonStats,
    apply_resource_format, apply_tool_format, apply_toon_format, looks_like_toon_rust_encoder,
    parse_toon_stats, resolve_encoder, resolve_output_format, run_encoder, validate_encoder,
};
pub use worker_stack::{worker_stack_size, worker_thread};
