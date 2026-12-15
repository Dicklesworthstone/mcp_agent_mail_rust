//! Embedded, authenticated mailbox operations over an injected live store.
//!
//! The host creates the [`Config`], [`DbPool`] and caller [`Cx`], registers
//! identities through its trusted setup path, and opens one [`Mailbox`] per
//! caller. Every operation revalidates that caller against the live database;
//! opening a handle does not freeze credentials or lifecycle authorization.
//! A session proof is appropriate only for a session authenticated by the host.
//!
//! This boundary supports same-project, explicit-recipient plain-text sends,
//! exact-parent replies, private inbox/thread reads, read receipts,
//! acknowledgement and file reservations. It does not auto-register identities
//! or resolve cross-project names. Replies name their immediate parent;
//! ordinary thread labels associate messages without inventing reply lineage.
//! No MCP server or async runtime is constructed. Existing archive writers may
//! lazily start their shared Git commit workers; filesystem/Git operations are
//! synchronous and cancellation is cooperative, not a hard I/O deadline.
//!
//! SQLite and Git cannot commit atomically. A [`Published`] result retains the
//! committed DB receipt even if archive publication is deferred. Hosts must
//! inspect that status, retain idempotency keys for retries, and drive bounded
//! [`Mailbox::repair`] passes during normal operation and after restart.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::idempotency::{IdempotencyClaim, IdempotentOutcome};
use mcp_agent_mail_db::queries::{self, InboxRow, MessageSenderProof, ThreadMessageRow};
use mcp_agent_mail_db::recovery_state::{
    PendingStateCursor, PendingStateReport, try_reconcile_pending_state_for_pool,
};
use mcp_agent_mail_db::{AgentRow, DbError, DbPool, FileReservationRow, MessageRow, ProjectRow};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::StorageError;
use crate::recovery::active_reservations::{
    ActiveReservationCursor, ActiveReservationReport, reconcile_active_reservations,
    reconcile_mailbox_reservation,
};
use crate::recovery::agent_reconcile::{
    AgentReconcileCursor, AgentReconcileReport, reconcile_agent_batch,
};
use crate::recovery::message_reconcile::database::{
    ReconcileCursor, ReconcileReport, ensure_mailbox_pool_writable,
    publish_mailbox_project_metadata, reconcile_mailbox_message, reconcile_message_batch,
    validate_pool_binding,
};
use crate::recovery::reservation_reconcile::{
    ReservationReconcileCursor, ReservationReconcileReport, reconcile_released_reservation,
    reconcile_reservation_releases,
};

macro_rules! mailbox_try {
    ($value:expr) => {
        match $value {
            Outcome::Ok(value) => value,
            Outcome::Err(error) => return Outcome::Err(error.into()),
            Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
            Outcome::Panicked(payload) => return Outcome::Panicked(payload),
        }
    };
}

macro_rules! mailbox_result {
    ($value:expr) => {
        match $value {
            Ok(value) => value,
            Err(error) => return Outcome::Err(error.into()),
        }
    };
}

/// Database, input or source failures. Message/reservation archive failures are
/// carried in [`Published::archive`] so callers retain the committed receipt.
/// Read and acknowledgement engines can report a recovery-sidecar error after
/// DB commit; retry the same message and retain any acknowledgement key.
#[derive(Debug, Error)]
pub enum MailboxError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("invalid {field}: {message}")]
    InvalidInput {
        field: &'static str,
        message: String,
    },
    #[error("mailbox source unavailable: {0}")]
    Source(String),
}

fn invalid(field: &'static str, message: impl Into<String>) -> MailboxError {
    MailboxError::InvalidInput {
        field,
        message: message.into(),
    }
}

/// Archive durability of the accompanying committed database result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchivePublication {
    /// Required message/reservation files passed the native publication checks
    /// and Git HEAD verification. Profile commits use the existing coalescer.
    Published,
    /// The DB result is committed, but full archive/guard coverage is unproven.
    /// In particular, this must not be presented as a successful durable grant.
    Deferred { reason: String },
    /// No publication was necessary (conflict, empty release, or expired replay).
    NotRequired,
}

/// A DB receipt together with the separately observable archive outcome.
#[derive(Debug)]
pub struct Published<T> {
    pub value: T,
    pub archive: ArchivePublication,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecipientKind {
    To,
    Cc,
    Bcc,
}

impl RecipientKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::To => "to",
            Self::Cc => "cc",
            Self::Bcc => "bcc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recipient {
    pub agent_id: i64,
    pub kind: RecipientKind,
}

