//! Configuration management for MCP Agent Mail
//!
//! Configuration is loaded from environment variables, matching the legacy Python
//! implementation's python-decouple pattern.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Ecosystem clients abort a request after this many milliseconds.
///
/// Health latency bounds are deliberately capped at this deadline so a
/// "warning" cannot be configured past the point at which users already
/// time out.
pub const ECOSYSTEM_CLIENT_DEADLINE_MS: u64 = 30_000;

/// Runtime SQLite `busy_timeout` (milliseconds) for request-path DB
/// connections.
///
/// Ordering invariant (br-ovy6e):
///
/// ```text
/// DB_RUNTIME_BUSY_TIMEOUT_MS (15s)
///     < ECOSYSTEM_CLIENT_DEADLINE_MS (30s)
///     < dispatch deadline + busy-work hard grace
///       (server AM_DISPATCH_HARD_GRACE_SECS, default +30s)
/// ```
///
/// A lock-contended query must give up while its dispatch is still attached,
/// so the blocking thread surfaces an attributed error and exits instead of
/// sleeping inside SQLite past the point where the dispatch layer zombifies
/// it. The gap below the client deadline has to hold everything else a write
/// waits for in the same request: its place in this process's writer line and
/// the activity update before it (checked in the DB crate, br-x6ufn).
///
/// Maintenance paths (WAL checkpoint, vacuum, one-shot archive
/// reconstruction) run off the request path and deliberately keep their own,
/// longer timeouts.
pub const DB_RUNTIME_BUSY_TIMEOUT_MS: u64 = 15_000;

// Compile-time guard for the ordering invariant documented above.
const _: () = assert!(
    DB_RUNTIME_BUSY_TIMEOUT_MS < ECOSYSTEM_CLIENT_DEADLINE_MS,
    "runtime SQLite busy_timeout must stay below the ecosystem client deadline \
     so lock-contended queries fail before their dispatch is abandoned (br-ovy6e)"
);

/// ATC experience write mode: controls whether `atc_note_*` calls persist
/// experience rows, log shadow traces, or are entirely suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum AtcWriteMode {
    Off,
    Shadow,
    Live,
}

impl AtcWriteMode {
    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "shadow" => Self::Shadow,
            "live" => Self::Live,
            _ => Self::Off,
        }
    }

    #[must_use]
    pub const fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    #[must_use]
    pub const fn is_shadow(self) -> bool {
        matches!(self, Self::Shadow)
    }

    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }
}

impl std::fmt::Display for AtcWriteMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::Shadow => f.write_str("shadow"),
            Self::Live => f.write_str("live"),
        }
    }
}

/// ATC effect executor mode (`AM_ATC_EXECUTOR_MODE`).
///
/// Controls whether the ATC operator loop turns its decisions into durable
/// side effects (advisory/probe mail, reservation releases). Independent of
/// [`AtcWriteMode`], which only gates the experience ledger.
///
/// - `shadow` (default): observe and decide, but emit no mail and release
///   nothing; effects are counted as `atc.shadow.would_insert` events.
/// - `dry_run`: like shadow, but effects are reported as suppressed
///   dry-run executions in the operator snapshot instead of trace events.
/// - `canary`: send advisories and liveness probes as real messages, but never
///   force-release reservations.
/// - `live`: execute every effect, including reservation releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AtcExecutorMode {
    #[default]
    Shadow,
    DryRun,
    Canary,
    Live,
}

impl AtcExecutorMode {
    /// Environment variable that selects the executor mode.
    pub const ENV_VAR: &str = "AM_ATC_EXECUTOR_MODE";
    /// Accepted spellings, one per mode (aliases `dry-run`/`dryrun` also parse).
    pub const VALUES: &[&str] = &["shadow", "dry_run", "canary", "live"];

    /// Resolve the executor mode from the layered environment
    /// (process env, then user env file, then project `.env`).
    #[must_use]
    pub fn from_env() -> Self {
        full_env_value(Self::ENV_VAR).map_or(Self::Shadow, |value| Self::from_str_lossy(&value))
    }

    /// Parse a mode name. Unknown or empty values fall back to `Shadow`:
    /// ATC observation stays active, but no durable messages or reservation
    /// releases are emitted. Requiring an explicit Live/Canary opt-in prevents
    /// a fresh install with the default write mode Off from turning passive
    /// liveness sampling into an unbounded mailbox-writing workload.
    #[must_use]
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "dry-run" | "dry_run" | "dryrun" => Self::DryRun,
            "canary" => Self::Canary,
            "live" => Self::Live,
            _ => Self::Shadow,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::DryRun => "dry_run",
            Self::Canary => "canary",
            Self::Live => "live",
        }
    }

    /// Whether the operator needs an async runtime to execute real effects.
    #[must_use]
    pub const fn requires_runtime(self) -> bool {
        matches!(self, Self::Canary | Self::Live)
    }

    /// Whether advisory messages are actually sent.
    #[must_use]
    pub const fn executes_advisories(self) -> bool {
        matches!(self, Self::Canary | Self::Live)
    }

    /// Whether liveness probe messages are actually sent.
    #[must_use]
    pub const fn executes_probes(self) -> bool {
        matches!(self, Self::Canary | Self::Live)
    }

    /// Whether file reservations may be force-released.
    #[must_use]
    pub const fn executes_releases(self) -> bool {
        matches!(self, Self::Live)
    }
}

impl std::fmt::Display for AtcExecutorMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default ATC population hydration recency window (`AM_ATC_POPULATION_RECENCY_SECS`): 7 days.
pub const ATC_POPULATION_RECENCY_SECS_DEFAULT: u64 = 7 * 24 * 3600;
/// Default cap on agents materialized per ATC population sync (`AM_ATC_POPULATION_LIMIT`).
pub const ATC_POPULATION_LIMIT_DEFAULT: usize = 4096;
/// Hard ceiling for `AM_ATC_POPULATION_LIMIT`; larger values are clamped.
pub const ATC_POPULATION_LIMIT_MAX: usize = 65_536;

/// Recency window (seconds) for ATC population hydration from the durable DB.
///
/// Agents whose `last_active_ts` is older than this are not seeded into the
/// ATC engine on cold start or periodic sync; they would immediately evaluate
/// as Dead and only generate an O(agents) burst of effects. Negative or
/// unparsable values fall back to the default. `0` hydrates nobody.
#[must_use]
pub fn atc_population_recency_secs() -> u64 {
    full_env_value("AM_ATC_POPULATION_RECENCY_SECS")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(ATC_POPULATION_RECENCY_SECS_DEFAULT)
}

/// Maximum agents materialized by one ATC population sync, clamped to the
/// range `1..=ATC_POPULATION_LIMIT_MAX` (see [`ATC_POPULATION_LIMIT_MAX`]).
/// Zero or unparsable values fall back to the default.
#[must_use]
pub fn atc_population_limit() -> usize {
    full_env_value("AM_ATC_POPULATION_LIMIT")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(ATC_POPULATION_LIMIT_DEFAULT)
        .min(ATC_POPULATION_LIMIT_MAX)
}

/// Optional path to an ATC liveness policy bundle JSON
/// (`AM_ATC_POLICY_BUNDLE_PATH`). Empty/whitespace values are treated as unset,
/// in which case the compiled-in baseline policy is used.
#[must_use]
pub fn atc_policy_bundle_path() -> Option<String> {
    full_env_value("AM_ATC_POLICY_BUNDLE_PATH")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Tool filtering configuration for context reduction.
#[derive(Debug, Clone)]
pub struct ToolFilterSettings {
    pub enabled: bool,
    pub profile: String,
    pub mode: String,
    pub clusters: Vec<String>,
    pub tools: Vec<String>,
}

impl Default for ToolFilterSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            profile: "full".to_string(),
            mode: "include".to_string(),
            clusters: Vec::new(),
            tools: Vec::new(),
        }
    }
}

/// Optional cryptographic proof gate for agent registration.
///
/// # Default posture (disabled)
///
/// When [`enabled`](Self::enabled) is `false` — the default — registration keeps
/// the historical **self-asserted** identity model with *zero* behavior change:
/// `register_agent` / `create_agent_identity` (and every macro that registers)
/// accept a caller-chosen identity without any proof. This preserves fast local
/// trusted multi-agent coordination.
///
/// # Enabled posture (fail-closed)
///
/// When `enabled` is `true`, registration requires a signed proof bundle whose
/// Ed25519 signature verifies against one of the configured [`trusted_keys`]
/// trust anchors AND whose claims bind the requested identity, program, model,
/// project, and capability scope. On a missing, malformed, untrusted, expired,
/// not-yet-valid, replayed, or mismatched proof the registration **fails closed**
/// (no row is written) with a distinct, actionable error.
///
/// [`trusted_keys`]: Self::trusted_keys
#[derive(Debug, Clone)]
pub struct ProofGateConfig {
    /// Master switch. `false` (default) => self-asserted registration (unchanged).
    pub enabled: bool,
    /// Trust-anchor Ed25519 public keys, base64 (standard alphabet), each
    /// decoding to exactly 32 raw bytes. Only proofs signed by one of these
    /// keys are accepted. Empty while `enabled` is `true` means *every*
    /// registration fails closed (no key can ever be trusted) — this is an
    /// intentional safe default, not a bypass.
    pub trusted_keys: Vec<String>,
    /// Maximum allowed proof lifetime in seconds (`expires_at - issued_at`).
    /// Rejects proofs minted with an over-long validity window so a single
    /// leaked proof cannot be replayed indefinitely. Default `300`.
    pub max_lifetime_seconds: u64,
    /// Clock-skew tolerance in seconds applied to `issued_at` / `expires_at`
    /// comparisons against server wall-clock. Default `60`.
    pub clock_skew_seconds: u64,
    /// Track consumed nonces in-process and reject replayed proofs. Default
    /// `true`. The nonce store is per-process (documented as such); it hardens
    /// against replay within a running server's lifetime and complements the
    /// mandatory `expires_at` bound.
    pub require_nonce: bool,
}

impl Default for ProofGateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trusted_keys: Vec::new(),
            max_lifetime_seconds: 300,
            clock_skew_seconds: 60,
            require_nonce: true,
        }
    }
}

/// Main configuration struct for MCP Agent Mail
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    // Interface mode (MCP default, CLI opt-in per ADR-001)
    pub interface_mode: InterfaceMode,

    // Application
    pub app_environment: AppEnvironment,
    /// A rejected user-global env-file or explicit bearer-token-file authority.
    ///
    /// When present, higher-level server entry points must refuse startup. A
    /// missing or rejected bearer token cannot safely degrade to `None`,
    /// because the loopback HTTP control plane intentionally permits a
    /// no-auth local mode when neither bearer nor JWT authentication is
    /// configured.
    pub user_env_authority_error: Option<String>,
    pub worktrees_enabled: bool,
    pub project_identity_mode: ProjectIdentityMode,
    pub project_identity_remote: String,

    // Database
    pub database_url: String,
    pub database_pool_size: Option<usize>,
    pub database_max_overflow: Option<usize>,
    pub database_pool_timeout: Option<u64>,
    /// Preset cache budget profile. Explicit per-budget env vars still win.
    pub cache_profile: CacheProfile,
    /// Total page-cache budget across all pooled connections (KiB).
    ///
    /// The per-connection `cache_size` PRAGMA is set to
    /// `database_cache_budget_kb / max_connections`, clamped to \[2 MiB, 64 MiB\].
    /// Override via `DATABASE_CACHE_BUDGET_KB`. Default: profile-derived
    /// `524_288` (512 MiB).
    pub database_cache_budget_kb: usize,
    /// In-memory read-cache entries per category.
    ///
    /// This bounds each hot lookup cache independently (projects by slug,
    /// projects by human key, agents by name, agents by id, and inbox stats).
    /// Override via `AM_READ_CACHE_ENTRIES_PER_CATEGORY`. Default:
    /// profile-derived `16_384`.
    pub read_cache_entries_per_category: usize,
    /// Run `PRAGMA quick_check` on pool initialization (default: true).
    pub integrity_check_on_startup: bool,
    /// Run periodic integrity checks, automatic backups and database maintenance.
    /// Independent of the boot-time probe (default: true).
    pub integrity_guard_enabled: bool,
    /// Seconds between background quick-check cycles (default: 300, minimum: 1).
    pub integrity_quick_check_interval_seconds: u64,
    /// Hours between periodic full `PRAGMA integrity_check` runs
    /// (default: 1, 0 = disabled).
    ///
    /// Historical note (#94): this used to default to 24h. In practice,
    /// long-running `serve-http` instances can silently accumulate
    /// `message_recipients` index inconsistencies between ticks while the
    /// runtime's own archive-snapshot auto-recovery keeps `/health` green —
    /// so a once-a-day cadence routinely hid real on-disk corruption for
    /// many hours. 1h is short enough that an operator noticing stale
    /// status flips it in under an hour, while still being long enough
    /// that a full scan (which walks every page) stays well under
    /// ambient write throughput.
    pub integrity_check_interval_hours: u64,

    // FrankenSQLite MVCC
    /// Use `BEGIN CONCURRENT` for write transactions (default: **false**).
    ///
    /// Disabled by default due to known MVCC snapshot-drift bug (GH#65):
    /// under sustained write load, `snapshot_high` lags behind `commit_seq`
    /// and all writes fail with `fcw_base_drift`.  Use `BEGIN IMMEDIATE`
    /// (single-writer) unless you have a specific need for concurrent
    /// writers and have tested your workload.
    pub fsqlite_concurrent_mode: bool,
    /// Max retries on MVCC page-level conflict or plain write contention
    /// (default: 16; the single source for the db crate's retry loop).
    pub fsqlite_concurrent_retries: u64,

    // Storage
    pub storage_root: PathBuf,
    pub git_author_name: String,
    pub git_author_email: String,
    pub inline_image_max_bytes: usize,
    pub convert_images: bool,
    pub keep_original_images: bool,
    pub allow_absolute_attachment_paths: bool,
    pub allow_ephemeral_projects_in_default_storage: bool,

    // Ephemeral isolation
    pub ephemeral_mode: crate::ephemeral::EphemeralMode,
    pub ephemeral_root: Option<std::path::PathBuf>,

    // Disk space monitoring
    pub disk_space_monitor_enabled: bool,
    pub disk_space_warning_mb: u64,
    pub disk_space_critical_mb: u64,
    pub disk_space_fatal_mb: u64,
    pub disk_space_check_interval_seconds: u64,

    // Archive git maintenance (background loose-object repack)
    pub archive_maintenance_enabled: bool,
    pub archive_maintenance_interval_secs: u64,

    // Periodic SQLite maintenance (background, off the request hot path; bead K4)
    pub db_maintenance_enabled: bool,
    pub db_checkpoint_interval_secs: u64,
    pub db_analyze_interval_secs: u64,
    // Compacts only the isolated ATC telemetry sidecar. Main-mailbox VACUUM
    // requires an explicit offline `am doctor vacuum --yes` (GH#372).
    pub db_vacuum_interval_secs: u64,
    pub db_journal_size_limit_bytes: u64,

    // Doctor recovery-debris retention (br-mudrv): bound forensic bundles +
    // `.corrupt-*` quarantine siblings that accumulate one-per-recovery-event
    // (a prod box reached ~19 GB). The background sweep only OBSERVES + ALERTS
    // (the forensic manifest forbids automatic deletion); `am doctor reclaim`
    // does the operator-explicit consolidation/reclaim.
    pub doctor_retention_enabled: bool,
    pub doctor_retention_keep_min: u64,
    pub doctor_retention_max_age_secs: u64,
    /// Per recovery-debris category byte ceiling. `0` disables the size rule.
    /// The effective cap self-scales to at least five times the live DB size.
    pub doctor_retention_max_bytes_per_category: u64,
    pub doctor_retention_alert_bytes: u64,
    pub doctor_retention_sweep_interval_secs: u64,
    // br-fx7sx: after a SUCCESSFUL startup self-heal, automatically
    // consolidate the stale recovery debris the failure episode left behind
    // (keeps the `doctor_retention_keep_min` newest per category as
    // forensics; MOVES into doctor/reclaimable/, never deletes).
    pub doctor_auto_reclaim_on_heal: bool,

    // Periodic git health sweep (read-only orphan-ref detection)
    pub health_sweep_enabled: bool,
    pub health_sweep_interval_seconds: u64,
    pub health_sweep_batch: usize,
    /// Tail-latency bound at which the archive commit coalescer makes the
    /// 30-second ecosystem client deadline functionally unsafe.
    pub health_commit_coalescer_p99_degraded_ms: u64,

    // Boot-time archive git integrity check
    pub boot_check_mode: String,
    pub boot_auto_repair_enabled: bool,

    // Memory pressure monitoring (RSS-based)
    pub memory_warning_mb: u64,
    pub memory_critical_mb: u64,
    pub memory_fatal_mb: u64,

    // HTTP
    pub http_host: String,
    pub http_port: u16,
    pub http_path: String,
    pub http_bearer_token: Option<String>,
    pub http_allow_localhost_unauthenticated: bool,
    pub http_request_log_enabled: bool,

    // HTTP Supervisor tuning (server-side)
    /// Max simultaneous connections the listener accepts (default 4096).
    pub http_max_connections: usize,
    /// Seconds to wait for in-flight requests during graceful shutdown (default 5).
    pub http_drain_timeout_secs: u64,
    /// Keep-alive idle timeout in seconds (default 15; <5 risks stale reuse).
    pub http_idle_timeout_secs: u64,
    /// Health-probe interval in seconds (default 2).
    pub http_probe_interval_secs: u64,
    /// Consecutive probe failures before marking unhealthy (default 3).
    pub http_probe_failure_threshold: u32,
    /// Seconds of grace after spawn before probing begins (default 15).
    pub http_probe_startup_grace_secs: u64,
    /// Per-probe timeout in seconds (default 3).
    pub http_probe_timeout_secs: u64,
    /// Minimum restart back-off in milliseconds (default 200).
    pub http_restart_backoff_min_ms: u64,
    /// Maximum restart back-off in milliseconds (default 5000).
    pub http_restart_backoff_max_ms: u64,
    /// Consecutive spawn failures before the supervisor exits (default 10).
    pub http_max_restart_failures: u32,

    // Rate Limiting
    pub http_rate_limit_enabled: bool,
    pub http_rate_limit_backend: RateLimitBackend,
    pub http_rate_limit_per_minute: u32,
    pub http_rate_limit_tools_per_minute: u32,
    pub http_rate_limit_resources_per_minute: u32,
    pub http_rate_limit_tools_burst: u32,
    pub http_rate_limit_resources_burst: u32,
    pub http_rate_limit_redis_url: Option<String>,

    // JWT
    pub http_jwt_enabled: bool,
    pub http_jwt_algorithms: Vec<String>,
    pub http_jwt_secret: Option<String>,
    pub http_jwt_jwks_url: Option<String>,
    pub http_jwt_audience: Option<String>,
    pub http_jwt_issuer: Option<String>,
    pub http_jwt_role_claim: String,

    // RBAC
    pub http_rbac_enabled: bool,
    pub http_rbac_reader_roles: Vec<String>,
    pub http_rbac_writer_roles: Vec<String>,
    pub http_rbac_default_role: String,
    pub http_rbac_readonly_tools: Vec<String>,

    // CORS
    pub http_cors_enabled: bool,
    pub http_cors_origins: Vec<String>,
    pub http_cors_allow_credentials: bool,
    pub http_cors_allow_methods: Vec<String>,
    pub http_cors_allow_headers: Vec<String>,

    /// Additional Host header values the HTTP listener accepts beyond the
    /// always-present built-ins (the configured `http_host`, its loopback
    /// probe variant, and `localhost`). Empty by default — keeping the
    /// listener loopback-only — so this is purely additive/opt-in. Populated
    /// from the `HTTP_ALLOWED_HOSTS` env var (comma-separated) or the
    /// `serve-http --allowed-host` flag. See GitHub issue #146.
    pub http_allowed_hosts: Vec<String>,

    // Contact & Messaging
    pub contact_enforcement_enabled: bool,
    pub contact_auto_ttl_seconds: u64,
    pub messaging_auto_register_recipients: bool,
    pub messaging_auto_handshake_on_block: bool,
    /// Opt-in fail-closed profile for `send_message`.
    ///
    /// When enabled, `send_message` requires a stored, matching sender
    /// registration token, never auto-registers unknown recipients, and emits
    /// a receipt that omits message payload fields. This remains opt-in so the
    /// default MCP/Python-parity send contract is unchanged.
    pub messaging_fail_closed_send_profile: bool,
    /// Opt-in MCP session-bound agent identity (GH#279,
    /// `MESSAGING_SESSION_IDENTITY`).
    ///
    /// When enabled, an MCP session (one stdio process, or one Streamable
    /// HTTP session identified by `Mcp-Session-Id`) remembers the agent
    /// identities it established (`create_agent_identity`, or a
    /// `register_agent` that created the agent). A bound agent is a verified
    /// sender in that session without a `sender_token` in the transcript, and
    /// a session that holds an identity in a project cannot act as another
    /// agent of that project by naming it. Off by default: the trusted-local,
    /// stateless contract is unchanged.
    pub messaging_session_identity: bool,

    // Message size limits (bytes). 0 = unlimited.
    pub max_message_body_bytes: usize,
    pub max_attachment_bytes: usize,
    pub max_total_message_bytes: usize,
    pub max_subject_bytes: usize,

    // File Reservations
    pub file_reservations_cleanup_enabled: bool,
    pub file_reservations_cleanup_interval_seconds: u64,
    pub file_reservation_inactivity_seconds: u64,
    pub file_reservation_activity_grace_seconds: u64,
    pub file_reservations_enforcement_enabled: bool,
    /// Retention horizon (days) for hard-pruning released/expired file
    /// reservations from the live DB (GH#154 item 2). When the cleanup worker is
    /// enabled, released reservations whose settled timestamp is older than this
    /// many days are `DELETE`d from `file_reservations` (the git archive retains
    /// the audit history, so the delete is non-destructive). `0` disables the
    /// retention prune (rows are only ever marked released, never deleted —
    /// the historical behavior).
    pub file_reservations_retention_days: u64,

    // Ack TTL warnings
    pub ack_ttl_enabled: bool,
    pub ack_ttl_seconds: u64,
    pub ack_ttl_scan_interval_seconds: u64,

    // Ack escalation
    pub ack_escalation_enabled: bool,
    pub ack_escalation_mode: String,
    pub ack_escalation_claim_ttl_seconds: u64,
    pub ack_escalation_claim_exclusive: bool,
    pub ack_escalation_claim_holder_name: String,

    // Search V3 rollout configuration
    pub search_rollout: SearchRolloutConfig,

    // LLM
    pub llm_enabled: bool,
    pub llm_default_model: String,
    pub llm_temperature: f64,
    pub llm_max_tokens: u32,

    // Notifications
    pub notifications_enabled: bool,
    pub notifications_signals_dir: PathBuf,
    pub notifications_include_metadata: bool,
    pub notifications_debounce_ms: u64,

    // Tool filtering
    pub tool_filter: ToolFilterSettings,

    // Registration proof gate (optional cryptographic gate; default off)
    pub proof_gate: ProofGateConfig,

    // Backpressure shedding
    /// When `true`, the dispatch layer rejects shedable (read-only, deferrable)
    /// tool calls while the system health level is Red.  Disabled by default
    /// to avoid false denials until validated against production workloads.
    pub backpressure_shedding_enabled: bool,

    // Instrumentation / query tracking
    pub instrumentation_enabled: bool,
    pub instrumentation_slow_query_ms: u64,
    pub tools_log_enabled: bool,
    pub tool_metrics_emit_enabled: bool,
    pub tool_metrics_emit_interval_seconds: u64,

    // Retention / Quota
    pub retention_report_enabled: bool,
    pub retention_report_interval_seconds: u64,
    pub retention_max_age_days: u64,
    /// Retention horizon (days) for hard-pruning settled mail messages from the
    /// live DB (GH#273, mirroring `file_reservations_retention_days` / GH#154).
    /// When > 0, the retention worker `DELETE`s messages that are (a) read by
    /// every recipient, (b) acknowledged by every recipient when the message
    /// requires acknowledgement, and (c) older than this many days. Recipient
    /// rows, delivery-event rows, and signal-receipt rows for the pruned
    /// messages are removed in the same pass, and the per-project git archive
    /// retains the full message history, so the delete is non-destructive to
    /// the durable record. `0` (the default) disables pruning — messages are
    /// only ever counted/reported, the historical behavior.
    pub messages_retention_days: u64,
    pub retention_ignore_project_patterns: Vec<String>,
    pub quota_enabled: bool,
    pub quota_attachments_limit_bytes: u64,
    pub quota_inbox_limit_count: u64,

    // TOON output format
    pub toon_bin: Option<String>,
    pub toon_stats_enabled: bool,
    pub output_format_default: Option<String>,

    // Logging
    pub log_level: String,
    pub log_rich_enabled: bool,
    pub log_tool_calls_enabled: bool,
    pub log_tool_calls_result_max_chars: usize,
    pub log_json_enabled: bool,

    // Console / TUI layout + persistence
    pub console_persist_path: PathBuf,
    pub console_auto_save: bool,
    pub console_interactive_enabled: bool,
    pub console_ui_height_percent: u16,
    pub console_ui_anchor: ConsoleUiAnchor,
    pub console_ui_auto_size: bool,
    pub console_inline_auto_min_rows: u16,
    pub console_inline_auto_max_rows: u16,
    pub console_split_mode: ConsoleSplitMode,
    pub console_split_ratio_percent: u16,
    pub console_theme: ConsoleThemeId,

    // TUI
    pub tui_enabled: bool,
    pub tui_dock_position: String,
    pub tui_dock_ratio_percent: u16,
    pub tui_dock_visible: bool,
    pub tui_high_contrast: bool,
    pub tui_key_hints: bool,
    pub tui_reduced_motion: bool,
    pub tui_screen_reader: bool,
    pub tui_keymap_profile: String,
    pub tui_active_preset: String,
    pub tui_effects: bool,
    pub tui_ambient: String,
    pub tui_debug: bool,
    pub export_dir: PathBuf,
    /// Thread tree guide style (`AM_TUI_THREAD_GUIDES`: ascii, unicode, bold,
    /// double, rounded). `None` lets the active theme choose.
    pub tui_thread_guides: Option<String>,
    pub tui_theme: String,
    pub tui_toast_enabled: bool,
    pub tui_toast_severity: String,
    pub tui_toast_position: String,
    pub tui_toast_max_visible: usize,
    pub tui_toast_info_dismiss_secs: u64,
    pub tui_toast_warn_dismiss_secs: u64,
    pub tui_toast_error_dismiss_secs: u64,
    pub tui_git_segfault_toast_enabled: bool,
    /// Enable one-shot contextual coach hints on first screen visit.
    pub tui_coach_hints_enabled: bool,

    // TUI screen tick strategy (Predictive Screen Tick Management).
    /// Screen tick strategy: `predictive`, `uniform`, `adjacent`, `active_only`.
    pub tui_tick_strategy: String,
    /// Divisor for the Uniform strategy; fallback divisor for Predictive.
    pub tui_tick_divisor: u64,
    /// Persist screen-transition data across TUI sessions.
    pub tui_tick_persist: bool,
    /// Minimum observed transitions before Predictive predictions are trusted.
    pub tui_tick_min_observations: u64,
    /// Temporal decay factor for transition counts (0.0–1.0).
    pub tui_tick_decay_factor: f64,

    // ATC (Air Traffic Controller) — proactive agent coordination
    /// Master switch for the ATC engine.
    pub atc_enabled: bool,
    /// Health probe interval in seconds.
    pub atc_probe_interval_secs: u64,
    /// Minimum interval between advisories to the same agent (seconds).
    pub atc_advisory_cooldown_secs: u64,
    /// Session summary posting interval (seconds).
    pub atc_summary_interval_secs: u64,
    /// Consecutive correct predictions required to exit safe mode.
    pub atc_safe_mode_recovery_count: u64,
    /// E-process martingale alert threshold (default 20.0 ≈ 5% significance).
    pub atc_eprocess_threshold: f64,
    /// CUSUM detection threshold.
    pub atc_cusum_threshold: f64,
    /// CUSUM minimum shift magnitude to detect.
    pub atc_cusum_delta: f64,
    /// Evidence ledger ring buffer capacity.
    pub atc_ledger_capacity: usize,
    /// Suspicion k-factor for rhythm-based liveness detection.
    pub atc_suspicion_k: f64,
    /// Experience write mode: `off` (suppress), `shadow` (trace-log only), `live` (persist).
    pub atc_write_mode: AtcWriteMode,
    /// Hard ceiling on raw `atc_experiences` rows — a true upper bound the table
    /// can never exceed. When the table exceeds this, the background maintenance
    /// worker first rolls up and evicts the oldest TERMINAL
    /// (resolved/censored/expired) rows down to a hysteresis target (rollups
    /// preserved, the learning-friendly path). If a large OPEN/unresolved backlog
    /// still leaves the table over the ceiling (e.g. the outcome-resolution
    /// pipeline is starved), it then force-rotates the oldest rows regardless of
    /// state — boundedness wins over preserving stale pending rows. A safety bound
    /// against the unbounded-growth incidents (css 2026-06: 629K rows / 2.41 GB
    /// that wedged startup; ts2: 859K rows / 3.36 GB corrupted `SQLite`). `0`
    /// disables the ceiling.
    pub atc_experience_max_rows: i64,
    /// Seconds between background ATC age and row-ceiling sweeps. Zero
    /// disables periodic sweeps. The append-time row ceiling is independent.
    pub atc_retention_sweep_interval_secs: u64,

    // Write-behind queue (WBQ) tuning
    /// Channel capacity for the write-behind queue (default 8192).
    pub wbq_channel_capacity: usize,
    /// Max operations drained per WBQ tick (default 256).
    pub wbq_drain_batch_cap: usize,
    /// WBQ flush interval in milliseconds (default 100).
    pub wbq_flush_interval_ms: u64,
    /// WBQ enqueue timeout in milliseconds (default 100).
    pub wbq_enqueue_timeout_ms: u64,

    // Git commit coalescer tuning. The flush interval and batch size
    // (`AM_ARCHIVE_BATCH_MS` / `AM_ARCHIVE_BATCH_EVENTS`, legacy aliases
    // `AM_COALESCER_FLUSH_MS` / `AM_COALESCER_MAX_BATCH_SIZE`) are parsed once,
    // by the storage crate that consumes them.
    /// Max parallel commit workers (default 32).
    pub coalescer_max_workers: usize,
    /// Per-repo coalescer queue depth (default 512).
    pub coalescer_queue_cap: usize,
}

/// Application environment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppEnvironment {
    Development,
    Production,
}

impl std::fmt::Display for AppEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Development => write!(f, "development"),
            Self::Production => write!(f, "production"),
        }
    }
}

/// Operator-selected cache sizing profile.
///
/// Profiles only choose safe defaults; explicit per-budget environment
/// variables such as `DATABASE_CACHE_BUDGET_KB` still override them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheProfile {
    Conservative,
    #[default]
    Balanced,
    HighMemory,
}

impl CacheProfile {
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "conservative" | "small" | "low" => Self::Conservative,
            "high-memory" | "high_memory" | "large-memory" | "large" | "256gb" => Self::HighMemory,
            _ => Self::Balanced,
        }
    }

    #[must_use]
    pub const fn database_cache_budget_kb(self) -> usize {
        match self {
            Self::Conservative => 128 * 1024,
            Self::Balanced => 512 * 1024,
            Self::HighMemory => 2 * 1024 * 1024,
        }
    }

    #[must_use]
    pub const fn read_cache_entries_per_category(self) -> usize {
        match self {
            Self::Conservative => 4_096,
            Self::Balanced => 16_384,
            Self::HighMemory => 131_072,
        }
    }
}

impl std::fmt::Display for CacheProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conservative => write!(f, "conservative"),
            Self::Balanced => write!(f, "balanced"),
            Self::HighMemory => write!(f, "high-memory"),
        }
    }
}

/// Search engine backend selection.
///
/// Controls which search implementation is used:
/// - `Legacy` — deprecated alias retained for config compatibility (maps to lexical)
/// - `Lexical` — Tantivy-based lexical search (Search V3)
/// - `Semantic` — vector embedding search (requires semantic feature)
/// - `Hybrid` — two-tier fusion: lexical + semantic + rerank
/// - `Auto` — adaptive engine selection based on query characteristics
/// - `Shadow` — (deprecated) run both and compare; use `SearchShadowMode` instead
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchEngine {
    /// `SQLite` FTS5 (legacy, **deprecated** — Tantivy is now default)
    #[deprecated(since = "0.3.0", note = "FTS5 path removed; use Lexical or Hybrid")]
    Legacy,
    /// Tantivy-based lexical search (Search V3, default)
    #[default]
    Lexical,
    /// Vector embedding search (requires semantic feature)
    Semantic,
    /// Two-tier fusion: lexical + semantic + rerank
    Hybrid,
    /// Adaptive engine selection based on query characteristics
    Auto,
    /// Shadow mode: execute comparison paths and log discrepancies.
    /// **Deprecated:** Use `SearchShadowMode` instead for finer control.
    #[deprecated(since = "0.2.0", note = "Use SearchShadowMode for shadow comparison")]
    Shadow,
}

impl SearchEngine {
    /// Parse from string value, with aliases for backwards compatibility.
    #[must_use]
    #[allow(clippy::match_same_arms)]
    pub fn parse(value: &str) -> Self {
        #[allow(deprecated)]
        match value.trim().to_ascii_lowercase().as_str() {
            // Legacy aliases map to Lexical (FTS5 path removed in br-2tnl.8.4)
            "legacy" | "fts5" | "fts" | "sqlite" => Self::Lexical,
            "lexical" | "tantivy" | "v3" => Self::Lexical,
            "semantic" | "vector" | "embedding" => Self::Semantic,
            "hybrid" | "fusion" => Self::Hybrid,
            "auto" | "adaptive" => Self::Auto,
            "shadow" => Self::Shadow,
            _ => Self::Lexical,
        }
    }

    /// Returns `true` if this engine requires semantic search capability.
    #[must_use]
    pub const fn requires_semantic(self) -> bool {
        matches!(self, Self::Semantic | Self::Hybrid | Self::Auto)
    }

    /// Returns `true` if this engine uses lexical search.
    #[must_use]
    #[allow(deprecated)]
    pub const fn uses_lexical(self) -> bool {
        matches!(
            self,
            Self::Legacy | Self::Lexical | Self::Hybrid | Self::Auto | Self::Shadow
        )
    }

    /// Returns `true` if this is shadow mode (deprecated variant).
    #[must_use]
    #[allow(deprecated)]
    pub const fn is_shadow(self) -> bool {
        matches!(self, Self::Shadow)
    }
}

impl std::fmt::Display for SearchEngine {
    #[allow(deprecated)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Legacy => write!(f, "legacy"),
            Self::Lexical => write!(f, "lexical"),
            Self::Semantic => write!(f, "semantic"),
            Self::Hybrid => write!(f, "hybrid"),
            Self::Auto => write!(f, "auto"),
            Self::Shadow => write!(f, "shadow"),
        }
    }
}

/// Shadow mode for Search V3 rollout validation.
///
/// Shadow mode runs both legacy and V3 engines, comparing results for validation
/// without affecting user-visible behavior (in `LogOnly` mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchShadowMode {
    /// Shadow mode disabled — only run the configured engine.
    #[default]
    Off,
    /// Run both engines, log comparison metrics, return only legacy results.
    LogOnly,
    /// Run both engines, log comparison, return V3 results (with divergence warnings).
    Compare,
}

impl SearchShadowMode {
    /// Parse from string value.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "log_only" | "log-only" | "logonly" | "log" => Self::LogOnly,
            "compare" | "v3" | "new" => Self::Compare,
            _ => Self::Off,
        }
    }

    /// Returns `true` if shadow mode is active (any mode other than Off).
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Returns `true` if V3 results should be returned to the user.
    #[must_use]
    pub const fn returns_v3(self) -> bool {
        matches!(self, Self::Compare)
    }
}

impl std::fmt::Display for SearchShadowMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => write!(f, "off"),
            Self::LogOnly => write!(f, "log_only"),
            Self::Compare => write!(f, "compare"),
        }
    }
}

/// Search V3 rollout configuration.
///
/// Provides safe rollout controls with explicit kill switches and per-surface overrides.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct SearchRolloutConfig {
    /// Primary search engine (default: Lexical/Tantivy).
    pub engine: SearchEngine,
    /// Shadow comparison mode (default: Off, deprecated with FTS removal).
    pub shadow_mode: SearchShadowMode,
    /// Kill switch for semantic search tier (default: false).
    pub semantic_enabled: bool,
    /// Kill switch for reranking tier (default: false).
    pub rerank_enabled: bool,
    /// Allow degraded fallback handling on search errors (default: true).
    pub fallback_on_error: bool,
    /// Kill switch for post-fusion diversity reranking (default: true).
    pub diversity_enabled: bool,
    /// Per-surface engine overrides (tool name -> engine).
    pub surface_overrides: HashMap<String, SearchEngine>,
}

impl Default for SearchRolloutConfig {
    fn default() -> Self {
        Self {
            engine: SearchEngine::default(),
            shadow_mode: SearchShadowMode::default(),
            semantic_enabled: false,
            rerank_enabled: false,
            diversity_enabled: true,
            fallback_on_error: true,
            surface_overrides: HashMap::new(),
        }
    }
}

impl SearchRolloutConfig {
    /// Resolve the effective engine for a given surface (tool name).
    ///
    /// Checks per-surface overrides first, then falls back to the global engine.
    /// Applies kill switch degradation (e.g., Hybrid -> Lexical if semantic disabled).
    #[must_use]
    pub fn effective_engine(&self, surface: &str) -> SearchEngine {
        self.allowed_engine(self.configured_engine(surface))
    }

    /// The engine configured for `surface` (its override, else the global
    /// engine) before the kill switches are applied.
    #[must_use]
    pub fn configured_engine(&self, surface: &str) -> SearchEngine {
        self.surface_overrides
            .get(surface)
            .copied()
            .unwrap_or(self.engine)
    }

    /// `engine` with the kill switches applied: while semantic search is
    /// disabled, every semantic-capable engine runs lexical. This also
    /// governs an explicit per-query request, so asking for an engine cannot
    /// bypass the switch.
    #[must_use]
    pub const fn allowed_engine(&self, engine: SearchEngine) -> SearchEngine {
        match engine {
            SearchEngine::Semantic | SearchEngine::Hybrid | SearchEngine::Auto
                if !self.semantic_enabled =>
            {
                SearchEngine::Lexical
            }
            other => other,
        }
    }

    /// Returns `true` if shadow mode should run for validation.
    #[must_use]
    pub const fn should_shadow(&self) -> bool {
        self.shadow_mode.is_active()
    }
}

/// Project identity resolution mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectIdentityMode {
    Dir,
    GitRemote,
    GitCommonDir,
    GitToplevel,
}

/// Interface mode: which surface is active.
///
/// Per ADR-001, mode is determined by which binary is executed:
/// - MCP server binary stamps `Mcp`
/// - CLI binary stamps `Cli`
///
/// There is intentionally no `INTERFACE_MODE` runtime environment variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InterfaceMode {
    /// MCP server mode (stdio or HTTP transport). Default for the main binary.
    #[default]
    Mcp,
    /// Operator CLI mode. Default for the CLI binary.
    Cli,
}

impl InterfaceMode {
    /// Returns `true` if the current mode is MCP (server).
    #[must_use]
    pub const fn is_mcp(self) -> bool {
        matches!(self, Self::Mcp)
    }

    /// Returns `true` if the current mode is CLI (operator).
    #[must_use]
    pub const fn is_cli(self) -> bool {
        matches!(self, Self::Cli)
    }
}

impl std::fmt::Display for InterfaceMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mcp => write!(f, "mcp"),
            Self::Cli => write!(f, "cli"),
        }
    }
}

/// Rate limit backend
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitBackend {
    Memory,
    Redis,
}

/// `StartupDashboard` UI anchor for Inline mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleUiAnchor {
    #[default]
    Bottom,
    Top,
}

impl ConsoleUiAnchor {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "bottom" | "b" => Some(Self::Bottom),
            "top" | "t" => Some(Self::Top),
            _ => None,
        }
    }
}

/// `StartupDashboard` console split mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleSplitMode {
    #[default]
    Inline,
    Left,
}

impl ConsoleSplitMode {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inline" | "i" => Some(Self::Inline),
            "left" | "l" => Some(Self::Left),
            _ => None,
        }
    }
}

/// Console theme selection (`FrankenTUI`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsoleThemeId {
    #[default]
    CyberpunkAurora,
    Darcula,
    LumenLight,
    NordicFrost,
    HighContrast,
}

impl ConsoleThemeId {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "cyberpunk_aurora" | "cyberpunk-aurora" | "cyberpunk" | "aurora" => {
                Some(Self::CyberpunkAurora)
            }
            "darcula" => Some(Self::Darcula),
            "lumen_light" | "lumen-light" | "lumen" | "light" => Some(Self::LumenLight),
            "nordic_frost" | "nordic-frost" | "nordic" => Some(Self::NordicFrost),
            "high_contrast" | "high-contrast" | "contrast" | "hc" => Some(Self::HighContrast),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// XDG Base Directory helpers
// ---------------------------------------------------------------------------

/// Application directory name used under XDG base directories.
const XDG_APP_DIR: &str = "mcp-agent-mail";

/// Return the XDG-compliant config directory for this application.
///
/// Resolution order:
///   1. `$XDG_CONFIG_HOME/mcp-agent-mail/` (or `~/.config/mcp-agent-mail/`)
///
/// The caller is responsible for backward-compat checks (i.e. preferring a
/// legacy path when it already exists on disk).
fn config_path_override(key: &str) -> Option<PathBuf> {
    real_env_value(key)
        .filter(|value| !value.trim().is_empty())
        .map(|value| PathBuf::from(shellexpand::tilde(&value).into_owned()))
}

fn configured_home_dir() -> Option<PathBuf> {
    config_path_override("HOME").or_else(dirs::home_dir)
}

fn absolute_xdg_path_override(key: &str) -> Option<PathBuf> {
    real_env_value(key)
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn xdg_config_dir() -> Option<PathBuf> {
    absolute_xdg_path_override("XDG_CONFIG_HOME")
        .or_else(|| {
            configured_home_dir()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".config"))
        })
        .or_else(dirs::config_dir)
        .filter(|path| path.is_absolute())
        .map(|d| d.join(XDG_APP_DIR))
}

/// Return the single user-global `config.env` path used by setup and runtime.
///
/// Empty or relative `XDG_CONFIG_HOME` values are ignored. The latter follows
/// the XDG Base Directory contract and, critically for this credential file,
/// prevents an ambient override from redirecting a bearer token below the
/// current working directory. `None` means no absolute user config directory
/// could be resolved, so callers that write credentials must fail closed.
#[must_use]
pub fn canonical_config_env_path() -> Option<PathBuf> {
    xdg_config_dir().map(|dir| dir.join("config.env"))
}

/// Return the XDG-compliant data directory for this application.
///
/// Resolution order:
///   1. `$XDG_DATA_HOME/mcp-agent-mail/` (or `~/.local/share/mcp-agent-mail/`)
fn xdg_data_dir() -> Option<PathBuf> {
    config_path_override("XDG_DATA_HOME")
        .or_else(|| configured_home_dir().map(|home| home.join(".local").join("share")))
        .or_else(dirs::data_dir)
        .map(|d| d.join(XDG_APP_DIR))
}

#[must_use]
pub fn default_storage_root_path() -> PathBuf {
    let legacy = configured_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".mcp_agent_mail_git_mailbox_repo");
    // Only prefer the legacy path if it actually *contains* an archive.
    // A bare-`exists()` check lets an empty `~/.mcp_agent_mail_git_mailbox_repo/`
    // stub (left over from a prior install, or created by accident) win
    // over a populated XDG archive — which then makes the pre-commit
    // guard unable to locate any project (#95). Requiring `projects/`
    // inside matches the invariant that `resolve_archive_root` later
    // relies on anyway.
    if legacy.join("projects").is_dir() {
        legacy
    } else {
        xdg_data_dir()
            .map(|d| d.join("git_mailbox_repo"))
            .unwrap_or(legacy)
    }
}

#[must_use]
pub fn is_default_storage_root(path: &Path) -> bool {
    path == default_storage_root_path()
}

/// Returns `true` if this process is running under a cargo/nextest/insta
/// *integration-test* harness or was spawned as a child of one.
///
/// Used by `guard_against_default_storage_root_in_test_mode` to decide
/// whether to refuse a fall-through to the real user storage root. The
/// check is deliberately narrow — we only want to fire in the specific
/// scenarios that historically leak (integration tests that spawn the `am`
/// binary as a subprocess, or nextest/insta test binaries). Unit tests
/// that just build a `Config` in-process for type-level work get a pass
/// because they normally don't touch the archive.
///
/// Markers intentionally EXCLUDE `CARGO_MANIFEST_DIR` (set by plain
/// `cargo test` / `cargo run` / build scripts — too broad) in favor of
/// harness-specific markers.
#[must_use]
pub fn is_running_under_cargo_test_harness() -> bool {
    let markers = [
        // Set by cargo for each integration test in `tests/` — points at a
        // per-test scratch directory. Inherited by subprocesses spawned
        // from integration tests, which is the exact leak scenario.
        "CARGO_TARGET_TMPDIR",
        // cargo-nextest marker — set for the duration of a nextest run
        // and inherited by its test binaries and their children.
        "NEXTEST_RUN_ID",
        // insta snapshot runner marker.
        "INSTA_WORKSPACE_ROOT",
    ];
    if markers
        .iter()
        .any(|k| process_env_value(k).is_some_and(|v| !v.trim().is_empty()))
    {
        return true;
    }
    // Fallback for UNIT tests run via plain `cargo test --lib` (br-3jkqw): none of
    // the markers above are set for `src/` unit tests (`CARGO_TARGET_TMPDIR` is
    // integration-test-only), so a unit test (e.g. the ack_ttl escalation cases)
    // that resolved `Config::from_env` to the default archive slipped past this
    // guard and leaked junk projects into the real user archive. Cargo compiles
    // every test/bench binary into `<target>/<profile>/deps/`, whereas the shipped
    // `am` / `mcp-agent-mail` binaries live one level up in `<target>/<profile>/`
    // (or an install dir like `~/.local/bin`), so a `current_exe` whose immediate
    // parent directory is `deps` is a cargo test/bench binary — never production.
    current_exe_is_cargo_test_artifact()
}

/// True when this crate is compiled as a unit-test harness or the running
/// executable has Cargo's conventional test/bench artifact layout
/// (`<target>/<profile>/deps/<name>-<hash>`).
///
/// Marker-independent fallback for [`is_running_under_cargo_test_harness`] so
/// `cargo test --lib` unit tests — which set none of the harness env markers —
/// are still guarded against writing to the default user archive (br-3jkqw).
/// Robust to custom/remote runners that relocate unit-test binaries and to a
/// renamed `CARGO_TARGET_DIR` (only the fixed `deps` leaf matters for dependent
/// integration-test artifacts). Production binaries are compiled without
/// `cfg(test)` and never live directly under a `deps` directory.
///
/// `AM_ASSUME_PRODUCTION_EXE` is a test-only escape hatch that forces `false` so
/// the production-path guard test can be exercised from within a (necessarily
/// `deps`-hosted) test binary. It must never be set outside tests.
fn current_exe_is_cargo_test_artifact() -> bool {
    if env_truthy("AM_ASSUME_PRODUCTION_EXE") {
        return false;
    }
    // Unit-test binaries are not guaranteed to execute directly from a
    // `deps/` directory. Remote-build artifact retrieval and custom Cargo
    // runners may relocate them under `build/<hash>/out/`. The compile-time
    // harness bit is authoritative and leaves production builds unchanged.
    if cfg!(test) {
        return true;
    }
    std::env::current_exe()
        .ok()
        .as_deref()
        .is_some_and(path_has_cargo_test_artifact_layout)
}

/// Cargo test/bench artifact locations, from the executable path alone:
///
/// * `<target>/<profile>/deps/<name>-<hash>` (the classic layout), and
/// * `<target>/<profile>/build/<package>/<hash>/out/<name>-<hash>` (the
///   build-dir layout of the pinned nightly, also where RCH-relocated test
///   binaries run from; GH#340). There no binary lives under `deps/`, so a
///   `deps`-only check left every integration-test binary outside this crate
///   undetected under plain `cargo test`.
///
/// Shipped binaries (`<target>/<profile>/am`, `~/.local/bin/am`) match neither.
fn path_has_cargo_test_artifact_layout(exe: &Path) -> bool {
    let Some(parent) = exe.parent() else {
        return false;
    };
    if parent.file_name().is_some_and(|name| name == "deps") {
        return true;
    }
    let in_build_out_dir = parent.file_name().is_some_and(|name| name == "out")
        && parent
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|name| name == "build");
    in_build_out_dir
        && exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(has_cargo_metadata_hash_suffix)
}

/// `<name>-<16 hex digits>` (optionally `.exe`): the hash Cargo appends to
/// test and bench artifacts. Build-script outputs in `out/` carry no such tag.
fn has_cargo_metadata_hash_suffix(file_name: &str) -> bool {
    let stem = file_name.strip_suffix(".exe").unwrap_or(file_name);
    stem.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// When this process is running under a test harness and `storage_root`
/// is the real user default, flag the likely leak. This closes the common
/// bug where a subprocess-spawning test fails to pass `STORAGE_ROOT` through
/// to the `am` binary and the binary silently starts writing to the real
/// user archive.
///
/// ## Behavior
///
/// This is the *diagnostic* layer. Resolving a `Config` is not what pollutes
/// the operator's archive; writing through it is, and that write is refused
/// fail-closed by the storage crate's single archive funnel
/// (`ensure_archive_root`, br-99aih), which shares this exact predicate
/// ([`default_storage_root_refused_under_test_harness`]). Hundreds of unit
/// tests across the workspace construct a `Config` from the ambient env
/// merely to read sizes and flags and never touch the archive; under
/// cargo-nextest (the release gate, whose `NEXTEST_RUN_ID` marker makes the
/// harness predicate true in every crate) a panic here fails all of them
/// for a leak they cannot cause. So, by default, this logs a WARN with the
/// actionable guidance and returns.
///
/// `AM_STRICT_HOME_STORAGE_GUARD=1` upgrades the warning to a panic, for a
/// suite that wants to force every test to set `STORAGE_ROOT` up front.
/// `AM_ALLOW_HOME_STORAGE_ROOT=1` silences the guard entirely for a test
/// that intentionally exercises the home-archive path — normally because it
/// first redirected `HOME`/`XDG_DATA_HOME` into a tempdir (see
/// [`with_isolated_default_storage_root_for_test`]).
///
/// Production binaries are unaffected: the harness predicate
/// ([`is_running_under_cargo_test_harness`]) never fires for a shipped `am`
/// binary that is not running under a test harness.
fn guard_against_default_storage_root_in_test_mode(storage_root: &Path) {
    if !default_storage_root_refused_under_test_harness(storage_root) {
        return;
    }
    let message = format!(
        "Config::from_env resolved storage_root to the default user archive ({}) while \
         running under a cargo/nextest/insta test harness. Archive writes through this root \
         are refused by the storage funnel; if this test writes to the archive it must set \
         STORAGE_ROOT explicitly, redirect HOME and XDG_DATA_HOME into a tempdir \
         (`with_isolated_default_storage_root_for_test`), or export \
         AM_ALLOW_HOME_STORAGE_ROOT=1 for an intentional home-archive test.",
        storage_root.display()
    );
    assert!(!env_truthy("AM_STRICT_HOME_STORAGE_GUARD"), "{message}");
    tracing::warn!("{message}");
}

/// True when a test harness must be refused the real default archive root.
///
/// All three conditions must hold: this process is a cargo/nextest/insta test
/// harness (or a child of one), `storage_root` is the real user default
/// archive, and `AM_ALLOW_HOME_STORAGE_ROOT` is not set.
///
/// Shared by the `Config::from_env` guard and the storage crate's
/// archive-root funnel (`ensure_archive_root`) so both layers refuse under
/// exactly the same conditions (br-99aih).
#[must_use]
pub fn default_storage_root_refused_under_test_harness(storage_root: &Path) -> bool {
    is_running_under_cargo_test_harness()
        && matches_default_storage_root(storage_root)
        && !env_truthy("AM_ALLOW_HOME_STORAGE_ROOT")
}

/// Returns `true` when the given env var is set to a truthy value through
/// the process-env resolution chain (honors test overrides, skips dotenv).
///
/// Uses the same truthy/falsy vocabulary as [`parse_bool`] so operators get
/// a consistent experience across all AM env vars.
fn env_truthy(key: &str) -> bool {
    process_env_value(key).is_some_and(|v| parse_bool(&v, false))
}

/// Symlink-resolving variant of [`is_default_storage_root`] for the test-mode
/// guard. `config.storage_root` is canonicalized during `Config::from_env`,
/// but `default_storage_root_path()` is not — a symlinked `$HOME` would
/// make the two differ and the raw equality check would miss the match.
///
/// Uses the same `canonicalize_storage_root` helper that `Config::from_env`
/// applied to the live `storage_root`, so symlinks are resolved consistently
/// even when the target path doesn't exist yet (fresh install). Comparing
/// canonicalized paths this way closes the hole without disturbing callers
/// of `is_default_storage_root` that rely on exact path equality.
fn matches_default_storage_root(storage_root: &Path) -> bool {
    if is_default_storage_root(storage_root) {
        return true;
    }
    let default = default_storage_root_path();
    let default_canonical = canonicalize_storage_root(&default).ok();
    let storage_canonical = canonicalize_storage_root(storage_root).ok();
    matches!(
        (default_canonical, storage_canonical),
        (Some(a), Some(b)) if a == b
    )
}

// ── Ephemeral auto-reroute ──────────────────────────────────────────────

/// Default base directory for ephemeral storage isolation.
///
/// Used when `ephemeral_root` is not explicitly configured.
const DEFAULT_EPHEMERAL_BASE: &str = "/tmp/.am-ephemeral";

// MCP workers, the tool cache and fresh DB pool configurations all load
// configuration independently. Pin the isolated mailbox before starting any
// of them. A request must never redirect another session's workers.
static SERVER_EPHEMERAL_ROOT: OnceLock<PathBuf> = OnceLock::new();

// Create one component at a time, before startup can create a lock, a DB
// sidecar or a Git directory. A predictable name in a shared temp directory
// is safe to reuse only under a trusted owner and a private final directory.
fn prepare_ephemeral_directory(root: &Path) -> io::Result<()> {
    crate::journal_io::prepare_mailbox_tree(root, |current, meta| {
        #[cfg(not(unix))]
        let _ = (current, meta);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // AM_EPHEMERAL_ROOT comes from the operator. Mounts above the
            // selected base may be administered by a different account.
            // The handle walk still refuses symlinks along the entire path.
            let base = root.parent();
            let system_temp =
                base == Some(Path::new(DEFAULT_EPHEMERAL_BASE)) && current == Path::new("/tmp");
            if !system_temp && Some(current) != base && current != root {
                return Ok(());
            }
            let owned = meta.uid() == nix::unistd::geteuid().as_raw();
            let private = owned && meta.mode() & 0o777 == 0o700;
            let trusted_parent = (owned || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0);
            if (current == root && !private) || !trusted_parent {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "unsafe ephemeral storage at {}. Set AM_EPHEMERAL_ROOT to a private directory",
                        current.display()
                    ),
                ));
            }
        }
        Ok(())
    })
    .map_err(|error| {
        // The system's own refusal names neither the folder nor the way out.
        if error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error().is_some() {
            unwritable_ephemeral_storage(root)
        } else {
            error
        }
    })
}

fn ephemeral_base(config: &Config) -> &Path {
    config
        .ephemeral_root
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_EPHEMERAL_BASE))
}

fn nearest_existing(path: &Path) -> &Path {
    path.ancestors().find(|part| part.exists()).unwrap_or(path)
}

fn unwritable_ephemeral_storage(root: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "this account cannot write the temporary mailbox folder {}. Set AM_EPHEMERAL_ROOT to a private directory",
            nearest_existing(root).display()
        ),
    )
}

/// Refuse a temporary mailbox that this account cannot write.
///
/// The folder for them belongs to whoever used it first, so every other account
/// on the machine needs to hear which folder it is and how to choose another
/// (br-w3fz3).
///
/// Any other storage root passes unchecked. Nothing is created.
pub fn check_ephemeral_storage_access(root: &Path, config: &Config) -> io::Result<()> {
    if root.parent() != Some(ephemeral_base(config)) {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use nix::unistd::{AccessFlags, access};

        let needed = AccessFlags::W_OK | AccessFlags::X_OK;
        if access(nearest_existing(root), needed).is_err() {
            return Err(unwritable_ephemeral_storage(root));
        }
    }
    Ok(())
}

/// Compute an isolated storage root for an ephemeral project.
///
/// When a project's path is detected as ephemeral (under `/tmp`, `/dev/shm`,
/// test harness directories, etc.) and the current `storage_root` is the
/// default global mailbox, this function returns an isolated directory
/// derived from a SHA-1 hash of the project path.  This prevents ephemeral
/// test/CI runs from contaminating the operator's production mail archive.
///
/// The isolated path is structured as:
/// ```text
/// <ephemeral_base>/<sha1_hex_12>/
/// ```
///
/// where `ephemeral_base` defaults to `/tmp/.am-ephemeral` but can be
/// overridden via `AM_EPHEMERAL_ROOT`.
///
/// Returns `None` if:
/// - The effective ephemeral class is `Production` (no reroute needed)
/// - The current `storage_root` is already non-default (operator explicitly
///   chose a storage location)
#[must_use]
pub fn compute_ephemeral_storage_root(project_root: &Path, config: &Config) -> Option<PathBuf> {
    compute_ephemeral_storage_root_with_env(project_root, config, &crate::ephemeral::std_env_lookup)
}

/// Like [`compute_ephemeral_storage_root`] but with an injectable environment
/// lookup, allowing tests to avoid picking up the cargo-test environment.
#[must_use]
pub fn compute_ephemeral_storage_root_with_env(
    project_root: &Path,
    config: &Config,
    env: &impl Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    use crate::ephemeral::{classify_ephemeral, resolve_ephemeral_class};

    // 1. Skip if the operator explicitly set a non-default storage root.
    if config.ephemeral_mode == crate::ephemeral::EphemeralMode::Deny
        || config.server_mailbox_is_isolated()
        || !matches_default_storage_root(&config.storage_root)
    {
        return None;
    }

    // 2. Classify the project root.
    let (detected, _signals) = classify_ephemeral(project_root, env);
    let effective = resolve_ephemeral_class(config.ephemeral_mode, detected);

    if !effective.is_ephemeral() {
        return None;
    }

    // 3. Compute a deterministic hash of the project path.
    let resolved = fs::canonicalize(project_root).ok();
    let path_str = resolved
        .as_deref()
        .unwrap_or(project_root)
        .to_string_lossy();
    let hash_hex = ephemeral_path_hash(&path_str);

    // 4. Build the isolated root.
    Some(ephemeral_base(config).join(&hash_hex))
}

/// Compute a 12-character hex hash of a path string for ephemeral isolation.
///
/// Uses SHA-1 (already a crate dependency) truncated to 12 hex chars (48 bits),
/// which gives ~281 trillion possible values — more than sufficient to avoid
/// collisions among concurrent test/CI runs.
fn ephemeral_path_hash(path: &str) -> String {
    use sha1::{Digest, Sha1};
    use std::fmt::Write as _;
    let mut hasher = Sha1::new();
    hasher.update(path.as_bytes());
    let digest = hasher.finalize();
    // Take first 6 bytes → 12 hex chars
    let mut hex = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Resolve `storage_root` to a canonical (symlink-free) path.
///
/// If the full path exists, `std::fs::canonicalize` resolves every symlink
/// component.  If it doesn't exist yet (first run), we walk upward to find
/// the longest existing prefix, canonicalize that, then re-append the
/// missing tail.  This lets a symlinked `STORAGE_ROOT` work while the
/// downstream `path_existing_prefix_has_symlink()` guards in the storage
/// crate continue to reject symlinks *within* the resolved tree.
fn canonicalize_storage_root(path: &Path) -> io::Result<PathBuf> {
    // Fast path: the entire path already exists.
    //
    // GH#216: on Windows `fs::canonicalize` returns extended-length (`\\?\`)
    // paths, which libgit2 mishandles (`Incorrect function. (os error 1)`),
    // breaking every archive write-back. Simplify back to the legacy form
    // whenever it round-trips safely.
    match fs::canonicalize(path) {
        Ok(c) => return Ok(crate::disk::simplify_verbatim_path(&c)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => { /* fall through */ }
        Err(e) => return Err(e),
    }

    // Walk upward to find the deepest existing ancestor, collecting the
    // trailing components that don't exist yet.
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    loop {
        match fs::canonicalize(cursor) {
            Ok(canonical_prefix) => {
                let mut resolved = crate::disk::simplify_verbatim_path(&canonical_prefix);
                for component in missing_tail.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(name) = cursor.file_name() {
                    missing_tail.push(name.to_os_string());
                }
                match cursor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Resolve a *data* path with backward compatibility.
///
/// `legacy_base` is the old parent directory (e.g. `~/.mcp_agent_mail`).
/// `subdir` is the child path within that base (e.g. `"signals"`,
/// `"exports"`).
///
/// If `legacy_base` already exists on disk, return `legacy_base/subdir` so
/// that existing installations are not disrupted.  Otherwise return the XDG
/// data dir joined with `subdir`.
///
/// Falls back to `legacy_base/subdir` if `dirs::data_dir()` is unavailable.
fn resolve_data_path(legacy_base: &Path, subdir: &str) -> PathBuf {
    if legacy_base.exists() {
        return legacy_base.join(subdir);
    }
    xdg_data_dir().map_or_else(|| legacy_base.join(subdir), |d| d.join(subdir))
}

/// Legacy default `DATABASE_URL` inherited from the Python implementation.
/// Used as a sentinel in `Config::default()` so that `from_env()` can detect
/// when no explicit `DATABASE_URL` was provided and derive the path from
/// `storage_root` instead.
const DEFAULT_LEGACY_DATABASE_URL: &str = "sqlite+aiosqlite:///./storage.sqlite3";
const BOOT_AUTO_REPAIR_GATE_VALUE: &str = "I_UNDERSTAND_THE_RISKS";

impl Default for Config {
    #[allow(clippy::too_many_lines)]
    fn default() -> Self {
        Self {
            // Interface mode: MCP by default (per ADR-001)
            interface_mode: InterfaceMode::Mcp,

            // Application
            app_environment: AppEnvironment::Development,
            user_env_authority_error: None,
            worktrees_enabled: false,
            project_identity_mode: ProjectIdentityMode::Dir,
            project_identity_remote: "origin".to_string(),

            // Database
            // Match legacy Python default (SQLAlchemy async URL).
            // This sentinel value is replaced in `from_env()` with a path
            // derived from `storage_root` when no explicit DATABASE_URL is set.
            database_url: DEFAULT_LEGACY_DATABASE_URL.to_string(),
            database_pool_size: None,
            database_max_overflow: None,
            database_pool_timeout: None,
            cache_profile: CacheProfile::Balanced,
            database_cache_budget_kb: CacheProfile::Balanced.database_cache_budget_kb(),
            read_cache_entries_per_category: CacheProfile::Balanced
                .read_cache_entries_per_category(),
            integrity_check_on_startup: true,
            integrity_guard_enabled: true,
            integrity_quick_check_interval_seconds: 300,
            integrity_check_interval_hours: 1,

            fsqlite_concurrent_mode: false,
            fsqlite_concurrent_retries: 16,

            // Storage
            storage_root: default_storage_root_path(),
            git_author_name: "mcp-agent".to_string(),
            git_author_email: "mcp-agent@example.com".to_string(),
            inline_image_max_bytes: 65536,
            convert_images: true,
            keep_original_images: false,
            allow_absolute_attachment_paths: false,
            allow_ephemeral_projects_in_default_storage: false,

            // Ephemeral isolation
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ephemeral_root: None,

            // Disk space monitoring
            disk_space_monitor_enabled: true,
            disk_space_warning_mb: 500,
            disk_space_critical_mb: 100,
            disk_space_fatal_mb: 10,
            disk_space_check_interval_seconds: 60,

            // Archive git maintenance
            archive_maintenance_enabled: true,
            archive_maintenance_interval_secs: 1800, // 30 minutes

            // Periodic SQLite maintenance (bead K4)
            db_maintenance_enabled: true,
            db_checkpoint_interval_secs: 300, // passive WAL checkpoint every 5 min
            db_analyze_interval_secs: 21_600, // refresh planner stats every 6 h
            db_vacuum_interval_secs: 86_400,  // ATC sidecar only, daily (0 disables)
            // 16 MiB WAL truncation cap: an automatic checkpoint over the cap is
            // promoted to TRUNCATE. Every fresh engine connection rescans the whole
            // WAL, so a smaller WAL is cheaper per send (br-v0ucm, br-yzk37).
            db_journal_size_limit_bytes: 16_777_216,

            // Doctor recovery-debris retention (br-mudrv)
            doctor_retention_enabled: true,
            doctor_retention_keep_min: 5, // count/age retention target per category
            doctor_retention_max_age_secs: 1_209_600, // retain < 14 days old unless size-bound
            doctor_retention_max_bytes_per_category: 1_073_741_824, // 1 GiB floor, scaled to >= 5x live DB
            doctor_retention_alert_bytes: 5_368_709_120,            // warn at 5 GiB reclaimable
            doctor_retention_sweep_interval_secs: 3_600,            // hourly observe+alert sweep
            doctor_auto_reclaim_on_heal: true, // br-fx7sx: tidy debris after a successful heal

            // Periodic git health sweep
            health_sweep_enabled: true,
            health_sweep_interval_seconds: 900, // 15 minutes
            health_sweep_batch: 5,
            health_commit_coalescer_p99_degraded_ms: 15_000,
            boot_check_mode: "warn".to_string(),
            boot_auto_repair_enabled: false,

            // Memory pressure monitoring
            memory_warning_mb: 2048,  // 2 GB
            memory_critical_mb: 4096, // 4 GB
            memory_fatal_mb: 8192,    // 8 GB

            // HTTP
            http_host: "127.0.0.1".to_string(),
            http_port: 8765,
            http_path: "/mcp/".to_string(),
            http_bearer_token: None,
            http_allow_localhost_unauthenticated: false,
            http_request_log_enabled: false,

            // HTTP Supervisor tuning
            http_max_connections: 4096,
            http_drain_timeout_secs: 5,
            http_idle_timeout_secs: 15,
            http_probe_interval_secs: 2,
            http_probe_failure_threshold: 3,
            http_probe_startup_grace_secs: 15,
            http_probe_timeout_secs: 3,
            http_restart_backoff_min_ms: 200,
            http_restart_backoff_max_ms: 5_000,
            http_max_restart_failures: 10,

            // Rate Limiting
            http_rate_limit_enabled: false,
            http_rate_limit_backend: RateLimitBackend::Memory,
            http_rate_limit_per_minute: 60,
            http_rate_limit_tools_per_minute: 60,
            http_rate_limit_resources_per_minute: 120,
            http_rate_limit_tools_burst: 0,
            http_rate_limit_resources_burst: 0,
            http_rate_limit_redis_url: None,

            // JWT
            http_jwt_enabled: false,
            http_jwt_algorithms: vec!["HS256".to_string()],
            http_jwt_secret: None,
            http_jwt_jwks_url: None,
            http_jwt_audience: None,
            http_jwt_issuer: None,
            http_jwt_role_claim: "role".to_string(),

            // RBAC
            http_rbac_enabled: true,
            http_rbac_reader_roles: vec![
                "reader".to_string(),
                "read".to_string(),
                "ro".to_string(),
            ],
            http_rbac_writer_roles: vec![
                "writer".to_string(),
                "write".to_string(),
                "tools".to_string(),
                "rw".to_string(),
            ],
            http_rbac_default_role: "reader".to_string(),
            http_rbac_readonly_tools: vec![
                "health_check".to_string(),
                "whois".to_string(),
                "list_agents".to_string(),
                "search_messages".to_string(),
                "summarize_thread".to_string(),
                "list_contacts".to_string(),
                "fetch_inbox_events".to_string(),
                "get_message_delivery_receipt".to_string(),
                "fetch_inbox_product".to_string(),
                "search_messages_product".to_string(),
                "summarize_thread_product".to_string(),
            ],

            // CORS
            http_cors_enabled: true,
            http_cors_origins: vec![],
            http_cors_allow_credentials: false,
            http_cors_allow_methods: vec!["*".to_string()],
            http_cors_allow_headers: vec!["*".to_string()],

            // Extra Host header allow-list (loopback-only by default).
            http_allowed_hosts: vec![],

            // Contact & Messaging
            contact_enforcement_enabled: true,
            contact_auto_ttl_seconds: 86400, // 24 hours
            messaging_auto_register_recipients: true,
            messaging_auto_handshake_on_block: true,
            messaging_fail_closed_send_profile: false,
            messaging_session_identity: false,

            // Message size limits
            max_message_body_bytes: 1_048_576,   // 1 MiB
            max_attachment_bytes: 10_485_760,    // 10 MiB per attachment
            max_total_message_bytes: 20_971_520, // 20 MiB total (body + all attachments)
            max_subject_bytes: 1_024,            // 1 KiB

            // File Reservations
            file_reservations_cleanup_enabled: false,
            file_reservations_cleanup_interval_seconds: 60,
            file_reservation_inactivity_seconds: 1800, // 30 minutes
            file_reservation_activity_grace_seconds: 900, // 15 minutes
            file_reservations_enforcement_enabled: true,
            file_reservations_retention_days: 30,

            // Ack TTL warnings
            ack_ttl_enabled: false,
            ack_ttl_seconds: 1800,
            ack_ttl_scan_interval_seconds: 60,

            // Ack escalation
            ack_escalation_enabled: false,
            ack_escalation_mode: "log".to_string(),
            ack_escalation_claim_ttl_seconds: 3600,
            ack_escalation_claim_exclusive: false,
            ack_escalation_claim_holder_name: String::new(),

            // Search V3 rollout configuration
            search_rollout: SearchRolloutConfig::default(),

            // LLM
            llm_enabled: false,
            llm_default_model: "gpt-5.4".to_string(),
            llm_temperature: 0.2,
            llm_max_tokens: 512,

            // Notifications
            notifications_enabled: false,
            notifications_signals_dir: resolve_data_path(
                &dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".mcp_agent_mail"),
                "signals",
            ),
            notifications_include_metadata: true,
            notifications_debounce_ms: 100,

            // Tool filtering
            tool_filter: ToolFilterSettings::default(),

            // Registration proof gate (disabled by default)
            proof_gate: ProofGateConfig::default(),

            // Backpressure shedding
            backpressure_shedding_enabled: false,

            // Instrumentation
            instrumentation_enabled: false,
            instrumentation_slow_query_ms: 250,
            tools_log_enabled: true,
            tool_metrics_emit_enabled: false,
            tool_metrics_emit_interval_seconds: 60,

            // Retention / Quota
            retention_report_enabled: false,
            retention_report_interval_seconds: 3600,
            retention_max_age_days: 180,
            // Message pruning is opt-in (GH#273): 0 = report-only, never delete.
            messages_retention_days: 0,
            // Override via RETENTION_IGNORE_PROJECT_PATTERNS env var.
            retention_ignore_project_patterns: vec![
                "demo".to_string(),
                "test*".to_string(),
                "testproj*".to_string(),
                "testproject".to_string(),
                "backendproj*".to_string(),
                "frontendproj*".to_string(),
            ],
            quota_enabled: false,
            quota_attachments_limit_bytes: 0,
            quota_inbox_limit_count: 0,

            // TOON output format
            toon_bin: None,
            toon_stats_enabled: false,
            output_format_default: None,

            // Logging
            log_level: "info".to_string(),
            log_rich_enabled: true,
            log_tool_calls_enabled: true,
            log_tool_calls_result_max_chars: 2000,
            log_json_enabled: false,

            // Console / TUI layout + persistence
            console_persist_path: xdg_config_dir()
                .unwrap_or_else(|| {
                    dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".config")
                        .join(XDG_APP_DIR)
                })
                .join("config.env"),
            console_auto_save: true,
            console_interactive_enabled: true,
            console_ui_height_percent: 33,
            console_ui_anchor: ConsoleUiAnchor::Bottom,
            console_ui_auto_size: true,
            console_inline_auto_min_rows: 8,
            console_inline_auto_max_rows: 18,
            console_split_mode: ConsoleSplitMode::Inline,
            console_split_ratio_percent: 30,
            console_theme: ConsoleThemeId::CyberpunkAurora,
            tui_enabled: true,
            tui_dock_position: "right".to_string(),
            tui_dock_ratio_percent: 40,
            tui_dock_visible: true,
            tui_high_contrast: false,
            tui_key_hints: true,
            tui_reduced_motion: false,
            tui_screen_reader: false,
            tui_keymap_profile: "default".to_string(),
            tui_active_preset: "default".to_string(),
            tui_effects: true,
            tui_ambient: "subtle".to_string(),
            tui_debug: false,
            export_dir: resolve_data_path(
                &dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".mcp_agent_mail"),
                "exports",
            ),
            tui_thread_guides: None,
            tui_theme: "default".to_string(),
            tui_toast_enabled: true,
            tui_toast_severity: "info".to_string(),
            tui_toast_position: "top-right".to_string(),
            tui_toast_max_visible: 3,
            tui_toast_info_dismiss_secs: 5,
            tui_toast_warn_dismiss_secs: 8,
            tui_toast_error_dismiss_secs: 15,
            tui_git_segfault_toast_enabled: true,
            tui_coach_hints_enabled: true,
            tui_tick_strategy: "predictive".to_string(),
            // Matches the tuned in-tree inactive-screen cadence (the original
            // plan said 5, but the TUI was later re-tuned to 12 to stop
            // background churn; the Predictive fallback keeps that envelope).
            tui_tick_divisor: 12,
            tui_tick_persist: true,
            tui_tick_min_observations: 20,
            tui_tick_decay_factor: 0.85,
            atc_enabled: true,
            atc_probe_interval_secs: 120,
            atc_advisory_cooldown_secs: 300,
            atc_summary_interval_secs: 300,
            atc_safe_mode_recovery_count: 20,
            atc_eprocess_threshold: 20.0,
            atc_cusum_threshold: 5.0,
            atc_cusum_delta: 0.1,
            atc_ledger_capacity: 1000,
            atc_suspicion_k: 3.0,
            atc_write_mode: AtcWriteMode::Off,
            atc_experience_max_rows: 50_000,
            atc_retention_sweep_interval_secs: 900,

            // WBQ tuning
            wbq_channel_capacity: 8_192,
            wbq_drain_batch_cap: 256,
            wbq_flush_interval_ms: 100,
            wbq_enqueue_timeout_ms: 100,

            // Coalescer tuning
            coalescer_max_workers: 32,
            coalescer_queue_cap: 512,
        }
    }
}

/// Parsed settings and their user-file authority always belong to one generation.
#[derive(Default)]
struct ConfigGeneration {
    config: std::sync::RwLock<Option<Config>>,
    user_env: OnceLock<std::sync::Arc<UserEnvLoad>>,
}

static CONFIG_CACHE: std::sync::LazyLock<std::sync::RwLock<std::sync::Arc<ConfigGeneration>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(std::sync::Arc::default()));

thread_local! {
    // Config construction is synchronous. Pin the generation for all nested
    // environment lookups, including the final authority-error field.
    static CONFIG_GENERATION_SCOPE: std::cell::RefCell<Option<std::sync::Arc<ConfigGeneration>>> =
        const { std::cell::RefCell::new(None) };
}

fn current_config_generation() -> std::sync::Arc<ConfigGeneration> {
    CONFIG_GENERATION_SCOPE
        .with(|scope| scope.borrow().clone())
        .unwrap_or_else(|| {
            CONFIG_CACHE
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
}

struct ConfigGenerationGuard {
    previous: Option<std::sync::Arc<ConfigGeneration>>,
}

impl ConfigGenerationGuard {
    fn enter(generation: std::sync::Arc<ConfigGeneration>) -> Self {
        let previous = CONFIG_GENERATION_SCOPE.with(|scope| scope.replace(Some(generation)));
        Self { previous }
    }
}

impl Drop for ConfigGenerationGuard {
    fn drop(&mut self) {
        CONFIG_GENERATION_SCOPE.with(|scope| scope.replace(self.previous.take()));
    }
}

fn test_config_env_overrides_active() -> bool {
    let process_overrides_empty = process_env_overrides()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty();
    !process_overrides_empty
}

fn global_config_cache_get() -> Config {
    global_config_cache_get_with_hook(|| {})
}

fn global_config_cache_get_with_hook(after_snapshot: impl FnOnce()) -> Config {
    if test_config_env_overrides_active() {
        return Config::from_env_with_generation_hook(after_snapshot);
    }

    let generation = current_config_generation();
    // Fast path: read lock, return clone if present
    {
        let guard = generation
            .config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref c) = *guard {
            return c.clone();
        }
    }
    // Slow path: build outside the write lock so recursive `Config::get()`
    // calls during `from_env()` cannot deadlock on this cache.
    let fresh = {
        let _scope = ConfigGenerationGuard::enter(std::sync::Arc::clone(&generation));
        Config::from_env_with_generation_hook(after_snapshot)
    };
    // A reset can replace the global generation while this build is in flight.
    // Publish only to the captured generation, never into its successor.
    let mut guard = generation
        .config
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ref cached) = *guard {
        return cached.clone();
    }
    *guard = Some(fresh.clone());
    fresh
}

fn global_config_cache_reset() {
    let mut guard = CONFIG_CACHE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = std::sync::Arc::default();
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redact secret fields to prevent accidental credential leakage in logs.
        f.debug_struct("Config")
            .field("app_environment", &self.app_environment)
            .field("user_env_authority_error", &self.user_env_authority_error)
            .field("database_url", &redact_db_url(&self.database_url))
            .field("cache_profile", &self.cache_profile)
            .field("database_cache_budget_kb", &self.database_cache_budget_kb)
            .field(
                "read_cache_entries_per_category",
                &self.read_cache_entries_per_category,
            )
            .field("http_host", &self.http_host)
            .field("http_port", &self.http_port)
            .field("http_path", &self.http_path)
            .field(
                "http_bearer_token",
                &self.http_bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "http_jwt_secret",
                &self.http_jwt_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("storage_root", &self.storage_root)
            .field("ephemeral_mode", &self.ephemeral_mode)
            .field("ephemeral_root", &self.ephemeral_root)
            .field("health_sweep_enabled", &self.health_sweep_enabled)
            .field(
                "health_sweep_interval_seconds",
                &self.health_sweep_interval_seconds,
            )
            .field("health_sweep_batch", &self.health_sweep_batch)
            .field(
                "health_commit_coalescer_p99_degraded_ms",
                &self.health_commit_coalescer_p99_degraded_ms,
            )
            .field("boot_check_mode", &self.boot_check_mode)
            .field("boot_auto_repair_enabled", &self.boot_auto_repair_enabled)
            .field("log_level", &self.log_level)
            .field("tui_enabled", &self.tui_enabled)
            .finish_non_exhaustive()
    }
}

impl Config {
    fn apply_environment_defaults(&mut self) {
        let is_dev = self.app_environment == AppEnvironment::Development;
        self.http_cors_enabled = is_dev;
    }

    /// Parse process environment variables using the current user-file generation.
    ///
    /// User-file values and authority errors stay pinned for the whole parse.
    /// Call [`Config::reset_cached`] after replacing or repairing `config.env`
    /// to reload that file; calling `from_env` alone retains its cached authority.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_env_with_generation_hook(|| {})
    }

    #[allow(clippy::too_many_lines)]
    fn from_env_with_generation_hook(after_snapshot: impl FnOnce()) -> Self {
        let _scope = ConfigGenerationGuard::enter(current_config_generation());
        // Load before the hook so tests can pause a real in-flight snapshot.
        // Production uses a no-op; every field still follows this same path.
        let _user_env = user_env_load();
        after_snapshot();
        let mut config = Self::default();

        // Interface mode is stamped by the binary at startup (ADR-001).
        // Config::from_env intentionally does not read any INTERFACE_MODE env var.

        // Application
        if let Some(v) = env_value("APP_ENVIRONMENT") {
            config.app_environment = match v.to_lowercase().as_str() {
                "production" | "prod" => AppEnvironment::Production,
                _ => AppEnvironment::Development,
            };
        }
        // Align CORS default with legacy behavior: enabled in development, disabled in production.
        config.apply_environment_defaults();
        let worktrees_enabled = env_bool("WORKTREES_ENABLED", config.worktrees_enabled);
        let git_identity_enabled = env_bool("GIT_IDENTITY_ENABLED", false);
        config.worktrees_enabled = worktrees_enabled || git_identity_enabled;
        if let Some(v) = env_value("PROJECT_IDENTITY_MODE") {
            config.project_identity_mode = match v.trim().to_lowercase().as_str() {
                "git-remote" => ProjectIdentityMode::GitRemote,
                "git-common-dir" => ProjectIdentityMode::GitCommonDir,
                "git-toplevel" => ProjectIdentityMode::GitToplevel,
                _ => ProjectIdentityMode::Dir,
            };
        }
        if let Some(v) = env_value("PROJECT_IDENTITY_REMOTE") {
            config.project_identity_remote = v;
        }

        // Database
        // Use infra_env_value to prevent a project-local .env from
        // hijacking the database path -- DATABASE_URL is infra-level.
        if let Some(v) = infra_env_value("DATABASE_URL") {
            config.database_url = v;
        }
        config.database_pool_size = env_usize_opt("DATABASE_POOL_SIZE");
        config.database_max_overflow = env_usize_opt("DATABASE_MAX_OVERFLOW");
        config.database_pool_timeout = env_u64_opt("DATABASE_POOL_TIMEOUT");
        if let Some(v) = env_value("AM_CACHE_PROFILE") {
            config.cache_profile = CacheProfile::parse(&v);
            config.database_cache_budget_kb = config.cache_profile.database_cache_budget_kb();
            config.read_cache_entries_per_category =
                config.cache_profile.read_cache_entries_per_category();
        }
        config.database_cache_budget_kb = env_value("DATABASE_CACHE_BUDGET_KB")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(config.database_cache_budget_kb)
            .clamp(16_384, 4_194_304); // 16 MiB .. 4 GiB
        config.read_cache_entries_per_category = env_value("AM_READ_CACHE_ENTRIES_PER_CATEGORY")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(config.read_cache_entries_per_category)
            .clamp(1_024, 1_048_576);
        config.integrity_check_on_startup = env_bool(
            "INTEGRITY_CHECK_ON_STARTUP",
            config.integrity_check_on_startup,
        );
        config.integrity_check_interval_hours = env_u64(
            "INTEGRITY_CHECK_INTERVAL_HOURS",
            config.integrity_check_interval_hours,
        );
        config.integrity_guard_enabled =
            env_bool("INTEGRITY_GUARD_ENABLED", config.integrity_guard_enabled);
        config.integrity_quick_check_interval_seconds = env_u64(
            "INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS",
            config.integrity_quick_check_interval_seconds,
        )
        .max(1);

        // Periodic SQLite maintenance knobs (bead K4). Each interval is in
        // seconds; 0 disables that op (and `DB_MAINTENANCE_ENABLED=false`
        // disables the whole maintenance cycle).
        config.db_maintenance_enabled =
            env_bool("DB_MAINTENANCE_ENABLED", config.db_maintenance_enabled);
        config.db_checkpoint_interval_secs = env_u64(
            "DB_CHECKPOINT_INTERVAL_SECS",
            config.db_checkpoint_interval_secs,
        );
        config.db_analyze_interval_secs =
            env_u64("DB_ANALYZE_INTERVAL_SECS", config.db_analyze_interval_secs);
        config.db_vacuum_interval_secs =
            env_u64("DB_VACUUM_INTERVAL_SECS", config.db_vacuum_interval_secs);
        config.db_journal_size_limit_bytes = env_u64(
            "DB_JOURNAL_SIZE_LIMIT_BYTES",
            config.db_journal_size_limit_bytes,
        );

        // Doctor recovery-debris retention (br-mudrv, GH#210). Count/age rules
        // select stale artifacts; the optional byte ceiling independently
        // selects oversized incident artifacts for move-only reclamation.
        // `DOCTOR_RETENTION_ENABLED=false` disables the background alert sweep.
        config.doctor_retention_enabled =
            env_bool("DOCTOR_RETENTION_ENABLED", config.doctor_retention_enabled);
        config.doctor_retention_keep_min = env_u64(
            "DOCTOR_RETENTION_KEEP_MIN",
            config.doctor_retention_keep_min,
        );
        config.doctor_retention_max_age_secs = env_u64(
            "DOCTOR_RETENTION_MAX_AGE_SECS",
            config.doctor_retention_max_age_secs,
        );
        config.doctor_retention_max_bytes_per_category = env_u64(
            "DOCTOR_RETENTION_MAX_BYTES_PER_CATEGORY",
            config.doctor_retention_max_bytes_per_category,
        );
        config.doctor_retention_alert_bytes = env_u64(
            "DOCTOR_RETENTION_ALERT_BYTES",
            config.doctor_retention_alert_bytes,
        );
        config.doctor_retention_sweep_interval_secs = env_u64(
            "DOCTOR_RETENTION_SWEEP_INTERVAL_SECS",
            config.doctor_retention_sweep_interval_secs,
        );
        config.doctor_auto_reclaim_on_heal = env_bool(
            "DOCTOR_AUTO_RECLAIM_ON_HEAL",
            config.doctor_auto_reclaim_on_heal,
        );

        // FrankenSQLite MVCC
        config.fsqlite_concurrent_mode =
            env_bool("FSQLITE_CONCURRENT_MODE", config.fsqlite_concurrent_mode);
        config.fsqlite_concurrent_retries = env_u64(
            "FSQLITE_CONCURRENT_RETRIES",
            config.fsqlite_concurrent_retries,
        );

        // Storage
        // Use infra_env_value to prevent a project-local .env from
        // hijacking the storage directory -- STORAGE_ROOT is infra-level.
        if let Some(v) = infra_env_value("STORAGE_ROOT") {
            config.storage_root = PathBuf::from(shellexpand::tilde(&v).into_owned());
        }
        if let Some(v) = env_value("GIT_AUTHOR_NAME") {
            config.git_author_name = v;
        }
        if let Some(v) = env_value("GIT_AUTHOR_EMAIL") {
            config.git_author_email = v;
        }
        config.inline_image_max_bytes =
            env_usize("INLINE_IMAGE_MAX_BYTES", config.inline_image_max_bytes);
        config.convert_images = env_bool("CONVERT_IMAGES", config.convert_images);
        config.keep_original_images = env_bool("KEEP_ORIGINAL_IMAGES", config.keep_original_images);
        config.allow_absolute_attachment_paths = env_bool(
            "ALLOW_ABSOLUTE_ATTACHMENT_PATHS",
            config.allow_absolute_attachment_paths,
        );
        // These settings select the mailbox just like STORAGE_ROOT. A checkout's
        // .env must not be able to opt into sharing or choose the destination.
        config.allow_ephemeral_projects_in_default_storage =
            infra_env_value("ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE")
                .is_some_and(|value| parse_bool(&value, false));

        // Ephemeral isolation
        if let Some(v) = infra_env_value("AM_EPHEMERAL_MODE") {
            config.ephemeral_mode = crate::ephemeral::EphemeralMode::from_str_lossy(&v);
        }
        // Legacy compat: ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE=true → Deny mode
        if config.allow_ephemeral_projects_in_default_storage
            && config.ephemeral_mode == crate::ephemeral::EphemeralMode::Auto
        {
            config.ephemeral_mode = crate::ephemeral::EphemeralMode::Deny;
        }
        if let Some(v) = infra_env_value("AM_EPHEMERAL_ROOT") {
            config.ephemeral_root = Some(std::path::PathBuf::from(
                shellexpand::tilde(&v).into_owned(),
            ));
        }

        // Disk space monitoring
        config.disk_space_monitor_enabled = env_bool(
            "DISK_SPACE_MONITOR_ENABLED",
            config.disk_space_monitor_enabled,
        );
        config.disk_space_warning_mb =
            env_u64("DISK_SPACE_WARNING_MB", config.disk_space_warning_mb);
        config.disk_space_critical_mb =
            env_u64("DISK_SPACE_CRITICAL_MB", config.disk_space_critical_mb);
        config.disk_space_fatal_mb = env_u64("DISK_SPACE_FATAL_MB", config.disk_space_fatal_mb);
        config.disk_space_check_interval_seconds = env_u64(
            "DISK_SPACE_CHECK_INTERVAL_SECONDS",
            config.disk_space_check_interval_seconds,
        );

        // Archive git maintenance
        config.archive_maintenance_enabled = !env_truthy("AM_ARCHIVE_MAINTENANCE_DISABLED");
        {
            const MIN_MAINTENANCE_INTERVAL_SECS: u64 = 60;
            const MAX_MAINTENANCE_INTERVAL_SECS: u64 = 86_400;
            let raw = env_u64(
                "AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS",
                config.archive_maintenance_interval_secs,
            );
            if !(MIN_MAINTENANCE_INTERVAL_SECS..=MAX_MAINTENANCE_INTERVAL_SECS).contains(&raw) {
                tracing::warn!(
                    raw,
                    min = MIN_MAINTENANCE_INTERVAL_SECS,
                    max = MAX_MAINTENANCE_INTERVAL_SECS,
                    "AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS out of bounds; clamping"
                );
            }
            config.archive_maintenance_interval_secs =
                raw.clamp(MIN_MAINTENANCE_INTERVAL_SECS, MAX_MAINTENANCE_INTERVAL_SECS);
        }

        // Periodic git health sweep
        config.health_sweep_enabled =
            env_bool("AM_HEALTH_SWEEP_ENABLED", config.health_sweep_enabled);
        config.health_sweep_interval_seconds = env_u64(
            "AM_HEALTH_SWEEP_INTERVAL_SEC",
            config.health_sweep_interval_seconds,
        )
        .max(1);
        config.health_sweep_batch =
            env_usize("AM_HEALTH_SWEEP_BATCH", config.health_sweep_batch).max(1);
        config.health_commit_coalescer_p99_degraded_ms = env_u64(
            "AM_HEALTH_COMMIT_COALESCER_P99_DEGRADED_MS",
            config.health_commit_coalescer_p99_degraded_ms,
        )
        .clamp(1, ECOSYSTEM_CLIENT_DEADLINE_MS);

        // Boot-time archive integrity check
        if let Some(raw_mode) = env_value("AM_BOOT_CHECK_MODE") {
            let normalized = raw_mode.trim().to_ascii_lowercase();
            config.boot_check_mode = match normalized.as_str() {
                "warn" | "abort" => normalized,
                "auto_repair" => {
                    if env_value("AM_BOOT_AUTO_REPAIR").as_deref()
                        == Some(BOOT_AUTO_REPAIR_GATE_VALUE)
                    {
                        config.boot_auto_repair_enabled = true;
                        normalized
                    } else {
                        tracing::error!(
                            target: "mcp_agent_mail::boot_check",
                            repo_slug = "config",
                            caller = "Config::from_env",
                            args_hash = "0000000000000000000000000000000000000000000000000000000000000000",
                            duration_ms = 0_u64,
                            outcome = "error",
                            git_version = "n/a",
                            mode = %normalized,
                            "boot_check_auto_repair_gate_violated"
                        );
                        "warn".to_string()
                    }
                }
                _ => {
                    tracing::warn!(
                        target: "mcp_agent_mail::config",
                        raw_mode = %raw_mode,
                        "invalid_boot_check_mode_defaulting_to_warn"
                    );
                    "warn".to_string()
                }
            };
        }

        // Memory pressure monitoring
        config.memory_warning_mb = env_u64("MEMORY_WARNING_MB", config.memory_warning_mb);
        config.memory_critical_mb = env_u64("MEMORY_CRITICAL_MB", config.memory_critical_mb);
        config.memory_fatal_mb = env_u64("MEMORY_FATAL_MB", config.memory_fatal_mb);

        // HTTP
        if let Some(v) = env_value("HTTP_HOST") {
            config.http_host = v;
        }
        config.http_port = env_u16("HTTP_PORT", config.http_port);
        if let Some(v) = env_value("HTTP_PATH") {
            config.http_path = normalize_http_path(&v);
        }
        // Service managers carry only this path, never the credential itself.
        // An explicitly selected file is authoritative even when an inline
        // token is also present; unreadable credentials must not downgrade the
        // loopback server to its intentionally supported no-auth mode.
        match configured_http_bearer_token_file() {
            Ok(Some(token)) => config.http_bearer_token = Some(token),
            Ok(None) => {
                config.http_bearer_token =
                    full_env_value("HTTP_BEARER_TOKEN").filter(|s| !s.is_empty());
            }
            Err(error) => config.user_env_authority_error = Some(error.to_string()),
        }
        config.http_allow_localhost_unauthenticated = env_bool(
            "HTTP_ALLOW_LOCALHOST_UNAUTHENTICATED",
            config.http_allow_localhost_unauthenticated,
        );
        config.http_request_log_enabled =
            env_bool("HTTP_REQUEST_LOG_ENABLED", config.http_request_log_enabled);

        // HTTP Supervisor tuning
        config.http_max_connections =
            env_usize("AM_HTTP_MAX_CONNECTIONS", config.http_max_connections).max(16);
        config.http_drain_timeout_secs =
            env_u64("AM_HTTP_DRAIN_TIMEOUT_SECS", config.http_drain_timeout_secs).max(1);
        config.http_idle_timeout_secs =
            env_u64("AM_HTTP_IDLE_TIMEOUT_SECS", config.http_idle_timeout_secs).max(2);
        config.http_probe_interval_secs = env_u64(
            "AM_HTTP_PROBE_INTERVAL_SECS",
            config.http_probe_interval_secs,
        )
        .max(1);
        config.http_probe_failure_threshold = env_u64(
            "AM_HTTP_PROBE_FAILURE_THRESHOLD",
            u64::from(config.http_probe_failure_threshold),
        )
        .clamp(1, 100) as u32;
        config.http_probe_startup_grace_secs = env_u64(
            "AM_HTTP_PROBE_STARTUP_GRACE_SECS",
            config.http_probe_startup_grace_secs,
        )
        .max(1);
        config.http_probe_timeout_secs =
            env_u64("AM_HTTP_PROBE_TIMEOUT_SECS", config.http_probe_timeout_secs).max(1);
        config.http_restart_backoff_min_ms = env_u64(
            "AM_HTTP_RESTART_BACKOFF_MIN_MS",
            config.http_restart_backoff_min_ms,
        )
        .max(50);
        config.http_restart_backoff_max_ms = env_u64(
            "AM_HTTP_RESTART_BACKOFF_MAX_MS",
            config.http_restart_backoff_max_ms,
        )
        .max(config.http_restart_backoff_min_ms);
        config.http_max_restart_failures = env_u64(
            "AM_HTTP_MAX_RESTART_FAILURES",
            u64::from(config.http_max_restart_failures),
        )
        .clamp(1, 1000) as u32;

        // Rate Limiting
        config.http_rate_limit_enabled =
            env_bool("HTTP_RATE_LIMIT_ENABLED", config.http_rate_limit_enabled);
        if let Some(v) = env_value("HTTP_RATE_LIMIT_BACKEND") {
            config.http_rate_limit_backend = match v.trim().to_lowercase().as_str() {
                "redis" => RateLimitBackend::Redis,
                _ => RateLimitBackend::Memory,
            };
        }
        config.http_rate_limit_per_minute = env_u32(
            "HTTP_RATE_LIMIT_PER_MINUTE",
            config.http_rate_limit_per_minute,
        );
        config.http_rate_limit_tools_per_minute = env_u32(
            "HTTP_RATE_LIMIT_TOOLS_PER_MINUTE",
            config.http_rate_limit_tools_per_minute,
        );
        config.http_rate_limit_resources_per_minute = env_u32(
            "HTTP_RATE_LIMIT_RESOURCES_PER_MINUTE",
            config.http_rate_limit_resources_per_minute,
        );
        config.http_rate_limit_tools_burst = env_u32(
            "HTTP_RATE_LIMIT_TOOLS_BURST",
            config.http_rate_limit_tools_burst,
        );
        config.http_rate_limit_resources_burst = env_u32(
            "HTTP_RATE_LIMIT_RESOURCES_BURST",
            config.http_rate_limit_resources_burst,
        );
        config.http_rate_limit_redis_url =
            env_value("HTTP_RATE_LIMIT_REDIS_URL").filter(|s| !s.is_empty());

        // JWT
        config.http_jwt_enabled = env_bool("HTTP_JWT_ENABLED", config.http_jwt_enabled);
        if let Some(v) = env_value("HTTP_JWT_ALGORITHMS") {
            config.http_jwt_algorithms = parse_csv(&v);
        }
        config.http_jwt_secret = env_value("HTTP_JWT_SECRET").filter(|s| !s.is_empty());
        config.http_jwt_jwks_url = env_value("HTTP_JWT_JWKS_URL").filter(|s| !s.is_empty());
        config.http_jwt_audience = env_value("HTTP_JWT_AUDIENCE").filter(|s| !s.is_empty());
        config.http_jwt_issuer = env_value("HTTP_JWT_ISSUER").filter(|s| !s.is_empty());
        if let Some(v) = env_value("HTTP_JWT_ROLE_CLAIM") {
            config.http_jwt_role_claim = v;
        }

        // RBAC
        config.http_rbac_enabled = env_bool("HTTP_RBAC_ENABLED", config.http_rbac_enabled);
        if let Some(v) = env_value("HTTP_RBAC_READER_ROLES") {
            config.http_rbac_reader_roles = parse_csv(&v);
        }
        if let Some(v) = env_value("HTTP_RBAC_WRITER_ROLES") {
            config.http_rbac_writer_roles = parse_csv(&v);
        }
        if let Some(v) = env_value("HTTP_RBAC_DEFAULT_ROLE") {
            config.http_rbac_default_role = v;
        }
        if let Some(v) = env_value("HTTP_RBAC_READONLY_TOOLS") {
            config.http_rbac_readonly_tools = parse_csv(&v);
        }

        // CORS
        config.http_cors_enabled = env_bool("HTTP_CORS_ENABLED", config.http_cors_enabled);
        if let Some(v) = env_value("HTTP_CORS_ORIGINS") {
            config.http_cors_origins = parse_csv(&v);
        }
        config.http_cors_allow_credentials = env_bool(
            "HTTP_CORS_ALLOW_CREDENTIALS",
            config.http_cors_allow_credentials,
        );
        if let Some(v) = env_value("HTTP_CORS_ALLOW_METHODS") {
            config.http_cors_allow_methods = parse_csv(&v);
        }
        if let Some(v) = env_value("HTTP_CORS_ALLOW_HEADERS") {
            config.http_cors_allow_headers = parse_csv(&v);
        }

        // Extra HTTP Host header allow-list (additive; loopback-only default).
        if let Some(v) = env_value("HTTP_ALLOWED_HOSTS") {
            config.http_allowed_hosts = parse_csv(&v);
        }

        // Contact & Messaging
        config.contact_enforcement_enabled = env_bool(
            "CONTACT_ENFORCEMENT_ENABLED",
            config.contact_enforcement_enabled,
        );
        config.contact_auto_ttl_seconds =
            env_u64("CONTACT_AUTO_TTL_SECONDS", config.contact_auto_ttl_seconds);
        config.messaging_auto_register_recipients = env_bool(
            "MESSAGING_AUTO_REGISTER_RECIPIENTS",
            config.messaging_auto_register_recipients,
        );
        config.messaging_auto_handshake_on_block = env_bool(
            "MESSAGING_AUTO_HANDSHAKE_ON_BLOCK",
            config.messaging_auto_handshake_on_block,
        );
        config.messaging_fail_closed_send_profile = env_bool(
            "MESSAGING_FAIL_CLOSED_SEND_PROFILE",
            config.messaging_fail_closed_send_profile,
        );
        config.messaging_session_identity = env_bool(
            "MESSAGING_SESSION_IDENTITY",
            config.messaging_session_identity,
        );

        // Message size limits
        config.max_message_body_bytes =
            env_usize("MAX_MESSAGE_BODY_BYTES", config.max_message_body_bytes);
        config.max_attachment_bytes =
            env_usize("MAX_ATTACHMENT_BYTES", config.max_attachment_bytes);
        config.max_total_message_bytes =
            env_usize("MAX_TOTAL_MESSAGE_BYTES", config.max_total_message_bytes);
        config.max_subject_bytes = env_usize("MAX_SUBJECT_BYTES", config.max_subject_bytes);

        // File Reservations
        config.file_reservations_cleanup_enabled = env_bool(
            "FILE_RESERVATIONS_CLEANUP_ENABLED",
            config.file_reservations_cleanup_enabled,
        );
        config.file_reservations_cleanup_interval_seconds = env_u64(
            "FILE_RESERVATIONS_CLEANUP_INTERVAL_SECONDS",
            config.file_reservations_cleanup_interval_seconds,
        );
        config.file_reservation_inactivity_seconds = env_u64(
            "FILE_RESERVATION_INACTIVITY_SECONDS",
            config.file_reservation_inactivity_seconds,
        );
        config.file_reservation_activity_grace_seconds = env_u64(
            "FILE_RESERVATION_ACTIVITY_GRACE_SECONDS",
            config.file_reservation_activity_grace_seconds,
        );
        config.file_reservations_enforcement_enabled = env_bool(
            "FILE_RESERVATIONS_ENFORCEMENT_ENABLED",
            config.file_reservations_enforcement_enabled,
        );
        config.file_reservations_retention_days = env_u64(
            "FILE_RESERVATIONS_RETENTION_DAYS",
            config.file_reservations_retention_days,
        );

        // Ack TTL warnings
        config.ack_ttl_enabled = env_bool("ACK_TTL_ENABLED", config.ack_ttl_enabled);
        config.ack_ttl_seconds = env_u64("ACK_TTL_SECONDS", config.ack_ttl_seconds);
        config.ack_ttl_scan_interval_seconds = env_u64(
            "ACK_TTL_SCAN_INTERVAL_SECONDS",
            config.ack_ttl_scan_interval_seconds,
        );

        // Ack escalation
        config.ack_escalation_enabled =
            env_bool("ACK_ESCALATION_ENABLED", config.ack_escalation_enabled);
        if let Some(v) = env_value("ACK_ESCALATION_MODE") {
            config.ack_escalation_mode = v;
        }
        config.ack_escalation_claim_ttl_seconds = env_u64(
            "ACK_ESCALATION_CLAIM_TTL_SECONDS",
            config.ack_escalation_claim_ttl_seconds,
        );
        config.ack_escalation_claim_exclusive = env_bool(
            "ACK_ESCALATION_CLAIM_EXCLUSIVE",
            config.ack_escalation_claim_exclusive,
        );
        if let Some(v) = env_value("ACK_ESCALATION_CLAIM_HOLDER_NAME") {
            config.ack_escalation_claim_holder_name = v;
        }

        // Search V3 rollout configuration
        // Primary engine: AM_SEARCH_ENGINE (legacy | lexical | semantic | hybrid | auto)
        if let Some(v) = env_value("AM_SEARCH_ENGINE").or_else(|| env_value("SEARCH_ENGINE")) {
            config.search_rollout.engine = SearchEngine::parse(&v);
        }
        // Shadow mode: AM_SEARCH_SHADOW_MODE (off | log_only | compare)
        if let Some(v) = env_value("AM_SEARCH_SHADOW_MODE") {
            config.search_rollout.shadow_mode = SearchShadowMode::parse(&v);
        }
        // Kill switches
        config.search_rollout.semantic_enabled = env_bool(
            "AM_SEARCH_SEMANTIC_ENABLED",
            config.search_rollout.semantic_enabled,
        );
        config.search_rollout.rerank_enabled = env_bool(
            "AM_SEARCH_RERANK_ENABLED",
            config.search_rollout.rerank_enabled,
        );
        config.search_rollout.diversity_enabled = env_bool(
            "AM_SEARCH_DIVERSITY_ENABLED",
            config.search_rollout.diversity_enabled,
        );
        config.search_rollout.fallback_on_error = env_bool(
            "AM_SEARCH_FALLBACK_ON_ERROR",
            config.search_rollout.fallback_on_error,
        );
        // Per-surface engine overrides: AM_SEARCH_ENGINE_FOR_<TOOL_NAME>
        // e.g., AM_SEARCH_ENGINE_FOR_SEARCH_MESSAGES=hybrid
        // Inspect only UTF-8 overrides; an unrelated malformed environment
        // value must not panic before a recorded credential error is returned.
        for (key, value) in env::vars_os() {
            if let Some(tool_name) = key
                .to_str()
                .and_then(|key| key.strip_prefix("AM_SEARCH_ENGINE_FOR_"))
                && let Some(value) = value.to_str()
            {
                let tool_name = tool_name.to_lowercase();
                let engine = SearchEngine::parse(value);
                config
                    .search_rollout
                    .surface_overrides
                    .insert(tool_name, engine);
            }
        }

        // LLM
        config.llm_enabled = env_bool("LLM_ENABLED", config.llm_enabled);
        let llm_model_explicit = env_value("LLM_DEFAULT_MODEL");
        if let Some(v) = llm_model_explicit {
            config.llm_default_model = v;
        } else if config.llm_enabled {
            eprintln!(
                "[warn] LLM_ENABLED=true but LLM_DEFAULT_MODEL is not set; \
                 using compiled default '{}' which may be outdated. \
                 Set LLM_DEFAULT_MODEL explicitly to suppress this warning.",
                config.llm_default_model,
            );
        }
        config.llm_temperature = env_f64("LLM_TEMPERATURE", config.llm_temperature);
        config.llm_max_tokens = env_u32("LLM_MAX_TOKENS", config.llm_max_tokens);

        // Notifications
        config.notifications_enabled =
            env_bool("NOTIFICATIONS_ENABLED", config.notifications_enabled);
        if let Some(v) = env_value("NOTIFICATIONS_SIGNALS_DIR") {
            config.notifications_signals_dir = PathBuf::from(shellexpand::tilde(&v).into_owned());
        }
        config.notifications_include_metadata = env_bool(
            "NOTIFICATIONS_INCLUDE_METADATA",
            config.notifications_include_metadata,
        );
        config.notifications_debounce_ms = env_u64(
            "NOTIFICATIONS_DEBOUNCE_MS",
            config.notifications_debounce_ms,
        );

        // Backpressure shedding
        config.backpressure_shedding_enabled = env_bool(
            "BACKPRESSURE_SHEDDING_ENABLED",
            config.backpressure_shedding_enabled,
        );

        // Instrumentation
        config.instrumentation_enabled =
            env_bool("INSTRUMENTATION_ENABLED", config.instrumentation_enabled);
        config.instrumentation_slow_query_ms = env_u64(
            "INSTRUMENTATION_SLOW_QUERY_MS",
            config.instrumentation_slow_query_ms,
        );
        config.tools_log_enabled = env_bool("TOOLS_LOG_ENABLED", config.tools_log_enabled);
        config.tool_metrics_emit_enabled = env_bool(
            "TOOL_METRICS_EMIT_ENABLED",
            config.tool_metrics_emit_enabled,
        );
        config.tool_metrics_emit_interval_seconds = env_u64(
            "TOOL_METRICS_EMIT_INTERVAL_SECONDS",
            config.tool_metrics_emit_interval_seconds,
        );

        // Retention / Quota
        config.retention_report_enabled =
            env_bool("RETENTION_REPORT_ENABLED", config.retention_report_enabled);
        config.retention_report_interval_seconds = env_u64(
            "RETENTION_REPORT_INTERVAL_SECONDS",
            config.retention_report_interval_seconds,
        );
        config.retention_max_age_days =
            env_u64("RETENTION_MAX_AGE_DAYS", config.retention_max_age_days);
        config.messages_retention_days =
            env_u64("MESSAGES_RETENTION_DAYS", config.messages_retention_days);
        if let Some(v) = env_value("RETENTION_IGNORE_PROJECT_PATTERNS") {
            config.retention_ignore_project_patterns = parse_csv(&v);
        }
        config.quota_enabled = env_bool("QUOTA_ENABLED", config.quota_enabled);
        config.quota_attachments_limit_bytes = env_u64(
            "QUOTA_ATTACHMENTS_LIMIT_BYTES",
            config.quota_attachments_limit_bytes,
        );
        config.quota_inbox_limit_count =
            env_u64("QUOTA_INBOX_LIMIT_COUNT", config.quota_inbox_limit_count);

        // Tool filtering
        config.tool_filter.enabled = env_bool("TOOLS_FILTER_ENABLED", config.tool_filter.enabled);
        if let Some(v) = env_value("TOOLS_FILTER_PROFILE") {
            config.tool_filter.profile = normalize_tool_filter_profile(&v);
        }
        if let Some(v) = env_value("TOOLS_FILTER_MODE") {
            config.tool_filter.mode = normalize_tool_filter_mode(&v);
        }
        if let Some(v) = env_value("TOOLS_FILTER_CLUSTERS") {
            config.tool_filter.clusters = parse_csv(&v);
        }
        if let Some(v) = env_value("TOOLS_FILTER_TOOLS") {
            config.tool_filter.tools = parse_csv(&v);
        }

        // Registration proof gate (optional cryptographic gate; default off).
        // When disabled these have zero effect; registration is unchanged.
        config.proof_gate.enabled = env_bool(
            "AM_REGISTRATION_PROOF_GATE_ENABLED",
            config.proof_gate.enabled,
        );
        if let Some(v) = env_value("AM_REGISTRATION_PROOF_TRUSTED_KEYS") {
            config.proof_gate.trusted_keys = parse_csv(&v);
        }
        config.proof_gate.max_lifetime_seconds = env_u64(
            "AM_REGISTRATION_PROOF_MAX_LIFETIME_SECONDS",
            config.proof_gate.max_lifetime_seconds,
        );
        config.proof_gate.clock_skew_seconds = env_u64(
            "AM_REGISTRATION_PROOF_CLOCK_SKEW_SECONDS",
            config.proof_gate.clock_skew_seconds,
        );
        config.proof_gate.require_nonce = env_bool(
            "AM_REGISTRATION_PROOF_REQUIRE_NONCE",
            config.proof_gate.require_nonce,
        );

        // TOON output format
        // Encoder binary: TOON_TRU_BIN > TOON_BIN > None (will use default "toon")
        config.toon_bin = env_value("TOON_TRU_BIN")
            .map(|v| v.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                env_value("TOON_BIN")
                    .map(|v| v.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
        config.toon_stats_enabled = env_bool("TOON_STATS", config.toon_stats_enabled);
        // Output format default: MCP_AGENT_MAIL_OUTPUT_FORMAT > TOON_DEFAULT_FORMAT > None
        config.output_format_default = env_value("MCP_AGENT_MAIL_OUTPUT_FORMAT")
            .map(|v| v.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                env_value("TOON_DEFAULT_FORMAT")
                    .map(|v| v.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
            });

        // Logging
        if let Some(v) = env_value("LOG_LEVEL") {
            match normalize_log_level(&v) {
                Some(level) => config.log_level = level.to_string(),
                None => eprintln!(
                    "[warn] LOG_LEVEL={v:?} is not one of trace, debug, info, warn, error, off; \
                     using '{}'",
                    config.log_level,
                ),
            }
        }
        config.log_rich_enabled = env_bool("LOG_RICH_ENABLED", config.log_rich_enabled);
        config.log_tool_calls_enabled =
            env_bool("LOG_TOOL_CALLS_ENABLED", config.log_tool_calls_enabled);
        config.log_tool_calls_result_max_chars = env_usize(
            "LOG_TOOL_CALLS_RESULT_MAX_CHARS",
            config.log_tool_calls_result_max_chars,
        );
        config.log_json_enabled = env_bool("LOG_JSON_ENABLED", config.log_json_enabled);

        // Console / TUI layout + persistence
        //
        // Console layout is a *user preference* and must not require editing a repo `.env`.
        // For `CONSOLE_*` keys we read:
        //   real env > user config envfile > defaults
        // and we do NOT fall back to working-directory `.env`.
        if let Some(v) = real_env_value("CONSOLE_PERSIST_PATH") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                config.console_persist_path =
                    PathBuf::from(shellexpand::tilde(trimmed).into_owned());
            }
        }
        let persisted_console = load_dotenv_file(&config.console_persist_path);
        let console_value = |key: &str| -> Option<String> {
            real_env_value(key)
                .or_else(|| persisted_console.get(key).cloned())
                .or_else(|| user_env_value(key))
        };
        let console_bool = |key: &str, default: bool| -> bool {
            console_value(key).map_or(default, |v| parse_bool(&v, default))
        };
        let console_u16 = |key: &str, default: u16| -> u16 {
            console_value(key)
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        let console_usize = |key: &str, default: usize| -> usize {
            console_value(key)
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        let console_u64 = |key: &str, default: u64| -> u64 {
            console_value(key)
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };

        config.console_auto_save = console_bool("CONSOLE_AUTO_SAVE", config.console_auto_save);
        config.console_interactive_enabled =
            console_bool("CONSOLE_INTERACTIVE", config.console_interactive_enabled);
        config.console_ui_height_percent = console_u16(
            "CONSOLE_UI_HEIGHT_PERCENT",
            config.console_ui_height_percent,
        )
        .clamp(10, 80);
        if let Some(v) = console_value("CONSOLE_UI_ANCHOR")
            && let Some(anchor) = ConsoleUiAnchor::parse(&v)
        {
            config.console_ui_anchor = anchor;
        }
        config.console_ui_auto_size =
            console_bool("CONSOLE_UI_AUTO_SIZE", config.console_ui_auto_size);
        config.console_inline_auto_min_rows = console_u16(
            "CONSOLE_INLINE_AUTO_MIN_ROWS",
            config.console_inline_auto_min_rows,
        )
        .max(4);
        config.console_inline_auto_max_rows = console_u16(
            "CONSOLE_INLINE_AUTO_MAX_ROWS",
            config.console_inline_auto_max_rows,
        )
        .max(config.console_inline_auto_min_rows);
        if let Some(v) = console_value("CONSOLE_SPLIT_MODE")
            && let Some(mode) = ConsoleSplitMode::parse(&v)
        {
            config.console_split_mode = mode;
        }
        config.console_split_ratio_percent = console_u16(
            "CONSOLE_SPLIT_RATIO_PERCENT",
            config.console_split_ratio_percent,
        )
        .clamp(10, 80);
        if let Some(v) = console_value("CONSOLE_THEME")
            && let Some(theme) = ConsoleThemeId::parse(&v)
        {
            config.console_theme = theme;
        }

        config.tui_enabled = env_bool("TUI_ENABLED", config.tui_enabled);
        if let Some(v) = console_value("TUI_DOCK_POSITION") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(lower.as_str(), "bottom" | "top" | "left" | "right") {
                config.tui_dock_position = lower;
            }
        }
        config.tui_dock_ratio_percent =
            console_u16("TUI_DOCK_RATIO_PERCENT", config.tui_dock_ratio_percent).clamp(20, 80);
        config.tui_dock_visible = console_bool("TUI_DOCK_VISIBLE", config.tui_dock_visible);
        config.tui_high_contrast = console_bool("TUI_HIGH_CONTRAST", config.tui_high_contrast);
        config.tui_key_hints = console_bool("TUI_KEY_HINTS", config.tui_key_hints);
        config.tui_reduced_motion = console_bool("TUI_REDUCED_MOTION", config.tui_reduced_motion);
        config.tui_screen_reader = console_bool("TUI_SCREEN_READER", config.tui_screen_reader);
        if let Some(v) = console_value("TUI_KEYMAP_PROFILE") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "default" | "vim" | "emacs" | "minimal" | "custom"
            ) {
                config.tui_keymap_profile = lower;
            }
        }
        if let Some(v) = console_value("TUI_ACTIVE_PRESET") {
            let trimmed = v.trim().to_string();
            if !trimmed.is_empty() {
                config.tui_active_preset = trimmed;
            }
        }
        config.tui_effects = console_bool("AM_TUI_EFFECTS", config.tui_effects);
        if let Some(v) = console_value("AM_TUI_AMBIENT") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(lower.as_str(), "off" | "subtle" | "full") {
                config.tui_ambient = lower;
            }
        }
        config.tui_debug = console_bool("AM_TUI_DEBUG", config.tui_debug);
        if let Some(v) = console_value("AM_EXPORT_DIR") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                config.export_dir = PathBuf::from(trimmed);
            }
        }
        if let Some(v) = console_value("AM_TUI_THREAD_GUIDES") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "ascii" | "unicode" | "bold" | "double" | "rounded"
            ) {
                config.tui_thread_guides = Some(lower);
            }
        }
        if let Some(v) = console_value("AM_TUI_THEME").or_else(|| console_value("TUI_THEME")) {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "default" | "solarized" | "dracula" | "nord" | "gruvbox" | "frankenstein"
            ) {
                config.tui_theme = lower;
            }
        }
        config.tui_toast_enabled = console_bool("AM_TUI_TOAST_ENABLED", config.tui_toast_enabled);
        if let Some(v) = console_value("AM_TUI_TOAST_SEVERITY") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "info" | "warning" | "warn" | "error" | "off"
            ) {
                config.tui_toast_severity = lower;
            }
        }
        if let Some(v) = console_value("AM_TUI_TOAST_POSITION") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "top-right" | "top-left" | "bottom-right" | "bottom-left"
            ) {
                config.tui_toast_position = lower;
            }
        }
        config.tui_toast_max_visible =
            console_usize("AM_TUI_TOAST_MAX_VISIBLE", config.tui_toast_max_visible).clamp(1, 10);
        config.tui_toast_info_dismiss_secs = console_u64(
            "AM_TUI_TOAST_INFO_DISMISS_SECS",
            config.tui_toast_info_dismiss_secs,
        )
        .max(1);
        config.tui_toast_warn_dismiss_secs = console_u64(
            "AM_TUI_TOAST_WARN_DISMISS_SECS",
            config.tui_toast_warn_dismiss_secs,
        )
        .max(1);
        config.tui_toast_error_dismiss_secs = console_u64(
            "AM_TUI_TOAST_ERROR_DISMISS_SECS",
            config.tui_toast_error_dismiss_secs,
        )
        .max(1);
        config.tui_git_segfault_toast_enabled = console_bool(
            "AM_TUI_GIT_SEGFAULT_TOAST_ENABLED",
            config.tui_git_segfault_toast_enabled,
        );
        config.tui_coach_hints_enabled =
            console_bool("AM_TUI_COACH_HINTS_ENABLED", config.tui_coach_hints_enabled);

        // TUI screen tick strategy. An unrecognized strategy string keeps the
        // default ("predictive") — the conservative fallback the TUI applies.
        if let Some(v) = console_value("AM_TUI_TICK_STRATEGY") {
            let lower = v.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "predictive" | "uniform" | "adjacent" | "active_only"
            ) {
                config.tui_tick_strategy = lower;
            }
        }
        config.tui_tick_divisor =
            console_u64("AM_TUI_TICK_DIVISOR", config.tui_tick_divisor).max(1);
        config.tui_tick_persist = console_bool("AM_TUI_TICK_PERSIST", config.tui_tick_persist);
        config.tui_tick_min_observations = console_u64(
            "AM_TUI_TICK_MIN_OBSERVATIONS",
            config.tui_tick_min_observations,
        )
        .max(1);
        if let Some(v) = console_value("AM_TUI_TICK_DECAY_FACTOR")
            && let Ok(parsed) = v.trim().parse::<f64>()
            && (0.0..=1.0).contains(&parsed)
        {
            config.tui_tick_decay_factor = parsed;
        }

        // ATC (Air Traffic Controller) configuration
        config.atc_enabled = console_bool("AM_ATC_ENABLED", config.atc_enabled);
        config.atc_probe_interval_secs =
            console_u64("AM_ATC_PROBE_INTERVAL_SECS", config.atc_probe_interval_secs).max(5);
        config.atc_advisory_cooldown_secs = console_u64(
            "AM_ATC_ADVISORY_COOLDOWN_SECS",
            config.atc_advisory_cooldown_secs,
        )
        .max(10);
        config.atc_summary_interval_secs = console_u64(
            "AM_ATC_SUMMARY_INTERVAL_SECS",
            config.atc_summary_interval_secs,
        )
        .max(10);
        config.atc_safe_mode_recovery_count = console_u64(
            "AM_ATC_SAFE_MODE_RECOVERY_COUNT",
            config.atc_safe_mode_recovery_count,
        )
        .max(1);
        if let Some(v) = console_value("AM_ATC_EPROCESS_THRESHOLD")
            && let Ok(f) = v.trim().parse::<f64>()
            && f > 0.0
            && f.is_finite()
        {
            config.atc_eprocess_threshold = f;
        }
        if let Some(v) = console_value("AM_ATC_CUSUM_THRESHOLD")
            && let Ok(f) = v.trim().parse::<f64>()
            && f > 0.0
            && f.is_finite()
        {
            config.atc_cusum_threshold = f;
        }
        if let Some(v) = console_value("AM_ATC_CUSUM_DELTA")
            && let Ok(f) = v.trim().parse::<f64>()
            && f > 0.0
            && f.is_finite()
        {
            config.atc_cusum_delta = f;
        }
        config.atc_ledger_capacity = usize::try_from(console_u64(
            "AM_ATC_LEDGER_CAPACITY",
            config.atc_ledger_capacity as u64,
        ))
        .unwrap_or(config.atc_ledger_capacity)
        .max(10);
        if let Some(v) = console_value("AM_ATC_SUSPICION_K")
            && let Ok(f) = v.trim().parse::<f64>()
            && f > 0.0
            && f.is_finite()
        {
            config.atc_suspicion_k = f;
        }
        if let Some(v) = console_value("AM_ATC_WRITE_MODE") {
            config.atc_write_mode = AtcWriteMode::from_str_lossy(&v);
        }
        if console_bool("ATC_LEARNING_DISABLED", false) {
            // ATC_LEARNING_DISABLED is the documented kill switch, so it must
            // fully disable the learning subsystem — NOT merely flip the write
            // mode. Durable ATC experience writes (the atc_experiences ledger)
            // are driven by the operator loop, which is gated by `atc_enabled`
            // and AM_ATC_EXECUTOR_MODE — NOT by atc_write_mode. The executor
            // now defaults to Shadow, but this top-level kill switch must also
            // stop explicitly configured Live/Canary operators.
            // Force the top-level gate off so the documented switch truly stops it.
            config.atc_write_mode = AtcWriteMode::Off;
            config.atc_enabled = false;
        }
        config.atc_experience_max_rows = i64::try_from(console_u64(
            "AM_ATC_EXPERIENCE_MAX_ROWS",
            u64::try_from(config.atc_experience_max_rows).unwrap_or(0),
        ))
        .unwrap_or(config.atc_experience_max_rows);
        config.atc_retention_sweep_interval_secs = console_u64(
            "AM_ATC_RETENTION_SWEEP_INTERVAL_SECS",
            config.atc_retention_sweep_interval_secs,
        );

        // WBQ tuning
        config.wbq_channel_capacity =
            env_usize("AM_WBQ_CHANNEL_CAPACITY", config.wbq_channel_capacity).clamp(256, 131_072);
        config.wbq_drain_batch_cap =
            env_usize("AM_WBQ_DRAIN_BATCH_CAP", config.wbq_drain_batch_cap).clamp(16, 4_096);
        config.wbq_flush_interval_ms =
            env_u64("AM_WBQ_FLUSH_INTERVAL_MS", config.wbq_flush_interval_ms).clamp(10, 10_000);
        config.wbq_enqueue_timeout_ms =
            env_u64("AM_WBQ_ENQUEUE_TIMEOUT_MS", config.wbq_enqueue_timeout_ms).clamp(10, 30_000);

        // Coalescer tuning
        config.coalescer_max_workers =
            env_usize("AM_COALESCER_MAX_WORKERS", config.coalescer_max_workers).clamp(1, 128);
        config.coalescer_queue_cap =
            env_usize("AM_COALESCER_QUEUE_CAP", config.coalescer_queue_cap).clamp(16, 16_384);

        // Canonicalize storage_root so that a symlinked STORAGE_ROOT (common
        // deployment pattern) is resolved to its real path at startup.  This
        // prevents the downstream symlink-rejection guards in ensure_dir() and
        // atomic_write_bytes() from rejecting writes to an otherwise valid
        // storage location.  If the path doesn't exist yet we attempt to
        // canonicalize the longest existing prefix and re-append the missing
        // tail, so that symlinks in existing ancestors are still resolved.
        // Failure is non-fatal: we keep the original path and let later I/O
        // surface any real problems.
        if let Ok(canonical) = canonicalize_storage_root(&config.storage_root) {
            config.storage_root = canonical;
        }

        // If no explicit DATABASE_URL was provided (still the legacy default),
        // derive the SQLite path from the resolved storage_root so that the
        // database lives alongside the storage directory rather than relative
        // to an arbitrary CWD.
        if config.database_url == DEFAULT_LEGACY_DATABASE_URL {
            config.database_url =
                crate::disk::sqlite_url_from_path(&config.storage_root.join("storage.sqlite3"));
        }
        if let Some(root) = SERVER_EPHEMERAL_ROOT.get() {
            config.use_ephemeral_root(root);
        }

        // ────────────────────────────────────────────────────────────
        // Test-mode guard (C2, br-99aih): if this process looks like it's
        // running under a cargo integration-test / nextest / insta harness
        // and just resolved the DEFAULT user storage_root, warn with
        // guidance (`AM_STRICT_HOME_STORAGE_GUARD=1` upgrades to a panic).
        // The fail-closed protection lives in the storage crate's archive
        // funnel, which refuses to initialize this root under the same
        // predicate; `AM_ALLOW_HOME_STORAGE_ROOT=1` bypasses both.
        // ────────────────────────────────────────────────────────────
        config.user_env_authority_error = config
            .user_env_authority_error
            .or_else(user_env_authority_error);
        guard_against_default_storage_root_in_test_mode(&config.storage_root);

        config
    }

    fn use_ephemeral_root(&mut self, root: &Path) {
        self.storage_root = root.to_path_buf();
        self.database_url = crate::disk::sqlite_url_from_path(&root.join("storage.sqlite3"));
        self.notifications_signals_dir = root.join("signals");
    }

    /// A private server must never attach to or take over a different listener.
    #[must_use]
    pub fn server_mailbox_is_isolated(&self) -> bool {
        SERVER_EPHEMERAL_ROOT.get() == Some(&self.storage_root)
    }

    /// Disabling automatic routing does not authorize a temporary project
    /// to write to the operator's default mailbox. Sharing is a separate opt-in.
    #[must_use]
    pub fn project_requires_isolation(&self, project: &Path) -> bool {
        use crate::ephemeral::{EphemeralMode, classify_ephemeral, std_env_lookup};
        if self.allow_ephemeral_projects_in_default_storage
            || self.server_mailbox_is_isolated()
            || !matches_default_storage_root(&self.storage_root)
        {
            return false;
        }
        self.ephemeral_mode == EphemeralMode::Force
            || classify_ephemeral(project, &std_env_lookup)
                .0
                .is_ephemeral()
    }

    /// Select the server mailbox and restrict new server files to their owner.
    /// Call once in the executable before owner checks, setup or worker startup.
    /// On Unix this tightens the process umask for the lifetime of the server.
    /// Embedders retain their caller-supplied mailbox and creation policy.
    pub fn isolate_server_mailbox(&mut self) -> io::Result<()> {
        self.validate_user_env_authority()?;
        #[cfg(unix)]
        {
            use nix::sys::stat::{Mode, umask};

            // SQLite and Git create their own files. Restrict the initial inode
            // mode, including sidecars, without chmod or a placeholder database
            // that could mask a missing primary during recovery.
            let private = Mode::S_IRWXG | Mode::S_IRWXO;
            let inherited = umask(Mode::S_IRWXU | private);
            umask(inherited | private);
        }
        if let Some(pinned) = SERVER_EPHEMERAL_ROOT.get() {
            if pinned != &self.storage_root
                || self.database_url
                    != crate::disk::sqlite_url_from_path(&pinned.join("storage.sqlite3"))
            {
                return Err(io::Error::other("server already owns a different mailbox"));
            }
            return Ok(());
        }
        let Some(root) = compute_ephemeral_storage_root(&env::current_dir()?, self) else {
            // A fresh XDG home needs its private directory before restart
            // coordination or any SQL probe. Never infer permission to create
            // the parent of a separately configured database.
            if matches_default_storage_root(&self.storage_root)
                && self.database_url
                    == crate::disk::sqlite_url_from_path(&self.storage_root.join("storage.sqlite3"))
                && !self.storage_root.try_exists()?
                && !default_storage_root_refused_under_test_harness(&self.storage_root)
            {
                crate::journal_io::prepare_mailbox_tree(&self.storage_root, |_, _| Ok(()))?;
            }
            return Ok(());
        };
        self.validate_ephemeral_root(&root)?;
        prepare_ephemeral_directory(&root)?;
        let pinned = SERVER_EPHEMERAL_ROOT.get_or_init(|| root.clone());
        if *pinned != root {
            return Err(io::Error::other("server already owns a different mailbox"));
        }
        self.use_ephemeral_root(pinned);
        Self::reset_cached();
        Ok(())
    }

    fn validate_ephemeral_root(&self, root: &Path) -> io::Result<()> {
        let default_url =
            crate::disk::sqlite_url_from_path(&self.storage_root.join("storage.sqlite3"));
        if self.database_url != default_url {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ephemeral launch with an explicit DATABASE_URL requires its own STORAGE_ROOT",
            ));
        }
        if !root.is_absolute()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AM_EPHEMERAL_ROOT must be an absolute directory without parent traversal",
            ));
        }
        let canonical = canonicalize_storage_root(root)?;
        if canonical.starts_with(&self.storage_root) || self.storage_root.starts_with(&canonical) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ephemeral storage must be separate from the default mailbox",
            ));
        }
        Ok(())
    }

    /// Return a clone of the globally cached configuration.
    ///
    /// On first call, parses environment variables via [`Config::from_env`] and
    /// stores the result in a process-wide cache. Subsequent calls return a
    /// clone of the cached value, avoiding repeated env-var parsing.
    ///
    /// Use this in hot paths (tool handlers) instead of `Config::from_env()`.
    /// `Config::from_env()` reparses process variables. To reload a replaced or
    /// repaired user config file as well, first call [`Config::reset_cached`].
    ///
    /// Cloning a ~60-field struct is ~2-3 KB and takes <1 microsecond — far
    /// cheaper than parsing 40+ environment variables with string conversions.
    #[must_use]
    pub fn get() -> Self {
        global_config_cache_get()
    }

    /// Start a new generation for parsed settings and the user env-file authority.
    ///
    /// After an atomic `config.env` replacement or repair, call this before
    /// [`Config::get`] or [`Config::from_env`] to reload both values and rejection
    /// state. Reads already in flight may finish with their complete old
    /// generation; they cannot repopulate the new cache with old settings.
    /// Reads begun after this call returns use the new generation. Existing
    /// `Config` clones remain snapshots; separate `env_value` calls are separate
    /// reads. Process env is still read normally and project `.env` caching is
    /// unchanged. This does not mutate files or the process environment.
    pub fn reset_cached() {
        global_config_cache_reset();
    }

    /// Reject use of a configuration whose user-global env-file or explicit
    /// bearer-token-file authority could not be read safely.
    ///
    /// Callers must perform this check before any server startup mutation. In
    /// particular, silently treating an unsafe credential file as absent would
    /// turn the default loopback HTTP listener into an unauthenticated control
    /// plane.
    pub fn validate_user_env_authority(&self) -> io::Result<()> {
        self.user_env_authority_error
            .as_ref()
            .map_or(Ok(()), |error| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    error.clone(),
                ))
            })
    }

    /// Returns whether running in production mode
    #[must_use]
    pub fn is_production(&self) -> bool {
        self.app_environment == AppEnvironment::Production
    }

    /// Canonical tick-strategy label for diagnostics surfaces (`am robot
    /// health`, tracing). Mirrors the strategy the TUI actually constructs:
    /// unknown strings resolve to `Predictive`, the conservative fallback.
    #[must_use]
    pub fn resolved_tick_strategy_label(&self) -> &'static str {
        match self.tui_tick_strategy.as_str() {
            "active_only" => "ActiveOnly",
            "uniform" => "Uniform",
            "adjacent" => "ActivePlusAdjacent",
            _ => "Predictive",
        }
    }

    /// Determine if a tool should be exposed based on tool filter settings.
    #[must_use]
    pub fn should_expose_tool(&self, tool_name: &str, cluster: &str) -> bool {
        let filter = &self.tool_filter;
        if !filter.enabled {
            return true;
        }

        let profile = filter.profile.as_str();
        if profile == "custom" {
            if filter.clusters.is_empty() && filter.tools.is_empty() {
                return true;
            }
            let in_cluster = filter.clusters.iter().any(|c| c == cluster);
            let in_tools = filter.tools.iter().any(|t| t == tool_name);
            if filter.mode == "exclude" {
                return !(in_cluster || in_tools);
            }
            return in_cluster || in_tools;
        }

        if profile == "full" {
            return true;
        }

        let (profile_clusters, profile_tools, profile_excluded_tools) = match profile {
            "core" => (
                &[
                    "identity",
                    "messaging",
                    "file_reservations",
                    "workflow_macros",
                ][..],
                &["health_check", "ensure_project"][..],
                // The core profile is the compact interactive mailbox surface.
                // Restart-safe monitor polling and delivery-receipt forensics
                // remain available through the messaging/full/custom profiles,
                // but are deliberately omitted here to preserve the
                // established core profile contract.
                &["fetch_inbox_events", "get_message_delivery_receipt"][..],
            ),
            "minimal" => (
                &[][..],
                &[
                    "health_check",
                    "ensure_project",
                    "register_agent",
                    "send_message",
                    "fetch_inbox",
                    "acknowledge_message",
                ][..],
                &[][..],
            ),
            "messaging" => (
                &["identity", "messaging", "contact"][..],
                &["health_check", "ensure_project", "search_messages"][..],
                &[][..],
            ),
            _ => (&[][..], &[][..], &[][..]),
        };

        if profile_excluded_tools.contains(&tool_name) {
            return false;
        }

        let in_cluster = profile_clusters.contains(&cluster);
        let in_tools = profile_tools.contains(&tool_name);

        if in_cluster || in_tools {
            return true;
        }

        profile_clusters.is_empty() && profile_tools.is_empty()
    }

    /// Build a startup bootstrap summary showing resolved config and sources.
    ///
    /// The summary is designed for concise terminal display, never exposes raw
    /// secrets, and explains exactly where each setting came from.
    #[must_use]
    pub fn bootstrap_summary(&self) -> BootstrapSummary {
        let mut lines = Vec::new();

        lines.push(BootstrapLine {
            key: "interface_mode",
            value: self.interface_mode.to_string(),
            source: ConfigSource::Default,
        });
        lines.push(BootstrapLine {
            key: "host",
            value: self.http_host.clone(),
            source: detect_source("HTTP_HOST"),
        });
        lines.push(BootstrapLine {
            key: "port",
            value: self.http_port.to_string(),
            source: detect_source("HTTP_PORT"),
        });
        lines.push(BootstrapLine {
            key: "path",
            value: self.http_path.clone(),
            source: ConfigSource::Default, // overridden by caller with CLI info
        });
        lines.push(BootstrapLine {
            key: "auth",
            value: match &self.http_bearer_token {
                Some(token) => format!("Bearer {}", mask_secret(token)),
                None if self.http_allow_localhost_unauthenticated => {
                    "none (localhost unauthenticated)".into()
                }
                None => "none".into(),
            },
            source: self
                .http_bearer_token
                .as_ref()
                .map_or(ConfigSource::Default, |_| {
                    if infra_env_value("HTTP_BEARER_TOKEN_FILE").is_some() {
                        detect_source("HTTP_BEARER_TOKEN_FILE")
                    } else {
                        detect_source("HTTP_BEARER_TOKEN")
                    }
                }),
        });
        lines.push(BootstrapLine {
            key: "db",
            value: redact_db_url(&self.database_url),
            source: detect_source("DATABASE_URL"),
        });
        lines.push(BootstrapLine {
            key: "storage",
            value: self.storage_root.display().to_string(),
            source: detect_source("STORAGE_ROOT"),
        });

        BootstrapSummary { lines }
    }
}

/// Where a configuration value was resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// Process environment variable.
    ProcessEnv,
    /// Project-local `.env` file in working directory.
    ProjectDotenv,
    /// User-global env file: `$XDG_CONFIG_HOME/mcp-agent-mail/config.env`,
    /// `$XDG_CONFIG_HOME/mcp-agent-mail/.env`, `~/.mcp_agent_mail/.env`,
    /// or `~/mcp_agent_mail/.env`.
    UserEnvFile,
    /// CLI argument override.
    CliArg,
    /// Hardcoded default.
    Default,
}

impl ConfigSource {
    /// Short label for terminal display.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ProcessEnv => "env",
            Self::ProjectDotenv => ".env",
            Self::UserEnvFile => "user-env",
            Self::CliArg => "cli",
            Self::Default => "default",
        }
    }
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One line in the startup bootstrap summary.
#[derive(Debug, Clone)]
pub struct BootstrapLine {
    /// Short key name (e.g. "host", "port", "auth").
    pub key: &'static str,
    /// Resolved display value (secrets masked).
    pub value: String,
    /// Where the value came from.
    pub source: ConfigSource,
}

/// Startup bootstrap summary showing resolved config sources.
#[derive(Debug, Clone)]
pub struct BootstrapSummary {
    pub lines: Vec<BootstrapLine>,
}

impl BootstrapSummary {
    /// Set the source for a given key (used by callers with extra context, e.g. CLI arg source).
    pub fn set_source(&mut self, key: &str, source: ConfigSource) {
        if let Some(line) = self.lines.iter_mut().find(|l| l.key == key) {
            line.source = source;
        }
    }

    /// Set value and source for a given key.
    pub fn set(&mut self, key: &str, value: String, source: ConfigSource) {
        if let Some(line) = self.lines.iter_mut().find(|l| l.key == key) {
            line.value = value;
            line.source = source;
        }
    }

    /// Format as a compact tree for terminal display.
    #[must_use]
    pub fn format(&self, mode: &str) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let _ = writeln!(out, "  am: Starting MCP Agent Mail server");
        let has_mode = !mode.is_empty();
        let last_idx = self.lines.len().saturating_sub(1);
        for (i, line) in self.lines.iter().enumerate() {
            let is_last = i == last_idx && !has_mode;
            let connector = if is_last {
                "\u{2514}\u{2500}"
            } else {
                "\u{251c}\u{2500}"
            };
            let _ = writeln!(
                out,
                "  {connector} {:<8} {} ({})",
                format!("{}:", line.key),
                line.value,
                line.source.label(),
            );
        }
        if has_mode {
            let _ = writeln!(out, "  \u{2514}\u{2500} {:<8} {mode}", "mode:");
        }
        out
    }
}

/// Mask a secret for display: show only the last 4 characters after `****`.
#[must_use]
pub fn mask_secret(value: &str) -> String {
    let char_count = value.chars().count();
    if char_count <= 8 {
        "****".to_string()
    } else {
        let suffix_rev: String = value.chars().rev().take(4).collect();
        let suffix: String = suffix_rev.chars().rev().collect();
        format!("****{suffix}")
    }
}

/// Redact credentials from a database URL while preserving the scheme and path.
///
/// Handles standard URL formats like `postgres://user:pass@host/db` and
/// `SQLite` paths like `sqlite:///path/to/db.sqlite3`.
fn redact_db_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |offset| authority_start + offset);
    let authority = &url[authority_start..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return url.to_string();
    };
    format!(
        "{}****{}",
        &url[..authority_start],
        &url[authority_start + at_pos..]
    )
}

/// Detect which config source tier provided a given key.
///
/// Checks tiers in order: process env → user env → project `.env` → default.
///
/// The user-global env file is the installer-managed canonical config, so it
/// must beat opportunistic working-directory `.env` files. This keeps the
/// installed `am` binary stable across arbitrary current working directories.
#[must_use]
pub fn detect_source(key: &str) -> ConfigSource {
    if env::var(key).is_ok() {
        return ConfigSource::ProcessEnv;
    }
    let user_env = user_env_load();
    if user_env.values.contains_key(key) {
        return ConfigSource::UserEnvFile;
    }
    if user_env.authority_error.is_some() {
        return ConfigSource::Default;
    }
    if dotenv_value(key).is_some() {
        return ConfigSource::ProjectDotenv;
    }
    ConfigSource::Default
}

// Helper functions for environment variable parsing

static DOTENV_VALUES: OnceLock<HashMap<String, String>> = OnceLock::new();
static PROCESS_ENV_OVERRIDES: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();

/// Maximum accepted size for one environment-file authority.
///
/// This bound applies both to the installer-managed user configuration and to
/// callers such as legacy import that deliberately inspect another env file
/// through the same no-follow reader.
pub const ENV_AUTHORITY_FILE_MAX_BYTES: u64 = 1024 * 1024;

const USER_ENV_FILE_MAX_BYTES: u64 = ENV_AUTHORITY_FILE_MAX_BYTES;

#[derive(Debug)]
struct UserEnvLoad {
    values: HashMap<String, String>,
    authority_error: Option<String>,
}

impl UserEnvLoad {
    fn absent() -> Self {
        Self {
            values: HashMap::new(),
            authority_error: None,
        }
    }

    const fn loaded(values: HashMap<String, String>) -> Self {
        Self {
            values,
            authority_error: None,
        }
    }

    fn rejected(path: &Path, error: &io::Error) -> Self {
        Self {
            values: HashMap::new(),
            authority_error: Some(format!(
                "refusing unsafe user configuration authority {}: {error}; repair the higher-priority config path before starting Agent Mail",
                path.display()
            )),
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_ENV_OVERRIDES: std::cell::RefCell<HashMap<String, String>> =
        std::cell::RefCell::new(HashMap::new());
}

fn process_env_overrides() -> &'static std::sync::Mutex<HashMap<String, String>> {
    PROCESS_ENV_OVERRIDES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn process_env_override_value(key: &str) -> Option<String> {
    let guard = process_env_overrides()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.get(key).cloned()
}

static TEST_SERIALIZER: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

thread_local! {
    /// Set while this thread is inside an override scope. Locking
    /// `TEST_SERIALIZER` again from the same thread never returns, and every
    /// later scope in the binary then queues behind it.
    static IN_PROCESS_ENV_OVERRIDE_SCOPE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

struct ProcessEnvOverrideGuard {
    previous: Vec<(String, Option<String>)>,
}

impl Drop for ProcessEnvOverrideGuard {
    fn drop(&mut self) {
        {
            let mut guard = process_env_overrides()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (key, previous) in self.previous.drain(..) {
                match previous {
                    Some(value) => {
                        guard.insert(key, value);
                    }
                    None => {
                        guard.remove(&key);
                    }
                }
            }
        }
        global_config_cache_reset();
        IN_PROCESS_ENV_OVERRIDE_SCOPE.set(false);
    }
}

/// Panics when called from inside another override scope on the same thread
/// (including the isolated-storage-root helpers): pass every override to the
/// outer scope instead.
#[doc(hidden)]
pub fn with_process_env_overrides_for_test<R>(
    overrides: &[(&str, &str)],
    f: impl FnOnce() -> R,
) -> R {
    assert!(
        !IN_PROCESS_ENV_OVERRIDE_SCOPE.get(),
        "nested env-override scope: this thread already holds one and would deadlock \
         the test binary; pass these overrides to the outer scope"
    );
    let _lock = TEST_SERIALIZER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = {
        let mut guard = process_env_overrides()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = overrides
            .iter()
            .map(|(key, _)| ((*key).to_string(), guard.get(*key).cloned()))
            .collect::<Vec<_>>();
        for (key, value) in overrides {
            guard.insert((*key).to_string(), (*value).to_string());
        }
        previous
    };

    global_config_cache_reset();
    let restore = ProcessEnvOverrideGuard { previous };
    IN_PROCESS_ENV_OVERRIDE_SCOPE.set(true);
    let result = f();
    drop(restore);
    result
}

/// Run `f` with the *default* storage root redirected into a private tempdir,
/// for tests that must exercise the "storage root is the default mailbox"
/// code paths (`is_default_storage_root(..) == true`) without ever touching
/// the operator's real archive.
///
/// `default_storage_root_path()` prefers `$HOME/.mcp_agent_mail_git_mailbox_repo`
/// whenever that legacy archive holds a `projects/` dir, so overriding only
/// `XDG_DATA_HOME` still resolves to the live archive on any host that has
/// run the daemon (br-99aih). This helper overrides `HOME`, `USERPROFILE`,
/// and `XDG_DATA_HOME` together, pins `STORAGE_ROOT` to the resolved root
/// (a user-global `config.env` that sets `STORAGE_ROOT` is loaded once per
/// process and would otherwise win over the redirected default), and sets
/// `AM_ALLOW_HOME_STORAGE_ROOT=1` because the redirected default root is, by
/// construction, private to the test. The closure receives the resolved
/// default root; it does not exist yet, and the whole tempdir is removed when
/// `f` returns.
///
/// The env-override lock is not reentrant: use
/// [`with_isolated_default_storage_root_and_env_overrides_for_test`] when the
/// test also needs other overrides (`DATABASE_URL`, ...).
#[doc(hidden)]
pub fn with_isolated_default_storage_root_for_test<R>(f: impl FnOnce(&Path) -> R) -> R {
    with_isolated_default_storage_root_and_env_overrides_for_test(&[], f)
}

/// [`with_isolated_default_storage_root_for_test`] with additional process-env
/// overrides applied in the same (non-reentrant) override scope. The isolation
/// keys (`HOME`, `USERPROFILE`, `XDG_DATA_HOME`, `STORAGE_ROOT`,
/// `AM_ALLOW_HOME_STORAGE_ROOT`) are applied after `extra_overrides`, so they
/// cannot be undone by it.
#[doc(hidden)]
pub fn with_isolated_default_storage_root_and_env_overrides_for_test<R>(
    extra_overrides: &[(&str, &str)],
    f: impl FnOnce(&Path) -> R,
) -> R {
    let tmp = tempfile::tempdir().expect("isolated default storage root tempdir");
    // Canonicalize so `Config::from_env`'s canonicalized `storage_root` compares
    // equal to the raw `default_storage_root_path()`; a symlinked TMPDIR would
    // otherwise make `is_default_storage_root` false for the resolved config.
    let base = canonicalize_storage_root(tmp.path()).expect("canonicalize isolated tempdir");
    let home = base.join("home");
    let xdg_data = base.join("xdg-data");
    fs::create_dir_all(&home).expect("create isolated home");
    fs::create_dir_all(&xdg_data).expect("create isolated xdg data dir");
    // No legacy `<home>/.mcp_agent_mail_git_mailbox_repo/projects/` exists in
    // the fresh home, so the XDG branch of `default_storage_root_path()` wins.
    let expected_root = xdg_data.join(XDG_APP_DIR).join("git_mailbox_repo");
    let home_text = home.to_string_lossy().into_owned();
    let xdg_data_text = xdg_data.to_string_lossy().into_owned();
    let expected_root_text = expected_root.to_string_lossy().into_owned();

    let mut overrides = extra_overrides.to_vec();
    overrides.extend([
        ("HOME", home_text.as_str()),
        ("USERPROFILE", home_text.as_str()),
        ("XDG_DATA_HOME", xdg_data_text.as_str()),
        ("STORAGE_ROOT", expected_root_text.as_str()),
        ("AM_ALLOW_HOME_STORAGE_ROOT", "1"),
    ]);

    let result = with_process_env_overrides_for_test(&overrides, || {
        let root = default_storage_root_path();
        assert!(
            root.starts_with(&base),
            "isolated default storage root {} escaped the tempdir {}",
            root.display(),
            base.display()
        );
        assert_eq!(
            root, expected_root,
            "isolated default storage root must resolve through the XDG branch"
        );
        assert!(
            is_default_storage_root(&root),
            "resolved root {} must be the default storage root",
            root.display()
        );
        f(&root)
    });
    drop(tmp);
    result
}

#[cfg(test)]
fn test_env_override_value(key: &str) -> Option<String> {
    TEST_ENV_OVERRIDES.with(|cell| cell.borrow().get(key).cloned())
}

fn dotenv_values() -> &'static HashMap<String, String> {
    DOTENV_VALUES.get_or_init(|| load_dotenv_file(Path::new(".env")))
}

/// Read a value from the .env file (if present).
#[must_use]
pub fn dotenv_value(key: &str) -> Option<String> {
    dotenv_values().get(key).cloned()
}

/// Candidate paths for the user-global env file, checked in order.
///
/// 1. Canonical XDG config dir `mcp-agent-mail/config.env`
/// 2. Canonical XDG config dir `mcp-agent-mail/.env` — compatibility mirror
/// 3. `~/.config/mcp-agent-mail/config.env` when distinct from the XDG dir
/// 4. `~/.config/mcp-agent-mail/.env`
/// 5. `~/.mcp_agent_mail/.env` — legacy preferred over the old shell wrapper
/// 6. `~/mcp_agent_mail/.env` — legacy (old shell wrapper)
fn push_user_env_candidate_dir(candidates: &mut Vec<PathBuf>, dir: &Path) {
    for file_name in ["config.env", ".env"] {
        let candidate = dir.join(file_name);
        if !candidates.iter().any(|existing| existing == &candidate) {
            candidates.push(candidate);
        }
    }
}

fn user_env_file_candidates(home: Option<&Path>, xdg_config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(6);
    if let Some(xdg) = xdg_config_dir {
        push_user_env_candidate_dir(&mut candidates, xdg);
    }
    if let Some(home) = home {
        push_user_env_candidate_dir(&mut candidates, &home.join(".config").join(XDG_APP_DIR));
        candidates.push(home.join(".mcp_agent_mail").join(".env"));
        candidates.push(home.join("mcp_agent_mail").join(".env"));
    }
    candidates
}

fn read_open_user_env_file_bounded(
    file: &mut std::fs::File,
    path: &Path,
    after_metadata: impl FnOnce(),
    after_read: impl FnOnce(),
) -> io::Result<Vec<u8>> {
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if metadata.len() > USER_ENV_FILE_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is {} bytes, exceeding the {}-byte user configuration limit",
                path.display(),
                metadata.len(),
                USER_ENV_FILE_MAX_BYTES
            ),
        ));
    }

    after_metadata();
    let allocation =
        usize::try_from(metadata.len().min(USER_ENV_FILE_MAX_BYTES)).unwrap_or(1024 * 1024);
    let mut bytes = Vec::with_capacity(allocation);
    file.by_ref()
        .take(USER_ENV_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > USER_ENV_FILE_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} grew beyond the {}-byte user configuration limit",
                path.display(),
                USER_ENV_FILE_MAX_BYTES
            ),
        ));
    }
    after_read();

    // A retained inode alone does not bind content: an in-place writer can
    // rewrite it while we read. Require two bounded observations to agree,
    // as well as stable handle metadata around both reads. This is bounded
    // race detection, not a lock or an atomic snapshot against a writer that
    // deliberately changes and restores bytes between observations.
    file.rewind()?;
    let mut confirmed = Vec::with_capacity(bytes.len());
    file.by_ref()
        .take(USER_ENV_FILE_MAX_BYTES + 1)
        .read_to_end(&mut confirmed)?;
    let after = file.metadata()?;
    let unchanged = metadata.len() == after.len()
        && metadata.modified()? == after.modified()?
        && u64::try_from(bytes.len()).ok() == Some(metadata.len());
    #[cfg(unix)]
    let unchanged = {
        use std::os::unix::fs::MetadataExt as _;
        unchanged
            && metadata.ctime() == after.ctime()
            && metadata.ctime_nsec() == after.ctime_nsec()
    };
    // Platforms without Unix ctime rely on size, mtime and repeated bytes.
    // In particular, restored/coarse mtime is never sufficient by itself.
    if !unchanged || bytes != confirmed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} changed file identity or content generation during read",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

#[cfg(not(all(unix, not(target_os = "redox"))))]
fn revalidate_open_user_env_leaf(path: &Path, file: std::fs::File) -> io::Result<()> {
    let opened = same_file::Handle::from_file(file)?;
    // Reopen the observed path through the platform's no-follow primitive.
    // On Windows this rejects every reparse point, including uncommon
    // non-name-surrogate reparse points.
    let observed_file = crate::disk::open_regular_file_no_follow(path)?;
    let observed = same_file::Handle::from_file(observed_file)?;
    if opened != observed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} changed file identity during read", path.display()),
        ));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "redox")))]
fn revalidate_open_user_env_parent(
    parent: &Path,
    parent_fd: &std::os::fd::OwnedFd,
    directory_flags: nix::fcntl::OFlag,
) -> io::Result<()> {
    use nix::fcntl::open;
    use nix::sys::stat::{Mode, fstat};

    let opened_parent = fstat(parent_fd).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} could not revalidate its open directory identity: {error}",
                parent.display()
            ),
        )
    })?;
    let observed_parent_fd = open(parent, directory_flags, Mode::empty()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed directory authority during read: {error}",
                parent.display()
            ),
        )
    })?;
    let observed_parent = fstat(&observed_parent_fd).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} could not revalidate its directory identity: {error}",
                parent.display()
            ),
        )
    })?;
    if opened_parent.st_dev != observed_parent.st_dev
        || opened_parent.st_ino != observed_parent.st_ino
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed directory identity during read",
                parent.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "redox")))]
fn read_user_env_candidate_with_hooks(
    path: &Path,
    after_parent_open: impl FnOnce(),
    after_file_open: impl FnOnce(),
    after_read: impl FnOnce(),
) -> io::Result<Option<Vec<u8>>> {
    use nix::errno::Errno;
    use nix::fcntl::{AtFlags, OFlag, open, openat};
    use nix::sys::stat::{Mode, SFlag, fstat, fstatat};

    let parent = env_authority_parent(path);
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    let directory_flags = OFlag::O_RDONLY
        | OFlag::O_CLOEXEC
        | OFlag::O_DIRECTORY
        | OFlag::O_NOFOLLOW
        | OFlag::O_NONBLOCK;
    let parent_fd = match open(parent, directory_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    };
    after_parent_open();

    let file_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let file_fd = match openat(&parent_fd, file_name, file_flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            // The leaf may genuinely be absent, but the bound directory could
            // also have been detached or replaced after `open(parent)`. Never
            // permit that race to fall through to a lower-precedence token.
            revalidate_open_user_env_parent(parent, &parent_fd, directory_flags)?;
            return Ok(None);
        }
        Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    };
    let mut file = std::fs::File::from(file_fd);
    let bytes = read_open_user_env_file_bounded(&mut file, path, after_file_open, after_read)?;
    let opened_file = fstat(&file).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} could not revalidate its open file identity: {error}",
                path.display()
            ),
        )
    })?;
    let observed_file =
        fstatat(&parent_fd, file_name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} changed file identity during read: {error}",
                    path.display()
                ),
            )
        })?;
    if !SFlag::from_bits_truncate(observed_file.st_mode).contains(SFlag::S_IFREG)
        || opened_file.st_dev != observed_file.st_dev
        || opened_file.st_ino != observed_file.st_ino
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} changed file identity during read", path.display()),
        ));
    }

    revalidate_open_user_env_parent(parent, &parent_fd, directory_flags)?;
    Ok(Some(bytes))
}

#[cfg(not(all(unix, not(target_os = "redox"))))]
fn user_env_parent_metadata_is_safe(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_type().is_dir()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_dir() && !metadata.file_type().is_symlink()
    }
}

#[cfg(windows)]
fn bind_user_env_parent(parent: &Path) -> io::Result<same_file::Handle> {
    use std::os::windows::fs::OpenOptionsExt as _;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let directory = std::fs::OpenOptions::new()
        .read(true)
        // Keep the selected directory authority rename-bound for the whole
        // read. Rust's Windows default also grants FILE_SHARE_DELETE, which
        // lets another process rename or replace the directory while this
        // handle is retained and defeats the identity revalidation below.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)?;
    if !user_env_parent_metadata_is_safe(&directory.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular directory authority", parent.display()),
        ));
    }
    same_file::Handle::from_file(directory)
}

#[cfg(all(not(windows), not(all(unix, not(target_os = "redox")))))]
fn bind_user_env_parent(parent: &Path) -> io::Result<same_file::Handle> {
    let metadata = fs::symlink_metadata(parent)?;
    if !user_env_parent_metadata_is_safe(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular directory authority", parent.display()),
        ));
    }
    same_file::Handle::from_path(parent)
}

#[cfg(not(all(unix, not(target_os = "redox"))))]
fn revalidate_user_env_parent(parent: &Path, expected: &same_file::Handle) -> io::Result<()> {
    let observed = bind_user_env_parent(parent).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed directory authority during read: {error}",
                parent.display()
            ),
        )
    })?;
    if expected != &observed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed directory identity during read",
                parent.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(all(unix, not(target_os = "redox"))))]
fn read_user_env_candidate_with_hooks(
    path: &Path,
    after_parent_open: impl FnOnce(),
    after_file_open: impl FnOnce(),
    after_read: impl FnOnce(),
) -> io::Result<Option<Vec<u8>>> {
    let parent = env_authority_parent(path);
    let parent_before = match bind_user_env_parent(parent) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };

    // `same_file::Handle` binds the platform directory identity. The non-Unix
    // implementation cannot open the leaf relative to that handle, so it
    // revalidates the parent immediately after the bounded leaf read and
    // rejects any observed replacement.
    after_parent_open();
    let mut file = match crate::disk::open_regular_file_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            revalidate_user_env_parent(parent, &parent_before)?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let bytes = read_open_user_env_file_bounded(&mut file, path, after_file_open, after_read)?;
    revalidate_open_user_env_leaf(path, file)?;
    revalidate_user_env_parent(parent, &parent_before)?;
    Ok(Some(bytes))
}

fn read_user_env_candidate(path: &Path) -> io::Result<Option<Vec<u8>>> {
    read_user_env_candidate_with_hooks(path, || {}, || {}, || {})
}

fn env_authority_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Read one explicitly selected environment-file authority as bounded UTF-8.
///
/// Setup and legacy import use this fresh (uncached) seam. Keeping it beside
/// runtime discovery ensures every caller gets the same regular-file,
/// no-follow, parent-binding, size-bound, identity-revalidation, and repeated
/// content/metadata checks as normal user configuration loading. These checks
/// detect observed races; they do not lock out arbitrary in-place writers.
///
/// # Errors
///
/// Returns an error when an existing authority is unsafe, unreadable,
/// oversized, invalid UTF-8, or changes identity/content generation during the read.
pub fn read_env_authority_text(path: &Path) -> io::Result<Option<String>> {
    let Some(bytes) = read_user_env_candidate(path)? else {
        return Ok(None);
    };
    String::from_utf8(bytes).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid UTF-8: {error}", path.display()),
        )
    })
}

/// Resolve the credential-file authority shared by runtime startup and setup.
///
/// A process value takes precedence over the user-global configuration; a
/// project .env cannot choose the file. Keep this separate from inline-token
/// resolution because setup ranks its explicit env-file snapshot ahead of an
/// inline process token. An invalid selected file must never fall through to
/// another credential source or to unauthenticated startup.
///
/// # Errors
///
/// Rejects non-UTF-8 process paths and invalid or unreadable credential files.
pub(crate) fn configured_http_bearer_token_file() -> io::Result<Option<String>> {
    if matches!(
        env::var("HTTP_BEARER_TOKEN_FILE"),
        Err(env::VarError::NotUnicode(_))
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP_BEARER_TOKEN_FILE must name a valid UTF-8 absolute path",
        ));
    }
    infra_env_value("HTTP_BEARER_TOKEN_FILE")
        .map(|path| read_http_bearer_token_file(Path::new(&path)))
        .transpose()
}

/// Read an explicitly selected bearer token without exposing it in process
/// arguments, service-manager metadata, or the process environment.
///
/// The file must have an absolute path and satisfy the same bounded,
/// regular-file, no-follow authority checks as user configuration. Its content
/// is literal UTF-8, not shell or dotenv syntax. One final LF or CRLF is allowed;
/// all other whitespace and punctuation are preserved exactly.
///
/// # Errors
///
/// Rejects missing, unsafe, unreadable, oversized, or invalid UTF-8 files, as
/// well as empty/whitespace-only tokens and tokens containing CR, LF, or NUL.
/// Error messages identify the file but never include credential contents.
pub fn read_http_bearer_token_file(path: &Path) -> io::Result<String> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTTP_BEARER_TOKEN_FILE must name an absolute path",
        ));
    }
    let contents = read_env_authority_text(path)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot read HTTP_BEARER_TOKEN_FILE {}: {error}",
                    path.display()
                ),
            )
        })?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("HTTP_BEARER_TOKEN_FILE {} does not exist", path.display()),
            )
        })?;
    let token = contents
        .strip_suffix("\r\n")
        .or_else(|| contents.strip_suffix('\n'))
        .unwrap_or(&contents);
    if token.trim().is_empty() || token.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HTTP_BEARER_TOKEN_FILE {} must contain one nonempty token without CR, LF, or NUL",
                path.display()
            ),
        ));
    }
    Ok(token.to_owned())
}

/// Return the current process's user env-file authority candidates in exact
/// precedence order.
///
/// This is the same list consumed by [`Config::from_env`]. Exposing the ordered
/// paths lets one-shot migration commands take a fresh, bounded snapshot
/// without consulting the process-global configuration cache.
#[must_use]
pub fn user_env_authority_candidates() -> Vec<PathBuf> {
    let home = configured_home_dir().filter(|path| path.is_absolute());
    let xdg = xdg_config_dir();
    user_env_file_candidates(home.as_deref(), xdg.as_deref())
}

fn load_user_env_values_from_with_reader(
    home: Option<&Path>,
    xdg_config_dir: Option<&Path>,
    mut read_candidate: impl FnMut(&Path) -> io::Result<Option<Vec<u8>>>,
) -> UserEnvLoad {
    let candidates = user_env_file_candidates(home, xdg_config_dir);
    for (index, path) in candidates.iter().enumerate() {
        let bytes = match read_candidate(path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(error) => return UserEnvLoad::rejected(path, &error),
        };

        // Absence is not a durable observation across independently opened
        // candidate paths. Before accepting a lower-precedence file, re-probe
        // every higher-precedence authority and fail closed if one appeared or
        // became unreadable while this selection was in flight.
        for higher_path in &candidates[..index] {
            match read_candidate(higher_path) {
                Ok(None) => {}
                Ok(Some(_)) => {
                    let error = io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "{} became present while evaluating lower-precedence {}",
                            higher_path.display(),
                            path.display()
                        ),
                    );
                    return UserEnvLoad::rejected(higher_path, &error);
                }
                Err(error) => return UserEnvLoad::rejected(higher_path, &error),
            }
        }

        let contents = match String::from_utf8(bytes) {
            Ok(contents) => contents,
            Err(error) => {
                let error = io::Error::new(io::ErrorKind::InvalidData, error);
                return UserEnvLoad::rejected(path, &error);
            }
        };
        return UserEnvLoad::loaded(parse_dotenv_contents(&contents));
    }
    UserEnvLoad::absent()
}

fn load_user_env_values_from(home: Option<&Path>, xdg_config_dir: Option<&Path>) -> UserEnvLoad {
    load_user_env_values_from_with_reader(home, xdg_config_dir, read_user_env_candidate)
}

fn user_env_load() -> std::sync::Arc<UserEnvLoad> {
    current_config_generation()
        .user_env
        .get_or_init(|| {
            let home = configured_home_dir().filter(|path| path.is_absolute());
            let xdg = xdg_config_dir();
            std::sync::Arc::new(load_user_env_values_from(home.as_deref(), xdg.as_deref()))
        })
        .clone()
}

/// Return the reason the user-global env-file authority was rejected.
///
/// An absent credential file is not an error and returns `None`. Once a
/// higher-precedence candidate exists but cannot be read as one bounded,
/// regular, no-follow authority, lower-precedence files are never consulted.
#[must_use]
pub fn user_env_authority_error() -> Option<String> {
    user_env_load().authority_error.clone()
}

/// Read a value from the user-global env file (`~/.mcp_agent_mail/.env`).
#[must_use]
pub fn user_env_value(key: &str) -> Option<String> {
    user_env_load().values.get(key).cloned()
}

/// Read a value with full precedence: process env → user env file → project `.env`.
#[must_use]
pub fn full_env_value(key: &str) -> Option<String> {
    env_value(key)
}

#[cfg(test)]
fn layered_env_value(
    process_value: Option<String>,
    user_envfile_value: Option<String>,
    project_dotenv_value: Option<String>,
) -> Option<String> {
    process_value
        .or(user_envfile_value)
        .or(project_dotenv_value)
}

/// Read a value from the process environment only.
///
/// Unlike [`env_value`], this intentionally skips the user-global env file and
/// project-local `.env` layers. It still honors the process-env override hook
/// used by tests and deterministic harnesses.
#[must_use]
pub fn process_env_value(key: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(v) = test_env_override_value(key) {
        return Some(v);
    }
    if let Some(v) = process_env_override_value(key) {
        return Some(v);
    }
    env::var(key).ok()
}

/// Canonical tracing level for a `LOG_LEVEL` value: case-insensitive, and the
/// Python-era `WARNING`, `CRITICAL` and `FATAL` spellings are accepted.
#[must_use]
pub fn normalize_log_level(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trace" => Some("trace"),
        "debug" => Some("debug"),
        "info" => Some("info"),
        "warn" | "warning" => Some("warn"),
        "error" | "critical" | "fatal" => Some("error"),
        "off" | "none" => Some("off"),
        _ => None,
    }
}

/// Whether `LOG_LEVEL` is stricter than the `warn` floor dependencies normally
/// log at, so it must silence their warnings too.
#[must_use]
pub fn log_level_silences_dependency_warnings(level: &str) -> bool {
    matches!(level, "error" | "off")
}

/// Read a value from the real environment first, then the user-global env file,
/// then the working-directory `.env`.
///
/// Once a higher-priority user env-file candidate is rejected, the project
/// `.env` tier is suppressed rather than becoming an accidental credential or
/// infrastructure fallback.
#[must_use]
pub fn env_value(key: &str) -> Option<String> {
    if let Some(value) = process_env_value(key) {
        return Some(value);
    }
    let user_env = user_env_load();
    if user_env.authority_error.is_some() {
        return None;
    }
    user_env
        .values
        .get(key)
        .cloned()
        .or_else(|| dotenv_value(key))
}

/// Read an **infrastructure-level** environment value.
///
/// Like [`env_value`], but deliberately skips the project-local `.env` file.
/// This prevents a random project's `.env` from hijacking core AM infra keys
/// such as `DATABASE_URL` and `STORAGE_ROOT`, which would silently redirect
/// the server to the wrong database or storage directory.
///
/// Precedence: process env -> user-global env file (only).
#[must_use]
pub fn infra_env_value(key: &str) -> Option<String> {
    if let Some(value) = process_env_value(key) {
        return Some(value);
    }
    let user_env = user_env_load();
    if user_env.authority_error.is_some() {
        return None;
    }
    user_env.values.get(key).cloned()
}

fn normalize_http_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "mcp" | "/mcp" | "/mcp/" => return "/mcp/".to_string(),
        "api" | "/api" | "/api/" => return "/api/".to_string(),
        _ => {}
    }

    if trimmed.is_empty() {
        return "/".to_string();
    }

    let mut with_leading = trimmed.to_string();
    if !with_leading.starts_with('/') {
        with_leading.insert(0, '/');
    }

    let without_trailing = with_leading.trim_end_matches('/');
    if without_trailing.is_empty() {
        "/".to_string()
    } else {
        format!("{without_trailing}/")
    }
}

/// Read from the real environment only (no working-directory `.env` fallback).
#[must_use]
fn real_env_value(key: &str) -> Option<String> {
    #[cfg(test)]
    if let Some(v) = test_env_override_value(key) {
        return Some(v);
    }
    if let Some(v) = process_env_override_value(key) {
        return Some(v);
    }
    env::var(key).ok()
}

pub(crate) fn load_dotenv_file(path: &Path) -> HashMap<String, String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    parse_dotenv_contents(&contents)
}

/// Update (or create) an envfile at `path` by replacing/adding the provided `KEY=value` pairs.
///
/// Preserves unrelated lines and comments. Keys are matched on `KEY=` after optional leading
/// whitespace and optional `export ` prefix.
pub fn update_envfile<S: std::hash::BuildHasher>(
    path: &Path,
    updates: &HashMap<&str, String, S>,
) -> io::Result<()> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out_lines: Vec<String> = Vec::new();

    for line in existing.lines() {
        let trimmed = line.trim_start();

        let is_export = trimmed.starts_with("export ");

        let content = if is_export { &trimmed[7..] } else { trimmed };

        let Some((key_str, _)) = content.split_once('=') else {
            out_lines.push(line.to_string());

            continue;
        };

        let key = key_str.trim();

        let Some(value) = updates.get(key) else {
            out_lines.push(line.to_string());

            continue;
        };

        let comment = extract_inline_comment(line);

        // Calculate the index of '=' to preserve everything before it.
        // We find the first '=' after the key to handle potential whitespace/quoting.
        let key_start_in_line = line.find(key).unwrap_or(0);
        let equals_relative_to_key = line[key_start_in_line..].find('=').unwrap_or(0);
        let equals_idx = key_start_in_line + equals_relative_to_key;

        let prefix = &line[..=equals_idx];

        let suffix = comment.map_or_else(String::new, |c| format!(" {c}"));

        let replaced = format!("{prefix}{value}{suffix}");

        out_lines.push(replaced);

        seen.insert(key);
    }

    let mut sorted_updates: Vec<_> = updates.iter().collect();
    sorted_updates.sort_by_key(|(k, _)| *k);

    for (key, value) in sorted_updates {
        if !seen.contains(key) {
            out_lines.push(format!("{key}={value}"));
        }
    }

    let mut out = out_lines.join("\n");
    out.push('\n');

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    // Write atomically to prevent partial writes/corruption
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{file_name}.{pid}.tmp"));
    fs::write(&tmp_path, out)?;
    match fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(e)
        }
    }
}

pub(crate) fn parse_dotenv_contents(contents: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = parse_dotenv_value(value.trim());
        map.insert(key.to_string(), value);
    }
    map
}

fn parse_dotenv_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let uncommented = strip_inline_comment(trimmed);
    parse_dotenv_quoted_segments(uncommented).unwrap_or_else(|| uncommented.to_string())
}

fn strip_inline_comment(value: &str) -> &str {
    if let Some(comment) = extract_inline_comment(value) {
        let comment_start = value.len() - comment.len();
        return value[..comment_start].trim_end();
    }
    value
}

fn extract_inline_comment(line: &str) -> Option<&str> {
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        // Single quotes: no escapes allowed, they end only at the next single quote
        if in_single_quote {
            if b == b'\'' {
                in_single_quote = false;
            }
            continue;
        }

        // Handle escapes (only relevant outside single quotes)
        if escaped {
            escaped = false;
            continue;
        }

        match b {
            b'\\' => escaped = true,
            b'\'' if !in_double_quote => in_single_quote = true,
            b'"' => in_double_quote = !in_double_quote,
            b'#' if !in_double_quote && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return Some(&line[i..]);
            }
            _ => {}
        }
    }
    None
}

fn parse_dotenv_quoted_segments(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped_in_double_quote = false;
    let mut escaped_unquoted = false;
    let mut saw_quote = false;

    for ch in value.chars() {
        if in_single_quote {
            if ch == '\'' {
                in_single_quote = false;
            } else {
                out.push(ch);
            }
            continue;
        }

        if in_double_quote {
            if escaped_in_double_quote {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                escaped_in_double_quote = false;
                continue;
            }

            match ch {
                '\\' => escaped_in_double_quote = true,
                '"' => in_double_quote = false,
                _ => out.push(ch),
            }
            continue;
        }

        if escaped_unquoted {
            out.push(ch);
            escaped_unquoted = false;
            continue;
        }

        match ch {
            '\'' => {
                in_single_quote = true;
                saw_quote = true;
            }
            '"' => {
                in_double_quote = true;
                saw_quote = true;
            }
            '\\' => {
                escaped_unquoted = true;
            }
            _ => out.push(ch),
        }
    }

    if in_single_quote || in_double_quote || escaped_in_double_quote {
        return None;
    }

    saw_quote.then_some(out)
}

pub(crate) fn parse_bool(value: &str, default: bool) -> bool {
    match value.trim().to_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" => true,
        "0" | "false" | "f" | "no" | "n" => false,
        _ => default,
    }
}

fn env_bool(key: &str, default: bool) -> bool {
    env_value(key).map_or(default, |v| parse_bool(&v, default))
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    // Trim before parsing so a process-env value carrying surrounding
    // whitespace or a trailing CR (e.g. sourced from a CRLF file) is honored
    // rather than silently reverting to the default — matching env_bool /
    // env_u64_opt, which already trim.
    env_value(key)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_u16(key: &str, default: u16) -> u16 {
    env_parse(key, default)
}

fn env_u32(key: &str, default: u32) -> u32 {
    env_parse(key, default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    env_parse(key, default)
}

fn env_usize(key: &str, default: usize) -> usize {
    env_parse(key, default)
}

fn env_u64_opt(key: &str) -> Option<u64> {
    env_value(key).and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            trimmed.parse().ok()
        }
    })
}

fn env_usize_opt(key: &str) -> Option<usize> {
    env_value(key).and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            trimmed.parse().ok()
        }
    })
}

fn parse_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn normalize_tool_filter_profile(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "full" | "core" | "minimal" | "messaging" | "custom" => value.trim().to_lowercase(),
        _ => "full".to_string(),
    }
}

fn normalize_tool_filter_mode(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "include" | "exclude" => value.trim().to_lowercase(),
        _ => "include".to_string(),
    }
}

fn env_f64(key: &str, default: f64) -> f64 {
    env_value(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|f| f.is_finite())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_f64_eq(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= f64::EPSILON,
            "expected {expected}, got {actual}"
        );
    }

    struct TestEnvOverrideGuard {
        previous: Vec<(String, Option<String>)>,
    }

    impl TestEnvOverrideGuard {
        fn set(vars: &[(&str, &str)]) -> Self {
            let mut previous = Vec::new();
            TEST_ENV_OVERRIDES.with(|cell| {
                let mut map = cell.borrow_mut();
                for (key, value) in vars {
                    let old = map.get(*key).cloned();
                    previous.push(((*key).to_string(), old));
                    map.insert((*key).to_string(), (*value).to_string());
                }
            });
            Self { previous }
        }
    }

    impl Drop for TestEnvOverrideGuard {
        fn drop(&mut self) {
            TEST_ENV_OVERRIDES.with(|cell| {
                let mut map = cell.borrow_mut();
                for (key, value) in self.previous.drain(..) {
                    match value {
                        Some(v) => {
                            map.insert(key, v);
                        }
                        None => {
                            map.remove(&key);
                        }
                    }
                }
            });
        }
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.http_port, 8765);
        assert!(config.database_pool_size.is_none());
        assert!(config.database_max_overflow.is_none());
        assert!(config.database_pool_timeout.is_none());
        assert_eq!(config.cache_profile, CacheProfile::Balanced);
        assert_eq!(config.database_cache_budget_kb, 512 * 1024);
        assert_eq!(config.read_cache_entries_per_category, 16_384);
        assert_eq!(
            config.database_url,
            "sqlite+aiosqlite:///./storage.sqlite3".to_string()
        );
        assert!(config.contact_enforcement_enabled);
        assert!(!config.messaging_fail_closed_send_profile);
        assert!(!config.allow_absolute_attachment_paths);
        assert!(!config.allow_ephemeral_projects_in_default_storage);
    }

    #[test]
    fn fail_closed_send_profile_is_opt_in_and_env_configurable() {
        let _env = TestEnvOverrideGuard::set(&[("MESSAGING_FAIL_CLOSED_SEND_PROFILE", "true")]);
        assert!(Config::from_env().messaging_fail_closed_send_profile);
    }

    #[test]
    fn env_parse_trims_surrounding_whitespace() {
        // A process-env value carrying surrounding whitespace or a trailing CR
        // (e.g. sourced from a CRLF file) must still be honored — matching
        // env_bool / env_u64_opt — instead of silently reverting to the default.
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_TEST_TRIM_U64", " 256 "),
            ("AM_TEST_TRIM_U32", "512\r"),
            ("AM_TEST_TRIM_F64", "  1.5\n"),
        ]);
        assert_eq!(env_u64("AM_TEST_TRIM_U64", 7), 256);
        assert_eq!(env_u32("AM_TEST_TRIM_U32", 7), 512);
        assert_f64_eq(env_f64("AM_TEST_TRIM_F64", 9.0), 1.5);
    }

    #[test]
    fn test_cache_profile_parsing_and_budget_defaults() {
        assert_eq!(
            CacheProfile::parse("conservative"),
            CacheProfile::Conservative
        );
        assert_eq!(
            CacheProfile::parse(" high_memory "),
            CacheProfile::HighMemory
        );
        assert_eq!(CacheProfile::parse("256GB"), CacheProfile::HighMemory);
        assert_eq!(CacheProfile::parse("unknown"), CacheProfile::Balanced);

        let _env = TestEnvOverrideGuard::set(&[("AM_CACHE_PROFILE", "high-memory")]);
        let config = Config::from_env();
        assert_eq!(config.cache_profile, CacheProfile::HighMemory);
        assert_eq!(config.database_cache_budget_kb, 2 * 1024 * 1024);
        assert_eq!(config.read_cache_entries_per_category, 131_072);
    }

    #[test]
    fn test_database_cache_budget_overrides_profile_and_clamps() {
        let env_guard = TestEnvOverrideGuard::set(&[
            ("AM_CACHE_PROFILE", "high-memory"),
            ("DATABASE_CACHE_BUDGET_KB", "999999999"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.cache_profile, CacheProfile::HighMemory);
        assert_eq!(config.database_cache_budget_kb, 4_194_304);

        drop(env_guard);

        let _env = TestEnvOverrideGuard::set(&[
            ("AM_CACHE_PROFILE", "conservative"),
            ("DATABASE_CACHE_BUDGET_KB", "1"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.cache_profile, CacheProfile::Conservative);
        assert_eq!(config.database_cache_budget_kb, 16_384);
    }

    #[test]
    fn test_read_cache_entry_budget_overrides_profile_and_clamps() {
        let env_guard = TestEnvOverrideGuard::set(&[
            ("AM_CACHE_PROFILE", "high-memory"),
            ("AM_READ_CACHE_ENTRIES_PER_CATEGORY", "999999999"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.cache_profile, CacheProfile::HighMemory);
        assert_eq!(config.read_cache_entries_per_category, 1_048_576);

        drop(env_guard);

        let _env = TestEnvOverrideGuard::set(&[
            ("AM_CACHE_PROFILE", "conservative"),
            ("AM_READ_CACHE_ENTRIES_PER_CATEGORY", "1"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.cache_profile, CacheProfile::Conservative);
        assert_eq!(config.read_cache_entries_per_category, 1_024);
    }

    #[test]
    fn test_tool_call_logging_config_defaults() {
        let config = Config::default();
        assert!(config.log_tool_calls_enabled);
        assert_eq!(config.log_tool_calls_result_max_chars, 2000);
    }

    #[test]
    fn test_tool_call_logging_config_from_env() {
        let _env = TestEnvOverrideGuard::set(&[
            ("LOG_TOOL_CALLS_ENABLED", "false"),
            ("LOG_TOOL_CALLS_RESULT_MAX_CHARS", "1234"),
        ]);

        let config = Config::from_env();
        assert!(!config.log_tool_calls_enabled);
        assert_eq!(config.log_tool_calls_result_max_chars, 1234);
    }

    #[test]
    fn test_proof_gate_config_defaults() {
        let config = Config::default();
        // Off by default => self-asserted registration is unchanged.
        assert!(!config.proof_gate.enabled);
        assert_eq!(config.proof_gate.trusted_keys, [] as [String; 0]);
        assert_eq!(config.proof_gate.max_lifetime_seconds, 300);
        assert_eq!(config.proof_gate.clock_skew_seconds, 60);
        assert!(config.proof_gate.require_nonce);
    }

    #[test]
    fn test_proof_gate_config_from_env() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_REGISTRATION_PROOF_GATE_ENABLED", "true"),
            (
                "AM_REGISTRATION_PROOF_TRUSTED_KEYS",
                " aaaa , bbbb ,, cccc ",
            ),
            ("AM_REGISTRATION_PROOF_MAX_LIFETIME_SECONDS", "900"),
            ("AM_REGISTRATION_PROOF_CLOCK_SKEW_SECONDS", "30"),
            ("AM_REGISTRATION_PROOF_REQUIRE_NONCE", "false"),
        ]);

        let config = Config::from_env();
        assert!(config.proof_gate.enabled);
        // parse_csv trims and drops empties.
        assert_eq!(config.proof_gate.trusted_keys, vec!["aaaa", "bbbb", "cccc"]);
        assert_eq!(config.proof_gate.max_lifetime_seconds, 900);
        assert_eq!(config.proof_gate.clock_skew_seconds, 30);
        assert!(!config.proof_gate.require_nonce);
    }

    #[test]
    fn test_archive_maintenance_interval_clamps_low() {
        let _env = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "5")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 60);
    }

    #[test]
    fn test_archive_maintenance_interval_clamps_high() {
        let _env = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "999999")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 86_400);
    }

    #[test]
    fn test_archive_maintenance_interval_accepts_valid() {
        let _env = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "900")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 900);
    }

    #[test]
    fn test_archive_maintenance_disabled_via_env() {
        let _env = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_DISABLED", "1")]);
        let config = Config::from_env();
        assert!(!config.archive_maintenance_enabled);
    }

    #[test]
    fn test_health_sweep_config_defaults() {
        let config = Config::default();
        assert!(config.health_sweep_enabled);
        assert_eq!(config.health_sweep_interval_seconds, 900);
        assert_eq!(config.health_sweep_batch, 5);
        assert_eq!(config.health_commit_coalescer_p99_degraded_ms, 15_000);
        assert_eq!(config.boot_check_mode, "warn");
        assert!(!config.boot_auto_repair_enabled);
    }

    #[test]
    fn test_commit_coalescer_health_bound_from_env_is_capped_at_client_deadline() {
        let _env =
            TestEnvOverrideGuard::set(&[("AM_HEALTH_COMMIT_COALESCER_P99_DEGRADED_MS", "40000")]);

        assert_eq!(
            Config::from_env().health_commit_coalescer_p99_degraded_ms,
            ECOSYSTEM_CLIENT_DEADLINE_MS
        );
    }

    #[test]
    fn test_health_sweep_config_from_env() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_HEALTH_SWEEP_ENABLED", "false"),
            ("AM_HEALTH_SWEEP_INTERVAL_SEC", "60"),
            ("AM_HEALTH_SWEEP_BATCH", "12"),
        ]);

        let config = Config::from_env();
        assert!(!config.health_sweep_enabled);
        assert_eq!(config.health_sweep_interval_seconds, 60);
        assert_eq!(config.health_sweep_batch, 12);
    }

    #[test]
    fn test_health_sweep_interval_invalid_env_falls_back_to_default() {
        let _env = TestEnvOverrideGuard::set(&[("AM_HEALTH_SWEEP_INTERVAL_SEC", "garbage")]);
        let config = Config::from_env();
        assert_eq!(config.health_sweep_interval_seconds, 900);
    }

    #[test]
    fn test_health_sweep_batch_floor_is_one() {
        let _env = TestEnvOverrideGuard::set(&[("AM_HEALTH_SWEEP_BATCH", "0")]);
        let config = Config::from_env();
        assert_eq!(config.health_sweep_batch, 1);
    }

    #[test]
    fn test_boot_check_mode_env_abort() {
        let _env = TestEnvOverrideGuard::set(&[("AM_BOOT_CHECK_MODE", "abort")]);

        let config = Config::from_env();

        assert_eq!(config.boot_check_mode, "abort");
        assert!(!config.boot_auto_repair_enabled);
    }

    #[test]
    fn test_boot_check_auto_repair_requires_literal_gate() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_BOOT_CHECK_MODE", "auto_repair"),
            ("AM_BOOT_AUTO_REPAIR", "true"),
        ]);

        let config = Config::from_env();

        assert_eq!(config.boot_check_mode, "warn");
        assert!(!config.boot_auto_repair_enabled);
    }

    #[test]
    fn test_boot_check_auto_repair_accepts_literal_gate() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_BOOT_CHECK_MODE", "auto_repair"),
            ("AM_BOOT_AUTO_REPAIR", BOOT_AUTO_REPAIR_GATE_VALUE),
        ]);

        let config = Config::from_env();

        assert_eq!(config.boot_check_mode, "auto_repair");
        assert!(config.boot_auto_repair_enabled);
    }

    #[test]
    fn test_atc_defaults_align_with_baseline_contract() {
        let config = Config::default();

        assert!(config.atc_enabled);
        assert_eq!(
            config.atc_probe_interval_secs,
            crate::atc_baseline::BASELINE_TIMING.probe_interval_micros as u64 / 1_000_000
        );
        assert_eq!(
            config.atc_advisory_cooldown_secs,
            crate::atc_baseline::BASELINE_TIMING.advisory_cooldown_micros as u64 / 1_000_000
        );
        assert_eq!(
            config.atc_summary_interval_secs,
            crate::atc_baseline::BASELINE_TIMING.summary_interval_micros as u64 / 1_000_000
        );
        assert_eq!(
            config.atc_safe_mode_recovery_count,
            crate::atc_baseline::BASELINE_CALIBRATION.safe_mode_recovery_count
        );
        assert_f64_eq(
            config.atc_eprocess_threshold,
            crate::atc_baseline::BASELINE_CALIBRATION.eprocess_alert_threshold,
        );
        assert_f64_eq(
            config.atc_cusum_threshold,
            crate::atc_baseline::BASELINE_CALIBRATION.cusum_threshold,
        );
        assert_f64_eq(
            config.atc_cusum_delta,
            crate::atc_baseline::BASELINE_CALIBRATION.cusum_delta,
        );
        assert_eq!(
            config.atc_ledger_capacity,
            crate::atc_baseline::BASELINE_CALIBRATION.ledger_capacity
        );
        assert_f64_eq(
            config.atc_suspicion_k,
            crate::atc_baseline::BASELINE_SUSPICION_K,
        );
    }

    #[test]
    fn test_atc_env_overrides_and_clamps() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_ATC_ENABLED", "false"),
            ("AM_ATC_PROBE_INTERVAL_SECS", "1"),
            ("AM_ATC_ADVISORY_COOLDOWN_SECS", "2"),
            ("AM_ATC_SUMMARY_INTERVAL_SECS", "3"),
            ("AM_ATC_SAFE_MODE_RECOVERY_COUNT", "0"),
            ("AM_ATC_EPROCESS_THRESHOLD", "21.5"),
            ("AM_ATC_CUSUM_THRESHOLD", "7.25"),
            ("AM_ATC_CUSUM_DELTA", "0.3"),
            ("AM_ATC_LEDGER_CAPACITY", "4"),
            ("AM_ATC_SUSPICION_K", "4.5"),
        ]);

        let config = Config::from_env();
        assert!(!config.atc_enabled);
        assert_eq!(config.atc_probe_interval_secs, 5);
        assert_eq!(config.atc_advisory_cooldown_secs, 10);
        assert_eq!(config.atc_summary_interval_secs, 10);
        assert_eq!(config.atc_safe_mode_recovery_count, 1);
        assert_f64_eq(config.atc_eprocess_threshold, 21.5);
        assert_f64_eq(config.atc_cusum_threshold, 7.25);
        assert_f64_eq(config.atc_cusum_delta, 0.3);
        assert_eq!(config.atc_ledger_capacity, 10);
        assert_f64_eq(config.atc_suspicion_k, 4.5);
    }

    #[test]
    fn test_atc_write_mode_parsing() {
        assert!(AtcWriteMode::from_str_lossy("off").is_off());
        assert!(AtcWriteMode::from_str_lossy("shadow").is_shadow());
        assert!(AtcWriteMode::from_str_lossy("SHADOW").is_shadow());
        assert!(AtcWriteMode::from_str_lossy("  Shadow  ").is_shadow());
        assert!(AtcWriteMode::from_str_lossy("live").is_live());
        assert!(AtcWriteMode::from_str_lossy("LIVE").is_live());
        assert!(AtcWriteMode::from_str_lossy("bogus").is_off());
        assert!(AtcWriteMode::from_str_lossy("").is_off());
    }

    #[test]
    fn test_atc_write_mode_env_override() {
        let _env = TestEnvOverrideGuard::set(&[("AM_ATC_WRITE_MODE", "shadow")]);
        let config = Config::from_env();
        assert!(config.atc_write_mode.is_shadow());
    }

    #[test]
    fn test_config_get_bypasses_stale_cache_when_process_override_active() {
        Config::reset_cached();
        {
            let stale = Config {
                atc_write_mode: AtcWriteMode::Off,
                ..Config::default()
            };
            let generation = current_config_generation();
            let mut guard = generation
                .config
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(stale);
        }

        with_process_env_overrides_for_test(
            &[
                ("AM_ATC_WRITE_MODE", "live"),
                ("ATC_LEARNING_DISABLED", "0"),
            ],
            || {
                assert!(Config::get().atc_write_mode.is_live());
            },
        );

        Config::reset_cached();
    }

    #[test]
    fn test_atc_learning_disabled_overrides_write_mode() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_ATC_WRITE_MODE", "live"),
            ("ATC_LEARNING_DISABLED", "1"),
        ]);
        let config = Config::from_env();
        assert!(
            config.atc_write_mode.is_off(),
            "ATC_LEARNING_DISABLED=1 must force write mode to off even when AM_ATC_WRITE_MODE=live"
        );
        assert!(
            !config.atc_enabled,
            "ATC_LEARNING_DISABLED=1 must fully disable ATC (atc_enabled=false), not just the \
             write mode — otherwise the Live operator keeps writing the experience ledger and \
             corrupts its index"
        );
    }

    #[test]
    fn test_atc_write_mode_default_is_off() {
        let config = Config::default();
        assert!(config.atc_write_mode.is_off());
    }

    #[test]
    fn test_console_layout_defaults() {
        let config = Config::default();
        assert_eq!(config.console_ui_height_percent, 33);
        assert_eq!(config.console_ui_anchor, ConsoleUiAnchor::Bottom);
        assert!(config.console_ui_auto_size);
        assert_eq!(config.console_inline_auto_min_rows, 8);
        assert_eq!(config.console_inline_auto_max_rows, 18);
        assert_eq!(config.console_split_mode, ConsoleSplitMode::Inline);
        assert_eq!(config.console_split_ratio_percent, 30);
        assert_eq!(config.console_theme, ConsoleThemeId::CyberpunkAurora);
        assert!(config.console_auto_save);
        assert!(config.console_interactive_enabled);
    }

    #[test]
    fn test_console_layout_from_env_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        let env_path_str = env_path.to_string_lossy().to_string();
        let vars = vec![
            ("CONSOLE_PERSIST_PATH", env_path_str.as_str()),
            ("CONSOLE_UI_HEIGHT_PERCENT", "50"),
            ("CONSOLE_UI_ANCHOR", "top"),
            ("CONSOLE_UI_AUTO_SIZE", "true"),
            ("CONSOLE_INLINE_AUTO_MIN_ROWS", "4"),
            ("CONSOLE_INLINE_AUTO_MAX_ROWS", "10"),
            ("CONSOLE_SPLIT_MODE", "left"),
            ("CONSOLE_SPLIT_RATIO_PERCENT", "40"),
            ("CONSOLE_THEME", "high_contrast"),
            ("CONSOLE_AUTO_SAVE", "false"),
            ("CONSOLE_INTERACTIVE", "false"),
        ];
        let _env = TestEnvOverrideGuard::set(&vars);

        let config = Config::from_env();
        assert_eq!(config.console_persist_path, env_path);
        assert_eq!(config.console_ui_height_percent, 50);
        assert_eq!(config.console_ui_anchor, ConsoleUiAnchor::Top);
        assert!(config.console_ui_auto_size);
        assert_eq!(config.console_inline_auto_min_rows, 4);
        assert_eq!(config.console_inline_auto_max_rows, 10);
        assert_eq!(config.console_split_mode, ConsoleSplitMode::Left);
        assert_eq!(config.console_split_ratio_percent, 40);
        assert_eq!(config.console_theme, ConsoleThemeId::HighContrast);
        assert!(!config.console_auto_save);
        assert!(!config.console_interactive_enabled);
    }

    #[test]
    fn test_console_layout_reads_user_envfile_when_env_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        std::fs::write(
            &env_path,
            "CONSOLE_UI_HEIGHT_PERCENT=55\nCONSOLE_UI_ANCHOR=top\nCONSOLE_UI_AUTO_SIZE=1\nCONSOLE_THEME=darcula\n",
        )
        .expect("write envfile");
        let env_path_str = env_path.to_string_lossy().to_string();
        let vars = vec![("CONSOLE_PERSIST_PATH", env_path_str.as_str())];
        let _env = TestEnvOverrideGuard::set(&vars);

        let config = Config::from_env();
        assert_eq!(config.console_persist_path, env_path);
        assert_eq!(config.console_ui_height_percent, 55);
        assert_eq!(config.console_ui_anchor, ConsoleUiAnchor::Top);
        assert!(config.console_ui_auto_size);
        assert_eq!(config.console_theme, ConsoleThemeId::Darcula);
    }

    #[test]
    fn test_tui_accessibility_reads_user_envfile_when_env_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        std::fs::write(
            &env_path,
            "TUI_HIGH_CONTRAST=true\nTUI_KEY_HINTS=false\nTUI_REDUCED_MOTION=1\nTUI_SCREEN_READER=yes\n",
        )
        .expect("write envfile");
        let env_path_str = env_path.to_string_lossy().to_string();
        let vars = vec![("CONSOLE_PERSIST_PATH", env_path_str.as_str())];
        let _env = TestEnvOverrideGuard::set(&vars);

        let config = Config::from_env();
        assert!(config.tui_high_contrast);
        assert!(!config.tui_key_hints);
        assert!(config.tui_reduced_motion);
        assert!(config.tui_screen_reader);
    }

    #[test]
    fn test_tui_theme_reads_user_envfile_when_env_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        std::fs::write(&env_path, "TUI_THEME=solarized\n").expect("write envfile");
        let env_path_str = env_path.to_string_lossy().to_string();
        let vars = vec![("CONSOLE_PERSIST_PATH", env_path_str.as_str())];
        let _env = TestEnvOverrideGuard::set(&vars);

        let config = Config::from_env();
        assert_eq!(config.tui_theme, "solarized");
    }

    #[test]
    fn test_console_persist_path_expands_tilde() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let _env = TestEnvOverrideGuard::set(&[(
            "CONSOLE_PERSIST_PATH",
            "~/.config/mcp-agent-mail/config.env",
        )]);
        let config = Config::from_env();
        assert_eq!(
            config.console_persist_path,
            home.join(".config/mcp-agent-mail/config.env")
        );
    }

    #[test]
    fn test_console_layout_env_overrides_user_envfile() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        std::fs::write(
            &env_path,
            "CONSOLE_UI_HEIGHT_PERCENT=40\nCONSOLE_THEME=darcula\n",
        )
        .expect("write envfile");
        let env_path_str = env_path.to_string_lossy().to_string();
        let vars = vec![
            ("CONSOLE_PERSIST_PATH", env_path_str.as_str()),
            ("CONSOLE_UI_HEIGHT_PERCENT", "60"),
            ("CONSOLE_THEME", "high_contrast"),
        ];
        let _env = TestEnvOverrideGuard::set(&vars);

        let config = Config::from_env();
        assert_eq!(config.console_ui_height_percent, 60);
        assert_eq!(config.console_theme, ConsoleThemeId::HighContrast);
    }

    #[test]
    fn test_update_envfile_handles_quoted_hash_correctly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        // Initial value is quoted and contains a hash
        std::fs::write(&env_path, "SECRET=\"password # with hash\"\nOTHER=1\n")
            .expect("write envfile");

        let mut updates: HashMap<&str, String> = HashMap::new();
        updates.insert("SECRET", "\"new_value\"".to_string());

        update_envfile(&env_path, &updates).expect("update envfile");
        let content = std::fs::read_to_string(&env_path).expect("read envfile");

        // If extract_inline_comment is broken, it will strip " # with hash" and append it as a comment
        // Resulting in: SECRET="new_value" # with hash
        // But the original intention was likely that " # with hash" was PART of the value.
        // However, update_envfile replaces the value entirely.
        // The issue is whether " # with hash" is considered a comment on the line or part of the value.
        // In .env syntax, comments start with #. But inside quotes, they are literal.
        // The current implementation treats it as a comment even inside quotes.

        // Let's assert what we expect. Correct behavior is that " # with hash" was part of the value,
        // so it should NOT be preserved as a comment on the new line.
        assert!(
            !content.contains("# with hash"),
            "Inline comment extractor incorrectly identified quoted hash as comment"
        );
        assert!(content.contains("SECRET=\"new_value\""));
    }

    #[test]
    fn test_update_envfile_preserves_real_inline_comments() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_path = tmp.path().join("config.env");
        std::fs::write(
            &env_path,
            "# Header comment\nOTHER=1\nexport CONSOLE_UI_HEIGHT_PERCENT=33 # trailing\n\n",
        )
        .expect("write envfile");

        let mut updates: HashMap<&str, String> = HashMap::new();
        updates.insert("CONSOLE_UI_HEIGHT_PERCENT", "50".to_string());
        updates.insert("CONSOLE_UI_ANCHOR", "top".to_string());

        update_envfile(&env_path, &updates).expect("update envfile");
        let content1 = std::fs::read_to_string(&env_path).expect("read envfile");
        assert!(content1.contains("# Header comment"));
        assert!(content1.contains("OTHER=1"));
        assert!(content1.contains("CONSOLE_UI_HEIGHT_PERCENT=50"));
        assert!(content1.contains("CONSOLE_UI_ANCHOR=top"));

        update_envfile(&env_path, &updates).expect("update envfile again");
        let content2 = std::fs::read_to_string(&env_path).expect("read envfile");
        assert_eq!(content1, content2, "expected update to be idempotent");
    }

    #[test]
    fn test_from_env() {
        // This just tests that from_env doesn't panic
        let _config = Config::from_env();
    }

    #[test]
    fn test_cors_defaults_follow_environment() {
        let mut config = Config {
            app_environment: AppEnvironment::Development,
            ..Config::default()
        };
        config.apply_environment_defaults();
        assert!(config.http_cors_enabled);

        let mut config = Config {
            app_environment: AppEnvironment::Production,
            ..Config::default()
        };
        config.apply_environment_defaults();
        assert!(!config.http_cors_enabled);
    }

    #[test]
    fn test_parse_bool_defaults() {
        assert!(parse_bool("true", false));
        assert!(parse_bool("1", false));
        assert!(!parse_bool("false", true));
        assert!(!parse_bool("0", true));
        assert!(parse_bool("maybe", true));
        assert!(!parse_bool("maybe", false));
        assert!(parse_bool("", true));
        assert!(!parse_bool("", false));
    }

    #[test]
    fn test_parse_csv_trims_and_skips_empty() {
        let parsed = parse_csv(" one, two , ,three,, ");
        assert_eq!(parsed, vec!["one", "two", "three"]);
    }

    #[test]
    fn test_load_dotenv_missing_returns_empty() {
        let values = load_dotenv_file(Path::new("/nonexistent/does-not-exist.env"));
        assert!(values.is_empty());
    }

    #[test]
    fn test_parse_dotenv_contents() {
        let contents = r#"
            # Comment
            export FOO=bar
            EMPTY=
            QUOTED="hello world"
            SINGLE='hi'
            TRAIL=keep # comment
            ESCAPED="line\nnext"
        "#;
        let values = parse_dotenv_contents(contents);
        assert_eq!(values.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(values.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(values.get("QUOTED"), Some(&"hello world".to_string()));
        assert_eq!(values.get("SINGLE"), Some(&"hi".to_string()));
        assert_eq!(values.get("TRAIL"), Some(&"keep".to_string()));
        assert_eq!(values.get("ESCAPED"), Some(&"line\nnext".to_string()));
    }

    #[test]
    fn test_parse_dotenv_contents_with_inline_quote_segments() {
        let contents = r#"
            CONCAT=bar" # not a comment"
            MIXED=prefix"quoted"suffix # real comment
            SINGLE=pre'quoted # literal'post # trailing comment
        "#;
        let values = parse_dotenv_contents(contents);
        assert_eq!(
            values.get("CONCAT").map(String::as_str),
            Some("bar # not a comment")
        );
        assert_eq!(
            values.get("MIXED").map(String::as_str),
            Some("prefixquotedsuffix")
        );
        assert_eq!(
            values.get("SINGLE").map(String::as_str),
            Some("prequoted # literalpost")
        );
    }

    // -----------------------------------------------------------------------
    // should_expose_tool
    // -----------------------------------------------------------------------

    fn make_filter(enabled: bool, profile: &str) -> Config {
        Config {
            tool_filter: ToolFilterSettings {
                enabled,
                profile: profile.to_string(),
                ..ToolFilterSettings::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn filter_disabled_exposes_all() {
        let config = make_filter(false, "full");
        assert!(config.should_expose_tool("send_message", "messaging"));
        assert!(config.should_expose_tool("obscure_tool", "unknown_cluster"));
    }

    #[test]
    fn default_rbac_readonly_tools_exclude_state_mutating_inbox_fetch() {
        let config = Config::default();

        assert!(
            !config
                .http_rbac_readonly_tools
                .iter()
                .any(|tool| tool == "fetch_inbox"),
            "fetch_inbox records read state and must require a writer role"
        );
        assert!(
            config
                .http_rbac_readonly_tools
                .iter()
                .any(|tool| tool == "fetch_inbox_events"),
            "fetch_inbox_events is non-mutating and should remain reader-accessible"
        );
        assert!(
            config
                .http_rbac_readonly_tools
                .iter()
                .any(|tool| tool == "fetch_inbox_product"),
            "fetch_inbox_product is non-mutating and should remain reader-accessible"
        );
        assert!(
            config
                .http_rbac_readonly_tools
                .iter()
                .any(|tool| tool == "get_message_delivery_receipt"),
            "get_message_delivery_receipt is non-mutating and should remain reader-accessible"
        );
    }

    #[test]
    fn full_profile_exposes_all() {
        let config = make_filter(true, "full");
        assert!(config.should_expose_tool("send_message", "messaging"));
        assert!(config.should_expose_tool("anything", "whatever"));
    }

    #[test]
    fn core_profile_includes_identity_cluster() {
        let config = make_filter(true, "core");
        assert!(config.should_expose_tool("register_agent", "identity"));
        assert!(config.should_expose_tool("create_agent_identity", "identity"));
    }

    #[test]
    fn core_profile_includes_messaging_cluster() {
        let config = make_filter(true, "core");
        assert!(config.should_expose_tool("send_message", "messaging"));
        assert!(config.should_expose_tool("reply_message", "messaging"));
    }

    #[test]
    fn core_profile_includes_file_reservations_cluster() {
        let config = make_filter(true, "core");
        assert!(config.should_expose_tool("file_reservation_paths", "file_reservations"));
    }

    #[test]
    fn core_profile_includes_workflow_macros_cluster() {
        let config = make_filter(true, "core");
        assert!(config.should_expose_tool("macro_start_session", "workflow_macros"));
    }

    #[test]
    fn core_profile_includes_explicit_tools() {
        let config = make_filter(true, "core");
        assert!(config.should_expose_tool("health_check", "other"));
        assert!(config.should_expose_tool("ensure_project", "other"));
    }

    #[test]
    fn core_profile_excludes_non_core_tools() {
        let config = make_filter(true, "core");
        assert!(!config.should_expose_tool("search_messages", "search"));
        assert!(!config.should_expose_tool("summarize_thread", "search"));
        assert!(
            !config.should_expose_tool("fetch_inbox_events", "messaging"),
            "restart-safe monitor polling belongs to the messaging profile, not compact core"
        );
        assert!(
            !config.should_expose_tool("get_message_delivery_receipt", "messaging"),
            "delivery-receipt forensics belong to the messaging profile, not compact core"
        );
    }

    #[test]
    fn minimal_profile_includes_only_six_tools() {
        let config = make_filter(true, "minimal");
        assert!(config.should_expose_tool("health_check", "any"));
        assert!(config.should_expose_tool("ensure_project", "any"));
        assert!(config.should_expose_tool("register_agent", "any"));
        assert!(config.should_expose_tool("send_message", "any"));
        assert!(config.should_expose_tool("fetch_inbox", "any"));
        assert!(config.should_expose_tool("acknowledge_message", "any"));
    }

    #[test]
    fn minimal_profile_excludes_others() {
        let config = make_filter(true, "minimal");
        assert!(!config.should_expose_tool("reply_message", "messaging"));
        assert!(!config.should_expose_tool("file_reservation_paths", "file_reservations"));
        assert!(!config.should_expose_tool("search_messages", "search"));
    }

    #[test]
    fn messaging_profile_includes_identity_messaging_contact() {
        let config = make_filter(true, "messaging");
        assert!(config.should_expose_tool("register_agent", "identity"));
        assert!(config.should_expose_tool("send_message", "messaging"));
        assert!(config.should_expose_tool("request_contact", "contact"));
    }

    #[test]
    fn messaging_profile_includes_explicit_tools() {
        let config = make_filter(true, "messaging");
        assert!(config.should_expose_tool("health_check", "other"));
        assert!(config.should_expose_tool("ensure_project", "other"));
        assert!(config.should_expose_tool("search_messages", "other"));
    }

    #[test]
    fn messaging_profile_excludes_reservations() {
        let config = make_filter(true, "messaging");
        assert!(!config.should_expose_tool("file_reservation_paths", "file_reservations"));
    }

    #[test]
    fn custom_include_mode_includes_listed() {
        let config = Config {
            tool_filter: ToolFilterSettings {
                enabled: true,
                profile: "custom".to_string(),
                mode: "include".to_string(),
                clusters: vec!["identity".to_string()],
                tools: vec!["search_messages".to_string()],
            },
            ..Config::default()
        };
        assert!(config.should_expose_tool("register_agent", "identity"));
        assert!(config.should_expose_tool("search_messages", "other"));
    }

    #[test]
    fn custom_include_mode_excludes_unlisted() {
        let config = Config {
            tool_filter: ToolFilterSettings {
                enabled: true,
                profile: "custom".to_string(),
                mode: "include".to_string(),
                clusters: vec!["identity".to_string()],
                tools: vec![],
            },
            ..Config::default()
        };
        assert!(!config.should_expose_tool("send_message", "messaging"));
    }

    #[test]
    fn custom_exclude_mode_excludes_listed() {
        let config = Config {
            tool_filter: ToolFilterSettings {
                enabled: true,
                profile: "custom".to_string(),
                mode: "exclude".to_string(),
                clusters: vec!["identity".to_string()],
                tools: vec!["search_messages".to_string()],
            },
            ..Config::default()
        };
        assert!(!config.should_expose_tool("register_agent", "identity"));
        assert!(!config.should_expose_tool("search_messages", "other"));
    }

    #[test]
    fn custom_exclude_mode_includes_unlisted() {
        let config = Config {
            tool_filter: ToolFilterSettings {
                enabled: true,
                profile: "custom".to_string(),
                mode: "exclude".to_string(),
                clusters: vec!["identity".to_string()],
                tools: vec![],
            },
            ..Config::default()
        };
        assert!(config.should_expose_tool("send_message", "messaging"));
    }

    #[test]
    fn custom_empty_lists_exposes_all() {
        let config = Config {
            tool_filter: ToolFilterSettings {
                enabled: true,
                profile: "custom".to_string(),
                mode: "include".to_string(),
                clusters: vec![],
                tools: vec![],
            },
            ..Config::default()
        };
        assert!(config.should_expose_tool("anything", "whatever"));
    }

    #[test]
    fn unknown_profile_acts_as_passthrough() {
        let config = make_filter(true, "nonexistent");
        // Unknown profile has empty cluster/tool lists, and since both are empty,
        // the final check `profile_clusters.is_empty() && profile_tools.is_empty()`
        // returns true — it acts as a pass-through (exposes all tools).
        assert!(config.should_expose_tool("anything", "whatever"));
    }

    #[test]
    fn tui_enabled_defaults_to_true() {
        let config = Config::default();
        assert!(config.tui_enabled);
    }

    #[test]
    fn tui_enabled_from_env_false() {
        let _env = TestEnvOverrideGuard::set(&[("TUI_ENABLED", "false")]);
        let config = Config::from_env();
        assert!(!config.tui_enabled);
    }

    #[test]
    fn tui_enabled_from_env_true() {
        let _env = TestEnvOverrideGuard::set(&[("TUI_ENABLED", "true")]);
        let config = Config::from_env();
        assert!(config.tui_enabled);
    }

    #[test]
    fn http_allowed_hosts_default_is_empty() {
        // #146: loopback-only by default — no extra Host headers are accepted
        // unless explicitly opted in.
        let config = Config::default();
        assert_eq!(config.http_allowed_hosts, [] as [String; 0]);
    }

    #[test]
    fn http_allowed_hosts_parsed_from_env_csv() {
        // #146: HTTP_ALLOWED_HOSTS is comma-separated, trimmed, empties skipped —
        // mirroring the HTTP_RBAC_READER_ROLES / HTTP_CORS_ORIGINS idiom.
        let _env =
            TestEnvOverrideGuard::set(&[("HTTP_ALLOWED_HOSTS", " mail.internal , 10.0.0.5 ,,")]);
        let config = Config::from_env();
        assert_eq!(
            config.http_allowed_hosts,
            vec!["mail.internal".to_string(), "10.0.0.5".to_string()]
        );
    }

    #[test]
    fn tui_toast_defaults() {
        let config = Config::default();
        assert!(config.tui_toast_enabled);
        assert_eq!(config.tui_toast_severity, "info");
        assert_eq!(config.tui_toast_position, "top-right");
        assert_eq!(config.tui_toast_max_visible, 3);
        assert_eq!(config.tui_toast_info_dismiss_secs, 5);
        assert_eq!(config.tui_toast_warn_dismiss_secs, 8);
        assert_eq!(config.tui_toast_error_dismiss_secs, 15);
        assert!(config.tui_git_segfault_toast_enabled);
    }

    #[test]
    fn tui_toast_from_env_overrides() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_TUI_TOAST_ENABLED", "false"),
            ("AM_TUI_TOAST_SEVERITY", "error"),
            ("AM_TUI_TOAST_POSITION", "bottom-left"),
            ("AM_TUI_TOAST_MAX_VISIBLE", "5"),
            ("AM_TUI_TOAST_INFO_DISMISS_SECS", "7"),
            ("AM_TUI_TOAST_WARN_DISMISS_SECS", "11"),
            ("AM_TUI_TOAST_ERROR_DISMISS_SECS", "19"),
            ("AM_TUI_GIT_SEGFAULT_TOAST_ENABLED", "false"),
        ]);
        let config = Config::from_env();
        assert!(!config.tui_toast_enabled);
        assert_eq!(config.tui_toast_severity, "error");
        assert_eq!(config.tui_toast_position, "bottom-left");
        assert_eq!(config.tui_toast_max_visible, 5);
        assert_eq!(config.tui_toast_info_dismiss_secs, 7);
        assert_eq!(config.tui_toast_warn_dismiss_secs, 11);
        assert_eq!(config.tui_toast_error_dismiss_secs, 19);
        assert!(!config.tui_git_segfault_toast_enabled);
    }

    #[test]
    fn tui_toast_invalid_values_fall_back_or_clamp() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_TUI_TOAST_SEVERITY", "loud"),
            ("AM_TUI_TOAST_POSITION", "center"),
            ("AM_TUI_TOAST_MAX_VISIBLE", "0"),
            ("AM_TUI_TOAST_INFO_DISMISS_SECS", "0"),
            ("AM_TUI_TOAST_WARN_DISMISS_SECS", "0"),
            ("AM_TUI_TOAST_ERROR_DISMISS_SECS", "0"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.tui_toast_severity, "info");
        assert_eq!(config.tui_toast_position, "top-right");
        assert_eq!(config.tui_toast_max_visible, 1);
        assert_eq!(config.tui_toast_info_dismiss_secs, 1);
        assert_eq!(config.tui_toast_warn_dismiss_secs, 1);
        assert_eq!(config.tui_toast_error_dismiss_secs, 1);
    }

    #[test]
    fn tui_v3_defaults() {
        let config = Config::default();
        assert!(config.tui_effects);
        assert_eq!(config.tui_ambient, "subtle");
        assert!(!config.tui_debug);
        let expected_export_dir = resolve_data_path(
            &dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".mcp_agent_mail"),
            "exports",
        );
        assert_eq!(config.export_dir, expected_export_dir);
        assert_eq!(config.tui_thread_guides, None);
        assert_eq!(config.tui_theme, "default");
    }

    #[test]
    fn tui_v3_from_env_overrides() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_TUI_EFFECTS", "false"),
            ("AM_TUI_AMBIENT", "full"),
            ("AM_TUI_DEBUG", "true"),
            ("AM_EXPORT_DIR", "/tmp/am-exports"),
            ("AM_TUI_THREAD_GUIDES", "DOUBLE"),
            ("AM_TUI_THEME", "gruvbox"),
        ]);
        let config = Config::from_env();
        assert!(!config.tui_effects);
        assert_eq!(config.tui_ambient, "full");
        assert!(config.tui_debug);
        assert_eq!(config.export_dir, PathBuf::from("/tmp/am-exports"));
        assert_eq!(config.tui_thread_guides.as_deref(), Some("double"));
        assert_eq!(config.tui_theme, "gruvbox");
    }

    #[test]
    fn tui_v3_frankenstein_theme_is_accepted() {
        let _env = TestEnvOverrideGuard::set(&[("AM_TUI_THEME", "frankenstein")]);
        let config = Config::from_env();
        assert_eq!(config.tui_theme, "frankenstein");
    }

    #[test]
    fn tui_v3_invalid_values_fall_back() {
        let _env = TestEnvOverrideGuard::set(&[
            ("AM_TUI_AMBIENT", "neon"),
            ("AM_EXPORT_DIR", ""),
            // "plain" was accepted by the retired AM_TUI_TREE_STYLE parser but
            // has no guide style in the Threads screen.
            ("AM_TUI_THREAD_GUIDES", "plain"),
            ("AM_TUI_THEME", "matrix"),
        ]);
        let config = Config::from_env();
        assert_eq!(config.tui_ambient, "subtle");
        let expected_export_dir = resolve_data_path(
            &dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".mcp_agent_mail"),
            "exports",
        );
        assert_eq!(config.export_dir, expected_export_dir);
        assert_eq!(config.tui_thread_guides, None);
        assert_eq!(config.tui_theme, "default");
    }

    // -----------------------------------------------------------------------
    // Config surface honesty (br-kp1in.20): no dead fields, no re-parsed knobs
    // -----------------------------------------------------------------------

    /// Index just past the `}` matching the `{` at `open`. Braces inside
    /// comments and string, raw-string and char literals do not count: the
    /// server's test module holds unbalanced ones (JSON fragments), and a
    /// module that never closes is not stripped at all.
    fn matching_brace_end(source: &str, open: usize) -> Option<usize> {
        let bytes = source.as_bytes();
        let mut depth = 0usize;
        let mut at = open;
        while at < bytes.len() {
            at = match bytes[at] {
                b'{' => {
                    depth += 1;
                    at + 1
                }
                b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(at + 1);
                    }
                    at + 1
                }
                b'/' if bytes.get(at + 1) == Some(&b'/') => source[at..]
                    .find('\n')
                    .map_or(bytes.len(), |line| at + line),
                b'/' if bytes.get(at + 1) == Some(&b'*') => block_comment_end(bytes, at)?,
                b'"' => string_end(bytes, at + 1)?,
                b'r' if opens_raw_literal(bytes, at) => {
                    raw_string_end(source, at + 1).unwrap_or(at + 1)
                }
                b'\'' => char_literal_end(source, at).unwrap_or(at + 1),
                _ => at + 1,
            };
        }
        None
    }

    /// `r` at `at` starts a raw string (`r"`, `r#"`, `br"`) or a raw
    /// identifier, not the tail of an identifier such as `bar`.
    fn opens_raw_literal(bytes: &[u8], at: usize) -> bool {
        let ends_identifier = at.checked_sub(1).is_some_and(|prev| {
            let byte = bytes[prev];
            (byte.is_ascii_alphanumeric() || byte == b'_') && byte != b'b'
        });
        !ends_identifier && matches!(bytes.get(at + 1), Some(b'"' | b'#'))
    }

    /// Past the `*/` closing the (nesting) block comment opened at `at`.
    fn block_comment_end(bytes: &[u8], mut at: usize) -> Option<usize> {
        let mut nesting = 0usize;
        while at + 1 < bytes.len() {
            match (bytes[at], bytes[at + 1]) {
                (b'/', b'*') => {
                    nesting += 1;
                    at += 2;
                }
                (b'*', b'/') => {
                    nesting -= 1;
                    at += 2;
                    if nesting == 0 {
                        return Some(at);
                    }
                }
                _ => at += 1,
            }
        }
        None
    }

    /// Past the unescaped `"` at or after `at`.
    fn string_end(bytes: &[u8], mut at: usize) -> Option<usize> {
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b'"' => return Some(at + 1),
                _ => at += 1,
            }
        }
        None
    }

    /// Past a raw string whose hashes/quote start at `at` (just after `r`),
    /// or `None` when `r#` is a raw identifier rather than a string.
    fn raw_string_end(source: &str, at: usize) -> Option<usize> {
        let hashes = source[at..].bytes().take_while(|b| *b == b'#').count();
        let body = at + hashes;
        if source.as_bytes().get(body) != Some(&b'"') {
            return None;
        }
        let close = format!("\"{}", "#".repeat(hashes));
        source[body + 1..]
            .find(&close)
            .map(|end| body + 1 + end + close.len())
    }

    /// Past the char literal opening at `at`, or `None` for a lifetime/label.
    fn char_literal_end(source: &str, at: usize) -> Option<usize> {
        let bytes = source.as_bytes();
        if bytes.get(at + 1) == Some(&b'\\') {
            // Skip the escaped character itself (it may be a quote), then
            // the rest of the escape (`\u{7b}`) up to the closing quote.
            let escaped = at + 2 + source[at + 2..].chars().next()?.len_utf8();
            return source[escaped..].find('\'').map(|end| escaped + end + 1);
        }
        let ch = source[at + 1..].chars().next()?;
        let close = at + 1 + ch.len_utf8();
        (bytes.get(close) == Some(&b'\'')).then_some(close + 1)
    }

    /// `source` without the item that starts at `header` (through the `}`
    /// matching the first `{` after it).
    fn strip_block_after(source: &str, header: &str) -> String {
        let Some(start) = source.find(header) else {
            return source.to_string();
        };
        let end = source[start..]
            .find('{')
            .and_then(|brace| matching_brace_end(source, start + brace));
        end.map_or_else(
            || source.to_string(),
            |end| format!("{}{}", &source[..start], &source[end..]),
        )
    }

    /// Drop every inline `#[cfg(test)] mod name { ... }` block so that only
    /// production code counts as a reader.
    fn strip_inline_test_modules(source: &str) -> String {
        const MARKER: &str = "#[cfg(test)]";
        let mut out = String::with_capacity(source.len());
        let mut rest = source;
        while let Some(at) = rest.find(MARKER) {
            let decl_start = at + MARKER.len();
            let decl = rest[decl_start..].trim_start();
            let decl = decl.strip_prefix("pub(crate) ").unwrap_or(decl);
            // `decl` is a suffix of `rest`, so its offset is the length delta.
            let module_open = decl.strip_prefix("mod ").and_then(|module| {
                let brace = module.find('{')?;
                module
                    .find(';')
                    .is_none_or(|semi| brace < semi)
                    .then_some(rest.len() - module.len() + brace)
            });
            if let Some(end) = module_open.and_then(|open| matching_brace_end(rest, open)) {
                out.push_str(&rest[..at]);
                rest = &rest[end..];
            } else {
                out.push_str(&rest[..decl_start]);
                rest = &rest[decl_start..];
            }
        }
        out.push_str(rest);
        out
    }

    fn production_sources() -> Vec<(std::path::PathBuf, String)> {
        let root = crate::flags::workspace_root();
        let mut files = Vec::new();
        crate::flags::collect_rust_sources(&root.join("crates"), &mut files);
        files
            .into_iter()
            .filter(|path| {
                !path
                    .strip_prefix(&root)
                    .unwrap_or(path)
                    .components()
                    .any(|c| {
                        matches!(
                            c.as_os_str().to_str(),
                            Some("tests" | "benches" | "examples")
                        )
                    })
            })
            .filter_map(|path| {
                let source = std::fs::read_to_string(&path).ok()?;
                Some((path, strip_inline_test_modules(&source)))
            })
            .collect()
    }

    fn is_ident_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    /// `.field` followed by a non-identifier character.
    fn reads_field(source: &str, field: &str) -> bool {
        let needle = format!(".{field}");
        source.match_indices(&needle).any(|(at, _)| {
            source[at + needle.len()..]
                .chars()
                .next()
                .is_none_or(|ch| !is_ident_char(ch))
        })
    }

    fn fields_without_readers(fields: &[String], sources: &[(String, String)]) -> Vec<String> {
        fields
            .iter()
            .filter(|field| !sources.iter().any(|(_, source)| reads_field(source, field)))
            .cloned()
            .collect()
    }

    fn config_rs_source() -> String {
        std::fs::read_to_string(
            crate::flags::workspace_root().join("crates/mcp-agent-mail-core/src/config.rs"),
        )
        .expect("read config.rs")
    }

    fn config_struct_fields(config_rs: &str) -> Vec<String> {
        let start = config_rs
            .find("\npub struct Config {\n")
            .expect("pub struct Config");
        let body = &config_rs[start..];
        let end = body.find("\n}\n").expect("end of struct Config");
        body[..end]
            .lines()
            .filter_map(|line| {
                let name = line.strip_prefix("    pub ")?.split_once(':')?.0;
                name.chars().all(is_ident_char).then(|| name.to_string())
            })
            .collect()
    }

    /// Config fields whose only job is to feed another field during
    /// `from_env`; the knob works, the stored copy is informational.
    const PARSE_TIME_ONLY_FIELDS: &[(&str, &str)] = &[(
        "cache_profile",
        "AM_CACHE_PROFILE selects database_cache_budget_kb and the read-cache sizes in from_env",
    )];

    #[test]
    fn dead_field_detector_flags_a_field_nothing_reads() {
        let fields = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let sources = vec![(
            "x.rs".to_string(),
            // `.alphabet` and `beta_extra` must not count as reads of alpha/beta.
            "fn f(c: &C) { let _ = c.gamma; c.alphabet(); c.beta_extra; }".to_string(),
        )];
        assert_eq!(
            fields_without_readers(&fields, &sources),
            vec!["alpha".to_string(), "beta".to_string()]
        );
    }

    #[test]
    fn every_config_field_has_a_production_reader() {
        let config_rs = config_rs_source();
        let fields = config_struct_fields(&config_rs);
        assert!(
            fields.len() > 150,
            "expected the full Config field list, parsed {}",
            fields.len()
        );
        // Inside config.rs, the struct, Default, Debug, and the env parser are
        // writers (or echo every field); only the rest of the file counts.
        let mut config_readers = strip_inline_test_modules(&config_rs);
        for header in [
            "\npub struct Config {",
            "\nimpl Default for Config {",
            "\nimpl std::fmt::Debug for Config {",
            "    fn from_env_with_generation_hook(",
        ] {
            config_readers = strip_block_after(&config_readers, header);
        }
        let config_path =
            crate::flags::workspace_root().join("crates/mcp-agent-mail-core/src/config.rs");
        let mut sources: Vec<(String, String)> = production_sources()
            .into_iter()
            .filter(|(path, _)| *path != config_path)
            .map(|(path, source)| (path.display().to_string(), source))
            .collect();
        assert!(sources.len() > 50, "scanned only {} files", sources.len());
        sources.push(("config.rs (non-parser code)".to_string(), config_readers));

        let dead: Vec<String> = fields_without_readers(&fields, &sources)
            .into_iter()
            .filter(|field| !PARSE_TIME_ONLY_FIELDS.iter().any(|(f, _)| f == field))
            .collect();
        assert!(
            dead.is_empty(),
            "Config fields with no production reader (wire them to their consumer or \
             delete them; no dead knobs): {dead:?}"
        );
        for (field, _why) in PARSE_TIME_ONLY_FIELDS {
            assert!(
                fields.iter().any(|f| f == field),
                "stale PARSE_TIME_ONLY_FIELDS entry: {field} is no longer a Config field"
            );
        }
    }

    const RAW_ENV_READERS: &[&str] = &[
        "var(",
        "var_os(",
        "env_value(",
        "infra_env_value(",
        "real_env_value(",
        "full_env_value(",
        "env_bool(",
        "env_truthy(",
        "env_u64(",
        "env_usize(",
    ];

    /// Env names the configuration parsers pass as a string literal to any call.
    fn env_names_parsed_by_config(config_rs: &str) -> std::collections::BTreeSet<String> {
        let mut names = std::collections::BTreeSet::new();
        for header in [
            "    fn from_env_with_generation_hook(",
            "pub(crate) fn configured_http_bearer_token_file(",
        ] {
            let start = config_rs.find(header).expect("configuration parser");
            let open = start + config_rs[start..].find('{').expect("parser body");
            let end = matching_brace_end(config_rs, open).expect("parser end");
            let parser = &config_rs[start..end];
            for (at, _) in parser.match_indices('(') {
                // Calls rustfmt splits across lines put the literal on the next line.
                let Some(rest) = parser[at + 1..].trim_start().strip_prefix('"') else {
                    continue;
                };
                let Some(end) = rest.find('"') else { continue };
                let name = &rest[..end];
                if name.len() >= 3
                    && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                {
                    names.insert(name.to_string());
                }
            }
        }
        names
    }

    /// `(name, file)` pairs where production code outside Config reads a knob
    /// that Config already parses.
    fn raw_rereads(
        names: &std::collections::BTreeSet<String>,
        sources: &[(String, String)],
    ) -> Vec<(String, String)> {
        let mut hits = Vec::new();
        for (file, source) in sources {
            for name in names {
                let quoted = format!("\"{name}\"");
                let reread = source.match_indices(&quoted).any(|(at, _)| {
                    let before = source[..at].trim_end();
                    RAW_ENV_READERS
                        .iter()
                        .any(|reader| before.ends_with(reader))
                });
                if reread {
                    hits.push((name.clone(), file.clone()));
                }
            }
        }
        hits
    }

    /// Justified raw reads of Config-owned knobs: `(name, file suffix, why)`.
    const RAW_REREAD_ALLOW: &[(&str, &str, &str)] = &[
        (
            "HTTP_PATH",
            "mcp-agent-mail/src/main.rs",
            "serve ranks HTTP_PATH against --path/--transport, which needs explicit-vs-default provenance",
        ),
        (
            "DATABASE_URL",
            "mcp-agent-mail-core/src/legacy.rs",
            "legacy detector reports which source (process env, project .env, user envfile) set it",
        ),
        (
            "STORAGE_ROOT",
            "mcp-agent-mail-core/src/legacy.rs",
            "legacy detector reports which source (process env, project .env, user envfile) set it",
        ),
        (
            "DATABASE_URL",
            "mcp-agent-mail-cli/src/lib.rs",
            "presence check: only the process env makes a doctor/activity mailbox scope explicit (GH#193)",
        ),
        (
            "STORAGE_ROOT",
            "mcp-agent-mail-cli/src/lib.rs",
            "presence check: only the process env makes a doctor/activity mailbox scope explicit (GH#193)",
        ),
        (
            "DATABASE_URL",
            "mcp-agent-mail-db/src/migrate.rs",
            "Python-DB discovery needs the raw URL; Config substitutes the Rust default when unset",
        ),
        (
            "STORAGE_ROOT",
            "mcp-agent-mail-guard/src/lib.rs",
            "explicit-vs-default provenance: the installed hook bakes in only an explicitly configured root and computes the default itself at commit time",
        ),
        (
            "FILE_RESERVATIONS_ENFORCEMENT_ENABLED",
            "mcp-agent-mail-guard/src/lib.rs",
            "git hook contract: the guard gates on the committing process env, like the hook script",
        ),
        (
            "WORKTREES_ENABLED",
            "mcp-agent-mail-guard/src/lib.rs",
            "git hook contract: the guard gates on the committing process env, like the hook script",
        ),
        (
            "GIT_IDENTITY_ENABLED",
            "mcp-agent-mail-guard/src/lib.rs",
            "git hook contract: the guard gates on the committing process env, like the hook script",
        ),
    ];

    #[test]
    fn reread_detector_flags_a_raw_env_read_of_a_config_knob() {
        let names: std::collections::BTreeSet<String> =
            ["FOO_KNOB".to_string(), "BAR_KNOB".to_string()].into();
        let sources = vec![
            (
                "a.rs".to_string(),
                "let v = std::env::var(\"FOO_KNOB\").ok();".to_string(),
            ),
            (
                "b.rs".to_string(),
                // A mention that is not an env read must not count.
                "tracing::warn!(\"BAR_KNOB is deprecated\"); let k = \"BAR_KNOB\";".to_string(),
            ),
        ];
        assert_eq!(
            raw_rereads(&names, &sources),
            vec![("FOO_KNOB".to_string(), "a.rs".to_string())]
        );
    }

    #[test]
    fn reread_detector_keeps_delegated_token_file_authority() {
        let names = env_names_parsed_by_config(
            r#"impl Config {
    fn from_env_with_generation_hook() {
        configured_http_bearer_token_file();
    }
}
pub(crate) fn configured_http_bearer_token_file() {
    infra_env_value("HTTP_BEARER_TOKEN_FILE");
}
"#,
        );
        let source = vec![(
            "setup.rs".to_string(),
            "let path = infra_env_value(\"HTTP_BEARER_TOKEN_FILE\");".to_string(),
        )];
        assert_eq!(
            raw_rereads(&names, &source),
            vec![("HTTP_BEARER_TOKEN_FILE".to_string(), "setup.rs".to_string())]
        );
    }

    #[test]
    fn test_module_stripping_skips_braces_in_literals_and_comments() {
        let source = r##"fn before() { var("KEEP_BEFORE"); }
#[cfg(test)]
mod tests {
    const OPEN: &str = "{\"jsonrpc\"";
    const RAW: &str = r#"}"{"#;
    const BYTE: u8 = b'{';
    const ESC: char = '\u{7b}';
    const QUOTE: char = '\'';
    fn life<'a>(x: &'a str) -> &'a str { x } // }
    /* { /* } */ */
    fn read() { var("TEST_ONLY"); }
}
fn after() { var("KEEP_AFTER"); }
"##;
        let stripped = strip_inline_test_modules(source);
        assert!(stripped.contains("KEEP_BEFORE"), "{stripped}");
        assert!(!stripped.contains("TEST_ONLY"), "{stripped}");
        assert!(
            stripped.contains("KEEP_AFTER"),
            "the module must end at its own brace: {stripped}"
        );
    }

    #[test]
    fn config_owned_knobs_are_not_reparsed_outside_config() {
        let config_rs = config_rs_source();
        let names = env_names_parsed_by_config(&config_rs);
        assert!(
            names.len() > 150
                && names.contains("DATABASE_POOL_SIZE")
                && names.contains("HTTP_BEARER_TOKEN_FILE"),
            "expected the full from_env knob list, parsed {}",
            names.len()
        );
        let config_path =
            crate::flags::workspace_root().join("crates/mcp-agent-mail-core/src/config.rs");
        let sources: Vec<(String, String)> = production_sources()
            .into_iter()
            .filter(|(path, _)| *path != config_path)
            .map(|(path, source)| (path.display().to_string(), source))
            .collect();
        let hits = raw_rereads(&names, &sources);
        let allowed = |name: &str, file: &str| {
            RAW_REREAD_ALLOW
                .iter()
                .any(|(n, suffix, _)| *n == name && file.ends_with(suffix))
        };
        let unjustified: Vec<&(String, String)> = hits
            .iter()
            .filter(|(name, file)| !allowed(name, file))
            .collect();
        assert!(
            unjustified.is_empty(),
            "knobs Config already parses are re-read raw (divergent default/clamp/.env \
             handling); read the Config field instead or justify in RAW_REREAD_ALLOW: \
             {unjustified:#?}"
        );
        for (name, suffix, _why) in RAW_REREAD_ALLOW {
            assert!(
                hits.iter()
                    .any(|(n, file)| n == name && file.ends_with(suffix)),
                "stale RAW_REREAD_ALLOW entry: {name} is no longer read raw in {suffix}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // mask_secret
    // -----------------------------------------------------------------------

    #[test]
    fn mask_secret_short_value_fully_masked() {
        assert_eq!(mask_secret("abc"), "****");
        assert_eq!(mask_secret("12345678"), "****");
    }

    #[test]
    fn mask_secret_long_value_shows_last_4() {
        assert_eq!(mask_secret("my-secret-token"), "****oken");
        assert_eq!(mask_secret("123456789"), "****6789");
    }

    #[test]
    fn mask_secret_unicode_shows_last_4_chars() {
        assert_eq!(
            mask_secret("prefix秘密秘密秘密秘密"),
            "****秘密秘密",
            "unicode secrets should not panic and should show last 4 chars"
        );
    }

    #[test]
    fn mask_secret_empty_is_fully_masked() {
        assert_eq!(mask_secret(""), "****");
    }

    // -----------------------------------------------------------------------
    // ConfigSource
    // -----------------------------------------------------------------------

    #[test]
    fn config_source_labels() {
        assert_eq!(ConfigSource::ProcessEnv.label(), "env");
        assert_eq!(ConfigSource::ProjectDotenv.label(), ".env");
        assert_eq!(ConfigSource::UserEnvFile.label(), "user-env");
        assert_eq!(ConfigSource::CliArg.label(), "cli");
        assert_eq!(ConfigSource::Default.label(), "default");
    }

    #[test]
    fn config_source_display() {
        assert_eq!(format!("{}", ConfigSource::ProcessEnv), "env");
        assert_eq!(format!("{}", ConfigSource::Default), "default");
    }

    // -----------------------------------------------------------------------
    // BootstrapSummary
    // -----------------------------------------------------------------------

    #[test]
    fn bootstrap_summary_default_config_has_expected_keys() {
        let config = Config::default();
        let summary = config.bootstrap_summary();
        let keys: Vec<&str> = summary.lines.iter().map(|l| l.key).collect();
        assert!(keys.contains(&"host"));
        assert!(keys.contains(&"port"));
        assert!(keys.contains(&"path"));
        assert!(keys.contains(&"auth"));
        assert!(keys.contains(&"db"));
        assert!(keys.contains(&"storage"));
    }

    #[test]
    fn bootstrap_summary_masks_bearer_token() {
        let config = Config {
            http_bearer_token: Some("my-super-secret-token".to_string()),
            ..Config::default()
        };
        let summary = config.bootstrap_summary();
        let auth_line = summary.lines.iter().find(|l| l.key == "auth").unwrap();
        assert!(auth_line.value.contains("****"));
        assert!(!auth_line.value.contains("my-super-secret-token"));
        assert!(auth_line.value.contains("oken")); // last 4 chars
    }

    #[test]
    fn bootstrap_summary_no_token_shows_none() {
        let config = Config::default();
        let summary = config.bootstrap_summary();
        let auth_line = summary.lines.iter().find(|l| l.key == "auth").unwrap();
        assert!(auth_line.value.contains("none"));
    }

    #[test]
    fn bootstrap_summary_set_source_overrides() {
        let config = Config::default();
        let mut summary = config.bootstrap_summary();
        summary.set_source("path", ConfigSource::CliArg);
        let path_line = summary.lines.iter().find(|l| l.key == "path").unwrap();
        assert_eq!(path_line.source, ConfigSource::CliArg);
    }

    #[test]
    fn bootstrap_summary_set_overrides_value_and_source() {
        let config = Config::default();
        let mut summary = config.bootstrap_summary();
        summary.set("path", "/mcp/".to_string(), ConfigSource::CliArg);
        let path_line = summary.lines.iter().find(|l| l.key == "path").unwrap();
        assert_eq!(path_line.value, "/mcp/");
        assert_eq!(path_line.source, ConfigSource::CliArg);
    }

    #[test]
    fn bootstrap_summary_format_includes_all_keys() {
        let config = Config::default();
        let summary = config.bootstrap_summary();
        let formatted = summary.format("HTTP + TUI");
        assert!(formatted.contains("host:"));
        assert!(formatted.contains("port:"));
        assert!(formatted.contains("auth:"));
        assert!(formatted.contains("db:"));
        assert!(formatted.contains("storage:"));
        assert!(formatted.contains("mode:"));
        assert!(formatted.contains("HTTP + TUI"));
    }

    #[test]
    fn bootstrap_summary_format_empty_mode_no_trailing_mode_line() {
        let config = Config::default();
        let summary = config.bootstrap_summary();
        let formatted = summary.format("");
        // Empty mode should not produce the trailing "mode: ..." line.
        // (Note: "interface_mode:" is always present as a summary key, so
        // we check specifically for the trailing mode footer pattern.)
        let has_trailing_mode = formatted.lines().any(|l| {
            let trimmed = l.trim();
            // The trailing mode line looks like: "└─ mode:    <value>"
            trimmed.contains("mode:") && !trimmed.contains("interface_mode:")
        });
        assert!(
            !has_trailing_mode,
            "Empty mode should not produce trailing mode line"
        );
    }

    // -----------------------------------------------------------------------
    // full_env_value precedence
    // -----------------------------------------------------------------------

    #[test]
    fn full_env_value_prefers_process_env() {
        let _env = TestEnvOverrideGuard::set(&[("HTTP_BEARER_TOKEN", "from-env")]);
        let val = full_env_value("HTTP_BEARER_TOKEN");
        assert_eq!(val.as_deref(), Some("from-env"));
    }

    #[test]
    fn layered_env_value_uses_user_env_as_final_fallback() {
        let value = layered_env_value(None, Some("from-user".to_string()), None);
        assert_eq!(value.as_deref(), Some("from-user"));
    }

    #[test]
    fn layered_env_value_preserves_process_user_project_precedence() {
        let user_wins = layered_env_value(
            None,
            Some("from-user".to_string()),
            Some("from-project".to_string()),
        );
        assert_eq!(user_wins.as_deref(), Some("from-user"));

        let process_wins = layered_env_value(
            Some("from-process".to_string()),
            Some("from-user".to_string()),
            Some("from-project".to_string()),
        );
        assert_eq!(process_wins.as_deref(), Some("from-process"));
    }

    #[test]
    fn bearer_token_loaded_from_env_override() {
        let _env = TestEnvOverrideGuard::set(&[("HTTP_BEARER_TOKEN", "test-token-12345")]);
        let config = Config::from_env();
        assert_eq!(
            config.http_bearer_token.as_deref(),
            Some("test-token-12345")
        );
    }

    #[test]
    fn bearer_token_empty_string_treated_as_none() {
        let _env = TestEnvOverrideGuard::set(&[("HTTP_BEARER_TOKEN", "")]);
        let config = Config::from_env();
        assert!(config.http_bearer_token.is_none());
    }

    #[test]
    fn bearer_token_file_preserves_literal_bytes_and_one_final_line_ending() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("service.token");
        let token = " \ttok#en'\"\\$%&<> =ümlaut\t ";
        for ending in ["", "\n", "\r\n"] {
            fs::write(&path, format!("{token}{ending}")).unwrap();
            assert_eq!(read_http_bearer_token_file(&path).unwrap(), token);
        }
    }

    #[test]
    fn bearer_token_file_rejects_invalid_contents_without_echoing_secrets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("service.token");
        for token in [
            "",
            " \t ",
            "\n",
            "\r\n",
            "private-sentinel\nsecond",
            "private-sentinel\n\n",
            "private-sentinel\r",
            "private-sentinel\0",
        ] {
            fs::write(&path, token).unwrap();
            let error = read_http_bearer_token_file(&path).expect_err("invalid token");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("HTTP_BEARER_TOKEN_FILE"));
            assert!(!error.to_string().contains("private-sentinel"));
        }
    }

    #[test]
    fn bearer_token_file_rejects_missing_relative_and_nonregular_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("missing.token");
        assert_eq!(
            read_http_bearer_token_file(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        for path in [Path::new(""), Path::new("relative.token")] {
            assert_eq!(
                read_http_bearer_token_file(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(read_http_bearer_token_file(tmp.path()).is_err());
    }

    #[test]
    fn bearer_token_file_rejects_invalid_utf8_and_oversized_authorities() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("service.token");
        fs::write(&path, b"private-sentinel\xff").unwrap();
        let error = read_http_bearer_token_file(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("private-sentinel"));

        fs::File::create(&path)
            .unwrap()
            .set_len(ENV_AUTHORITY_FILE_MAX_BYTES + 1)
            .unwrap();
        let error = read_http_bearer_token_file(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("private-sentinel"));
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn bearer_token_file_rejects_symlinks_and_fifo() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_parent = tmp.path().join("real-parent");
        fs::create_dir(&real_parent).unwrap();
        let real = real_parent.join("service.token");
        fs::write(&real, "private-sentinel").unwrap();
        let linked_file = tmp.path().join("linked.token");
        symlink(&real, &linked_file).unwrap();
        let linked_parent = tmp.path().join("linked-parent");
        symlink(&real_parent, &linked_parent).unwrap();
        let fifo = tmp.path().join("fifo.token");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR).unwrap();

        for path in [linked_file, linked_parent.join("service.token"), fifo] {
            let error = read_http_bearer_token_file(&path).expect_err("unsafe authority");
            assert!(!error.to_string().contains("private-sentinel"));
        }
        assert_eq!(fs::read_to_string(&real).unwrap(), "private-sentinel");
    }

    #[cfg(unix)]
    #[test]
    fn bearer_token_file_rejects_unreadable_authority() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("service.token");
        fs::write(&path, "private-sentinel").unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        // A privileged runner can still read mode 000; do not claim it exercised
        // the kernel's permission denial in that case.
        let unreadable = fs::File::open(&path).is_err();
        let result = read_http_bearer_token_file(&path);
        fs::set_permissions(&path, permissions).unwrap();
        if unreadable {
            let error = result.expect_err("unreadable credential must be rejected");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(!error.to_string().contains("private-sentinel"));
        }
    }

    #[test]
    fn bearer_token_file_overrides_inline_token_and_invalid_file_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("service.token");
        let _generation = ConfigGenerationGuard::enter(std::sync::Arc::default());
        let _env = TestEnvOverrideGuard::set(&[
            ("HOME", tmp.path().to_str().unwrap()),
            ("XDG_CONFIG_HOME", tmp.path().to_str().unwrap()),
            ("STORAGE_ROOT", tmp.path().to_str().unwrap()),
            ("HTTP_BEARER_TOKEN_FILE", path.to_str().unwrap()),
            ("HTTP_BEARER_TOKEN", "forbidden-inline-fallback"),
        ]);

        let missing = Config::from_env();
        assert!(missing.http_bearer_token.is_none());
        assert!(missing.validate_user_env_authority().is_err());

        fs::write(&path, "private-file-token").unwrap();
        let valid = Config::from_env();
        assert_eq!(
            valid.http_bearer_token.as_deref(),
            Some("private-file-token")
        );
        valid.validate_user_env_authority().unwrap();
        assert!(!format!("{valid:?}").contains("private-file-token"));

        fs::write(&path, "private-file-token\nsecond-line").unwrap();
        let invalid = Config::from_env();
        assert!(invalid.http_bearer_token.is_none());
        let error = invalid.validate_user_env_authority().unwrap_err();
        assert!(error.to_string().contains("HTTP_BEARER_TOKEN_FILE"));
        assert!(!error.to_string().contains("private-file-token"));
        assert!(!format!("{invalid:?}").contains("private-file-token"));
    }

    #[test]
    fn bearer_token_file_empty_setting_fails_closed() {
        let _env = TestEnvOverrideGuard::set(&[
            ("HTTP_BEARER_TOKEN_FILE", ""),
            ("HTTP_BEARER_TOKEN", "forbidden-inline-fallback"),
        ]);
        let config = Config::from_env();
        assert!(config.http_bearer_token.is_none());
        assert!(config.validate_user_env_authority().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fresh_process_bearer_token_file_rejects_non_utf8_path_without_fallback() {
        use std::os::unix::ffi::OsStringExt as _;

        const CHILD_MARKER: &str = "AM_TEST_NON_UTF8_BEARER_TOKEN_FILE_CHILD";
        if std::env::var_os(CHILD_MARKER).is_some() {
            let config = Config::from_env();
            assert!(config.http_bearer_token.is_none());
            let error = config.validate_user_env_authority().unwrap_err();
            let message = error.to_string();
            assert!(message.contains("HTTP_BEARER_TOKEN_FILE"));
            assert!(message.contains("valid UTF-8"));
            assert!(!message.contains("private-sentinel"));
            println!("{CHILD_MARKER}:executed");
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::tests::fresh_process_bearer_token_file_rejects_non_utf8_path_without_fallback",
                "--nocapture",
            ])
            .current_dir(tmp.path())
            .env(CHILD_MARKER, "1")
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("STORAGE_ROOT", tmp.path().join("storage"))
            .env("HTTP_BEARER_TOKEN", "forbidden-inline-fallback")
            .env(
                "HTTP_BEARER_TOKEN_FILE",
                std::ffi::OsString::from_vec(b"/private-sentinel-\xff".to_vec()),
            )
            .output()
            .expect("spawn isolated invalid token-file path child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains(&format!("{CHILD_MARKER}:executed")),
            "child must execute the non-UTF-8 case: {stdout}\n{stderr}"
        );
    }

    #[test]
    fn fresh_process_bearer_token_file_uses_user_config_but_ignores_project_override() {
        const CHILD_MARKER: &str = "AM_TEST_BEARER_TOKEN_FILE_AUTHORITY_CHILD";
        if let Ok(mode) = std::env::var(CHILD_MARKER) {
            let config = Config::from_env();
            let expected = if mode == "user" {
                "user-file-token"
            } else {
                "inline-token"
            };
            assert_eq!(config.http_bearer_token.as_deref(), Some(expected));
            config.validate_user_env_authority().unwrap();
            println!("{CHILD_MARKER}:{mode}:executed");
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("user").join(XDG_APP_DIR);
        fs::create_dir_all(&config_dir).unwrap();
        let token_path = tmp.path().join("service.token");
        fs::write(&token_path, "user-file-token").unwrap();
        fs::write(
            config_dir.join("config.env"),
            format!("HTTP_BEARER_TOKEN_FILE={}\n", token_path.display()),
        )
        .unwrap();
        fs::write(
            tmp.path().join(".env"),
            "HTTP_BEARER_TOKEN_FILE=forbidden-relative-project-path\n",
        )
        .unwrap();

        for mode in ["user", "project"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "config::tests::fresh_process_bearer_token_file_uses_user_config_but_ignores_project_override",
                    "--nocapture",
                ])
                .current_dir(tmp.path())
                .env(CHILD_MARKER, mode)
                .env("HOME", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path().join(mode))
                .env("STORAGE_ROOT", tmp.path().join("storage"))
                .env("HTTP_BEARER_TOKEN", "inline-token")
                .env_remove("HTTP_BEARER_TOKEN_FILE")
                .output()
                .expect("spawn isolated token-file config child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(
                stdout.contains(&format!("{CHILD_MARKER}:{mode}:executed")),
                "child must execute the selected case: {stdout}\n{stderr}"
            );
        }
    }

    #[test]
    fn http_path_env_is_normalized() {
        let _env = TestEnvOverrideGuard::set(&[("HTTP_PATH", "api")]);
        let config = Config::from_env();
        assert_eq!(config.http_path, "/api/");
    }

    #[test]
    fn default_http_path_is_mcp() {
        let config = Config::default();
        assert_eq!(config.http_path, "/mcp/");
    }

    #[test]
    fn default_http_host_is_loopback() {
        let config = Config::default();
        assert_eq!(config.http_host, "127.0.0.1");
    }

    // -----------------------------------------------------------------------
    // user env-file authority
    // -----------------------------------------------------------------------

    #[test]
    fn user_env_load_is_empty_when_no_candidates_exist() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("missing-xdg").join(XDG_APP_DIR);
        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_prefers_xdg_config_env_over_legacy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join(".config/mcp-agent-mail");
        let dotted = tmp.path().join(".mcp_agent_mail");
        let legacy = tmp.path().join("mcp_agent_mail");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&dotted).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(xdg.join("config.env"), "FOO=xdg\n").unwrap();
        std::fs::write(dotted.join(".env"), "FOO=bar\n").unwrap();
        std::fs::write(legacy.join(".env"), "FOO=baz\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert_eq!(load.values.get("FOO").map(String::as_str), Some("xdg"));
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_prefers_custom_xdg_over_portable_home_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let portable = tmp.path().join(".config/mcp-agent-mail");
        let custom_xdg = tmp.path().join("custom-xdg").join("mcp-agent-mail");
        std::fs::create_dir_all(&portable).unwrap();
        std::fs::create_dir_all(&custom_xdg).unwrap();
        std::fs::write(portable.join("config.env"), "FOO=portable\n").unwrap();
        std::fs::write(custom_xdg.join("config.env"), "FOO=custom\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&custom_xdg));
        assert_eq!(load.values.get("FOO").map(String::as_str), Some("custom"));
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_prefers_xdg_dotenv_mirror_over_legacy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join(".config/mcp-agent-mail");
        let dotted = tmp.path().join(".mcp_agent_mail");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&dotted).unwrap();
        std::fs::write(xdg.join(".env"), "FOO=xdg-mirror\n").unwrap();
        std::fs::write(dotted.join(".env"), "FOO=legacy\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert_eq!(
            load.values.get("FOO").map(String::as_str),
            Some("xdg-mirror")
        );
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_rejects_higher_candidate_appearing_before_lower_acceptance() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let higher = xdg.join("config.env");
        let lower = xdg.join(".env");
        let mut higher_reads = 0_u8;

        let load = load_user_env_values_from_with_reader(Some(tmp.path()), Some(&xdg), |path| {
            if path == higher {
                higher_reads += 1;
                return if higher_reads == 1 {
                    Ok(None)
                } else {
                    Ok(Some(b"FOO=higher\n".to_vec()))
                };
            }
            if path == lower {
                return Ok(Some(b"FOO=lower\n".to_vec()));
            }
            Ok(None)
        });

        assert_eq!(higher_reads, 2, "higher authority must be re-probed");
        assert!(load.values.is_empty());
        assert!(
            load.authority_error
                .as_deref()
                .is_some_and(|error| error.contains("became present"))
        );
    }

    #[test]
    fn user_env_file_candidates_do_not_duplicate_same_portable_and_native_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let portable = tmp.path().join(".config").join(XDG_APP_DIR);
        let candidates = user_env_file_candidates(Some(tmp.path()), Some(&portable));
        let config_env = portable.join("config.env");
        let compat_env = portable.join(".env");
        assert_eq!(
            candidates
                .iter()
                .filter(|path| *path == &config_env)
                .count(),
            1,
            "config.env candidate should not be duplicated when dirs::config_dir matches ~/.config"
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|path| *path == &compat_env)
                .count(),
            1,
            ".env candidate should not be duplicated when dirs::config_dir matches ~/.config"
        );
    }

    #[test]
    fn canonical_config_env_path_uses_custom_absolute_xdg() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-config");
        let xdg_text = xdg.to_string_lossy();
        let home_text = tmp.path().to_string_lossy();
        let _env = TestEnvOverrideGuard::set(&[
            ("XDG_CONFIG_HOME", xdg_text.as_ref()),
            ("HOME", home_text.as_ref()),
        ]);

        assert_eq!(
            canonical_config_env_path(),
            Some(xdg.join(XDG_APP_DIR).join("config.env"))
        );
    }

    #[test]
    fn canonical_config_env_path_treats_empty_xdg_as_unset() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home_text = tmp.path().to_string_lossy();
        let _env =
            TestEnvOverrideGuard::set(&[("XDG_CONFIG_HOME", ""), ("HOME", home_text.as_ref())]);

        assert_eq!(
            canonical_config_env_path(),
            Some(
                tmp.path()
                    .join(".config")
                    .join(XDG_APP_DIR)
                    .join("config.env")
            )
        );
    }

    #[test]
    fn canonical_config_env_path_ignores_relative_xdg() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home_text = tmp.path().to_string_lossy();
        let _env = TestEnvOverrideGuard::set(&[
            ("XDG_CONFIG_HOME", "relative-config"),
            ("HOME", home_text.as_ref()),
        ]);

        let selected = canonical_config_env_path().expect("absolute HOME fallback");
        assert_eq!(
            selected,
            tmp.path()
                .join(".config")
                .join(XDG_APP_DIR)
                .join("config.env")
        );
        assert!(selected.is_absolute());
    }

    #[test]
    fn user_env_load_can_resolve_custom_xdg_without_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-config").join(XDG_APP_DIR);
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::write(xdg.join("config.env"), "FOO=custom\n").unwrap();

        let load = load_user_env_values_from(None, Some(&xdg));
        assert_eq!(load.values.get("FOO").map(String::as_str), Some("custom"));
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_allows_legacy_migration_when_canonical_paths_are_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("missing-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(".env"), "FOO=legacy\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert_eq!(load.values.get("FOO").map(String::as_str), Some("legacy"));
        assert!(load.authority_error.is_none());
    }

    #[test]
    fn user_env_load_rejects_canonical_obstruction_without_legacy_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        std::fs::create_dir_all(xdg.join("config.env")).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(
            load.authority_error
                .as_deref()
                .is_some_and(|error| error.contains("config.env"))
        );
    }

    #[test]
    fn user_env_load_rejects_invalid_utf8_without_legacy_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(xdg.join("config.env"), [0xff, 0xfe, 0xfd]).unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(
            load.authority_error
                .as_deref()
                .is_some_and(|error| error.contains("invalid utf-8"))
        );
    }

    #[test]
    fn user_env_load_rejects_oversized_file_without_legacy_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            xdg.join("config.env"),
            vec![b'x'; usize::try_from(USER_ENV_FILE_MAX_BYTES).unwrap() + 1],
        )
        .unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(
            load.authority_error
                .as_deref()
                .is_some_and(|error| error.contains("exceeding"))
        );
    }

    #[test]
    fn env_authority_parent_normalizes_a_bare_relative_path() {
        assert_eq!(
            env_authority_parent(Path::new("config.env")),
            Path::new(".")
        );
        assert_eq!(
            env_authority_parent(Path::new("nested/config.env")),
            Path::new("nested")
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_env_load_rejects_unreadable_file_without_legacy_fallback() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        let candidate = xdg.join("config.env");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(&candidate, "FOO=canonical\n").unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();
        let original_permissions = std::fs::metadata(&candidate).unwrap().permissions();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o000)).unwrap();

        // A privileged test runner may retain read access despite mode 000. In
        // that environment the kernel cannot provide the unreadable control;
        // all ordinary non-root runners exercise the rejection below.
        if std::fs::File::open(&candidate).is_ok() {
            std::fs::set_permissions(&candidate, original_permissions).unwrap();
            return;
        }
        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        std::fs::set_permissions(&candidate, original_permissions).unwrap();
        assert!(load.values.is_empty());
        assert!(load.authority_error.is_some());
    }

    #[test]
    fn user_env_load_permission_error_deterministically_suppresses_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        let canonical = xdg.join("config.env");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(&canonical, "FOO=canonical\n").unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();

        let load = load_user_env_values_from_with_reader(Some(tmp.path()), Some(&xdg), |path| {
            if path == canonical {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected unreadable authority",
                ))
            } else {
                read_user_env_candidate(path)
            }
        });

        assert!(load.values.is_empty());
        assert!(
            load.authority_error
                .as_deref()
                .is_some_and(|error| error.contains("injected unreadable authority"))
        );
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn user_env_load_rejects_leaf_symlink_without_legacy_fallback() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg = tmp.path().join("custom-xdg").join(XDG_APP_DIR);
        let legacy = tmp.path().join(".mcp_agent_mail");
        let redirected = tmp.path().join("redirected.env");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(&redirected, "FOO=redirected\n").unwrap();
        symlink(&redirected, xdg.join("config.env")).unwrap();
        std::fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(load.authority_error.is_some());
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn user_env_load_rejects_parent_symlink_without_home_fallback() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let xdg_root = tmp.path().join("custom-xdg");
        let real_parent = tmp.path().join("real-parent");
        let xdg = xdg_root.join(XDG_APP_DIR);
        let portable = tmp.path().join(".config").join(XDG_APP_DIR);
        std::fs::create_dir_all(&xdg_root).unwrap();
        std::fs::create_dir_all(&real_parent).unwrap();
        std::fs::create_dir_all(&portable).unwrap();
        std::fs::write(real_parent.join("config.env"), "FOO=redirected\n").unwrap();
        std::fs::write(portable.join("config.env"), "FOO=stale-home\n").unwrap();
        symlink(&real_parent, &xdg).unwrap();

        let load = load_user_env_values_from(Some(tmp.path()), Some(&xdg));
        assert!(load.values.is_empty());
        assert!(load.authority_error.is_some());
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn user_env_parent_path_replacement_is_rejected_after_bound_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("authority");
        let replacement = tmp.path().join("replacement");
        let detached = tmp.path().join("detached");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&replacement).unwrap();
        std::fs::write(parent.join("config.env"), "FOO=bound\n").unwrap();
        std::fs::write(replacement.join("config.env"), "FOO=swapped\n").unwrap();
        let candidate = parent.join("config.env");

        let error = read_user_env_candidate_with_hooks(
            &candidate,
            || {
                std::fs::rename(&parent, &detached).unwrap();
                std::fs::rename(&replacement, &parent).unwrap();
            },
            || {},
            || {},
        )
        .expect_err("parent replacement must invalidate the authority");
        assert!(error.to_string().contains("identity"));
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn user_env_parent_replacement_is_rejected_when_bound_leaf_is_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("authority");
        let replacement = tmp.path().join("replacement");
        let detached = tmp.path().join("detached");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&replacement).unwrap();
        std::fs::write(replacement.join("config.env"), "FOO=swapped\n").unwrap();
        let candidate = parent.join("config.env");

        let error = read_user_env_candidate_with_hooks(
            &candidate,
            || {
                std::fs::rename(&parent, &detached).unwrap();
                std::fs::rename(&replacement, &parent).unwrap();
            },
            || {},
            || {},
        )
        .expect_err("an absent leaf in a detached authority must not permit fallback");
        assert!(error.to_string().contains("identity"));
    }

    #[cfg(windows)]
    #[test]
    fn bound_user_env_parent_denies_rename_until_handle_closes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("authority");
        let renamed = tmp.path().join("renamed-authority");
        std::fs::create_dir(&parent).unwrap();

        let bound = bind_user_env_parent(&parent).expect("bind parent authority");
        let error = std::fs::rename(&parent, &renamed)
            .expect_err("FILE_SHARE_DELETE must remain disabled while authority is bound");
        assert!(error.raw_os_error().is_some(), "{error}");

        drop(bound);
        std::fs::rename(&parent, &renamed)
            .expect("closing the authority handle must release the rename lock");
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn user_env_leaf_path_replacement_is_rejected_after_bound_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("authority");
        let displaced = tmp.path().join("displaced.env");
        std::fs::create_dir_all(&parent).unwrap();
        let candidate = parent.join("config.env");
        std::fs::write(&candidate, "FOO=bound\n").unwrap();

        let error = read_user_env_candidate_with_hooks(
            &candidate,
            || {},
            || {
                std::fs::rename(&candidate, &displaced).unwrap();
                std::fs::write(&candidate, "FOO=swapped\n").unwrap();
            },
            || {},
        )
        .expect_err("leaf replacement must invalidate the authority");
        assert!(error.to_string().contains("identity"));
    }

    #[test]
    fn user_env_in_place_mutation_rejects_without_legacy_fallback() {
        for (after_first_read, replacement) in [
            (false, "FOO=grown-after-metadata\n"),
            (false, "FOO=x\n"),
            (true, "FOO=after!\n"), // Same length; restored mtime cannot hide changed bytes.
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let xdg = tmp.path().join("authority");
            let legacy = tmp.path().join(".mcp_agent_mail");
            fs::create_dir(&xdg).unwrap();
            fs::create_dir(&legacy).unwrap();
            let candidate = xdg.join("config.env");
            fs::write(&candidate, "FOO=before\n").unwrap();
            fs::write(legacy.join(".env"), "FOO=stale\n").unwrap();
            let identity = same_file::Handle::from_path(&candidate).unwrap();
            let modified = fs::metadata(&candidate).unwrap().modified().unwrap();
            let mutate = || {
                use std::io::Write as _;
                let mut writer = fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&candidate)
                    .unwrap();
                writer.write_all(replacement.as_bytes()).unwrap();
                writer.sync_all().unwrap();
                writer.set_modified(modified).unwrap();
                assert_eq!(identity, same_file::Handle::from_path(&candidate).unwrap());
                assert_eq!(
                    fs::metadata(&candidate).unwrap().modified().unwrap(),
                    modified
                );
                if after_first_read {
                    assert_eq!(fs::metadata(&candidate).unwrap().len(), 11);
                }
            };
            let mut consulted = Vec::new();
            let load =
                load_user_env_values_from_with_reader(Some(tmp.path()), Some(&xdg), |path| {
                    consulted.push(path.to_path_buf());
                    read_user_env_candidate_with_hooks(
                        path,
                        || {},
                        || {
                            if !after_first_read {
                                mutate();
                            }
                        },
                        || {
                            if after_first_read {
                                mutate();
                            }
                        },
                    )
                });
            assert!(
                load.values.is_empty(),
                "mutation phase after_read={after_first_read}"
            );
            assert!(
                load.authority_error
                    .as_deref()
                    .is_some_and(|error| error.contains("changed"))
            );
            assert_eq!(
                consulted,
                [candidate],
                "rejected authority must suppress fallback"
            );
        }
    }

    #[test]
    fn user_env_read_accepts_stable_generation_at_size_bounds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let candidate = tmp.path().join("config.env");
        for size in [0, 1, USER_ENV_FILE_MAX_BYTES] {
            let contents = "x".repeat(usize::try_from(size).unwrap());
            fs::write(&candidate, &contents).unwrap();
            assert_eq!(read_env_authority_text(&candidate).unwrap(), Some(contents));
        }
        fs::write(
            &candidate,
            vec![b'x'; usize::try_from(USER_ENV_FILE_MAX_BYTES + 1).unwrap()],
        )
        .unwrap();
        assert!(read_env_authority_text(&candidate).is_err());
    }

    #[test]
    fn fresh_process_config_reload_replaces_cached_token() {
        run_config_reload_case("token");
    }

    #[test]
    fn fresh_process_config_reload_repairs_cached_rejection() {
        run_config_reload_case("rejection");
    }

    #[test]
    fn fresh_process_config_reload_isolates_concurrent_readers() {
        run_config_reload_case("concurrent");
    }

    #[test]
    fn fresh_process_config_reload_restores_scope_after_panic() {
        run_config_reload_case("panic");
    }

    fn replace_reload_fixture(path: &Path, token: &str, port: u16) {
        use std::io::Write as _;

        let mut staged = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
        writeln!(staged, "HTTP_BEARER_TOKEN={token}\nHTTP_PORT={port}").unwrap();
        staged.as_file().sync_all().unwrap();
        staged
            .persist(path)
            .expect("atomic configuration replacement");
    }

    fn assert_reload_config(config: &Config, token: &str, port: u16) {
        assert_eq!(config.http_bearer_token.as_deref(), Some(token));
        assert_eq!(config.http_port, port);
        config.validate_user_env_authority().unwrap();
    }

    fn exercise_concurrent_reload(path: &Path) {
        use std::sync::mpsc;
        use std::time::Duration;

        // Repeat with an accepted and a rejected old authority. The hook pauses
        // actual Config construction after its real file snapshot is loaded.
        for rejected in [false, true] {
            if rejected {
                fs::write(path, [0xff]).unwrap();
            } else {
                replace_reload_fixture(path, "reload-old", 8761);
            }
            Config::reset_cached();
            let old = user_env_load();
            assert_eq!(old.authority_error.is_some(), rejected);
            std::thread::scope(|scope| {
                let (ready_tx, ready_rx) = mpsc::channel();
                let mut releases = Vec::new();
                let mut readers = Vec::new();
                for index in 0..8 {
                    let (release_tx, release_rx) = mpsc::channel();
                    releases.push(release_tx);
                    let ready_tx = ready_tx.clone();
                    readers.push(scope.spawn(move || {
                        let pause = || {
                            ready_tx.send(()).unwrap();
                            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                        };
                        if index % 2 == 0 {
                            global_config_cache_get_with_hook(pause)
                        } else {
                            Config::from_env_with_generation_hook(pause)
                        }
                    }));
                }
                for _ in 0..8 {
                    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                }
                replace_reload_fixture(path, "reload-new", 8762);
                Config::reset_cached();
                assert_reload_config(&Config::get(), "reload-new", 8762);
                assert_reload_config(&Config::from_env(), "reload-new", 8762);
                for release in releases {
                    release.send(()).unwrap();
                }
                for reader in readers {
                    let config = reader.join().unwrap();
                    if rejected {
                        assert!(config.http_bearer_token.is_none());
                        assert_eq!(config.http_port, Config::default().http_port);
                        assert!(config.validate_user_env_authority().is_err());
                    } else {
                        assert_reload_config(&config, "reload-old", 8761);
                    }
                }
            });
            // Old in-flight builders must not repopulate the replacement cache.
            assert_reload_config(&Config::get(), "reload-new", 8762);
            assert!(user_env_authority_error().is_none());
        }
    }

    fn run_config_reload_case(case: &str) {
        const CHILD_MARKER: &str = "AM_TEST_CONFIG_RELOAD_CHILD";
        if std::env::var(CHILD_MARKER).as_deref() == Ok(case) {
            let path = user_env_authority_candidates().into_iter().next().unwrap();
            if case == "concurrent" {
                exercise_concurrent_reload(&path);
                println!("{CHILD_MARKER}:{case}:executed");
                return;
            }
            if case == "panic" {
                assert_reload_config(&Config::get(), "reload-old", 8761);
                let panic = std::panic::catch_unwind(|| {
                    Config::from_env_with_generation_hook(|| {
                        replace_reload_fixture(&path, "reload-new", 8762);
                        Config::reset_cached();
                        panic!("deliberate configuration parse interruption");
                    });
                });
                assert!(panic.is_err());
                assert_reload_config(&Config::get(), "reload-new", 8762);
                println!("{CHILD_MARKER}:{case}:executed");
                return;
            }
            let before = Config::get();
            if case == "rejection" {
                assert!(before.http_bearer_token.is_none());
                assert!(before.validate_user_env_authority().is_err());
                assert_eq!(detect_source("HTTP_BEARER_TOKEN"), ConfigSource::Default);
            } else {
                assert_reload_config(&before, "reload-old", 8761);
            }

            replace_reload_fixture(&path, "reload-new", 8762);
            // Replacing the file alone does not silently change a running generation.
            assert_eq!(Config::get().http_bearer_token, before.http_bearer_token);
            Config::reset_cached();
            assert_reload_config(&Config::get(), "reload-new", 8762);
            assert_reload_config(&Config::from_env(), "reload-new", 8762);
            assert_eq!(
                user_env_value("HTTP_BEARER_TOKEN").as_deref(),
                Some("reload-new")
            );
            assert!(user_env_authority_error().is_none());
            assert_eq!(
                detect_source("HTTP_BEARER_TOKEN"),
                ConfigSource::UserEnvFile
            );
            println!("{CHILD_MARKER}:{case}:executed");
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home");
        let xdg = root.join("config");
        let config_dir = xdg.join(XDG_APP_DIR);
        let project = root.join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&project).unwrap();
        let path = config_dir.join("config.env");
        if case == "rejection" {
            fs::write(&path, [0xff]).unwrap();
        } else {
            replace_reload_fixture(&path, "reload-old", 8761);
        }
        fs::write(
            project.join(".env"),
            "HTTP_BEARER_TOKEN=forbidden-fallback\n",
        )
        .unwrap();

        let test = match case {
            "token" => "fresh_process_config_reload_replaces_cached_token",
            "rejection" => "fresh_process_config_reload_repairs_cached_rejection",
            "concurrent" => "fresh_process_config_reload_isolates_concurrent_readers",
            "panic" => "fresh_process_config_reload_restores_scope_after_panic",
            _ => unreachable!("known reload case"),
        };
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("config::tests::{test}"), "--nocapture"])
            .current_dir(&project)
            .env(CHILD_MARKER, case)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("STORAGE_ROOT", root.join("storage"))
            .env_remove("HTTP_BEARER_TOKEN")
            .env_remove("HTTP_PORT")
            .output()
            .expect("isolated reload child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains(&format!("{CHILD_MARKER}:{case}:executed")),
            "child did not execute the selected test: {stdout}\n{stderr}"
        );
    }

    #[test]
    fn fresh_process_runtime_prefers_custom_xdg_token_over_home_fallback() {
        const CHILD_MARKER: &str = "AM_TEST_CUSTOM_XDG_TOKEN_CHILD";
        if std::env::var_os(CHILD_MARKER).is_some() {
            let config = Config::from_env();
            assert_eq!(
                config.http_bearer_token.as_deref(),
                Some("new-custom-xdg-token"),
                "fresh runtime must load the same custom-XDG credential setup writes"
            );
            println!("{CHILD_MARKER}:executed");
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("custom-config");
        let home_config = home.join(".config").join(XDG_APP_DIR);
        let xdg_config = xdg.join(XDG_APP_DIR);
        std::fs::create_dir_all(&home_config).unwrap();
        std::fs::create_dir_all(&xdg_config).unwrap();
        std::fs::write(
            home_config.join("config.env"),
            "HTTP_BEARER_TOKEN=stale-home-token\n",
        )
        .unwrap();
        std::fs::write(
            xdg_config.join("config.env"),
            "HTTP_BEARER_TOKEN=new-custom-xdg-token\n",
        )
        .unwrap();

        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .arg("--exact")
            .arg("config::tests::fresh_process_runtime_prefers_custom_xdg_token_over_home_fallback")
            .arg("--nocapture")
            .env(CHILD_MARKER, "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env_remove("HTTP_BEARER_TOKEN")
            .output()
            .expect("spawn isolated config child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "isolated config child failed: {}\nstdout: {stdout}\nstderr: {stderr}",
            output.status
        );
        assert!(
            stdout.contains(&format!("{CHILD_MARKER}:executed"))
                || stderr.contains(&format!("{CHILD_MARKER}:executed")),
            "isolated child exited successfully without executing the exact test\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[test]
    fn fresh_process_runtime_rejects_unsafe_canonical_authority_without_fallback() {
        use std::os::unix::fs::symlink;

        const CHILD_MARKER: &str = "AM_TEST_UNSAFE_XDG_AUTHORITY_CHILD";
        if std::env::var_os(CHILD_MARKER).is_some() {
            let config = Config::from_env();
            assert!(
                config.http_bearer_token.is_none(),
                "unsafe user authority must suppress HOME and project-dotenv token fallbacks"
            );
            let error = config
                .validate_user_env_authority()
                .expect_err("unsafe user authority must reject server startup");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("config.env"));
            println!("{CHILD_MARKER}:executed");
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("custom-config");
        let redirected = tmp.path().join("redirected.env");
        let home_config = home.join(".config").join(XDG_APP_DIR);
        let xdg_config = xdg.join(XDG_APP_DIR);
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&home_config).unwrap();
        std::fs::create_dir_all(&xdg_config).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            home_config.join("config.env"),
            "HTTP_BEARER_TOKEN=stale-home-token\n",
        )
        .unwrap();
        std::fs::write(&redirected, "HTTP_BEARER_TOKEN=redirected-token\n").unwrap();
        std::fs::write(
            project.join(".env"),
            "HTTP_BEARER_TOKEN=stale-project-token\n",
        )
        .unwrap();
        symlink(&redirected, xdg_config.join("config.env")).unwrap();

        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .arg("--exact")
            .arg(
                "config::tests::fresh_process_runtime_rejects_unsafe_canonical_authority_without_fallback",
            )
            .arg("--nocapture")
            .current_dir(&project)
            .env(CHILD_MARKER, "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env_remove("HTTP_BEARER_TOKEN")
            .output()
            .expect("spawn isolated config child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "isolated config child failed: {}\nstdout: {stdout}\nstderr: {stderr}",
            output.status
        );
        assert!(
            stdout.contains(&format!("{CHILD_MARKER}:executed"))
                || stderr.contains(&format!("{CHILD_MARKER}:executed")),
            "isolated child exited successfully without executing the exact test\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    #[test]
    fn default_storage_root_path_respects_overridden_xdg_data_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&xdg_data).expect("create xdg data");
        let home_text = home.to_string_lossy().into_owned();
        let xdg_data_text = xdg_data.to_string_lossy().into_owned();

        let resolved = with_process_env_overrides_for_test(
            &[
                ("HOME", home_text.as_str()),
                ("XDG_DATA_HOME", xdg_data_text.as_str()),
            ],
            default_storage_root_path,
        );

        assert_eq!(
            resolved,
            xdg_data.join(XDG_APP_DIR).join("git_mailbox_repo")
        );
    }

    #[test]
    fn default_storage_root_path_prefers_overridden_home_legacy_repo_when_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let legacy = home.join(".mcp_agent_mail_git_mailbox_repo");
        let xdg_data = tmp.path().join("xdg-data");
        // A populated legacy archive has a `projects/` subdir; that's
        // the invariant the resolver downstream checks for anyway.
        std::fs::create_dir_all(legacy.join("projects")).expect("create legacy repo");
        std::fs::create_dir_all(&xdg_data).expect("create xdg data");
        let home_text = home.to_string_lossy().into_owned();
        let xdg_data_text = xdg_data.to_string_lossy().into_owned();

        let resolved = with_process_env_overrides_for_test(
            &[
                ("HOME", home_text.as_str()),
                ("XDG_DATA_HOME", xdg_data_text.as_str()),
            ],
            default_storage_root_path,
        );

        assert_eq!(resolved, legacy);
    }

    #[test]
    fn default_storage_root_path_ignores_empty_legacy_dir_and_falls_back_to_xdg() {
        // Regression for #95: an empty `~/.mcp_agent_mail_git_mailbox_repo`
        // stub (from a prior install or accidental mkdir) used to be
        // preferred via `legacy.exists()`, which then made the pre-commit
        // guard fail to locate the real archive under XDG.
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let legacy = home.join(".mcp_agent_mail_git_mailbox_repo");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(&legacy).expect("create empty legacy stub");
        std::fs::create_dir_all(&xdg_data).expect("create xdg data");
        let home_text = home.to_string_lossy().into_owned();
        let xdg_data_text = xdg_data.to_string_lossy().into_owned();

        let resolved = with_process_env_overrides_for_test(
            &[
                ("HOME", home_text.as_str()),
                ("XDG_DATA_HOME", xdg_data_text.as_str()),
            ],
            default_storage_root_path,
        );

        assert_eq!(
            resolved,
            xdg_data.join(XDG_APP_DIR).join("git_mailbox_repo")
        );
    }

    #[test]
    fn integrity_guard_and_startup_flags_resolve_independently() {
        assert!(Config::default().integrity_guard_enabled);
        assert_eq!(
            Config::default().integrity_quick_check_interval_seconds,
            300
        );
        for (startup, guard, maintenance) in [
            ("false", "true", "true"),
            ("true", "false", "true"),
            ("false", "true", "false"),
        ] {
            with_isolated_default_storage_root_and_env_overrides_for_test(
                &[
                    ("INTEGRITY_CHECK_ON_STARTUP", startup),
                    ("INTEGRITY_GUARD_ENABLED", guard),
                    ("DB_MAINTENANCE_ENABLED", maintenance),
                    ("INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS", "0"),
                ],
                |_| {
                    let config = Config::from_env();
                    assert_eq!(config.integrity_check_on_startup, startup == "true");
                    assert_eq!(config.integrity_guard_enabled, guard == "true");
                    assert_eq!(config.db_maintenance_enabled, maintenance == "true");
                    assert_eq!(config.integrity_quick_check_interval_seconds, 1);
                    let flag = crate::flags::find_flag("INTEGRITY_GUARD_ENABLED").unwrap();
                    let snapshot = crate::flags::flag_snapshot(&config, flag);
                    assert_eq!(snapshot.current_value, guard);
                    assert_eq!(snapshot.source, "env");
                },
            );
        }
    }

    #[test]
    fn isolated_default_storage_root_helper_redirects_default_root_into_tempdir() {
        // br-99aih: the helper must hand tests a default storage root that is
        // (a) the default root by every definition the guard uses, (b) not
        // refused by the guard, (c) what `Config::from_env` resolves to, and
        // (d) private to the test — inside the tempdir and gone afterwards —
        // even on a host whose real `~/.mcp_agent_mail_git_mailbox_repo/projects/`
        // exists.
        let temp_base =
            canonicalize_storage_root(&std::env::temp_dir()).expect("canonical temp directory");

        let (root, from_env_root) = with_isolated_default_storage_root_for_test(|root| {
            assert!(is_default_storage_root(root));
            assert!(
                !default_storage_root_refused_under_test_harness(root),
                "isolated default root must not be refused: {}",
                root.display()
            );
            assert!(
                root.starts_with(&temp_base),
                "isolated root {} must live under the temp dir {}",
                root.display(),
                temp_base.display()
            );
            // Simulate a test seeding the archive so cleanup is observable.
            std::fs::create_dir_all(root.join("projects").join("probe"))
                .expect("seed isolated archive");
            let config = Config::from_env();
            assert!(is_default_storage_root(&config.storage_root));
            (root.to_path_buf(), config.storage_root)
        });

        assert_eq!(root, from_env_root);
        assert!(
            root.ends_with(Path::new(XDG_APP_DIR).join("git_mailbox_repo")),
            "isolated root must be the XDG default layout: {}",
            root.display()
        );
        assert!(
            !root.exists(),
            "isolated tempdir must be removed once the closure returns: {}",
            root.display()
        );
    }

    #[test]
    fn isolated_default_storage_root_helper_applies_extra_overrides_but_keeps_isolation() {
        let temp_base =
            canonicalize_storage_root(&std::env::temp_dir()).expect("canonical temp directory");
        with_isolated_default_storage_root_and_env_overrides_for_test(
            &[
                ("HTTP_PORT", "48123"),
                // Isolation keys win over extra overrides.
                ("HOME", "/definitely/not/a/home"),
                ("AM_ALLOW_HOME_STORAGE_ROOT", ""),
            ],
            |root| {
                let config = Config::from_env();
                assert_eq!(config.http_port, 48123, "extra override must apply");
                assert_eq!(config.storage_root, root);
                assert!(root.starts_with(&temp_base));
                assert!(!root.starts_with("/definitely/not/a/home"));
                assert!(!default_storage_root_refused_under_test_harness(root));
            },
        );
    }

    #[test]
    fn nested_env_override_scope_panics_instead_of_deadlocking() {
        let nested = std::panic::catch_unwind(|| {
            with_isolated_default_storage_root_for_test(|_| {
                with_process_env_overrides_for_test(&[("HTTP_PORT", "48124")], || ());
            });
        });
        let message = nested.expect_err("a nested scope must not proceed");
        let message = message
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| message.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(message.contains("nested env-override scope"), "{message}");

        // The unwound outer scope released the lock and restored its keys.
        let (port, storage_root) =
            with_process_env_overrides_for_test(&[("HTTP_PORT", "48125")], || {
                (
                    Config::from_env().http_port,
                    process_env_override_value("STORAGE_ROOT"),
                )
            });
        assert_eq!(port, 48125);
        assert_eq!(storage_root, None);
    }

    // -----------------------------------------------------------------------
    // C2/C3 — test-mode guard against default storage_root fall-through
    // -----------------------------------------------------------------------

    #[test]
    fn test_mode_guard_passes_when_storage_root_is_explicit_tempdir() {
        // If storage_root doesn't match the (overridden) default, the guard
        // must not fire — regardless of whether we're under cargo test.
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        let explicit = tmp.path().join("explicit-isolated");
        std::fs::create_dir_all(&explicit).unwrap();

        with_process_env_overrides_for_test(
            &[
                ("HOME", home.to_string_lossy().as_ref()),
                ("XDG_DATA_HOME", xdg_data.to_string_lossy().as_ref()),
                // Inject a harness marker explicitly so this test doesn't
                // depend on whether the enclosing process set one.
                ("CARGO_TARGET_TMPDIR", tmp.path().to_string_lossy().as_ref()),
            ],
            || {
                // Must not panic.
                guard_against_default_storage_root_in_test_mode(&explicit);
            },
        );
    }

    #[test]
    fn cargo_test_artifacts_are_recognised_in_both_layouts() {
        // GH#340: the pinned nightly (and RCH-relocated binaries) run tests from
        // `build/<package>/<hash>/out/`, where a `deps`-only check missed them.
        for test_binary in [
            "/w/target/debug/deps/it-0123456789abcdef",
            "/w/target/debug/build/mcp-agent-mail-storage/62e7a103e31a8cdc/out/it-0123456789abcdef",
            "/w/target/debug/build/mcp-agent-mail-db/fffffffffffffff0/out/mcp_agent_mail_db-a1b2c3d4e5f60718",
            "/w/target/debug/build/mcp-agent-mail-cli/0123456789abcdef/out/it-0123456789abcdef.exe",
        ] {
            assert!(
                path_has_cargo_test_artifact_layout(Path::new(test_binary)),
                "{test_binary} is a cargo test artifact"
            );
        }
        // Shipped binaries, build-script outputs and look-alikes must never be
        // mistaken for a test harness (the guard would then refuse real use).
        for not_a_test in [
            "/home/u/.local/bin/am",
            "/w/target/release/am",
            "/w/target/debug/mcp-agent-mail",
            "/w/target/debug/build/zstd-sys/0123456789abcdef/out/libzstd.a",
            "/w/target/debug/build/pkg/0123456789abcdef/out/gen-notahexhash12",
            "/w/target/debug/build/pkg/out/it-0123456789abcdef",
            "/srv/out/it-0123456789abcdef",
            "am",
        ] {
            assert!(
                !path_has_cargo_test_artifact_layout(Path::new(not_a_test)),
                "{not_a_test} is not a cargo test artifact"
            );
        }
    }

    #[test]
    fn test_mode_guard_warns_but_does_not_panic_by_default_under_harness() {
        // br-99aih: when a test harness is active and storage_root is the
        // default, the Config-level guard WARNS and returns; the fail-closed
        // refusal lives in the storage crate's archive funnel. A panic here
        // would fail every unit test that merely resolves a Config under
        // cargo-nextest (whose NEXTEST_RUN_ID marker makes the harness
        // predicate true in every crate). Seed
        // `<home>/.mcp_agent_mail_git_mailbox_repo/projects/` so the legacy
        // branch of `default_storage_root_path()` wins, exactly as on a host
        // that has run the daemon.
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let legacy = home.join(".mcp_agent_mail_git_mailbox_repo");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(legacy.join("projects")).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();

        with_process_env_overrides_for_test(
            &[
                ("HOME", home.to_string_lossy().as_ref()),
                ("XDG_DATA_HOME", xdg_data.to_string_lossy().as_ref()),
                ("CARGO_TARGET_TMPDIR", tmp.path().to_string_lossy().as_ref()),
                // Pin STORAGE_ROOT to the seeded legacy root: the user-global
                // config.env is loaded once per process and may carry its own
                // STORAGE_ROOT, which would otherwise steer `Config::from_env`
                // away from the default root this test is about.
                ("STORAGE_ROOT", legacy.to_string_lossy().as_ref()),
                // Neither the bypass nor the (now redundant) strict flag.
                ("AM_ALLOW_HOME_STORAGE_ROOT", ""),
                ("AM_STRICT_HOME_STORAGE_GUARD", ""),
            ],
            || {
                let default_path = default_storage_root_path();
                assert_eq!(default_path, legacy, "seeded legacy archive must win");
                assert!(
                    default_storage_root_refused_under_test_harness(&default_path),
                    "shared predicate must flag the default root under a harness"
                );

                let direct = std::panic::catch_unwind(|| {
                    guard_against_default_storage_root_in_test_mode(&default_path);
                });
                assert!(
                    direct.is_ok(),
                    "guard must warn, not panic, under a harness by default"
                );

                let via_from_env = std::panic::catch_unwind(Config::from_env);
                let config = via_from_env
                    .expect("Config::from_env must resolve (with a warning) under a harness");
                assert_eq!(
                    config.storage_root, default_path,
                    "the resolved root is still the default; only archive writes are refused"
                );
            },
        );
    }

    #[test]
    fn test_mode_guard_panics_in_strict_mode_under_harness() {
        // `AM_STRICT_HOME_STORAGE_GUARD=1` upgrades the default warning to a
        // panic for suites that want every test to set STORAGE_ROOT up front.
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();

        let result = std::panic::catch_unwind(|| {
            with_process_env_overrides_for_test(
                &[
                    ("HOME", home.to_string_lossy().as_ref()),
                    ("XDG_DATA_HOME", xdg_data.to_string_lossy().as_ref()),
                    ("CARGO_TARGET_TMPDIR", tmp.path().to_string_lossy().as_ref()),
                    ("AM_ALLOW_HOME_STORAGE_ROOT", ""),
                    ("AM_STRICT_HOME_STORAGE_GUARD", "1"),
                ],
                || {
                    let default_path = default_storage_root_path();
                    guard_against_default_storage_root_in_test_mode(&default_path);
                },
            );
        });

        assert!(
            result.is_err(),
            "expected guard to panic in strict mode when storage_root matches default"
        );
    }

    #[test]
    fn test_mode_guard_bypassed_by_am_allow_home_storage_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_data = tmp.path().join("xdg-data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();

        with_process_env_overrides_for_test(
            &[
                ("HOME", home.to_string_lossy().as_ref()),
                ("XDG_DATA_HOME", xdg_data.to_string_lossy().as_ref()),
                ("CARGO_TARGET_TMPDIR", tmp.path().to_string_lossy().as_ref()),
                ("AM_ALLOW_HOME_STORAGE_ROOT", "1"),
            ],
            || {
                let default_path = default_storage_root_path();
                // Must not panic with override.
                guard_against_default_storage_root_in_test_mode(&default_path);
            },
        );
    }

    #[test]
    fn test_mode_guard_passes_when_not_under_test_harness() {
        // If none of the harness markers are set, the guard must not fire
        // even if storage_root matches the default. This is the production
        // binary case.
        let tmp = tempfile::tempdir().expect("tempdir");
        // Canonical base so `Config::from_env`'s canonicalized storage_root
        // compares equal to the raw default path below, including Windows'
        // simplified spelling used by Config.
        let base = canonicalize_storage_root(tmp.path()).expect("canonical tempdir");
        let home = base.join("home");
        let xdg_data = base.join("xdg-data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg_data).unwrap();
        let expected_default = xdg_data.join(XDG_APP_DIR).join("git_mailbox_repo");

        with_process_env_overrides_for_test(
            &[
                ("HOME", home.to_string_lossy().as_ref()),
                ("XDG_DATA_HOME", xdg_data.to_string_lossy().as_ref()),
                // Pin STORAGE_ROOT to the default so a user-global config.env
                // (loaded once per process) cannot steer `Config::from_env`
                // away from the default root under test.
                ("STORAGE_ROOT", expected_default.to_string_lossy().as_ref()),
                ("AM_ALLOW_HOME_STORAGE_ROOT", ""),
                // Clear all harness markers via override, and force the exe-in-deps
                // fallback off (br-3jkqw) so this test can exercise the true
                // production path from within a (necessarily deps-hosted) test binary.
                ("CARGO_TARGET_TMPDIR", ""),
                ("NEXTEST_RUN_ID", ""),
                ("INSTA_WORKSPACE_ROOT", ""),
                ("AM_ASSUME_PRODUCTION_EXE", "1"),
            ],
            || {
                let default_path = default_storage_root_path();
                assert_eq!(default_path, expected_default);
                // Must not panic when no harness marker is set.
                guard_against_default_storage_root_in_test_mode(&default_path);
                assert!(
                    !default_storage_root_refused_under_test_harness(&default_path),
                    "production path must never be refused"
                );
                // br-99aih: the production path must still resolve the default
                // root through `Config::from_env` — the refusal is test-only.
                let config = Config::from_env();
                assert_eq!(
                    config.storage_root, default_path,
                    "production Config::from_env must still yield default_storage_root_path()"
                );
                assert!(is_default_storage_root(&config.storage_root));
            },
        );
    }

    #[test]
    fn exe_in_cargo_deps_dir_flags_unit_test_binary_without_markers() {
        // br-3jkqw: a plain `cargo test --lib` unit-test binary sets none of the
        // harness env markers, yet it is compiled into `<target>/<profile>/deps/`.
        // The exe-in-deps fallback must flag it so `Config::from_env` still guards
        // against writing to the default user archive. This test binary is itself
        // such a binary, so the detector must report `true` with markers cleared
        // and the production escape hatch unset.
        with_process_env_overrides_for_test(
            &[
                ("CARGO_TARGET_TMPDIR", ""),
                ("NEXTEST_RUN_ID", ""),
                ("INSTA_WORKSPACE_ROOT", ""),
                ("AM_ASSUME_PRODUCTION_EXE", ""),
            ],
            || {
                assert!(
                    is_running_under_cargo_test_harness(),
                    "exe-in-deps fallback must flag this unit-test binary even with all env markers cleared"
                );
            },
        );
    }

    // -----------------------------------------------------------------------
    // detect_source
    // -----------------------------------------------------------------------

    #[test]
    fn detect_source_returns_default_for_unknown_key() {
        let source = detect_source("NONEXISTENT_KEY_THAT_NOBODY_SETS_12345");
        assert_eq!(source, ConfigSource::Default);
    }

    #[test]
    fn detect_source_returns_process_env_when_set() {
        // PATH is always set in process environment
        let source = detect_source("PATH");
        assert_eq!(source, ConfigSource::ProcessEnv);
    }

    // -----------------------------------------------------------------------
    // InterfaceMode (binary-stamped; no INTERFACE_MODE env var)
    // -----------------------------------------------------------------------

    // -- InterfaceMode helpers --

    #[test]
    fn interface_mode_default_is_mcp() {
        let mode = InterfaceMode::default();
        assert_eq!(mode, InterfaceMode::Mcp);
        assert!(mode.is_mcp());
        assert!(!mode.is_cli());
    }

    #[test]
    fn interface_mode_cli_helpers() {
        let mode = InterfaceMode::Cli;
        assert!(mode.is_cli());
        assert!(!mode.is_mcp());
    }

    #[test]
    fn interface_mode_display() {
        assert_eq!(InterfaceMode::Mcp.to_string(), "mcp");
        assert_eq!(InterfaceMode::Cli.to_string(), "cli");
    }

    #[test]
    fn interface_mode_equality() {
        assert_eq!(InterfaceMode::Mcp, InterfaceMode::Mcp);
        assert_eq!(InterfaceMode::Cli, InterfaceMode::Cli);
        assert_ne!(InterfaceMode::Mcp, InterfaceMode::Cli);
    }

    // No resolver tests: mode is a binary-level decision (see ADR-001), and
    // Config::from_env does not consult any INTERFACE_MODE env var.

    #[test]
    fn redact_db_url_strips_credentials() {
        assert_eq!(
            redact_db_url("postgres://user:pass@localhost/db"),
            "postgres://****@localhost/db"
        );
        assert_eq!(
            redact_db_url("postgres://admin:s3cret@host:5432/mydb?sslmode=require"),
            "postgres://****@host:5432/mydb?sslmode=require"
        );
        assert_eq!(
            redact_db_url("postgres://user:p@ss@localhost/db"),
            "postgres://****@localhost/db"
        );
    }

    #[test]
    fn redact_db_url_preserves_no_credential_urls() {
        assert_eq!(
            redact_db_url("sqlite:///path/to/db.sqlite3"),
            "sqlite:///path/to/db.sqlite3"
        );
        assert_eq!(
            redact_db_url("sqlite:///tmp/mail@box.sqlite3"),
            "sqlite:///tmp/mail@box.sqlite3"
        );
        assert_eq!(
            redact_db_url("sqlite+aiosqlite:///tmp/mail@box.sqlite3?mode=rwc"),
            "sqlite+aiosqlite:///tmp/mail@box.sqlite3?mode=rwc"
        );
        assert_eq!(redact_db_url("sqlite:///:memory:"), "sqlite:///:memory:");
    }

    #[test]
    fn redact_db_url_handles_edge_cases() {
        // No scheme at all
        assert_eq!(redact_db_url("/just/a/path"), "/just/a/path");
        // Empty string
        assert_eq!(redact_db_url(""), "");
        // Scheme but no @ (no credentials)
        assert_eq!(
            redact_db_url("postgres://localhost/db"),
            "postgres://localhost/db"
        );
    }

    // ── SearchEngine coverage ─────────────────────────────────────────

    #[test]
    #[allow(deprecated)]
    fn search_engine_parse_all_aliases() {
        // Legacy aliases now map to Lexical (FTS5 decommissioned in br-2tnl.8.4)
        assert_eq!(SearchEngine::parse("legacy"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("fts5"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("fts"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("sqlite"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("lexical"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("tantivy"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("v3"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse("semantic"), SearchEngine::Semantic);
        assert_eq!(SearchEngine::parse("vector"), SearchEngine::Semantic);
        assert_eq!(SearchEngine::parse("embedding"), SearchEngine::Semantic);
        assert_eq!(SearchEngine::parse("hybrid"), SearchEngine::Hybrid);
        assert_eq!(SearchEngine::parse("fusion"), SearchEngine::Hybrid);
        assert_eq!(SearchEngine::parse("auto"), SearchEngine::Auto);
        assert_eq!(SearchEngine::parse("adaptive"), SearchEngine::Auto);
        assert_eq!(SearchEngine::parse("shadow"), SearchEngine::Shadow);
        // Unknown falls back to Lexical
        assert_eq!(SearchEngine::parse("unknown"), SearchEngine::Lexical);
        assert_eq!(SearchEngine::parse(""), SearchEngine::Lexical);
        // Case insensitive
        assert_eq!(SearchEngine::parse("HYBRID"), SearchEngine::Hybrid);
        assert_eq!(SearchEngine::parse("  Semantic  "), SearchEngine::Semantic);
    }

    #[test]
    #[allow(deprecated)]
    fn search_engine_requires_semantic() {
        assert!(!SearchEngine::Legacy.requires_semantic());
        assert!(!SearchEngine::Lexical.requires_semantic());
        assert!(SearchEngine::Semantic.requires_semantic());
        assert!(SearchEngine::Hybrid.requires_semantic());
        assert!(SearchEngine::Auto.requires_semantic());
        assert!(!SearchEngine::Shadow.requires_semantic());
    }

    #[test]
    #[allow(deprecated)]
    fn search_engine_uses_lexical() {
        assert!(SearchEngine::Legacy.uses_lexical());
        assert!(SearchEngine::Lexical.uses_lexical());
        assert!(!SearchEngine::Semantic.uses_lexical());
        assert!(SearchEngine::Hybrid.uses_lexical());
        assert!(SearchEngine::Auto.uses_lexical());
        assert!(SearchEngine::Shadow.uses_lexical());
    }

    #[test]
    #[allow(deprecated)]
    fn search_engine_is_shadow() {
        assert!(!SearchEngine::Legacy.is_shadow());
        assert!(!SearchEngine::Lexical.is_shadow());
        assert!(SearchEngine::Shadow.is_shadow());
    }

    #[test]
    #[allow(deprecated)]
    fn search_engine_display() {
        assert_eq!(SearchEngine::Legacy.to_string(), "legacy");
        assert_eq!(SearchEngine::Lexical.to_string(), "lexical");
        assert_eq!(SearchEngine::Semantic.to_string(), "semantic");
        assert_eq!(SearchEngine::Hybrid.to_string(), "hybrid");
        assert_eq!(SearchEngine::Auto.to_string(), "auto");
        assert_eq!(SearchEngine::Shadow.to_string(), "shadow");
    }

    // ── SearchShadowMode coverage ─────────────────────────────────────

    #[test]
    fn search_shadow_mode_parse_all_aliases() {
        assert_eq!(
            SearchShadowMode::parse("log_only"),
            SearchShadowMode::LogOnly
        );
        assert_eq!(
            SearchShadowMode::parse("log-only"),
            SearchShadowMode::LogOnly
        );
        assert_eq!(
            SearchShadowMode::parse("logonly"),
            SearchShadowMode::LogOnly
        );
        assert_eq!(SearchShadowMode::parse("log"), SearchShadowMode::LogOnly);
        assert_eq!(
            SearchShadowMode::parse("compare"),
            SearchShadowMode::Compare
        );
        assert_eq!(SearchShadowMode::parse("v3"), SearchShadowMode::Compare);
        assert_eq!(SearchShadowMode::parse("new"), SearchShadowMode::Compare);
        // Unknown falls back to Off
        assert_eq!(SearchShadowMode::parse("unknown"), SearchShadowMode::Off);
        assert_eq!(SearchShadowMode::parse(""), SearchShadowMode::Off);
        // Case insensitive
        assert_eq!(
            SearchShadowMode::parse("LOG_ONLY"),
            SearchShadowMode::LogOnly
        );
    }

    #[test]
    fn search_shadow_mode_is_active() {
        assert!(!SearchShadowMode::Off.is_active());
        assert!(SearchShadowMode::LogOnly.is_active());
        assert!(SearchShadowMode::Compare.is_active());
    }

    #[test]
    fn search_shadow_mode_returns_v3() {
        assert!(!SearchShadowMode::Off.returns_v3());
        assert!(!SearchShadowMode::LogOnly.returns_v3());
        assert!(SearchShadowMode::Compare.returns_v3());
    }

    #[test]
    fn search_shadow_mode_display() {
        assert_eq!(SearchShadowMode::Off.to_string(), "off");
        assert_eq!(SearchShadowMode::LogOnly.to_string(), "log_only");
        assert_eq!(SearchShadowMode::Compare.to_string(), "compare");
    }

    // ── SearchRolloutConfig coverage ──────────────────────────────────

    #[test]
    fn effective_engine_uses_global_default() {
        let cfg = SearchRolloutConfig {
            engine: SearchEngine::Lexical,
            semantic_enabled: true,
            ..SearchRolloutConfig::default()
        };
        assert_eq!(
            cfg.effective_engine("search_messages"),
            SearchEngine::Lexical
        );
    }

    #[test]
    #[allow(deprecated)]
    fn effective_engine_per_surface_override() {
        let mut cfg = SearchRolloutConfig {
            engine: SearchEngine::Legacy,
            semantic_enabled: true,
            ..SearchRolloutConfig::default()
        };
        cfg.surface_overrides
            .insert("search_messages".to_string(), SearchEngine::Hybrid);
        assert_eq!(
            cfg.effective_engine("search_messages"),
            SearchEngine::Hybrid
        );
        assert_eq!(cfg.effective_engine("other_tool"), SearchEngine::Legacy);
    }

    #[test]
    fn allowed_engine_applies_the_kill_switch_to_explicit_requests() {
        let disabled = SearchRolloutConfig::default();
        assert!(!disabled.semantic_enabled, "semantic search is opt-in");
        for requested in [
            SearchEngine::Semantic,
            SearchEngine::Hybrid,
            SearchEngine::Auto,
        ] {
            assert_eq!(disabled.allowed_engine(requested), SearchEngine::Lexical);
        }
        let enabled = SearchRolloutConfig {
            semantic_enabled: true,
            ..SearchRolloutConfig::default()
        };
        assert_eq!(
            enabled.allowed_engine(SearchEngine::Hybrid),
            SearchEngine::Hybrid
        );
        assert_eq!(
            enabled.allowed_engine(SearchEngine::Auto),
            SearchEngine::Auto
        );
        assert_eq!(
            disabled.allowed_engine(SearchEngine::Lexical),
            SearchEngine::Lexical
        );
    }

    #[test]
    fn effective_engine_kill_switch_degrades_semantic() {
        let cfg = SearchRolloutConfig {
            engine: SearchEngine::Semantic,
            semantic_enabled: false,
            ..SearchRolloutConfig::default()
        };
        assert_eq!(cfg.effective_engine("any"), SearchEngine::Lexical);
    }

    #[test]
    fn effective_engine_kill_switch_degrades_hybrid_to_lexical() {
        let cfg = SearchRolloutConfig {
            engine: SearchEngine::Hybrid,
            semantic_enabled: false,
            ..SearchRolloutConfig::default()
        };
        assert_eq!(cfg.effective_engine("any"), SearchEngine::Lexical);
    }

    #[test]
    fn effective_engine_kill_switch_degrades_auto_to_lexical() {
        let cfg = SearchRolloutConfig {
            engine: SearchEngine::Auto,
            semantic_enabled: false,
            ..SearchRolloutConfig::default()
        };
        assert_eq!(cfg.effective_engine("any"), SearchEngine::Lexical);
    }

    #[test]
    fn should_shadow_delegates_to_mode() {
        let cfg = SearchRolloutConfig::default();
        assert!(!cfg.should_shadow());

        let cfg2 = SearchRolloutConfig {
            shadow_mode: SearchShadowMode::LogOnly,
            ..SearchRolloutConfig::default()
        };
        assert!(cfg2.should_shadow());
    }

    // ── Console parser coverage ───────────────────────────────────────

    #[test]
    fn console_ui_anchor_parse() {
        assert_eq!(
            ConsoleUiAnchor::parse("bottom"),
            Some(ConsoleUiAnchor::Bottom)
        );
        assert_eq!(ConsoleUiAnchor::parse("b"), Some(ConsoleUiAnchor::Bottom));
        assert_eq!(ConsoleUiAnchor::parse("top"), Some(ConsoleUiAnchor::Top));
        assert_eq!(ConsoleUiAnchor::parse("t"), Some(ConsoleUiAnchor::Top));
        assert_eq!(ConsoleUiAnchor::parse("unknown"), None);
        assert_eq!(ConsoleUiAnchor::parse("TOP"), Some(ConsoleUiAnchor::Top));
    }

    #[test]
    fn console_split_mode_parse() {
        assert_eq!(
            ConsoleSplitMode::parse("inline"),
            Some(ConsoleSplitMode::Inline)
        );
        assert_eq!(ConsoleSplitMode::parse("i"), Some(ConsoleSplitMode::Inline));
        assert_eq!(
            ConsoleSplitMode::parse("left"),
            Some(ConsoleSplitMode::Left)
        );
        assert_eq!(ConsoleSplitMode::parse("l"), Some(ConsoleSplitMode::Left));
        assert_eq!(ConsoleSplitMode::parse("unknown"), None);
    }

    #[test]
    fn console_theme_id_parse() {
        assert_eq!(
            ConsoleThemeId::parse("cyberpunk"),
            Some(ConsoleThemeId::CyberpunkAurora)
        );
        assert_eq!(
            ConsoleThemeId::parse("cyberpunk_aurora"),
            Some(ConsoleThemeId::CyberpunkAurora)
        );
        assert_eq!(
            ConsoleThemeId::parse("cyberpunk-aurora"),
            Some(ConsoleThemeId::CyberpunkAurora)
        );
        assert_eq!(
            ConsoleThemeId::parse("aurora"),
            Some(ConsoleThemeId::CyberpunkAurora)
        );
        assert_eq!(
            ConsoleThemeId::parse("darcula"),
            Some(ConsoleThemeId::Darcula)
        );
        assert_eq!(
            ConsoleThemeId::parse("lumen"),
            Some(ConsoleThemeId::LumenLight)
        );
        assert_eq!(
            ConsoleThemeId::parse("light"),
            Some(ConsoleThemeId::LumenLight)
        );
        assert_eq!(
            ConsoleThemeId::parse("nordic"),
            Some(ConsoleThemeId::NordicFrost)
        );
        assert_eq!(
            ConsoleThemeId::parse("hc"),
            Some(ConsoleThemeId::HighContrast)
        );
        assert_eq!(
            ConsoleThemeId::parse("high_contrast"),
            Some(ConsoleThemeId::HighContrast)
        );
        assert_eq!(ConsoleThemeId::parse("unknown"), None);
    }

    // ── Config::is_production ─────────────────────────────────────────

    #[test]
    fn config_is_production() {
        let mut cfg = Config::default();
        assert!(!cfg.is_production(), "default should be development");
        cfg.app_environment = AppEnvironment::Production;
        assert!(cfg.is_production());
    }

    // ── Ephemeral auto-reroute ───────────────────────────────────────

    #[test]
    fn ephemeral_server_pins_one_mailbox_for_every_worker() {
        // Each server has its own process. Do not pin the test runner's cache.
        const CHILD: &str = "AM_TEST_MAILBOX_CHILD";
        if let Ok(case) = env::var(CHILD) {
            check_server_mailbox_case(&case);
            println!("verified mailbox {case}");
            return;
        }
        for case in [
            "auto", "force", "deny", "share", "explicit", "storage", "conflict",
        ] {
            let temp = tempfile::Builder::new()
                .prefix("am-session-")
                .tempdir()
                .unwrap();
            let home = temp.path().canonicalize().unwrap();
            let mut child = std::process::Command::new(env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "config::tests::ephemeral_server_pins_one_mailbox_for_every_worker",
                    "--nocapture",
                ])
                .env_clear()
                .current_dir(&home)
                .env(CHILD, case)
                .env("HOME", &home)
                .env("TMPDIR", &home)
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("AM_EPHEMERAL_ROOT", home.join("private"));
            if case == "share" {
                // This child is still a Cargo test binary. Its entire HOME
                // and XDG tree above belong to this private fixture.
                child.env("AM_ALLOW_HOME_STORAGE_ROOT", "1");
                child.env("ALLOW_EPHEMERAL_PROJECTS_IN_DEFAULT_STORAGE", "1");
            } else if matches!(case, "deny" | "force") {
                child.env("AM_EPHEMERAL_MODE", case);
            }
            if matches!(case, "explicit" | "storage") {
                child.env("STORAGE_ROOT", home.join("archive"));
            }
            if matches!(case, "explicit" | "conflict") {
                child.env(
                    "DATABASE_URL",
                    crate::disk::sqlite_url_from_path(&home.join("other.sqlite3")),
                );
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains(&format!("verified mailbox {case}")),
                "isolated server case {case} failed: {output:?}"
            );
        }
    }

    fn check_server_mailbox_case(case: &str) {
        let mut config = Config::get();
        let mut original = config.clone();
        let base = env::current_dir().unwrap().join("private");
        if case == "conflict" {
            let err = config.isolate_server_mailbox().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(!base.exists());
            assert!(!original.storage_root.exists());
            return;
        }
        // Only this fixture's subprocess changes its creation mask.
        #[cfg(unix)]
        nix::sys::stat::umask(nix::sys::stat::Mode::empty());
        config.isolate_server_mailbox().unwrap();
        config.isolate_server_mailbox().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let file = std::fs::File::create_new("new-mailbox-file").unwrap();
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        if matches!(case, "deny" | "share" | "explicit" | "storage") {
            assert_eq!(config.storage_root, original.storage_root);
            assert_eq!(config.database_url, original.database_url);
            assert!(!config.server_mailbox_is_isolated());
            assert_eq!(config.project_requires_isolation(&base), case == "deny");
            assert!(!base.exists());
            if case == "share" {
                assert!(config.storage_root.is_dir());
                assert!(!config.storage_root.join("storage.sqlite3").exists());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    let mode = config.storage_root.metadata().unwrap().mode();
                    assert_eq!(mode & 0o777, 0o700);
                }
            }
            return;
        }
        assert!(config.server_mailbox_is_isolated());
        assert_eq!(config.storage_root.parent(), Some(base.as_path()));
        assert!(!original.storage_root.exists());
        assert_eq!(
            config.notifications_signals_dir,
            config.storage_root.join("signals")
        );
        assert_eq!(
            config.database_url,
            crate::disk::sqlite_url_from_path(&config.storage_root.join("storage.sqlite3"))
        );
        assert_eq!(Config::get().storage_root, config.storage_root);
        Config::reset_cached();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_eq!(Config::get().storage_root, config.storage_root);
                    assert_eq!(Config::from_env().database_url, config.database_url);
                });
            }
        });
        assert!(original.isolate_server_mailbox().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ephemeral_server_rejects_unsafe_storage_and_resolves_aliases() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let root = home.join("default");
        let config = Config {
            storage_root: root.clone(),
            database_url: crate::disk::sqlite_url_from_path(&root.join("storage.sqlite3")),
            ..Config::default()
        };
        for unsafe_path in [
            root.join("sub"),
            home.clone(),
            home.join("../other"),
            PathBuf::from("relative"),
        ] {
            assert!(config.validate_ephemeral_root(&unsafe_path).is_err());
        }
        let alias = home.join("alias");
        symlink(&home, &alias).unwrap();
        assert!(prepare_ephemeral_directory(&alias.join("new")).is_err());
        assert!(!home.join("new").exists());
        let safe = home.join("new/private");
        prepare_ephemeral_directory(&safe).unwrap();
        assert_eq!(safe.metadata().unwrap().mode() & 0o777, 0o700);
        let untrusted_base = home.join("untrusted");
        fs::create_dir(&untrusted_base).unwrap();
        fs::set_permissions(&untrusted_base, fs::Permissions::from_mode(0o777)).unwrap();
        let refused = untrusted_base.join("mailbox");
        let err = prepare_ephemeral_directory(&refused).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!refused.exists());
        // Root may write into any folder, but not use a plain file as one.
        let closed_base = home.join("closed");
        fs::write(&closed_base, b"").unwrap();
        fs::set_permissions(&closed_base, fs::Permissions::from_mode(0o600)).unwrap();
        let below = |base: &Path| Config {
            ephemeral_root: Some(base.to_path_buf()),
            ..Config::default()
        };
        let err =
            check_ephemeral_storage_access(&closed_base.join("mailbox"), &below(&closed_base))
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let text = err.to_string();
        assert!(text.contains(closed_base.to_str().unwrap()), "{text}");
        assert!(text.contains("AM_EPHEMERAL_ROOT"), "{text}");
        // A mailbox somewhere else is not this check's business.
        check_ephemeral_storage_access(&closed_base.join("mailbox"), &below(&home)).unwrap();
        let open_base = home.join("not-yet-there");
        check_ephemeral_storage_access(&open_base.join("mailbox"), &below(&open_base)).unwrap();
        assert!(!open_base.exists());
        let left = home.join("collision-a");
        let right = home.join("collision_a");
        assert_eq!(
            crate::slugify(&left.to_string_lossy()),
            crate::slugify(&right.to_string_lossy())
        );
        let automatic = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Force,
            ..Config::default()
        };
        let real = compute_ephemeral_storage_root(&home, &automatic).unwrap();
        assert_ne!(
            compute_ephemeral_storage_root(&left, &automatic).unwrap(),
            compute_ephemeral_storage_root(&right, &automatic).unwrap()
        );
        assert_eq!(
            compute_ephemeral_storage_root(&alias, &automatic),
            Some(real)
        );
    }

    #[test]
    fn ephemeral_path_hash_deterministic() {
        let h1 = super::ephemeral_path_hash("/tmp/test-project");
        let h2 = super::ephemeral_path_hash("/tmp/test-project");
        assert_eq!(h1, h2, "same input should produce same hash");
        assert_eq!(h1.len(), 12, "hash should be 12 hex chars");
    }

    #[test]
    fn ephemeral_path_hash_distinct() {
        let h1 = super::ephemeral_path_hash("/tmp/project-a");
        let h2 = super::ephemeral_path_hash("/tmp/project-b");
        assert_ne!(h1, h2, "different inputs should produce different hashes");
    }

    // Use a clean env for ephemeral reroute tests so RUST_TEST_THREADS
    // (set by cargo test) doesn't accidentally classify production paths
    // as ephemeral. Path-only classification is tested in ephemeral.rs.
    fn no_env(_key: &str) -> Option<String> {
        None
    }

    #[test]
    fn compute_ephemeral_storage_root_returns_isolated_path_for_tmp() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/test-project"),
            &config,
            &no_env,
        );
        assert!(
            result.is_some(),
            "tmp path should trigger ephemeral reroute"
        );
        let isolated = result.unwrap();
        assert!(
            isolated.to_string_lossy().contains(".am-ephemeral"),
            "isolated path should be under default ephemeral base"
        );
    }

    #[test]
    fn compute_ephemeral_storage_root_returns_none_for_production_path() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/data/projects/real-project"),
            &config,
            &no_env,
        );
        assert!(
            result.is_none(),
            "production path should not trigger reroute"
        );
    }

    #[test]
    fn compute_ephemeral_storage_root_returns_none_for_custom_storage_root() {
        let config = Config {
            storage_root: PathBuf::from("/custom/storage"),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/test-project"),
            &config,
            &no_env,
        );
        assert!(
            result.is_none(),
            "custom storage root should bypass reroute"
        );
    }

    #[test]
    fn compute_ephemeral_storage_root_respects_deny_mode() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Deny,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/test-project"),
            &config,
            &no_env,
        );
        assert!(result.is_none(), "deny mode should prevent reroute");
    }

    #[test]
    fn compute_ephemeral_storage_root_uses_custom_ephemeral_root() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ephemeral_root: Some(PathBuf::from("/dev/shm/custom-eph")),
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/test-project"),
            &config,
            &no_env,
        );
        assert!(result.is_some());
        let isolated = result.unwrap();
        assert!(
            isolated.starts_with("/dev/shm/custom-eph"),
            "should use custom ephemeral_root, got: {isolated:?}"
        );
    }

    #[test]
    fn compute_ephemeral_storage_root_dev_shm_path() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/dev/shm/agent-session"),
            &config,
            &no_env,
        );
        assert!(result.is_some(), "/dev/shm path should trigger reroute");
    }

    // ── Ephemeral contamination prevention tests (br-97gc6.5.2.2.5) ──

    #[test]
    fn ephemeral_projects_get_distinct_isolated_roots() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let root_a = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/ci-run-1234"),
            &config,
            &no_env,
        )
        .expect("ci project should reroute");
        let root_b = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/ci-run-5678"),
            &config,
            &no_env,
        )
        .expect("ci project should reroute");
        assert_ne!(
            root_a, root_b,
            "distinct ephemeral projects must get distinct storage roots"
        );
    }

    #[test]
    fn ephemeral_reroute_never_returns_default_storage_root() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };
        let default_root = default_storage_root_path();

        for path in &["/tmp/test", "/dev/shm/smoke", "/tmp/.cache/agent"] {
            let result = compute_ephemeral_storage_root_with_env(Path::new(path), &config, &no_env);
            if let Some(isolated) = &result {
                assert_ne!(
                    isolated, &default_root,
                    "ephemeral root for {path} must NOT be the default archive"
                );
                assert!(
                    !isolated.starts_with(&default_root),
                    "ephemeral root for {path} must NOT be inside the default archive"
                );
            }
        }
    }

    #[test]
    fn production_paths_never_rerouted_in_auto_mode() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let production_paths = [
            "/data/projects/my-app",
            "/home/ubuntu/work/project",
            "/opt/services/mail",
            "/var/lib/agent-mail",
        ];
        for path in &production_paths {
            let result = compute_ephemeral_storage_root_with_env(Path::new(path), &config, &no_env);
            assert!(
                result.is_none(),
                "production path {path} must NOT trigger ephemeral reroute"
            );
        }
    }

    #[test]
    fn force_mode_reroutes_even_production_paths() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Force,
            ..Config::default()
        };

        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/data/projects/real-production"),
            &config,
            &no_env,
        );
        assert!(
            result.is_some(),
            "force mode should reroute even production paths"
        );
        let isolated = result.unwrap();
        assert!(
            isolated.to_string_lossy().contains(".am-ephemeral"),
            "force mode should use ephemeral base, got: {isolated:?}"
        );
    }

    #[test]
    fn deny_mode_prevents_reroute_for_all_paths() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Deny,
            ..Config::default()
        };

        let ephemeral_paths = ["/tmp/test-project", "/dev/shm/ci", "/tmp/.cache/agent-work"];
        for path in &ephemeral_paths {
            let result = compute_ephemeral_storage_root_with_env(Path::new(path), &config, &no_env);
            assert!(
                result.is_none(),
                "deny mode must prevent reroute for {path}"
            );
        }
    }

    #[test]
    fn default_tick_strategy_config_is_predictive_with_tuned_cadence() {
        let config = Config::default();
        assert_eq!(
            config.tui_tick_strategy, "predictive",
            "default tick strategy must be predictive"
        );
        assert_eq!(
            config.tui_tick_divisor, 12,
            "fallback divisor must match the tuned inactive-screen cadence"
        );
        assert!(config.tui_tick_persist, "persistence defaults on");
        assert_eq!(config.tui_tick_min_observations, 20);
        assert!((config.tui_tick_decay_factor - 0.85).abs() < f64::EPSILON);
    }

    #[test]
    fn resolved_tick_strategy_label_maps_every_strategy_string() {
        let mut config = Config::default();
        assert_eq!(config.resolved_tick_strategy_label(), "Predictive");
        config.tui_tick_strategy = "uniform".to_string();
        assert_eq!(config.resolved_tick_strategy_label(), "Uniform");
        config.tui_tick_strategy = "adjacent".to_string();
        assert_eq!(config.resolved_tick_strategy_label(), "ActivePlusAdjacent");
        config.tui_tick_strategy = "active_only".to_string();
        assert_eq!(config.resolved_tick_strategy_label(), "ActiveOnly");
        // Unknown strings resolve to the conservative fallback rather than
        // failing: the TUI must always have a working strategy.
        config.tui_tick_strategy = "warp_speed".to_string();
        assert_eq!(config.resolved_tick_strategy_label(), "Predictive");
    }

    #[test]
    fn default_config_blocks_ephemeral_in_default_storage() {
        let config = Config::default();
        assert!(
            !config.allow_ephemeral_projects_in_default_storage,
            "default config must block ephemeral projects in default storage"
        );
    }

    #[test]
    fn allow_ephemeral_in_default_storage_switches_to_deny_mode() {
        let mut config = Config {
            allow_ephemeral_projects_in_default_storage: true,
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };
        // The env-reading path does this conversion, so simulate it:
        if config.allow_ephemeral_projects_in_default_storage
            && config.ephemeral_mode == crate::ephemeral::EphemeralMode::Auto
        {
            config.ephemeral_mode = crate::ephemeral::EphemeralMode::Deny;
        }
        let result = compute_ephemeral_storage_root_with_env(
            Path::new("/tmp/test-project"),
            &config,
            &no_env,
        );
        assert!(
            result.is_none(),
            "allow_ephemeral_projects_in_default_storage=true should prevent reroute"
        );
    }

    #[test]
    fn ephemeral_isolated_root_is_deterministic_across_calls() {
        let config = Config {
            storage_root: default_storage_root_path(),
            ephemeral_mode: crate::ephemeral::EphemeralMode::Auto,
            ..Config::default()
        };

        let path = Path::new("/tmp/deterministic-test");
        let root_a = compute_ephemeral_storage_root_with_env(path, &config, &no_env);
        let root_b = compute_ephemeral_storage_root_with_env(path, &config, &no_env);
        assert_eq!(
            root_a, root_b,
            "same ephemeral path must always produce the same isolated root"
        );
    }

    #[test]
    fn archive_maintenance_interval_exact_min_boundary_passes() {
        let _guard = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "60")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 60);
    }

    #[test]
    fn archive_maintenance_interval_exact_max_boundary_passes() {
        let _guard =
            TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "86400")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 86_400);
    }

    #[test]
    fn archive_maintenance_interval_non_numeric_falls_back_to_default() {
        let _guard = TestEnvOverrideGuard::set(&[("AM_ARCHIVE_MAINTENANCE_INTERVAL_SECS", "abc")]);
        let config = Config::from_env();
        assert_eq!(config.archive_maintenance_interval_secs, 1800);
    }

    /// br-kp1in.20: `LOG_LEVEL` is parsed once into a canonical tracing level.
    #[test]
    fn log_level_normalizes_python_spellings_and_rejects_unknown_values() {
        for (raw, expected) in [
            ("INFO", "info"),
            (" Debug ", "debug"),
            ("WARNING", "warn"),
            ("warn", "warn"),
            ("CRITICAL", "error"),
            ("off", "off"),
        ] {
            let _guard = TestEnvOverrideGuard::set(&[("LOG_LEVEL", raw)]);
            assert_eq!(Config::from_env().log_level, expected, "LOG_LEVEL={raw:?}");
        }
        let _guard = TestEnvOverrideGuard::set(&[("LOG_LEVEL", "loud")]);
        assert_eq!(
            Config::from_env().log_level,
            "info",
            "an unknown level keeps the default instead of producing an unusable filter"
        );
        assert!(log_level_silences_dependency_warnings("error"));
        assert!(log_level_silences_dependency_warnings("off"));
        assert!(!log_level_silences_dependency_warnings("warn"));
        assert!(!log_level_silences_dependency_warnings("debug"));
    }

    /// br-kp1in.20: auxiliary runtime knobs (`AM_GIT_FLOCK_TIMEOUT_SECS`,
    /// `AM_GIT_BINARY`, `AM_IDEMPOTENCY_RETENTION_SECS`, `STARTUP_READINESS_BIND_TIMEOUT_SECS`,
    /// `AM_TUI_THREAD_PAGE_SIZE`, `AM_TUI_FULL_REDRAW_MAX_SECS`) route through
    /// `env_value` / `infra_env_value` so `config.env` reaches them.
    #[test]
    fn user_config_env_reaches_flock_timeout_and_git_binary_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let xdg_config = tmp.path().join("xdg-config");
        let app_config_dir = xdg_config.join(XDG_APP_DIR);
        std::fs::create_dir_all(&home).expect("create home");
        std::fs::create_dir_all(&app_config_dir).expect("create app config dir");
        std::fs::write(
            app_config_dir.join("config.env"),
            "AM_GIT_FLOCK_TIMEOUT_SECS=77\n\
             AM_GIT_BINARY=/custom/git/from/user/config/env\n\
             AM_IDEMPOTENCY_RETENTION_SECS=3600\n\
             STARTUP_READINESS_BIND_TIMEOUT_SECS=45\n\
             AM_TUI_THREAD_PAGE_SIZE=150\n\
             AM_TUI_FULL_REDRAW_MAX_SECS=12.5\n",
        )
        .expect("write config.env");

        let home_str = home.to_string_lossy().into_owned();
        let xdg_str = xdg_config.to_string_lossy().into_owned();
        with_process_env_overrides_for_test(
            &[
                ("HOME", home_str.as_str()),
                ("XDG_CONFIG_HOME", xdg_str.as_str()),
            ],
            || {
                assert_eq!(crate::git_lock::flock_timeout_secs(), 77);
                assert_eq!(
                    infra_env_value("AM_GIT_BINARY").as_deref(),
                    Some("/custom/git/from/user/config/env")
                );
                assert_eq!(
                    env_value("AM_IDEMPOTENCY_RETENTION_SECS").as_deref(),
                    Some("3600")
                );
                assert_eq!(
                    env_value("STARTUP_READINESS_BIND_TIMEOUT_SECS").as_deref(),
                    Some("45")
                );
                assert_eq!(env_value("AM_TUI_THREAD_PAGE_SIZE").as_deref(), Some("150"));
                assert_eq!(
                    env_value("AM_TUI_FULL_REDRAW_MAX_SECS").as_deref(),
                    Some("12.5")
                );
            },
        );
    }
}
