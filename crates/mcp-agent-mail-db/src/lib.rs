//! Database layer for MCP Agent Mail
//!
//! This crate provides:
//! - SQLite database operations via `sqlmodel` on FrankenSQLite
//! - Connection pooling
//! - Schema migrations
//! - Search V3 retrieval integration (frankensearch lexical/semantic/hybrid)
//!
//! # Embedded access for an authenticated actor
//!
//! A host can supply its own [`DbPool`] and `asupersync::Cx` without starting
//! an MCP server. Use the proof-bearing operations when acting for an agent:
//!
//! - [`queries::authenticate_mailbox_actor`] validates the current identity.
//! - [`queries::create_message_with_recipients_with_actor_proof`] sends to
//!   explicit recipients in the same project, enforcing contact policy.
//! - [`queries::reply_message_with_actor_proof`] replies to a visible parent,
//!   preserving its thread and exact immediate-parent lineage.
//! - [`queries::fetch_inbox_with_actor_proof`] reads that agent's inbox.
//! - [`queries::list_thread_messages_with_actor_proof`] reads visible thread
//!   messages, applying visibility before the result limit.
//! - [`queries::mark_message_read_with_actor_proof`] records a read receipt,
//!   preserving the first read timestamp without acknowledging delivery.
//! - [`queries::acknowledge_message_with_actor_proof`] acknowledges delivery.
//! - [`queries::create_file_reservations_with_actor_proof`] and
//!   [`queries::release_reservations_with_actor_proof`] operate on its leases.
//!
//! Each operation rechecks the proof and active lifecycle in the transaction
//! that reads or changes the data, including before an idempotent replay.
//! An earlier successful authentication is never a cached authorization.
//! Inbox and thread reads remove blind-copy metadata for non-senders.
//!
//! Use [`queries::MessageSenderProof::Token`] for a registration credential.
//! Its `Session` variant is for an identity already authenticated by the host;
//! accepting arbitrary client-provided session fields would defeat that trust
//! boundary. Existing query entry points without a proof remain trusted host
//! primitives.
//!
//! ```no_run
//! use asupersync::{Cx, Outcome};
//! use mcp_agent_mail_db::{DbError, DbPool, queries};
//!
//! async fn read_agent_inbox(
//!     cx: &Cx,
//!     pool: &DbPool,
//!     project_id: i64,
//!     agent_id: i64,
//!     agent_name: &str,
//!     registration_token: &str,
//! ) -> Outcome<Vec<queries::InboxRow>, DbError> {
//!     let proof = queries::MessageSenderProof::Token(queries::AgentCredentialProof {
//!         project_id,
//!         agent_name,
//!         registration_token,
//!     });
//!     queries::fetch_inbox_with_actor_proof(
//!         cx, pool, project_id, agent_id, None, 50, true, proof,
//!     )
//!     .await
//! }
//! ```
//!
//! For keyed send, reply, acknowledgement and reservation requests, the host
//! supplies an [`IdempotencyClaim`] whose fingerprint covers the normalized
//! arguments. Use the canonical tool name (`send_message`, `reply_message`,
//! `acknowledge_message` or `file_reservation_paths`); the authenticated entry
//! point isolates its stored keys by actor and from ordinary tool requests.
//! A replay describes the original database result, not renewed authority to
//! publish an old lease.
//! When reconstruction has a readable source database, it preserves live
//! `mailbox/send_message`, `mailbox/reply_message`,
//! `mailbox/file_reservation_paths` and versioned `mailbox/acknowledge_message`
//! receipts. It proves actor ownership and incarnation while remapping actor-key
//! prefixes and result identities.
//! Opaque client suffixes and fingerprints are preserved, including empty
//! values already accepted by these database entry points. Send and reservation
//! fingerprints must use request identities that survive database row remapping.
//! Replies also prove the same immutable immediate parent and stored lineage;
//! the numeric parent ID supplied in the original request must stay unchanged.
//! Acknowledgements also prove the same immutable message and exact direct or
//! shared delivery receipt; their numeric request message ID must stay unchanged.
//! Earlier acknowledgement tuples contain only timestamps and cannot prove that
//! identity, so a live tuple refuses reconstruction instead of losing its retry
//! protection. Archive-only reconstruction cannot recover these retry receipts.
//!
//! These are database operations. Applications that promise archive-backed
//! durability must also integrate the `mcp-agent-mail-storage` publication and
//! recovery paths; a committed reservation row alone does not prove that the
//! pre-commit guard can see its archive artifact.
//!
//!
//! # Timestamp Convention
//!
//! All timestamps are stored as `i64` (microseconds since Unix epoch) internally.
//! This matches `sqlmodel`'s convention. Helper functions are provided to convert
//! to/from `chrono::NaiveDateTime` for API compatibility.