/// Markdown is stored verbatim; attachment processing is deliberately absent.
/// For replies, omit `thread_id` to inherit the parent's thread, or supply the
/// same thread explicitly. Subject, recipients, topic, importance and ACK intent
/// remain explicit; they are not copied from another message.
#[derive(Debug)]
pub struct SendRequest<'a> {
    pub subject: &'a str,
    pub body_md: &'a str,
    pub recipients: &'a [Recipient],
    pub thread_id: Option<&'a str>,
    pub topic: Option<&'a str>,
    pub importance: &'a str,
    pub ack_required: bool,
    pub idempotency_key: Option<&'a str>,
}

#[derive(Debug)]
pub struct ReservationRequest<'a> {
    pub paths: &'a [&'a str],
    pub ttl_seconds: i64,
    pub exclusive: bool,
    pub reason: &'a str,
    pub idempotency_key: Option<&'a str>,
}

/// Host-owned scheduling hints, never authority to republish captured rows.
#[derive(Debug, Default)]
pub struct MailboxRecoveryCursor {
    pub agents: AgentReconcileCursor,
    pub messages: ReconcileCursor,
    pub active_reservations: ActiveReservationCursor,
    pub released_reservations: ReservationReconcileCursor,
    pub recovery_state: PendingStateCursor,
    recovery_state_source_identity: String,
}

impl MailboxRecoveryCursor {
    /// Use the host's startup time (UTC microseconds) to prioritize mail left
    /// unarchived by an earlier process. Each engine retains its own work bounds.
    #[must_use]
    pub fn settled_before(started_at: i64) -> Self {
        Self {
            messages: ReconcileCursor::settled_before(started_at),
            ..Self::default()
        }
    }
}

/// Independent pass results allow one unavailable archive lane to leave the
/// other repair lanes usable. Success is not a certificate of an empty backlog.
#[derive(Debug)]
pub struct MailboxRecoveryReport {
    pub agents: Result<AgentReconcileReport, String>,
    pub messages: Result<ReconcileReport, String>,
    pub active_reservations: Result<ActiveReservationReport, String>,
    pub released_reservations: Result<ReservationReconcileReport, String>,
    /// Outbox snapshots whose recovery publication was confirmed and retired
    /// in this pass. Git publication uses the shared coalescer separately.
    pub recovery_state: Result<PendingStateReport, String>,
}

/// A borrowed live mailbox binding. Intentionally does not implement `Debug`:
/// the caller proof may contain a registration token.
pub struct Mailbox<'a> {
    config: &'a Config,
    pool: &'a DbPool,
    project_id: i64,
    agent_id: i64,
    proof: MessageSenderProof<'a>,
}

impl<'a> Mailbox<'a> {
    /// Bind an already registered, active caller to a writable file-backed
    /// pool and its configured archive root. No global config is consulted.
    pub async fn open(
        cx: &Cx,
        config: &'a Config,
        pool: &'a DbPool,
        project_id: i64,
        agent_id: i64,
        proof: MessageSenderProof<'a>,
    ) -> Outcome<Self, MailboxError> {
        let mailbox = Self {
            config,
            pool,
            project_id,
            agent_id,
            proof,
        };
        mailbox_try!(mailbox.prepare(cx).await);
        mailbox_try!(
            queries::authenticate_mailbox_actor(cx, pool, project_id, agent_id, proof).await
        );
        Outcome::Ok(mailbox)
    }

    // Cold pool initialization can acquire recovery promotion. Always finish
    // it before taking the outer writer lease; keep no connection across a
    // later query, including when the caller injects a one-connection pool.
    async fn prepare(&self, cx: &Cx) -> Outcome<(), MailboxError> {
        let conn = mailbox_try!(
            self.pool
                .acquire(cx)
                .await
                .map_err(|error| DbError::Pool(error.to_string()))
        );
        drop(conn);
        mailbox_result!(
            validate_pool_binding(self.pool, self.config).map_err(MailboxError::Source)
        );
        mailbox_result!(ensure_mailbox_pool_writable(cx, self.pool).map_err(MailboxError::Source));
        Outcome::Ok(())
    }

    async fn admit(
        &self,
        cx: &Cx,
    ) -> Outcome<mcp_agent_mail_db::write_barrier::WriteActivityGuard, MailboxError> {
        mailbox_try!(self.prepare(cx).await);
        let guard = mailbox_result!(
            mcp_agent_mail_db::write_barrier::try_begin_write_activity().ok_or_else(|| {
                MailboxError::Source(
                    "recovery promotion temporarily prevents mailbox activity".into(),
                )
            })
        );
        mailbox_result!(
            validate_pool_binding(self.pool, self.config).map_err(MailboxError::Source)
        );
        mailbox_try!(
            queries::authenticate_mailbox_actor(
                cx,
                self.pool,
                self.project_id,
                self.agent_id,
                self.proof,
            )
            .await
        );
        Outcome::Ok(guard)
    }

    /// Send to named agents in the same project. The transaction rechecks
    /// credentials, active lifecycle, contact policy and idempotency together.
    pub async fn send(
        &self,
        cx: &Cx,
        request: &SendRequest<'_>,
    ) -> Outcome<Published<IdempotentOutcome<MessageRow>>, MailboxError> {
        self.send_inner(cx, request, None).await
    }

    /// Reply to an exact visible parent in this project. Thread inheritance,
    /// parent visibility and live caller authority are checked together in the
    /// write transaction. Retry keys are isolated from ordinary sends.
    pub async fn reply(
        &self,
        cx: &Cx,
        parent_id: i64,
        request: &SendRequest<'_>,
    ) -> Outcome<Published<IdempotentOutcome<MessageRow>>, MailboxError> {
        if parent_id <= 0 {
            return Outcome::Err(invalid("parent_id", "expected a positive message ID"));
        }
        self.send_inner(cx, request, Some(parent_id)).await
    }

    #[allow(clippy::too_many_lines)]
    async fn send_inner(
        &self,
        cx: &Cx,
        request: &SendRequest<'_>,
        reply_to: Option<i64>,
    ) -> Outcome<Published<IdempotentOutcome<MessageRow>>, MailboxError> {
        mailbox_result!(validate_send(self.config, request));
        let _activity = mailbox_try!(self.admit(cx).await);
        let project =
            mailbox_try!(queries::get_project_by_id(cx, self.pool, self.project_id).await);
        let actor =
            mailbox_try!(queries::get_agent_by_id_fresh(cx, self.pool, self.agent_id).await);
        let mut seen = BTreeSet::new();
        let mut named = Vec::with_capacity(request.recipients.len());
        let mut recipients = Vec::with_capacity(request.recipients.len());
        for recipient in request.recipients {
            if recipient.agent_id <= 0 || !seen.insert(recipient.agent_id) {
                return Outcome::Err(invalid(
                    "recipients",
                    "each positive agent ID must appear exactly once",
                ));
            }
            let agent = mailbox_try!(
                queries::get_agent_by_id_fresh(cx, self.pool, recipient.agent_id).await
            );
            if agent.project_id != self.project_id {
                return Outcome::Err(invalid(
                    "recipients",
                    "cross-project delivery is outside this mailbox",
                ));
            }
            named.push((agent.name, recipient.kind.as_str()));
            recipients.push((recipient.agent_id, recipient.kind.as_str()));
        }
        named.sort_unstable();
        if reply_to.is_none()
            && let Some(thread) = request.thread_id
            && thread.bytes().all(|byte| byte.is_ascii_digit())
        {
            let visible = mailbox_try!(self.thread(cx, thread, 1).await);
            if !visible
                .iter()
                .any(|row| row.thread_id.as_deref() == Some(thread))
            {
                return Outcome::Err(invalid(
                    "thread_id",
                    "numeric threads must already exist and be visible to the caller",
                ));
            }
        }
        let topic = request.topic.map(str::trim);
        let mut request_identity = json!({
            "version": 1, "project": project.human_key, "sender": actor.name,
            "subject": request.subject, "body_md": request.body_md,
            "recipients": named, "thread_id": request.thread_id, "topic": topic,
            "importance": request.importance, "ack_required": request.ack_required,
        });
        // Preserve the existing send fingerprint exactly. A reply additionally
        // binds its numeric immediate parent; salvage must prove that identity
        // unchanged before preserving its opaque retry fingerprint.
        if let Some(parent_id) = reply_to {
            request_identity["reply_to"] = json!(parent_id);
        }
        let fingerprint = fingerprint(&request_identity);
        let tool = if reply_to.is_some() {
            "reply_message"
        } else {
            "send_message"
        };
        let idempotency = claim(self.project_id, tool, request.idempotency_key, &fingerprint);
        let value = mailbox_try!(if let Some(parent_id) = reply_to {
            queries::reply_message_with_actor_proof(
                cx,
                self.pool,
                self.project_id,
                self.agent_id,
                parent_id,
                request.subject,
                request.body_md,
                request.thread_id,
                topic,
                request.importance,
                request.ack_required,
                &recipients,
                self.proof,
                idempotency,
            )
            .await
        } else {
            queries::create_message_with_recipients_with_actor_proof(
                cx,
                self.pool,
                self.project_id,
                self.agent_id,
                request.subject,
                request.body_md,
                request.thread_id,
                topic,
                request.importance,
                request.ack_required,
                &recipients,
                self.proof,
                idempotency,
            )
            .await
        });
        let archive = match &value {
            IdempotentOutcome::Conflict(_) => ArchivePublication::NotRequired,
            IdempotentOutcome::Fresh(row) | IdempotentOutcome::Replayed(row) => {
                let mut ids = seen.into_iter().collect::<Vec<_>>();
                ids.push(self.agent_id);
                match self.publish_profiles(cx, &project, &ids).await {
                    Ok(()) => publication(
                        row.id
                            .ok_or_else(|| "committed message has no identity".to_string())
                            .and_then(|id| {
                                reconcile_mailbox_message(
                                    cx,
                                    self.pool,
                                    self.config,
                                    id,
                                    &project.slug,
                                    &actor.name,
                                )
                            })
                            .map(|_| ()),
                    ),
                    Err(reason) => ArchivePublication::Deferred { reason },
                }
            }
        };
        Outcome::Ok(Published { value, archive })
    }