// Raised for the trait solver: proving Send/CoerceUnsized for the boxed async blocks in
// queries.rs overflows the default limit on newer rustc. Not a defect in the code.
#![recursion_limit = "512"]
// Health-verdict reuse needs the real Windows volume/file identity, never a
// length/timestamp substitute. This workspace already requires nightly Rust.
#![cfg_attr(windows, feature(windows_by_handle))]
#![forbid(unsafe_code)]
#![allow(
    clippy::result_large_err,
    clippy::match_same_arms,
    clippy::sliced_string_as_bytes,
    clippy::needless_pass_by_value,
    clippy::ref_option,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    clippy::manual_let_else,
    clippy::option_if_let_else,
    clippy::too_many_arguments,
    clippy::items_after_statements,
    clippy::bool_to_int_with_if,
    clippy::redundant_clone,
    clippy::doc_markdown,
    clippy::unused_async,
    clippy::uninlined_format_args,
    clippy::missing_const_for_fn
)]

pub mod ack_scan;
pub mod archive_anomaly;
pub mod atc_queries;
pub mod cache;
pub mod circuit_breaker;
/// Experimental request coalescing; not wired into production database reads.
pub mod coalesce;
pub mod error;
pub mod forensics;
pub mod id_floor;
pub mod idempotency;
pub mod integrity;
pub mod invariants;
pub mod mail_explorer;
pub mod mailbox_verdict;
pub mod message_context;
pub mod migrate;
pub mod models;
pub mod never_written_pages;
pub mod overview;
#[path = "pool_registry.rs"]
pub mod pool;
#[path = "pool.rs"]
mod pool_impl;
pub mod product_inbox;
pub mod project_mailbox;
pub mod queries;
pub mod query_assistance;
pub mod query_plan_diagnostics;
pub mod reconstruct;
mod reconstruct_delivery;
mod reconstruct_idempotency;
pub mod reconstruct_state;
pub mod recovery_breaker;
pub mod recovery_retention;
pub mod recovery_state;
pub mod retry;
pub mod s3fifo;
pub mod schema;
pub mod search_cache;
pub mod search_candidates;
pub mod search_canonical;
pub mod search_consistency;
pub mod search_diversity;
pub mod search_engine;
pub mod search_envelope;
pub mod search_error;
pub mod search_filter_compiler;
pub mod search_fusion;
pub mod search_index_layout;
pub mod search_planner;
pub mod search_recipes;
pub mod search_response;
pub mod search_rollout;
pub mod search_scope;
pub mod search_service;
pub mod search_updater;
#[cfg(feature = "tantivy-engine")]
pub mod search_v3;
pub mod sibling_suggestions;
pub mod snapshot;
pub mod sync;
#[cfg(feature = "tantivy-engine")]
pub mod tantivy_schema;
mod turn_queue;
pub mod wal_classify;
pub mod write_barrier;

#[cfg(not(feature = "tantivy-engine"))]
pub mod search_v3 {
    use std::path::Path;
    use std::sync::Arc;

    use crate::search_planner::{SearchQuery as PlannerQuery, SearchResult as PlannerResult};

    /// No-op lexical bridge used when the Tantivy engine feature is disabled.
    #[derive(Debug, Default)]
    pub struct TantivyBridge;

    impl TantivyBridge {
        /// Return no lexical results when the Tantivy engine is unavailable.
        #[must_use]
        pub fn search(&self, _query: &PlannerQuery) -> Vec<PlannerResult> {
            Vec::new()
        }

        /// Feature-disabled builds do not maintain a Tantivy index directory.
        #[must_use]
        pub fn index_dir(&self) -> &Path {
            Path::new("")
        }
    }

    /// Message projection normally written into the lexical index.
    #[derive(Debug, Clone)]
    pub struct IndexableMessage {
        pub id: i64,
        pub project_id: i64,
        pub project_slug: String,
        pub sender_name: String,
        pub subject: String,
        pub body_md: String,
        pub thread_id: Option<String>,
        pub importance: String,
        pub created_ts: i64,
    }