    /// A non-consuming private inbox read. It does not change read or ACK state.
    pub async fn inbox(
        &self,
        cx: &Cx,
        since_ts: Option<i64>,
        limit: usize,
        include_bodies: bool,
    ) -> Outcome<Vec<InboxRow>, MailboxError> {
        mailbox_try!(self.prepare(cx).await);
        queries::fetch_inbox_with_actor_proof(
            cx,
            self.pool,
            self.project_id,
            self.agent_id,
            since_ts,
            limit,
            include_bodies,
            self.proof,
        )
        .await
        .map_err(MailboxError::from)
    }

    /// Read only this caller's visible messages, with BCC metadata redacted.
    pub async fn thread(
        &self,
        cx: &Cx,
        thread_id: &str,
        limit: usize,
    ) -> Outcome<Vec<ThreadMessageRow>, MailboxError> {
        mailbox_try!(self.prepare(cx).await);
        queries::list_thread_messages_with_actor_proof(
            cx,
            self.pool,
            self.project_id,
            self.agent_id,
            thread_id,
            limit,
            self.proof,
        )
        .await
        .map_err(MailboxError::from)
    }

    /// Mark this caller's delivery read without acknowledging it. Repeating
    /// the operation preserves the original timestamp and retries recovery
    /// publication; no idempotency key is necessary. A sidecar error can follow
    /// DB commit, so retry the same message after a publication failure.
    pub async fn mark_read(&self, cx: &Cx, message_id: i64) -> Outcome<i64, MailboxError> {
        let _activity = mailbox_try!(self.admit(cx).await);
        queries::mark_message_read_with_actor_proof(
            cx,
            self.pool,
            self.agent_id,
            message_id,
            self.proof,
        )
        .await
        .map_err(MailboxError::from)
    }

    /// Acknowledge this caller's delivery through the normal atomic receipt
    /// engine. Its recovery sidecar is published by that engine; a sidecar
    /// failure can follow DB commit, so retain the same key when retrying.
    pub async fn acknowledge(
        &self,
        cx: &Cx,
        message_id: i64,
        idempotency_key: Option<&str>,
    ) -> Outcome<IdempotentOutcome<(i64, i64)>, MailboxError> {
        mailbox_result!(validate_key(idempotency_key));
        let _activity = mailbox_try!(self.admit(cx).await);
        let fingerprint = fingerprint(&json!({"version": 1, "message_id": message_id}));
        queries::acknowledge_message_with_actor_proof(
            cx,
            self.pool,
            self.agent_id,
            message_id,
            self.proof,
            claim(
                self.project_id,
                "acknowledge_message",
                idempotency_key,
                &fingerprint,
            ),
        )
        .await
        .map_err(MailboxError::from)
    }

    /// Acquire/renew leases with the normal atomic overlap checks. A deferred
    /// archive status is a partial grant: the DB lease exists, but guard-visible
    /// durability must be repaired before a host reports a durable grant.
    pub async fn reserve(
        &self,
        cx: &Cx,
        request: &ReservationRequest<'_>,
    ) -> Outcome<Published<IdempotentOutcome<Vec<FileReservationRow>>>, MailboxError> {
        mailbox_result!(validate_key(request.idempotency_key));
        let paths = mailbox_result!(normalize_paths(request.paths));
        if paths.is_empty() || request.ttl_seconds <= 0 || request.ttl_seconds > 86_400 {
            return Outcome::Err(invalid(
                "reservation",
                "supply at least one path and a TTL of 1..=86400 seconds",
            ));
        }
        let _activity = mailbox_try!(self.admit(cx).await);
        let project =
            mailbox_try!(queries::get_project_by_id(cx, self.pool, self.project_id).await);
        let actor =
            mailbox_try!(queries::get_agent_by_id_fresh(cx, self.pool, self.agent_id).await);
        let generation = mailbox_try!(self.generation(cx).await);
        let fingerprint = fingerprint(&json!({
            "version": 1, "project": project.human_key, "agent": actor.name,
            "paths": paths, "ttl_seconds": request.ttl_seconds,
            "exclusive": request.exclusive, "reason": request.reason,
        }));
        let value = mailbox_try!(
            queries::create_file_reservations_with_actor_proof(
                cx,
                self.pool,
                self.project_id,
                self.agent_id,
                &paths,
                request.ttl_seconds,
                request.exclusive,
                request.reason,
                self.proof,
                claim(
                    self.project_id,
                    "file_reservation_paths",
                    request.idempotency_key,
                    &fingerprint
                ),
            )
            .await
        );
        let archive = match &value {
            IdempotentOutcome::Conflict(_) => ArchivePublication::NotRequired,
            IdempotentOutcome::Fresh(rows) | IdempotentOutcome::Replayed(rows) => {
                match self.publish_profiles(cx, &project, &[self.agent_id]).await {
                    Err(reason) => ArchivePublication::Deferred { reason },
                    Ok(()) => self.publish_reservations(cx, rows, &generation),
                }
            }
        };
        Outcome::Ok(Published { value, archive })
    }

    /// Release only this caller's leases. Omit both filters to release all;
    /// present empty filters are rejected to avoid an accidental broad release.
    pub async fn release(
        &self,
        cx: &Cx,
        paths: Option<&[&str]>,
        ids: Option<&[i64]>,
    ) -> Outcome<Published<Vec<FileReservationRow>>, MailboxError> {
        let paths = mailbox_result!(paths.map(normalize_paths).transpose());
        if paths.as_ref().is_some_and(Vec::is_empty)
            || ids.is_some_and(|ids| {
                ids.is_empty() || ids.len() > 256 || ids.iter().any(|id| *id <= 0)
            })
        {
            return Outcome::Err(invalid(
                "release filters",
                "present filters must contain 1..=256 valid entries",
            ));
        }
        let _activity = mailbox_try!(self.admit(cx).await);
        let generation = mailbox_try!(self.generation(cx).await);
        let value = mailbox_try!(
            queries::release_reservations_with_actor_proof(
                cx,
                self.pool,
                self.project_id,
                self.agent_id,
                paths.as_deref(),
                ids,
                self.proof,
            )
            .await
        );
        let mut archive = if value.is_empty() {
            ArchivePublication::NotRequired
        } else {
            ArchivePublication::Published
        };
        for row in &value {
            if let Err(reason) =
                reconcile_released_reservation(cx, self.pool, self.config, row, &generation)
            {
                archive = ArchivePublication::Deferred { reason };
                break;
            }
        }
        Outcome::Ok(Published { value, archive })
    }