    /// Tantivy is disabled, so bridge initialization is a deterministic no-op.
    pub fn init_bridge(_index_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Tantivy is disabled, so bridge switching is a deterministic no-op.
    pub fn init_or_switch_bridge(_index_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Tantivy is disabled, so no bridge is ever active.
    #[must_use]
    pub fn is_bridge_initialized_for(_index_dir: &Path) -> bool {
        false
    }

    /// Tantivy is disabled, so no bridge is available.
    #[must_use]
    pub fn get_bridge() -> Option<Arc<TantivyBridge>> {
        None
    }

    #[cfg(test)]
    pub(crate) fn reset_bridge_for_tests() {}

    pub(crate) fn resolve_search_sqlite_path_from_database_url(db_url: &str) -> Option<String> {
        let database_url = if Path::new(db_url).is_absolute() {
            std::borrow::Cow::Owned(format!("sqlite:///{db_url}"))
        } else {
            std::borrow::Cow::Borrowed(db_url)
        };
        crate::pool::resolve_mailbox_sqlite_path(&database_url)
            .ok()
            .map(|resolved| resolved.canonical_path)
    }

    /// Tantivy is disabled, so lexical backfill is a deterministic no-op.
    pub fn backfill_from_db(_db_url: &str) -> Result<(usize, usize), String> {
        Ok((0, 0))
    }

    /// Tantivy is disabled, so lexical backfill is a deterministic no-op.
    pub fn backfill_from_db_as(
        _db_url: &str,
        _identity_path: Option<&str>,
    ) -> Result<(usize, usize), String> {
        Ok((0, 0))
    }

    /// Tantivy is disabled, so no other process can hold an index writer
    /// this one contends for (br-kp1in.18).
    #[must_use]
    pub fn is_writer_held_elsewhere(_error: &str) -> bool {
        false
    }
}

// Semantic/hybrid search modules (feature-gated)
#[cfg(feature = "hybrid")]
pub mod search_auto_init;
#[cfg(feature = "hybrid")]
pub mod search_embedder;
#[cfg(feature = "hybrid")]
pub mod search_embedding_jobs;
#[cfg(feature = "hybrid")]
pub mod search_fs_bridge;
#[cfg(feature = "hybrid")]
pub mod search_metrics;
#[cfg(feature = "hybrid")]
pub mod search_model2vec;
#[cfg(feature = "hybrid")]
pub mod search_two_tier;
#[cfg(feature = "hybrid")]
pub mod search_vector_index;
pub mod timestamps;
pub mod tracking;
pub mod unacked_inbox;

pub use atc_queries::{
    CompactSummary, ExperienceStream, ExpiredExperienceCandidate, OpenExperienceFilter,
    OpenExperienceSummary, RollupEntry, SequenceRange,
};
pub use cache::{
    CacheDiagnosticsSnapshot, CacheEntryCounts, CacheFootprintEstimate, CacheMetrics,
    CacheMetricsSnapshot, cache_diagnostics_snapshot, cache_metrics, read_cache,
};
pub use circuit_breaker::{
    CorruptionBreakerSnapshot, CorruptionCircuitBreaker, corruption_circuit_breaker,
    reset_corruption_circuit_breaker,
};
/// Experimental utilities; production database reads do not use these types.
pub use coalesce::{CoalesceMap, CoalesceMetrics, CoalesceOutcome};
pub use error::{
    DB_FAILURE_ENVELOPE_SCHEMA_VERSION, DbError, DbErrorClass, DbErrorClassification,
    DbErrorSeverity, DbFailureEnvelope, DbFailureFdPressure, DbFailureLockOwner,
    DbFailureRetryReport, DbResult, classify_db_error_message, fd_eviction_freed,
    is_corruption_error, is_fd_exhaustion_error, is_lock_error, is_mailbox_ownership_contention,
    is_pool_exhausted_error,
};
pub use forensics::{
    ForensicFileLock, ForensicPreSnapshot, ForensicProcessHolder, MailboxForensicCapture,
    capture_mailbox_forensic_bundle, capture_pre_recovery_snapshot,
};
pub use idempotency::{
    DEFAULT_IDEMPOTENCY_RETENTION_SECS, IDEMPOTENCY_RETENTION_ENV, IdempotencyClaim,
    IdempotencyConflict, IdempotentOutcome, idempotency_retention_secs,
};
pub use integrity::{
    CheckKind, IntegrityCheckOutcome, IntegrityCheckResult, IntegrityMetrics,
    MailboxIntegrityStatus, MailboxIntegrityVerdict, attempt_vacuum_recovery, full_check,
    incremental_check, inspect_mailbox_integrity, integrity_details_are_suspect, integrity_metrics,
    is_full_check_due, quick_check,
};
pub use invariants::{
    SCHEMA_INVARIANT_REPLAY_COMMAND, SCHEMA_INVARIANT_SCOPES, SchemaInvariantFinding,
    SchemaInvariantKind, SchemaInvariantReport, check_schema_invariants,
    check_schema_invariants_conn,
};
pub use mailbox_verdict::{
    DURABILITY_TRANSITIONS, DurabilityState, DurabilityTransition, MailboxArchiveDriftState,
    MailboxArchiveDriftVerdict, MailboxHealthVerdict, MailboxSqlitePathVerdict, MailboxState,
    ProbeResult, ProbeSeverity, VerdictOptions, compute_mailbox_verdict,
    inspect_mailbox_archive_drift, validate_durability_transition,
    verdict_prefers_archive_snapshot_reads,
    verdict_prefers_archive_snapshot_reads_for_primary_read_surface,
};
pub use migrate::{
    ColumnConversionResult, MigrationError, MigrationSummary, TIMESTAMP_COLUMNS, TimestampFormat,
    convert_all_timestamps, convert_column, copy_python_database_to_rust, detect_column_format,
    detect_timestamp_format, find_python_database, text_to_micros,
};
pub use models::*;
pub use pool::{
    BacklogPressure,
    CANARY_AGENT_PREFIX,
    CANARY_PREFIX,
    CANARY_PROJECT_SLUG,
    CANARY_STORAGE_DIR_PREFIX,
    // Canary namespace, metrics, and alert-isolation policy (br-97gc6.5.2.6.5.4)
    CanaryAlertPolicy,
    CanaryAlertTier,
    DbPool,
    DbPoolConfig,
    DeferralOutcome,
    DeferredWriteQueue,
    DeferredWriteQueueStatus,
    GuardedReadOnlyConn,
    GuardedReadOnlyEngine,
    MailboxDbInventory,
    MailboxRecoveryLockState,
    MailboxSidecarState,
    MutatingSurface,
    OverloadPolicy,
    ReadOnlyIntentGuard,
    RecoveryAction,
    RecoveryAdmissionStatus,
    RecoveryApproval,
    ReplayCompensationLog,
    ReplayCompensationRecord,
    ReplayResult,
    ResolvedMailboxSqlitePath,
    WriteRouteDisposition,
    auto_pool_size,
    canary_agent_name,
    canary_mailbox_created,
    canary_mailbox_destroyed,
    canary_storage_root,
    classify_canary_outcome,
    create_pool,
    create_pool_without_startup_init,
    create_query_only_pool,
    deferred_write_queue,
    ensure_sqlite_file_healthy,
    ensure_sqlite_file_healthy_with_archive,
    evaluate_write_route,
    get_cached_pool,
    get_or_create_live_query_only_pool,
    get_or_create_pool,
    inspect_mailbox_db_inventory,
    inspect_mailbox_recovery_lock,
    inspect_mailbox_sidecar_state,
    is_canary_identifier,
    is_canary_path,
    is_corruption_error_message,
    is_sqlite_recovery_error_message,
    is_sqlite_snapshot_conflict_error_message,
    open_sqlite_file_with_recovery,
    promote_recovery_candidate,
    reconstruct_sqlite_file_with_archive_salvage,
    record_canary_probe,
    recovery_admission,
    resolve_mailbox_sqlite_path,
    sqlite_primary_read_path_is_healthy,
    sqlite_recovery_candidate_is_standalone,
    sqlite_recovery_candidate_passes_full_integrity_check,
};
pub use queries::{LeaseOutcome, MvccRetryMetrics, RollupSnapshot, mvcc_retry_metrics};
pub use reconstruct::{
    ArchiveDeltaApplyOutcome, ArchiveDeltaApplyStats, ArchiveDriftReport, ArchiveDriftReportSchema,
    ArchiveMessageInventory, MailboxProjectIdentity, ProjectIdentityMismatch, ReconstructStats,
    SalvageSourceVerdict, apply_archive_ahead_delta, archive_delta_apply_max_messages,
    archive_missing_project_identities, classify_salvage_source, collect_db_message_ids,
    collect_db_project_identities, compute_archive_drift_report,
    mailbox_project_identity_matches_db, neutralize_private_salvage_artifact,
    reconstruct_from_archive, reconstruct_from_archive_with_live_salvage,
    reconstruct_from_archive_with_private_salvage, scan_archive_message_ids,
    scan_archive_message_inventory,
};
pub use retry::{
    CIRCUIT_BREAKER, CIRCUIT_DB, CIRCUIT_GIT, CIRCUIT_LLM, CIRCUIT_SIGNAL, CircuitBreaker,
    CircuitState, DbHealthStatus, RetryConfig, Subsystem, SubsystemCircuitStatus, circuit_for,
    db_health_status, retry_sync,
};
pub use timestamps::{
    ClockSkewMetrics, clock_skew_metrics, clock_skew_reset, iso_to_micros, micros_to_iso,
    micros_to_naive, naive_to_micros, now_micros, now_micros_raw,
};
pub use tracking::{
    ActiveTrackerGuard, QueryTracker, QueryTrackerSnapshot, SlowQueryEntry, TableId,
    active_tracker, elapsed_us, query_timer, record_query, set_active_tracker,
};

/// Global query tracker instance.
///
/// Disabled by default (zero overhead). Call `QUERY_TRACKER.enable(threshold_ms)`
/// at startup when `config.instrumentation_enabled` is true.
pub static QUERY_TRACKER: std::sync::LazyLock<QueryTracker> =
    std::sync::LazyLock::new(QueryTracker::new);

// Re-export search types for consumers
pub use query_assistance::{QueryAssistance, parse_query_assistance};
pub use sqlmodel;
pub use sqlmodel_core;
pub use sqlmodel_frankensqlite;
pub use sqlmodel_sqlite;

/// The connection type used by this crate's pool and queries.
///
/// Runtime mailbox traffic uses SQLModel's FrankenSQLite driver. Recovery and
/// verification paths that must inspect canonical SQLite metadata use the
/// distinct `CanonicalDbConn` alias below.
pub type DbConn = sqlmodel_frankensqlite::FrankenConnection;

/// The connection type used by canonical verification and recovery flows.
///
/// Kept as a distinct alias at call sites that are specifically doing
/// verification/recovery work.
pub type CanonicalDbConn = sqlmodel_sqlite::SqliteConnection;

pub fn close_db_conn(conn: DbConn, context: &'static str) {
    if let Err(error) = conn.close_sync() {
        tracing::warn!(
            context,
            error = %error,
            "failed to close FrankenSQLite connection explicitly"
        );
    }
}

pub struct DbConnGuard {
    conn: Option<DbConn>,
    context: &'static str,
}

impl DbConnGuard {
    #[must_use]
    pub const fn new(conn: DbConn, context: &'static str) -> Self {
        Self {
            conn: Some(conn),
            context,
        }
    }

    #[must_use]
    pub fn into_inner(mut self) -> DbConn {
        self.conn.take().expect("DbConnGuard already released")
    }
}

impl std::ops::Deref for DbConnGuard {
    type Target = DbConn;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("DbConnGuard already released")
    }
}

impl std::ops::DerefMut for DbConnGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("DbConnGuard already released")
    }
}