    /// Run one finite pass of each existing recovery engine using current live
    /// source authority. The pool owner may share these cursors across handles;
    /// scans cover that injected store, not just the caller's deliveries.
    pub async fn repair(
        &self,
        cx: &Cx,
        cursor: &mut MailboxRecoveryCursor,
        stop: &AtomicBool,
    ) -> Outcome<MailboxRecoveryReport, MailboxError> {
        let _activity = mailbox_try!(self.admit(cx).await);
        Outcome::Ok(MailboxRecoveryReport {
            agents: reconcile_agent_batch(cx, self.pool, self.config, &mut cursor.agents, stop),
            messages: reconcile_message_batch(
                cx,
                self.pool,
                self.config,
                &mut cursor.messages,
                stop,
            ),
            active_reservations: reconcile_active_reservations(
                cx,
                self.pool,
                self.config,
                &mut cursor.active_reservations,
                stop,
            ),
            released_reservations: reconcile_reservation_releases(
                cx,
                self.pool,
                self.config,
                &mut cursor.released_reservations,
                stop,
            ),
            recovery_state: self.repair_recovery_state(cx, cursor, stop).await,
        })
    }

    async fn repair_recovery_state(
        &self,
        cx: &Cx,
        cursor: &mut MailboxRecoveryCursor,
        stop: &AtomicBool,
    ) -> Result<PendingStateReport, String> {
        let resources_available = || {
            mcp_agent_mail_core::global_metrics()
                .system
                .disk_pressure_level
                .load()
                < mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
        };
        if !resources_available() {
            return Err("recovery state publication deferred by critical disk pressure".into());
        }
        if mcp_agent_mail_db::corruption_circuit_breaker().is_tripped() {
            return Err(
                "recovery state publication refused: source corruption breaker is open".into(),
            );
        }
        let should_continue = || {
            !stop.load(Ordering::Acquire)
                && cx.checkpoint().is_ok()
                && resources_available()
                && !mcp_agent_mail_db::corruption_circuit_breaker().is_tripped()
        };
        if !should_continue() {
            return Ok(PendingStateReport {
                interrupted: true,
                more: true,
                ..PendingStateReport::default()
            });
        }
        let conn = match self.pool.acquire(cx).await {
            Outcome::Ok(conn) => conn,
            Outcome::Err(error) => {
                return Err(format!("recovery state acquisition failed: {error}"));
            }
            Outcome::Cancelled(_) => return Err("recovery state acquisition cancelled".into()),
            Outcome::Panicked(_) => return Err("recovery state acquisition panicked".into()),
        };
        let identity = self.pool.sqlite_identity_key();
        if cursor.recovery_state_source_identity != identity {
            cursor.recovery_state_source_identity = identity;
            cursor.recovery_state = PendingStateCursor::default();
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // This exact connection must support retirement of the versions
            // whose snapshots are published. Do not publish from a reader and
            // discover only afterward that its durable debt cannot be cleared.
            let rows = conn
                .query_sync("PRAGMA query_only", &[])
                .map_err(|error| DbError::Sqlite(error.to_string()))?;
            let row = rows
                .first()
                .ok_or_else(|| DbError::Internal("missing source query_only state".into()))?;
            if row
                .get_as::<i64>(0)
                .map_err(|error| DbError::Sqlite(error.to_string()))?
                != 0
            {
                return Err(DbError::Internal(
                    "recovery state source is query-only".into(),
                ));
            }
            // The pool wrapper checks retirement, source/root authority and
            // generation under nonblocking recovery admission. The publisher
            // seals files before acknowledging exact outbox versions, and
            // finishes that seal if cancellation arrives after a write.
            try_reconcile_pending_state_for_pool(
                self.pool,
                &conn,
                &mut cursor.recovery_state,
                32,
                &should_continue,
            )
        }))
        .unwrap_or_else(|_| {
            Err(DbError::Internal(
                "recovery state publication panicked".into(),
            ))
        });
        if result.is_err() {
            // An interrupted transaction or pager must not return to the
            // caller's pool, including a pool containing just one connection.
            mcp_agent_mail_db::close_db_conn(conn.detach(), "failed embedded recovery publication");
        } else {
            drop(conn);
        }
        match result {
            Ok(report) => {
                // Quiet restarted hosts may have no ordinary message writer
                // to start the Git worker. Also resume already sealed debt:
                // an empty SQL outbox does not prove the archive reached HEAD.
                if !report.interrupted
                    && mcp_agent_mail_db::recovery_state::pending_archive_roots(false)
                        .iter()
                        .any(|root| root.as_path() == self.pool.storage_root())
                {
                    let _ = crate::get_commit_coalescer();
                }
                Ok(report)
            }
            Err(error) => {
                mcp_agent_mail_db::corruption_circuit_breaker().observe_error(&error);
                Err(format!("recovery state reconciliation failed: {error}"))
            }
        }
    }

    async fn generation(&self, cx: &Cx) -> Outcome<String, MailboxError> {
        let generation = mailbox_try!(queries::db_generation_id(cx, self.pool).await);
        match generation {
            Some(value)
                if !value.is_empty()
                    && value.len() <= 128
                    && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Outcome::Ok(value)
            }
            _ => Outcome::Err(MailboxError::Source(
                "a live database generation is required for reservation publication".into(),
            )),
        }
    }

    fn publish_reservations(
        &self,
        cx: &Cx,
        rows: &[FileReservationRow],
        generation: &str,
    ) -> ArchivePublication {
        let mut active = false;
        for row in rows {
            // Reconciliation rereads current release/renewal state under the
            // publication locks. Never queue a captured active grant, including
            // a historical idempotency result, for a later overwrite.
            match reconcile_mailbox_reservation(cx, self.pool, self.config, row, generation) {
                Ok(Some(_)) => active = true,
                Ok(None) => {}
                Err(reason) => return ArchivePublication::Deferred { reason },
            }
        }
        if active {
            ArchivePublication::Published
        } else {
            ArchivePublication::NotRequired
        }
    }

    async fn publish_profiles(
        &self,
        cx: &Cx,
        project: &ProjectRow,
        ids: &[i64],
    ) -> Result<(), String> {
        cx.checkpoint()
            .map_err(|_| "archive publication cancelled after database commit".to_string())?;
        if mcp_agent_mail_core::global_metrics()
            .system
            .disk_pressure_level
            .load()
            >= mcp_agent_mail_core::disk::DiskPressure::Critical.as_u64()
        {
            return Err("critical disk pressure prevented archive metadata publication".into());
        }
        validate_pool_binding(self.pool, self.config)?;
        let archive =
            crate::ensure_archive(self.config, &project.slug).map_err(|error| error.to_string())?;
        publish_mailbox_project_metadata(cx, &archive, self.config, project)
            .map_err(|error| error.to_string())?;
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            let agent = after_commit(queries::get_agent_by_id_fresh(cx, self.pool, id).await)?;
            if agent.project_id != self.project_id {
                return Err("archive profile identity changed after database commit".into());
            }
            let deregistered_at =
                after_commit(queries::get_agent_deregistered_at(cx, self.pool, id).await)?;
            crate::write_agent_profile_with_config(
                &archive,
                self.config,
                &profile(&agent, deregistered_at),
            )
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn after_commit<T>(outcome: Outcome<T, DbError>) -> Result<T, String> {
    match outcome {
        Outcome::Ok(value) => Ok(value),
        Outcome::Err(error) => Err(error.to_string()),
        Outcome::Cancelled(_) => Err("archive publication cancelled after database commit".into()),
        Outcome::Panicked(_) => Err("archive source read panicked after database commit".into()),
    }
}

fn publication(result: Result<(), String>) -> ArchivePublication {
    match result {
        Ok(()) => ArchivePublication::Published,
        Err(reason) => ArchivePublication::Deferred { reason },
    }
}

fn fingerprint(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

fn claim<'a>(
    project_id: i64,
    tool: &'a str,
    key: Option<&'a str>,
    fingerprint: &'a str,
) -> Option<IdempotencyClaim<'a>> {
    key.map(|key| IdempotencyClaim {
        project_id,
        tool,
        key,
        fingerprint,
    })
}

fn validate_key(key: Option<&str>) -> Result<(), MailboxError> {
    if key.is_some_and(|key| key.is_empty() || key.len() > 256 || key.chars().any(char::is_control))
    {
        return Err(invalid(
            "idempotency_key",
            "use 1..=256 bytes without control characters",
        ));
    }
    Ok(())
}

fn valid_label(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn validate_send(config: &Config, request: &SendRequest<'_>) -> Result<(), MailboxError> {
    validate_key(request.idempotency_key)?;
    if request.recipients.is_empty() || request.recipients.len() > 1000 {
        return Err(invalid("recipients", "supply 1..=1000 explicit recipients"));
    }
    for (field, size, limit) in [
        ("subject", request.subject.len(), config.max_subject_bytes),
        (
            "body_md",
            request.body_md.len(),
            config.max_message_body_bytes,
        ),
        (
            "message",
            request.subject.len().saturating_add(request.body_md.len()),
            config.max_total_message_bytes,
        ),
    ] {
        if limit > 0 && size > limit {
            return Err(invalid(field, "configured byte limit exceeded"));
        }
    }
    if !matches!(request.importance, "low" | "normal" | "high" | "urgent") {
        return Err(invalid(
            "importance",
            "expected low, normal, high, or urgent",
        ));
    }
    if request
        .thread_id
        .is_some_and(|thread| !valid_label(thread, 128))
    {
        return Err(invalid(
            "thread_id",
            "expected a safe alphanumeric thread label of at most 128 bytes",
        ));
    }
    if request
        .topic
        .is_some_and(|topic| !valid_label(topic.trim(), 64))
    {
        return Err(invalid(
            "topic",
            "expected a safe alphanumeric topic of at most 64 bytes",
        ));
    }
    Ok(())
}

fn normalize_paths<'a>(paths: &[&'a str]) -> Result<Vec<&'a str>, MailboxError> {
    if paths.len() > 256 {
        return Err(invalid(
            "paths",
            "at most 256 paths are accepted per operation",
        ));
    }
    let mut normalized = BTreeSet::new();
    for path in paths {
        let path = path.trim();
        if path.is_empty()
            || path.len() > 4096
            || path.contains("..")
            || path.contains('\\')
            || path.chars().any(char::is_control)
            || Path::new(path).is_absolute()
            || !mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(path).is_matchable()
        {
            return Err(invalid(
                "paths",
                "paths must be bounded, relative, matchable patterns without traversal",
            ));
        }
        normalized.insert(path);
    }
    Ok(normalized.into_iter().collect())
}