impl Drop for DbConnGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            close_db_conn(conn, self.context);
        }
    }
}

#[must_use]
pub const fn guard_db_conn(conn: DbConn, context: &'static str) -> DbConnGuard {
    DbConnGuard::new(conn, context)
}

#[cfg(test)]
mod tests {
    #[test]
    fn normal_mailbox_connection_aliases_use_frankensqlite_runtime() {
        let runtime_type = std::any::type_name::<super::DbConn>();
        assert!(
            runtime_type.contains("sqlmodel_frankensqlite"),
            "DbConn must route normal mailbox traffic through sqlmodel_frankensqlite, got {runtime_type}"
        );
        assert!(
            runtime_type.contains("FrankenConnection"),
            "DbConn must be the SQLModel FrankenSQLite connection, got {runtime_type}"
        );

        let canonical_type = std::any::type_name::<super::CanonicalDbConn>();
        assert!(
            canonical_type.contains("sqlmodel_sqlite"),
            "CanonicalDbConn must stay on canonical sqlmodel_sqlite, got {canonical_type}"
        );
        assert!(
            !canonical_type.contains("frankensqlite") && !canonical_type.contains("fsqlite"),
            "CanonicalDbConn must not route verification/recovery through FrankenSQLite: {canonical_type}"
        );
    }
}