// Deliberately enumerate the durable profile fields. Serializing AgentRow
// directly would copy its registration token into the Git archive.
fn profile(agent: &AgentRow, deregistered_at: Option<i64>) -> Value {
    json!({
        "id": agent.id, "project_id": agent.project_id, "name": agent.name,
        "program": agent.program, "model": agent.model, "task_description": agent.task_description,
        "inception_ts": mcp_agent_mail_db::micros_to_iso(agent.inception_ts),
        "last_active_ts": mcp_agent_mail_db::micros_to_iso(agent.last_active_ts),
        "attachments_policy": agent.attachments_policy, "contact_policy": agent.contact_policy,
        "reaper_exempt": agent.reaper_exempt != 0,
        "retired_at": agent.retired_at.map(mcp_agent_mail_db::micros_to_iso),
        "deregistered_at": deregistered_at.map(mcp_agent_mail_db::micros_to_iso),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_project_metadata_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            storage_root: temp.path().join("archive"),
            ..Config::default()
        };
        let archive = crate::ensure_archive(&config, "project").unwrap();
        let path = archive.root.join("project.json");
        let conflicting =
            br#"{"id":71,"slug":"project","human_key":"/another-project","created_at":1}"#;
        std::fs::write(&path, conflicting).unwrap();
        let project = ProjectRow {
            id: Some(71),
            slug: "project".into(),
            human_key: "/project".into(),
            created_at: 1,
        };
        assert!(
            publish_mailbox_project_metadata(&Cx::for_testing(), &archive, &config, &project)
                .is_err()
        );
        assert_eq!(std::fs::read(path).unwrap(), conflicting);
    }

    #[test]
    fn archived_profile_preserves_terminal_lifecycle_without_credentials() {
        let agent = AgentRow {
            id: Some(81),
            project_id: 71,
            name: "BlueLake".into(),
            registration_token: Some("must-never-enter-the-archive".into()),
            retired_at: Some(2_000_000),
            ..AgentRow::default()
        };
        let value = profile(&agent, Some(3_000_000));
        assert_eq!(value["name"], "BlueLake");
        assert_eq!(
            value["retired_at"],
            mcp_agent_mail_db::micros_to_iso(2_000_000)
        );
        assert_eq!(
            value["deregistered_at"],
            mcp_agent_mail_db::micros_to_iso(3_000_000)
        );
        assert!(value.get("registration_token").is_none());
        assert!(!value.to_string().contains("must-never-enter-the-archive"));
    }
}
