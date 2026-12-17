//! Optional host-enforced authenticated identity and lease-generation fencing
//! boundary alongside the advisory embedded [`crate::mailbox::Mailbox`] API.
//!
//! # Advisory vs. Host-Enforced Modes
//!
//! Ordinary MCP/CLI clients and [`crate::mailbox::Mailbox`] without a host
//! authority operate in [`LeaseEnforcementMode::AdvisoryOnly`]. A display name,
//! cooperative Git hook, or SQLite database generation cannot enforce a host
//! write boundary after ownership has changed.
//!
//! Hosts that own an actual write boundary may opt in to
//! [`LeaseEnforcementMode::HostEnforced`] via [`HostLeaseAuthority`] and
//! [`HostFencedMailbox`]:
//! - Identities bind an authenticated host principal (`principal_id`) and
//!   non-recycled `session_incarnation` to a canonical project (`project_uid`)
//!   and exclusive `display_name`. Display names cannot be stolen or reused by
//!   another authenticated session.
//! - Resource objects resolve canonically across path aliases (`.`, `..`,
//!   trailing slashes, symlinks) inside the project's canonical root and reject
//!   escapes.
//! - Each granted, renewed, or reacquired lease receives a strictly monotonic,
//!   persisted `generation: u64` qualified by the persisted `issuer_id` — never
//!   recycled across releases, expiries, or restarts, and collision-free across
//!   independent issuers.
//! - Protected writes and renames validate `issuer_id`, active session
//!   incarnation, canonical object identity, current lease generation, and
//!   strict expiry (`now_us < expires_at_us`) **atomically under the exclusive
//!   boundary flock** together with the filesystem write, eliminating
//!   check-then-write gaps.
//! - Authority loss, offline authority, unavailable/regressed clock, or
//!   unsupported enforcement mode fail closed with typed errors and **never**
//!   silently downgrade a mandatory lease to advisory mode.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use asupersync::{Cx, Outcome};
use fs2::FileExt as _;
use mcp_agent_mail_core::resolve_project_identity;
use mcp_agent_mail_db::idempotency::IdempotentOutcome;
use mcp_agent_mail_db::timestamps::MailboxClock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::mailbox::{ArchivePublication, Mailbox, MailboxError, Published, ReservationRequest};

const AUTHORITY_STATE_SCHEMA_VERSION: u32 = 1;
const AUTHORITY_STATE_FILE: &str = "host_lease_authority_v1.json";
const AUTHORITY_LOCK_FILE: &str = "host_lease_boundary.lock";

/// Explicitly distinguishes ordinary cooperative/advisory reservation behavior
/// from mandatory host-enforced write-boundary fencing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseEnforcementMode {
    /// Cooperative advisory reservations (default for MCP/CLI clients and
    /// standalone [`Mailbox`] without a host boundary).
    AdvisoryOnly,
    /// Mandatory host-enforced generation fencing at the actual write boundary.
    /// Unavailable authority or clock fails closed and never downgrades.
    HostEnforced,
}

/// Typed, fail-closed errors for host-enforced identity and lease fencing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HostAuthorityError {
    #[error("host-enforced lease mode is unsupported: {reason}")]
    Unsupported { reason: String },

    #[error("host authority is unavailable or offline: {reason}")]
    AuthorityUnavailable { reason: String },

    #[error("host clock is unavailable or regressed: {reason}")]
    ClockUnavailable { reason: String },

    #[error("invalid host authority input ({field}): {message}")]
    InvalidInput {
        field: &'static str,
        message: String,
    },

    #[error(
        "display name '{display_name}' in project '{project_uid}' is already bound to another active session"
    )]
    DisplayNameBoundToOtherSession {
        project_uid: String,
        display_name: String,
    },

    #[error(
        "authenticated session '{session_incarnation}' for principal '{principal_id}' is unknown or revoked"
    )]
    SessionNotActive {
        principal_id: String,
        session_incarnation: String,
    },

    #[error(
        "principal '{caller_principal}' (incarnation '{caller_incarnation}') does not own lease generation {generation} held by '{holder_principal}'"
    )]
    ForeignPrincipal {
        caller_principal: String,
        caller_incarnation: String,
        holder_principal: String,
        generation: u64,
    },

    #[error(
        "lease conflict on '{canonical_rel_path}' in project '{project_uid}': held by principal '{holder_principal}' (generation {holder_generation}, expires_at_us={expires_at_us})"
    )]
    LeaseConflict {
        project_uid: String,
        canonical_rel_path: String,
        holder_principal: String,
        holder_generation: u64,
        expires_at_us: i64,
    },

    #[error(
        "lease generation {presented_generation} (issuer '{presented_issuer}') is stale; current authority is generation {current_generation:?} (issuer '{current_issuer}')"
    )]
    StaleGeneration {
        presented_issuer: String,
        presented_generation: u64,
        current_issuer: String,
        current_generation: Option<u64>,
    },

    #[error(
        "lease generation {generation} on '{canonical_rel_path}' expired at {expires_at_us} (now={now_us})"
    )]
    LeaseExpired {
        canonical_rel_path: String,
        generation: u64,
        expires_at_us: i64,
        now_us: i64,
    },

    #[error("lease generation {generation} on '{canonical_rel_path}' has been released or revoked")]
    LeaseRevoked {
        canonical_rel_path: String,
        generation: u64,
    },

    #[error("target path '{requested_path}' escapes canonical project root '{project_root}'")]
    PathEscapesProjectRoot {
        requested_path: String,
        project_root: String,
    },

    #[error(
        "commit boundary target alias or canonical identity changed: bound to '{expected_rel_path}' (inode={expected_inode:?}), observed '{observed_rel_path}' (inode={observed_inode:?})"
    )]
    AliasOrTargetChanged {
        expected_rel_path: String,
        expected_inode: Option<(u64, u64)>,
        observed_rel_path: String,
        observed_inode: Option<(u64, u64)>,
    },

    #[error(
        "cross-project scope violation: token belongs to project '{token_project_uid}', operation targets '{target_project_uid}'"
    )]
    CrossProjectScope {
        token_project_uid: String,
        target_project_uid: String,
    },

    #[error("mailbox operation failed under host authority: {0}")]
    Mailbox(String),

    #[error("host authority persistence/io error: {0}")]
    Io(String),
}

/// Authenticated host principal + non-recycled session incarnation bound to a
/// canonical project and exclusive display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSessionBinding {
    pub issuer_id: String,
    pub project_uid: String,
    pub project_canonical_root: PathBuf,
    pub principal_id: String,
    pub session_incarnation: String,
    pub display_name: String,
    pub active: bool,
    pub registered_at_us: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at_us: Option<i64>,
}

/// Canonical resource identity inside a project's canonical root across path
/// aliases and symlinks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalResourceObject {
    pub project_uid: String,
    pub canonical_rel_path: String,
    pub canonical_abs_path: PathBuf,
    pub observed_inode: Option<(u64, u64)>,
}

/// Enforceable fencing token returned by the host authority for one active
/// lease on one canonical resource object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseFenceToken {
    pub issuer_id: String,
    pub generation: u64,
    pub project_uid: String,
    pub canonical_rel_path: String,
    pub observed_inode: Option<(u64, u64)>,
    pub principal_id: String,
    pub session_incarnation: String,
    pub display_name: String,
    pub issued_at_us: i64,
    pub expires_at_us: i64,
}

/// A staged write held before entering the host commit boundary, enabling
/// deterministic race testing against delayed writers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedProtectedWrite {
    pub token: LeaseFenceToken,
    pub requested_path: PathBuf,
    pub payload: Vec<u8>,
}

/// Receipt emitted after an atomic host-fenced write or rename succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedWriteReceipt {
    pub issuer_id: String,
    pub generation: u64,
    pub project_uid: String,
    pub canonical_rel_path: String,
    pub principal_id: String,
    pub session_incarnation: String,
    pub committed_at_us: i64,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostAuthorityEventKind {
    SessionRegistered,
    SessionRevoked,
    LeaseGranted,
    LeaseRenewed,
    LeaseReleased,
    LeaseRevoked,
    WriteCommitted,
    WriteDenied,
    ObjectRenamed,
    RenameDenied,
}

/// Immutable, secret-free audit record persisted for independent history
/// verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAuthorityEvent {
    pub seq: u64,
    pub issuer_id: String,
    pub kind: HostAuthorityEventKind,
    pub timestamp_us: i64,
    pub project_uid: String,
    pub principal_id: String,
    pub session_incarnation: String,
    pub canonical_rel_path: Option<String>,
    pub generation: Option<u64>,
    pub expires_at_us: Option<i64>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedLeaseRecord {
    pub generation: u64,
    pub project_uid: String,
    pub canonical_rel_path: String,
    pub observed_inode: Option<(u64, u64)>,
    pub principal_id: String,
    pub session_incarnation: String,
    pub display_name: String,
    pub issued_at_us: i64,
    pub expires_at_us: i64,
    pub released_at_us: Option<i64>,
    pub revoked_at_us: Option<i64>,
}

impl PersistedLeaseRecord {
    fn is_live_at(&self, now_us: i64) -> bool {
        self.released_at_us.is_none() && self.revoked_at_us.is_none() && now_us < self.expires_at_us
    }

    fn to_token(&self, issuer_id: &str) -> LeaseFenceToken {
        LeaseFenceToken {
            issuer_id: issuer_id.to_string(),
            generation: self.generation,
            project_uid: self.project_uid.clone(),
            canonical_rel_path: self.canonical_rel_path.clone(),
            observed_inode: self.observed_inode,
            principal_id: self.principal_id.clone(),
            session_incarnation: self.session_incarnation.clone(),
            display_name: self.display_name.clone(),
            issued_at_us: self.issued_at_us,
            expires_at_us: self.expires_at_us,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAuthorityState {
    schema_version: u32,
    issuer_id: String,
    next_generation: u64,
    next_event_seq: u64,
    /// Keyed by `(project_uid, principal_id, session_incarnation)`.
    sessions: BTreeMap<String, HostSessionBinding>,
    /// Current lease per `(project_uid, canonical_rel_path)`.
    leases: BTreeMap<String, PersistedLeaseRecord>,
    /// Immutable audit log.
    events: Vec<HostAuthorityEvent>,
}

/// Optional host-backed identity and lease fencing authority.
///
/// Persists issuer identity, monotonic lease generations, authenticated session
/// incarnations, and audit history durably in `authority_dir`, serialized by an
/// OS exclusive `flock` across threads and process restarts.
pub struct HostLeaseAuthority {
    authority_dir: PathBuf,
    clock: MailboxClock,
    available: Arc<AtomicBool>,
    enforced_supported: bool,
    process_guard: Mutex<()>,
}

impl HostLeaseAuthority {
    /// Open or initialize a persistent host-enforced authority directory with an
    /// explicit issuer identity and host-supplied [`MailboxClock`].
    pub fn open(
        authority_dir: impl AsRef<Path>,
        issuer_id: impl Into<String>,
        clock: MailboxClock,
    ) -> Result<Self, HostAuthorityError> {
        let issuer_id = issuer_id.into();
        validate_non_empty("issuer_id", &issuer_id)?;
        let authority_dir = authority_dir.as_ref().to_path_buf();
        fs::create_dir_all(&authority_dir).map_err(|e| HostAuthorityError::Io(e.to_string()))?;

        let authority = Self {
            authority_dir,
            clock,
            available: Arc::new(AtomicBool::new(true)),
            enforced_supported: true,
            process_guard: Mutex::new(()),
        };
        authority.with_exclusive_state(|state_opt| {
            if let Some(existing) = state_opt {
                if existing.issuer_id != issuer_id {
                    return Err(HostAuthorityError::AuthorityUnavailable {
                        reason: format!(
                            "persisted authority issuer '{}' does not match requested issuer '{issuer_id}'",
                            existing.issuer_id
                        ),
                    });
                }
            } else {
                *state_opt = Some(PersistedAuthorityState {
                    schema_version: AUTHORITY_STATE_SCHEMA_VERSION,
                    issuer_id: issuer_id.clone(),
                    next_generation: 1,
                    next_event_seq: 1,
                    sessions: BTreeMap::new(),
                    leases: BTreeMap::new(),
                    events: Vec::new(),
                });
            }
            Ok(())
        })?;
        Ok(authority)
    }

    /// Construct a host authority handle whose host runtime explicitly does NOT
    /// support mandatory write-boundary fencing (fails closed with
    /// [`HostAuthorityError::Unsupported`] on every mandatory operation and
    /// never silently downgrades to advisory mode).
    #[must_use]
    pub fn unsupported(authority_dir: impl AsRef<Path>, clock: MailboxClock) -> Self {
        Self {
            authority_dir: authority_dir.as_ref().to_path_buf(),
            clock,
            available: Arc::new(AtomicBool::new(true)),
            enforced_supported: false,
            process_guard: Mutex::new(()),
        }
    }

    /// Explicit mode discovery.
    #[must_use]
    pub const fn enforcement_mode(&self) -> LeaseEnforcementMode {
        if self.enforced_supported {
            LeaseEnforcementMode::HostEnforced
        } else {
            LeaseEnforcementMode::AdvisoryOnly
        }
    }

    /// Toggle simulated/live authority reachability (e.g. offline host broker).
    /// When `false`, every mandatory operation fails closed with
    /// [`HostAuthorityError::AuthorityUnavailable`].
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::Release);
    }

    #[must_use]
    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    /// Read the persisted immutable audit history without modifying state.
    pub fn audit_history(&self) -> Result<Vec<HostAuthorityEvent>, HostAuthorityError> {
        self.with_exclusive_state_readonly(|state| Ok(state.events.clone()))
    }

    /// Read the persisted issuer identifier for this authority store.
    pub fn issuer_id(&self) -> Result<String, HostAuthorityError> {
        self.with_exclusive_state_readonly(|state| Ok(state.issuer_id.clone()))
    }

    /// Register an authenticated host session binding `(principal_id, session_incarnation)`
    /// to a canonical project root and exclusive `display_name`.
    ///
    /// Refuses display-name reuse across distinct active sessions without
    /// changing existing ownership.
    pub fn register_session(
        &self,
        project_root: &Path,
        principal_id: &str,
        session_incarnation: &str,
        display_name: &str,
    ) -> Result<HostSessionBinding, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        validate_non_empty("principal_id", principal_id)?;
        validate_non_empty("session_incarnation", session_incarnation)?;
        validate_non_empty("display_name", display_name)?;
        let (project_uid, canonical_root) = canonical_project_root(project_root)?;
        let now_us = self.sample_clock()?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let key = session_map_key(&project_uid, principal_id, session_incarnation);

            // Idempotent return if exact same active session already registered with same display_name.
            if let Some(existing) = state.sessions.get(&key) {
                if !existing.active {
                    return Err(HostAuthorityError::SessionNotActive {
                        principal_id: principal_id.to_string(),
                        session_incarnation: session_incarnation.to_string(),
                    });
                }
                if existing.display_name == display_name {
                    return Ok(existing.clone());
                }
                return Err(HostAuthorityError::DisplayNameBoundToOtherSession {
                    project_uid: project_uid.clone(),
                    display_name: display_name.to_string(),
                });
            }

            // Refuse display-name theft / reuse by any other active session in the same project.
            if state.sessions.values().any(|s| {
                s.active
                    && s.project_uid == project_uid
                    && s.display_name.eq_ignore_ascii_case(display_name)
                    && (s.principal_id != principal_id
                        || s.session_incarnation != session_incarnation)
            }) {
                return Err(HostAuthorityError::DisplayNameBoundToOtherSession {
                    project_uid: project_uid.clone(),
                    display_name: display_name.to_string(),
                });
            }

            let binding = HostSessionBinding {
                issuer_id: state.issuer_id.clone(),
                project_uid: project_uid.clone(),
                project_canonical_root: canonical_root,
                principal_id: principal_id.to_string(),
                session_incarnation: session_incarnation.to_string(),
                display_name: display_name.to_string(),
                active: true,
                registered_at_us: now_us,
                revoked_at_us: None,
            };
            state.sessions.insert(key, binding.clone());
            push_event(
                state,
                HostAuthorityEventKind::SessionRegistered,
                now_us,
                &project_uid,
                principal_id,
                session_incarnation,
                None,
                None,
                None,
                None,
                None,
                "registered",
            );
            Ok(binding)
        })
    }

    /// Revoke an authenticated session incarnation and fence all leases held by it.
    pub fn revoke_session(&self, session: &HostSessionBinding) -> Result<(), HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        let now_us = self.sample_clock()?;
        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            check_issuer(state, &session.issuer_id, 0)?;
            let key = session_map_key(
                &session.project_uid,
                &session.principal_id,
                &session.session_incarnation,
            );
            let Some(record) = state.sessions.get_mut(&key) else {
                return Err(HostAuthorityError::SessionNotActive {
                    principal_id: session.principal_id.clone(),
                    session_incarnation: session.session_incarnation.clone(),
                });
            };
            record.active = false;
            record.revoked_at_us = Some(now_us);
            let mut fenced_paths = Vec::new();
            for lease in state.leases.values_mut() {
                if lease.project_uid == session.project_uid
                    && lease.principal_id == session.principal_id
                    && lease.session_incarnation == session.session_incarnation
                    && lease.is_live_at(now_us)
                {
                    lease.revoked_at_us = Some(now_us);
                    fenced_paths.push((lease.canonical_rel_path.clone(), lease.generation));
                }
            }
            push_event(
                state,
                HostAuthorityEventKind::SessionRevoked,
                now_us,
                &session.project_uid,
                &session.principal_id,
                &session.session_incarnation,
                None,
                None,
                None,
                None,
                None,
                "revoked",
            );
            for (rel_path, gen_id) in fenced_paths {
                push_event(
                    state,
                    HostAuthorityEventKind::LeaseRevoked,
                    now_us,
                    &session.project_uid,
                    &session.principal_id,
                    &session.session_incarnation,
                    Some(rel_path),
                    Some(gen_id),
                    None,
                    None,
                    None,
                    "session_revoked",
                );
            }
            Ok(())
        })
    }

    /// Acquire an exclusive host-enforced lease on a resource object (resolved
    /// canonically across path aliases inside the session's canonical project).
    pub fn acquire_lease(
        &self,
        session: &HostSessionBinding,
        resource_path: &Path,
        ttl_seconds: i64,
    ) -> Result<LeaseFenceToken, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        if !(1..=86_400).contains(&ttl_seconds) {
            return Err(HostAuthorityError::InvalidInput {
                field: "ttl_seconds",
                message: "TTL must be in 1..=86400 seconds".to_string(),
            });
        }
        let now_us = self.sample_clock()?;
        let ttl_us =
            ttl_seconds
                .checked_mul(1_000_000)
                .ok_or_else(|| HostAuthorityError::InvalidInput {
                    field: "ttl_seconds",
                    message: "TTL microsecond overflow".to_string(),
                })?;
        let expires_at_us =
            now_us
                .checked_add(ttl_us)
                .ok_or_else(|| HostAuthorityError::InvalidInput {
                    field: "ttl_seconds",
                    message: "lease expiry overflow".to_string(),
                })?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let live_session = verify_active_session(state, session)?;
            let canonical = resolve_canonical_resource(
                &live_session.project_uid,
                &live_session.project_canonical_root,
                resource_path,
            )?;
            let lease_key = lease_map_key(&canonical.project_uid, &canonical.canonical_rel_path);

            if let Some(existing) = state.leases.get(&lease_key)
                && existing.is_live_at(now_us)
            {
                let same_owner = existing.principal_id == live_session.principal_id
                    && existing.session_incarnation == live_session.session_incarnation;
                if !same_owner {
                    return Err(HostAuthorityError::LeaseConflict {
                        project_uid: canonical.project_uid,
                        canonical_rel_path: canonical.canonical_rel_path,
                        holder_principal: existing.principal_id.clone(),
                        holder_generation: existing.generation,
                        expires_at_us: existing.expires_at_us,
                    });
                }
            }

            let generation = alloc_generation(state)?;
            let record = PersistedLeaseRecord {
                generation,
                project_uid: canonical.project_uid.clone(),
                canonical_rel_path: canonical.canonical_rel_path.clone(),
                observed_inode: canonical.observed_inode,
                principal_id: live_session.principal_id.clone(),
                session_incarnation: live_session.session_incarnation.clone(),
                display_name: live_session.display_name.clone(),
                issued_at_us: now_us,
                expires_at_us,
                released_at_us: None,
                revoked_at_us: None,
            };
            let token = record.to_token(&state.issuer_id);
            state.leases.insert(lease_key, record);
            push_event(
                state,
                HostAuthorityEventKind::LeaseGranted,
                now_us,
                &canonical.project_uid,
                &live_session.principal_id,
                &live_session.session_incarnation,
                Some(canonical.canonical_rel_path),
                Some(generation),
                Some(expires_at_us),
                None,
                None,
                "granted",
            );
            Ok(token)
        })
    }

    /// Renew an active lease strictly owned by `session`, minting a new
    /// strictly greater fencing generation so pre-renewal tokens are fenced off.
    pub fn renew_lease(
        &self,
        session: &HostSessionBinding,
        token: &LeaseFenceToken,
        extend_seconds: i64,
    ) -> Result<LeaseFenceToken, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        if !(1..=86_400).contains(&extend_seconds) {
            return Err(HostAuthorityError::InvalidInput {
                field: "extend_seconds",
                message: "extension TTL must be in 1..=86400 seconds".to_string(),
            });
        }
        let now_us = self.sample_clock()?;
        let new_expiry = now_us
            .checked_add(extend_seconds * 1_000_000)
            .ok_or_else(|| HostAuthorityError::InvalidInput {
                field: "extend_seconds",
                message: "renewal expiry overflow".to_string(),
            })?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let live_session = verify_active_session(state, session)?;
            validate_token_ownership_and_liveness(state, &live_session, token, now_us)?;

            let lease_key = lease_map_key(&token.project_uid, &token.canonical_rel_path);
            let generation = alloc_generation(state)?;
            let record = state.leases.get_mut(&lease_key).ok_or_else(|| {
                HostAuthorityError::StaleGeneration {
                    presented_issuer: token.issuer_id.clone(),
                    presented_generation: token.generation,
                    current_issuer: state.issuer_id.clone(),
                    current_generation: None,
                }
            })?;
            record.generation = generation;
            record.expires_at_us = record.expires_at_us.max(new_expiry);
            let renewed = record.to_token(&state.issuer_id);
            let final_expiry = record.expires_at_us;
            push_event(
                state,
                HostAuthorityEventKind::LeaseRenewed,
                now_us,
                &token.project_uid,
                &live_session.principal_id,
                &live_session.session_incarnation,
                Some(token.canonical_rel_path.clone()),
                Some(generation),
                Some(final_expiry),
                None,
                None,
                "renewed",
            );
            Ok(renewed)
        })
    }

    /// Release an active lease strictly owned by `session`. Foreign principals
    /// or other session incarnations are refused without altering ownership.
    pub fn release_lease(
        &self,
        session: &HostSessionBinding,
        token: &LeaseFenceToken,
    ) -> Result<(), HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        let now_us = self.sample_clock()?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let live_session = verify_active_session(state, session)?;
            validate_token_ownership_and_liveness(state, &live_session, token, now_us)?;

            let lease_key = lease_map_key(&token.project_uid, &token.canonical_rel_path);
            if let Some(record) = state.leases.get_mut(&lease_key) {
                record.released_at_us = Some(now_us);
            }
            push_event(
                state,
                HostAuthorityEventKind::LeaseReleased,
                now_us,
                &token.project_uid,
                &live_session.principal_id,
                &live_session.session_incarnation,
                Some(token.canonical_rel_path.clone()),
                Some(token.generation),
                None,
                None,
                None,
                "released",
            );
            Ok(())
        })
    }

    /// Administratively revoke a lease generation (returns fence receipt, never
    /// grants a lease to the revoker, and advances monotonic generation so the
    /// revoked token can never authorize subsequent writes).
    pub fn force_revoke_lease(
        &self,
        project_root: &Path,
        resource_path: &Path,
        reason: &str,
    ) -> Result<u64, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        validate_non_empty("reason", reason)?;
        let (project_uid, canonical_root) = canonical_project_root(project_root)?;
        let canonical = resolve_canonical_resource(&project_uid, &canonical_root, resource_path)?;
        let now_us = self.sample_clock()?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let lease_key = lease_map_key(&canonical.project_uid, &canonical.canonical_rel_path);
            let fence_gen = alloc_generation(state)?;
            if let Some(record) = state.leases.get_mut(&lease_key) {
                let prior_principal = record.principal_id.clone();
                let prior_incarnation = record.session_incarnation.clone();
                record.revoked_at_us = Some(now_us);
                record.generation = fence_gen;
                push_event(
                    state,
                    HostAuthorityEventKind::LeaseRevoked,
                    now_us,
                    &canonical.project_uid,
                    &prior_principal,
                    &prior_incarnation,
                    Some(canonical.canonical_rel_path),
                    Some(fence_gen),
                    None,
                    None,
                    None,
                    &format!("force_revoked:{reason}"),
                );
            }
            Ok(fence_gen)
        })
    }

    /// Stage a protected write without mutating the target file yet.
    /// The actual validation and filesystem commit happen atomically in
    /// [`Self::commit_protected_write`].
    #[must_use]
    pub fn prepare_protected_write(
        &self,
        token: LeaseFenceToken,
        requested_path: impl AsRef<Path>,
        payload: Vec<u8>,
    ) -> PreparedProtectedWrite {
        PreparedProtectedWrite {
            token,
            requested_path: requested_path.as_ref().to_path_buf(),
            payload,
        }
    }

    /// Atomically validate the presented fencing token, live session authority,
    /// canonical path/alias identity, and strict lease expiry **under the
    /// exclusive boundary flock** and commit the protected file write.
    ///
    /// On ANY refusal, ZERO bytes of the target object are modified and a
    /// `WriteDenied` event (with `before_sha256 == after_sha256`) is recorded
    /// when authority state is reachable.
    pub fn commit_protected_write(
        &self,
        session: &HostSessionBinding,
        prepared: &PreparedProtectedWrite,
    ) -> Result<ProtectedWriteReceipt, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        let now_us = self.sample_clock()?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let token = &prepared.token;

            let validation =
                validate_write_boundary(state, session, token, &prepared.requested_path, now_us);
            let canonical = match validation {
                Ok(canonical) => canonical,
                Err(err) => {
                    // Best-effort observe unchanged bytes for audit receipt (never writes).
                    let observed_hash = state
                        .sessions
                        .get(&session_map_key(
                            &session.project_uid,
                            &session.principal_id,
                            &session.session_incarnation,
                        ))
                        .and_then(|s| {
                            resolve_canonical_resource(
                                &s.project_uid,
                                &s.project_canonical_root,
                                &prepared.requested_path,
                            )
                            .ok()
                        })
                        .and_then(|c| sha256_file_if_exists(&c.canonical_abs_path).ok().flatten());
                    push_event(
                        state,
                        HostAuthorityEventKind::WriteDenied,
                        now_us,
                        &token.project_uid,
                        &session.principal_id,
                        &session.session_incarnation,
                        Some(token.canonical_rel_path.clone()),
                        Some(token.generation),
                        Some(token.expires_at_us),
                        observed_hash.clone(),
                        observed_hash,
                        &format!("denied:{err}"),
                    );
                    return Err(err);
                }
            };

            let before_sha256 = sha256_file_if_exists(&canonical.canonical_abs_path)?;
            write_file_atomic(&canonical.canonical_abs_path, &prepared.payload)?;
            let after_sha256 = hex::encode(Sha256::digest(&prepared.payload));
            let new_inode = file_inode(&canonical.canonical_abs_path);

            // Keep lease's observed inode synchronized with the atomic replacement
            // written by this authorized owner so subsequent writes under the same
            // valid token recognize the owner's own replacement.
            let lease_key = lease_map_key(&canonical.project_uid, &canonical.canonical_rel_path);
            if let Some(record) = state.leases.get_mut(&lease_key) {
                record.observed_inode = new_inode;
            }

            push_event(
                state,
                HostAuthorityEventKind::WriteCommitted,
                now_us,
                &canonical.project_uid,
                &session.principal_id,
                &session.session_incarnation,
                Some(canonical.canonical_rel_path.clone()),
                Some(token.generation),
                Some(token.expires_at_us),
                before_sha256.clone(),
                Some(after_sha256.clone()),
                "committed",
            );

            Ok(ProtectedWriteReceipt {
                issuer_id: state.issuer_id.clone(),
                generation: token.generation,
                project_uid: canonical.project_uid,
                canonical_rel_path: canonical.canonical_rel_path,
                principal_id: session.principal_id.clone(),
                session_incarnation: session.session_incarnation.clone(),
                committed_at_us: now_us,
                before_sha256,
                after_sha256,
            })
        })
    }

    /// Atomically rename a leased object under the exclusive boundary flock.
    ///
    /// - Validates active ownership over `from_path` via `token`.
    /// - Verifies `to_path` stays inside the same canonical project root and is
    ///   not held by another active lease.
    /// - Performs the rename atomically, revokes/fences the old canonical path
    ///   generation (so delayed writers holding `token` for the old path are
    ///   rejected), and returns a fresh [`LeaseFenceToken`] with a new strictly
    ///   higher generation bound to the renamed canonical destination!
    pub fn rename_protected_object(
        &self,
        session: &HostSessionBinding,
        token: &LeaseFenceToken,
        from_path: &Path,
        to_path: &Path,
    ) -> Result<LeaseFenceToken, HostAuthorityError> {
        self.ensure_mandatory_ready()?;
        let now_us = self.sample_clock()?;

        self.with_exclusive_state(|state_opt| {
            let state = require_state(state_opt)?;
            let src = match validate_write_boundary(state, session, token, from_path, now_us) {
                Ok(c) => c,
                Err(err) => {
                    push_event(
                        state,
                        HostAuthorityEventKind::RenameDenied,
                        now_us,
                        &token.project_uid,
                        &session.principal_id,
                        &session.session_incarnation,
                        Some(token.canonical_rel_path.clone()),
                        Some(token.generation),
                        Some(token.expires_at_us),
                        None,
                        None,
                        &format!("denied:{err}"),
                    );
                    return Err(err);
                }
            };
            let live_session = verify_active_session(state, session)?;
            let dst = resolve_canonical_resource(
                &live_session.project_uid,
                &live_session.project_canonical_root,
                to_path,
            )?;

            let dst_key = lease_map_key(&dst.project_uid, &dst.canonical_rel_path);
            if let Some(existing_dst) = state.leases.get(&dst_key)
                && existing_dst.is_live_at(now_us)
                && (existing_dst.principal_id != live_session.principal_id
                    || existing_dst.session_incarnation != live_session.session_incarnation)
            {
                let err = HostAuthorityError::LeaseConflict {
                    project_uid: dst.project_uid.clone(),
                    canonical_rel_path: dst.canonical_rel_path.clone(),
                    holder_principal: existing_dst.principal_id.clone(),
                    holder_generation: existing_dst.generation,
                    expires_at_us: existing_dst.expires_at_us,
                };
                push_event(
                    state,
                    HostAuthorityEventKind::RenameDenied,
                    now_us,
                    &token.project_uid,
                    &session.principal_id,
                    &session.session_incarnation,
                    Some(dst.canonical_rel_path),
                    Some(token.generation),
                    Some(token.expires_at_us),
                    None,
                    None,
                    &format!("denied:{err}"),
                );
                return Err(err);
            }

            if let Some(parent) = dst.canonical_abs_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| HostAuthorityError::Io(format!("rename parent mkdir: {e}")))?;
            }
            let before_sha = sha256_file_if_exists(&src.canonical_abs_path)?;
            fs::rename(&src.canonical_abs_path, &dst.canonical_abs_path).map_err(|e| {
                HostAuthorityError::Io(format!(
                    "atomic rename {} -> {} failed: {e}",
                    src.canonical_abs_path.display(),
                    dst.canonical_abs_path.display()
                ))
            })?;
            let after_sha = sha256_file_if_exists(&dst.canonical_abs_path)?;
            let new_inode = file_inode(&dst.canonical_abs_path);

            // Fence old path generation so delayed writers holding the pre-rename token fail.
            let src_key = lease_map_key(&src.project_uid, &src.canonical_rel_path);
            let remaining_expiry = state
                .leases
                .get(&src_key)
                .map_or(token.expires_at_us, |r| r.expires_at_us);
            if let Some(old_record) = state.leases.get_mut(&src_key) {
                old_record.revoked_at_us = Some(now_us);
            }

            let new_gen = alloc_generation(state)?;
            let new_record = PersistedLeaseRecord {
                generation: new_gen,
                project_uid: dst.project_uid.clone(),
                canonical_rel_path: dst.canonical_rel_path.clone(),
                observed_inode: new_inode,
                principal_id: live_session.principal_id.clone(),
                session_incarnation: live_session.session_incarnation.clone(),
                display_name: live_session.display_name.clone(),
                issued_at_us: now_us,
                expires_at_us: remaining_expiry,
                released_at_us: None,
                revoked_at_us: None,
            };
            let new_token = new_record.to_token(&state.issuer_id);
            state.leases.insert(dst_key, new_record);

            push_event(
                state,
                HostAuthorityEventKind::ObjectRenamed,
                now_us,
                &dst.project_uid,
                &live_session.principal_id,
                &live_session.session_incarnation,
                Some(format!(
                    "{} -> {}",
                    src.canonical_rel_path, dst.canonical_rel_path
                )),
                Some(new_gen),
                Some(remaining_expiry),
                before_sha,
                after_sha,
                "renamed",
            );

            Ok(new_token)
        })
    }

    fn ensure_mandatory_ready(&self) -> Result<(), HostAuthorityError> {
        if !self.enforced_supported {
            return Err(HostAuthorityError::Unsupported {
                reason: "host write-boundary enforcement is not available on this platform/runtime; refusing to downgrade mandatory lease to advisory".to_string(),
            });
        }
        if !self.is_available() {
            return Err(HostAuthorityError::AuthorityUnavailable {
                reason: "host lease authority is offline or unreachable; refusing silent advisory fallback".to_string(),
            });
        }
        Ok(())
    }

    fn sample_clock(&self) -> Result<i64, HostAuthorityError> {
        self.clock
            .now_micros()
            .map_err(|err| HostAuthorityError::ClockUnavailable {
                reason: err.to_string(),
            })
    }

    fn lock_file(&self) -> Result<File, HostAuthorityError> {
        fs::create_dir_all(&self.authority_dir)
            .map_err(|e| HostAuthorityError::Io(e.to_string()))?;
        let lock_path = self.authority_dir.join(AUTHORITY_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| HostAuthorityError::Io(format!("open boundary lock: {e}")))?;
        file.lock_exclusive()
            .map_err(|e| HostAuthorityError::Io(format!("acquire boundary lock: {e}")))?;
        Ok(file)
    }

    fn state_path(&self) -> PathBuf {
        self.authority_dir.join(AUTHORITY_STATE_FILE)
    }

    fn with_exclusive_state<T>(
        &self,
        f: impl FnOnce(&mut Option<PersistedAuthorityState>) -> Result<T, HostAuthorityError>,
    ) -> Result<T, HostAuthorityError> {
        let _proc_lock = self
            .process_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock_file = self.lock_file()?;
        let state_path = self.state_path();
        let mut state_opt = if state_path.exists() {
            let bytes =
                fs::read(&state_path).map_err(|e| HostAuthorityError::AuthorityUnavailable {
                    reason: format!("cannot read persisted authority state: {e}"),
                })?;
            let parsed: PersistedAuthorityState = serde_json::from_slice(&bytes).map_err(|e| {
                HostAuthorityError::AuthorityUnavailable {
                    reason: format!("corrupt persisted authority state: {e}"),
                }
            })?;
            Some(parsed)
        } else {
            None
        };

        let result = f(&mut state_opt);
        if let Some(ref state) = state_opt {
            // Persist updated state (including recorded WriteDenied / RenameDenied audit events!).
            let payload = serde_json::to_vec_pretty(state)
                .map_err(|e| HostAuthorityError::Io(format!("serialize authority state: {e}")))?;
            write_file_atomic(&state_path, &payload)?;
        }
        let _ = lock_file.unlock();
        result
    }

    fn with_exclusive_state_readonly<T>(
        &self,
        f: impl FnOnce(&PersistedAuthorityState) -> Result<T, HostAuthorityError>,
    ) -> Result<T, HostAuthorityError> {
        let _proc_lock = self
            .process_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock_file = self.lock_file()?;
        let state_path = self.state_path();
        let bytes =
            fs::read(&state_path).map_err(|e| HostAuthorityError::AuthorityUnavailable {
                reason: format!("cannot read persisted authority state: {e}"),
            })?;
        let parsed: PersistedAuthorityState = serde_json::from_slice(&bytes).map_err(|e| {
            HostAuthorityError::AuthorityUnavailable {
                reason: format!("corrupt persisted authority state: {e}"),
            }
        })?;
        let result = f(&parsed);
        let _ = lock_file.unlock();
        result
    }
}

/// Optional host-enforced wrapper coupling an embedded [`Mailbox`] with a
/// [`HostLeaseAuthority`].
///
/// Ordinary callers that use [`Mailbox`] directly remain strictly
/// [`LeaseEnforcementMode::AdvisoryOnly`]. Callers that construct a
/// [`HostFencedMailbox`] get mandatory generation-fenced leases synchronized
/// with the embedded mailbox reservation record.
pub struct HostFencedMailbox<'a> {
    mailbox: &'a Mailbox<'a>,
    authority: &'a HostLeaseAuthority,
    session: HostSessionBinding,
}

/// Combined receipt from a host-fenced reservation backed by both the
/// authoritative host lease fence and the embedded mailbox DB/archive record.
#[derive(Debug)]
pub struct HostFencedReservation {
    pub fence: LeaseFenceToken,
    pub mailbox_archive: ArchivePublication,
    pub mailbox_reservation_ids: Vec<i64>,
}

impl<'a> HostFencedMailbox<'a> {
    pub fn bind(
        mailbox: &'a Mailbox<'a>,
        authority: &'a HostLeaseAuthority,
        session: HostSessionBinding,
    ) -> Result<Self, HostAuthorityError> {
        if authority.enforcement_mode() != LeaseEnforcementMode::HostEnforced {
            return Err(HostAuthorityError::Unsupported {
                reason: "HostFencedMailbox requires LeaseEnforcementMode::HostEnforced".to_string(),
            });
        }
        Ok(Self {
            mailbox,
            authority,
            session,
        })
    }

    #[must_use]
    pub fn enforcement_mode(&self) -> LeaseEnforcementMode {
        self.authority.enforcement_mode()
    }

    #[must_use]
    pub const fn session(&self) -> &HostSessionBinding {
        &self.session
    }

    /// Acquire a mandatory host-fenced lease AND record the corresponding
    /// advisory-visible reservation in the embedded [`Mailbox`].
    ///
    /// Host authority admission runs FIRST: if authority is offline, clock is
    /// unavailable, session is revoked, or another principal holds the
    /// canonical object, the call fails closed immediately without touching the
    /// mailbox or downgrading to advisory mode.
    pub async fn reserve_fenced(
        &self,
        cx: &Cx,
        resource_path: &Path,
        ttl_seconds: i64,
        reason: &str,
        idempotency_key: Option<&str>,
    ) -> Result<HostFencedReservation, HostAuthorityError> {
        let fence = self
            .authority
            .acquire_lease(&self.session, resource_path, ttl_seconds)?;
        let path_slice = [fence.canonical_rel_path.as_str()];
        let req = ReservationRequest {
            paths: &path_slice,
            ttl_seconds,
            exclusive: true,
            reason,
            idempotency_key,
        };
        let outcome = self.mailbox.reserve(cx, &req).await;
        match outcome {
            Outcome::Ok(Published { value, archive }) => {
                let ids = match value {
                    IdempotentOutcome::Fresh(rows) | IdempotentOutcome::Replayed(rows) => {
                        rows.into_iter().filter_map(|r| r.id).collect()
                    }
                    IdempotentOutcome::Conflict(msg) => {
                        let _ = self.authority.release_lease(&self.session, &fence);
                        return Err(HostAuthorityError::Mailbox(format!(
                            "idempotency conflict during fenced reservation: {msg:?}"
                        )));
                    }
                };
                Ok(HostFencedReservation {
                    fence,
                    mailbox_archive: archive,
                    mailbox_reservation_ids: ids,
                })
            }
            Outcome::Err(MailboxError::Database(err)) => {
                let _ = self.authority.release_lease(&self.session, &fence);
                Err(HostAuthorityError::Mailbox(err.to_string()))
            }
            Outcome::Err(err) => {
                let _ = self.authority.release_lease(&self.session, &fence);
                Err(HostAuthorityError::Mailbox(err.to_string()))
            }
            Outcome::Cancelled(reason) => {
                let _ = self.authority.release_lease(&self.session, &fence);
                Err(HostAuthorityError::Mailbox(format!(
                    "cancelled: {reason:?}"
                )))
            }
            Outcome::Panicked(payload) => {
                let _ = self.authority.release_lease(&self.session, &fence);
                Err(HostAuthorityError::Mailbox(format!(
                    "panicked: {payload:?}"
                )))
            }
        }
    }

    pub fn prepare_write(
        &self,
        token: LeaseFenceToken,
        requested_path: impl AsRef<Path>,
        payload: Vec<u8>,
    ) -> PreparedProtectedWrite {
        self.authority
            .prepare_protected_write(token, requested_path, payload)
    }

    pub fn commit_write(
        &self,
        prepared: &PreparedProtectedWrite,
    ) -> Result<ProtectedWriteReceipt, HostAuthorityError> {
        self.authority
            .commit_protected_write(&self.session, prepared)
    }

    pub fn renew_fenced(
        &self,
        token: &LeaseFenceToken,
        extend_seconds: i64,
    ) -> Result<LeaseFenceToken, HostAuthorityError> {
        self.authority
            .renew_lease(&self.session, token, extend_seconds)
    }

    pub async fn release_fenced(
        &self,
        cx: &Cx,
        token: &LeaseFenceToken,
    ) -> Result<(), HostAuthorityError> {
        self.authority.release_lease(&self.session, token)?;
        let path_slice = [token.canonical_rel_path.as_str()];
        let _ = self.mailbox.release(cx, Some(&path_slice), None).await;
        Ok(())
    }

    pub fn rename_fenced(
        &self,
        token: &LeaseFenceToken,
        from_path: &Path,
        to_path: &Path,
    ) -> Result<LeaseFenceToken, HostAuthorityError> {
        self.authority
            .rename_protected_object(&self.session, token, from_path, to_path)
    }
}

/// Independent audit-history verifier.
///
/// Reconstructs per-`(issuer_id, project_uid, canonical_rel_path)` active lease
/// ownership strictly from the recorded event stream and fails if:
/// - Any `WriteDenied` event has `before_sha256 != after_sha256` (a reported
///   denial that still mutated the object is ALWAYS a failure!).
/// - Any `WriteCommitted` event was authorized by an inactive/revoked session,
///   wrong `issuer_id`, stale/non-current `generation`, wrong principal or
///   incarnation, or expired lease (`timestamp_us >= expires_at_us`).
/// - Final object digests diverge from `expected_final_hashes`.
pub fn verify_host_fencing_history(
    events: &[HostAuthorityEvent],
    expected_final_hashes: &BTreeMap<(String, String), String>,
) -> Result<(), String> {
    #[derive(Clone)]
    struct ActiveLease {
        issuer_id: String,
        generation: u64,
        principal_id: String,
        session_incarnation: String,
        expires_at_us: i64,
    }

    let mut active_sessions: BTreeMap<(String, String, String, String), bool> = BTreeMap::new();
    let mut active_leases: BTreeMap<(String, String, String), ActiveLease> = BTreeMap::new();
    let mut last_hashes: BTreeMap<(String, String), String> = BTreeMap::new();

    for ev in events {
        let sess_key = (
            ev.issuer_id.clone(),
            ev.project_uid.clone(),
            ev.principal_id.clone(),
            ev.session_incarnation.clone(),
        );
        match ev.kind {
            HostAuthorityEventKind::SessionRegistered => {
                active_sessions.insert(sess_key, true);
            }
            HostAuthorityEventKind::SessionRevoked => {
                active_sessions.insert(sess_key, false);
                active_leases.retain(|(iss, proj, _), l| {
                    !(iss == &ev.issuer_id
                        && proj == &ev.project_uid
                        && l.principal_id == ev.principal_id
                        && l.session_incarnation == ev.session_incarnation)
                });
            }
            HostAuthorityEventKind::LeaseGranted | HostAuthorityEventKind::LeaseRenewed => {
                let rel = ev
                    .canonical_rel_path
                    .clone()
                    .ok_or_else(|| format!("seq {} missing canonical_rel_path", ev.seq))?;
                let generation = ev
                    .generation
                    .ok_or_else(|| format!("seq {} missing generation", ev.seq))?;
                let expires_at_us = ev
                    .expires_at_us
                    .ok_or_else(|| format!("seq {} missing expires_at_us", ev.seq))?;
                active_leases.insert(
                    (ev.issuer_id.clone(), ev.project_uid.clone(), rel),
                    ActiveLease {
                        issuer_id: ev.issuer_id.clone(),
                        generation,
                        principal_id: ev.principal_id.clone(),
                        session_incarnation: ev.session_incarnation.clone(),
                        expires_at_us,
                    },
                );
            }
            HostAuthorityEventKind::LeaseReleased | HostAuthorityEventKind::LeaseRevoked => {
                if let Some(rel) = ev.canonical_rel_path.clone() {
                    active_leases.remove(&(ev.issuer_id.clone(), ev.project_uid.clone(), rel));
                }
            }
            HostAuthorityEventKind::ObjectRenamed => {
                let spec = ev
                    .canonical_rel_path
                    .as_deref()
                    .ok_or_else(|| format!("seq {} rename missing path pair", ev.seq))?;
                let (src, dst) = spec
                    .split_once(" -> ")
                    .ok_or_else(|| format!("seq {} malformed rename pair '{spec}'", ev.seq))?;
                active_leases.remove(&(
                    ev.issuer_id.clone(),
                    ev.project_uid.clone(),
                    src.to_string(),
                ));
                let generation = ev
                    .generation
                    .ok_or_else(|| format!("seq {} rename missing generation", ev.seq))?;
                let expires_at_us = ev
                    .expires_at_us
                    .ok_or_else(|| format!("seq {} rename missing expires_at_us", ev.seq))?;
                active_leases.insert(
                    (
                        ev.issuer_id.clone(),
                        ev.project_uid.clone(),
                        dst.to_string(),
                    ),
                    ActiveLease {
                        issuer_id: ev.issuer_id.clone(),
                        generation,
                        principal_id: ev.principal_id.clone(),
                        session_incarnation: ev.session_incarnation.clone(),
                        expires_at_us,
                    },
                );
                last_hashes.remove(&(ev.project_uid.clone(), src.to_string()));
                if let Some(h) = ev.after_sha256.clone() {
                    last_hashes.insert((ev.project_uid.clone(), dst.to_string()), h);
                }
            }
            HostAuthorityEventKind::WriteDenied | HostAuthorityEventKind::RenameDenied => {
                if ev.before_sha256 != ev.after_sha256 {
                    return Err(format!(
                        "seq {}: denied operation mutated object bytes (before={:?}, after={:?})",
                        ev.seq, ev.before_sha256, ev.after_sha256
                    ));
                }
            }
            HostAuthorityEventKind::WriteCommitted => {
                if !active_sessions.get(&sess_key).copied().unwrap_or(false) {
                    return Err(format!(
                        "seq {}: write committed for inactive/unknown session ({}, {}, {})",
                        ev.seq, ev.issuer_id, ev.principal_id, ev.session_incarnation
                    ));
                }
                let rel = ev
                    .canonical_rel_path
                    .clone()
                    .ok_or_else(|| format!("seq {} write missing canonical_rel_path", ev.seq))?;
                let generation = ev
                    .generation
                    .ok_or_else(|| format!("seq {} write missing generation", ev.seq))?;
                let lease = active_leases
                    .get(&(ev.issuer_id.clone(), ev.project_uid.clone(), rel.clone()))
                    .ok_or_else(|| {
                        format!(
                            "seq {}: write committed without active lease for issuer='{}' object='{}'",
                            ev.seq, ev.issuer_id, rel
                        )
                    })?;
                if lease.issuer_id != ev.issuer_id
                    || lease.generation != generation
                    || lease.principal_id != ev.principal_id
                    || lease.session_incarnation != ev.session_incarnation
                {
                    return Err(format!(
                        "seq {}: stale or mismatched write authorization (presented issuer={} gen={} principal={} inc={}, active issuer={} gen={} principal={} inc={})",
                        ev.seq,
                        ev.issuer_id,
                        generation,
                        ev.principal_id,
                        ev.session_incarnation,
                        lease.issuer_id,
                        lease.generation,
                        lease.principal_id,
                        lease.session_incarnation
                    ));
                }
                if ev.timestamp_us >= lease.expires_at_us {
                    return Err(format!(
                        "seq {}: write committed at/after expiry (now={} >= expires={})",
                        ev.seq, ev.timestamp_us, lease.expires_at_us
                    ));
                }
                if let Some(after) = ev.after_sha256.clone() {
                    last_hashes.insert((ev.project_uid.clone(), rel), after);
                }
            }
        }
    }

    for (key, expected_hash) in expected_final_hashes {
        let observed = last_hashes.get(key);
        if observed != Some(expected_hash) {
            return Err(format!(
                "final hash mismatch for project='{}' object='{}': expected {}, observed {:?}",
                key.0, key.1, expected_hash, observed
            ));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn validate_non_empty(field: &'static str, value: &str) -> Result<(), HostAuthorityError> {
    if value.trim().is_empty() {
        return Err(HostAuthorityError::InvalidInput {
            field,
            message: "must not be empty".to_string(),
        });
    }
    Ok(())
}

fn require_state(
    state_opt: &mut Option<PersistedAuthorityState>,
) -> Result<&mut PersistedAuthorityState, HostAuthorityError> {
    state_opt
        .as_mut()
        .ok_or_else(|| HostAuthorityError::AuthorityUnavailable {
            reason: "host lease authority state is uninitialized".to_string(),
        })
}

fn check_issuer(
    state: &PersistedAuthorityState,
    presented_issuer: &str,
    presented_generation: u64,
) -> Result<(), HostAuthorityError> {
    if state.issuer_id != presented_issuer {
        return Err(HostAuthorityError::StaleGeneration {
            presented_issuer: presented_issuer.to_string(),
            presented_generation,
            current_issuer: state.issuer_id.clone(),
            current_generation: None,
        });
    }
    Ok(())
}

fn alloc_generation(state: &mut PersistedAuthorityState) -> Result<u64, HostAuthorityError> {
    let gen_id = state.next_generation;
    state.next_generation =
        gen_id
            .checked_add(1)
            .ok_or_else(|| HostAuthorityError::AuthorityUnavailable {
                reason: "monotonic lease generation counter exhausted".to_string(),
            })?;
    Ok(gen_id)
}

fn session_map_key(project_uid: &str, principal_id: &str, session_incarnation: &str) -> String {
    format!("{project_uid}\0{principal_id}\0{session_incarnation}")
}

fn lease_map_key(project_uid: &str, canonical_rel_path: &str) -> String {
    format!("{project_uid}\0{canonical_rel_path}")
}

fn verify_active_session(
    state: &PersistedAuthorityState,
    session: &HostSessionBinding,
) -> Result<HostSessionBinding, HostAuthorityError> {
    check_issuer(state, &session.issuer_id, 0)?;
    let key = session_map_key(
        &session.project_uid,
        &session.principal_id,
        &session.session_incarnation,
    );
    let Some(record) = state.sessions.get(&key) else {
        return Err(HostAuthorityError::SessionNotActive {
            principal_id: session.principal_id.clone(),
            session_incarnation: session.session_incarnation.clone(),
        });
    };
    if !record.active {
        return Err(HostAuthorityError::SessionNotActive {
            principal_id: session.principal_id.clone(),
            session_incarnation: session.session_incarnation.clone(),
        });
    }
    Ok(record.clone())
}

fn validate_token_ownership_and_liveness(
    state: &PersistedAuthorityState,
    live_session: &HostSessionBinding,
    token: &LeaseFenceToken,
    now_us: i64,
) -> Result<(), HostAuthorityError> {
    if token.issuer_id != state.issuer_id {
        return Err(HostAuthorityError::StaleGeneration {
            presented_issuer: token.issuer_id.clone(),
            presented_generation: token.generation,
            current_issuer: state.issuer_id.clone(),
            current_generation: None,
        });
    }
    if token.project_uid != live_session.project_uid {
        return Err(HostAuthorityError::CrossProjectScope {
            token_project_uid: token.project_uid.clone(),
            target_project_uid: live_session.project_uid.clone(),
        });
    }
    let lease_key = lease_map_key(&token.project_uid, &token.canonical_rel_path);
    let Some(record) = state.leases.get(&lease_key) else {
        return Err(HostAuthorityError::StaleGeneration {
            presented_issuer: token.issuer_id.clone(),
            presented_generation: token.generation,
            current_issuer: state.issuer_id.clone(),
            current_generation: None,
        });
    };
    if record.principal_id != live_session.principal_id
        || record.session_incarnation != live_session.session_incarnation
    {
        return Err(HostAuthorityError::ForeignPrincipal {
            caller_principal: live_session.principal_id.clone(),
            caller_incarnation: live_session.session_incarnation.clone(),
            holder_principal: record.principal_id.clone(),
            generation: record.generation,
        });
    }
    if record.generation != token.generation {
        return Err(HostAuthorityError::StaleGeneration {
            presented_issuer: token.issuer_id.clone(),
            presented_generation: token.generation,
            current_issuer: state.issuer_id.clone(),
            current_generation: Some(record.generation),
        });
    }
    if record.released_at_us.is_some() || record.revoked_at_us.is_some() {
        return Err(HostAuthorityError::LeaseRevoked {
            canonical_rel_path: token.canonical_rel_path.clone(),
            generation: token.generation,
        });
    }
    if now_us >= record.expires_at_us {
        return Err(HostAuthorityError::LeaseExpired {
            canonical_rel_path: token.canonical_rel_path.clone(),
            generation: token.generation,
            expires_at_us: record.expires_at_us,
            now_us,
        });
    }
    Ok(())
}

fn validate_write_boundary(
    state: &PersistedAuthorityState,
    session: &HostSessionBinding,
    token: &LeaseFenceToken,
    requested_path: &Path,
    now_us: i64,
) -> Result<CanonicalResourceObject, HostAuthorityError> {
    let live_session = verify_active_session(state, session)?;
    validate_token_ownership_and_liveness(state, &live_session, token, now_us)?;

    let canonical = resolve_canonical_resource(
        &live_session.project_uid,
        &live_session.project_canonical_root,
        requested_path,
    )?;
    if canonical.canonical_rel_path != token.canonical_rel_path {
        return Err(HostAuthorityError::AliasOrTargetChanged {
            expected_rel_path: token.canonical_rel_path.clone(),
            expected_inode: token.observed_inode,
            observed_rel_path: canonical.canonical_rel_path,
            observed_inode: canonical.observed_inode,
        });
    }
    // Check current persisted lease record's observed inode to catch external
    // rename/swap of the underlying target between grant and commit.
    let lease_key = lease_map_key(&token.project_uid, &token.canonical_rel_path);
    if let Some(record) = state.leases.get(&lease_key)
        && let Some(expected_inode) = record.observed_inode
        && canonical.observed_inode != Some(expected_inode)
    {
        return Err(HostAuthorityError::AliasOrTargetChanged {
            expected_rel_path: token.canonical_rel_path.clone(),
            expected_inode: Some(expected_inode),
            observed_rel_path: canonical.canonical_rel_path,
            observed_inode: canonical.observed_inode,
        });
    }
    Ok(canonical)
}

fn canonical_project_root(project_root: &Path) -> Result<(String, PathBuf), HostAuthorityError> {
    let canonical_root =
        fs::canonicalize(project_root).map_err(|e| HostAuthorityError::InvalidInput {
            field: "project_root",
            message: format!(
                "cannot canonicalize project root '{}': {e}",
                project_root.display()
            ),
        })?;
    let ident = resolve_project_identity(&canonical_root.display().to_string());
    Ok((ident.project_uid, canonical_root))
}

/// Resolve `requested_path` (relative or absolute, including symlinks,
/// dangling symlinks, and `.` / `..`) to its canonical path inside
/// `project_canonical_root`.
pub fn resolve_canonical_resource(
    project_uid: &str,
    project_canonical_root: &Path,
    requested_path: &Path,
) -> Result<CanonicalResourceObject, HostAuthorityError> {
    let mut joined = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        project_canonical_root.join(requested_path)
    };

    // Follow dangling final symlinks explicitly so a dangling symlink pointing
    // outside `project_canonical_root` can never pass as an in-root path.
    for depth in 0..=32 {
        match fs::symlink_metadata(&joined) {
            Ok(meta) if meta.file_type().is_symlink() && !joined.exists() => {
                if depth == 32 {
                    return Err(HostAuthorityError::InvalidInput {
                        field: "resource_path",
                        message: format!(
                            "symlink resolution loop on '{}'",
                            requested_path.display()
                        ),
                    });
                }
                let link_target = fs::read_link(&joined).map_err(|e| {
                    HostAuthorityError::Io(format!("read symlink '{}': {e}", joined.display()))
                })?;
                joined = if link_target.is_absolute() {
                    link_target
                } else if let Some(parent) = joined.parent() {
                    parent.join(link_target)
                } else {
                    project_canonical_root.join(link_target)
                };
            }
            _ => break,
        }
    }

    let resolved_abs = if joined.exists() {
        fs::canonicalize(&joined).map_err(|e| {
            HostAuthorityError::Io(format!(
                "cannot canonicalize target '{}': {e}",
                joined.display()
            ))
        })?
    } else {
        // Walk up until an existing ancestor can be canonicalized, preserving
        // trailing `..` and normal components so symlinked parent dirs resolve
        // before lexical normalization of the non-existent tail.
        let mut cursor = joined.as_path();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !cursor.exists() {
            match cursor.components().next_back() {
                Some(Component::Normal(name)) => tail.push(name.to_os_string()),
                Some(Component::ParentDir) => tail.push(std::ffi::OsString::from("..")),
                Some(Component::CurDir) => {}
                _ => break,
            }
            match cursor.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
                _ => break,
            }
        }
        let mut base = fs::canonicalize(cursor).map_err(|e| {
            HostAuthorityError::Io(format!(
                "cannot canonicalize ancestor '{}' of '{}': {e}",
                cursor.display(),
                joined.display()
            ))
        })?;
        for part in tail.into_iter().rev() {
            base.push(part);
        }
        normalize_lexical_abs(&base)
    };

    let rel = resolved_abs
        .strip_prefix(project_canonical_root)
        .map_err(|_| HostAuthorityError::PathEscapesProjectRoot {
            requested_path: requested_path.display().to_string(),
            project_root: project_canonical_root.display().to_string(),
        })?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    if rel_str.is_empty() {
        return Err(HostAuthorityError::InvalidInput {
            field: "resource_path",
            message: "resource path must identify a file within the project root".to_string(),
        });
    }

    let observed_inode = file_inode(&resolved_abs);
    Ok(CanonicalResourceObject {
        project_uid: project_uid.to_string(),
        canonical_rel_path: rel_str,
        canonical_abs_path: resolved_abs,
        observed_inode,
    })
}

fn normalize_lexical_abs(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(unix)]
fn file_inode(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_inode(_path: &Path) -> Option<(u64, u64)> {
    None
}

fn sha256_file_if_exists(path: &Path) -> Result<Option<String>, HostAuthorityError> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|e| {
        HostAuthorityError::Io(format!("read target '{}' for digest: {e}", path.display()))
    })?;
    Ok(Some(hex::encode(Sha256::digest(&bytes))))
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), HostAuthorityError> {
    let parent = path.parent().ok_or_else(|| {
        HostAuthorityError::Io(format!(
            "target path '{}' has no parent directory",
            path.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|e| HostAuthorityError::Io(e.to_string()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".am-fenced-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| HostAuthorityError::Io(format!("create atomic temp file: {e}")))?;
    tmp.write_all(bytes)
        .map_err(|e| HostAuthorityError::Io(format!("write atomic temp file: {e}")))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| HostAuthorityError::Io(format!("fsync atomic temp file: {e}")))?;
    tmp.persist(path).map_err(|e| {
        HostAuthorityError::Io(format!(
            "atomic rename to '{}' failed: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_event(
    state: &mut PersistedAuthorityState,
    kind: HostAuthorityEventKind,
    timestamp_us: i64,
    project_uid: &str,
    principal_id: &str,
    session_incarnation: &str,
    canonical_rel_path: Option<String>,
    generation: Option<u64>,
    expires_at_us: Option<i64>,
    before_sha256: Option<String>,
    after_sha256: Option<String>,
    outcome: &str,
) {
    let seq = state.next_event_seq;
    state.next_event_seq = seq.saturating_add(1);
    state.events.push(HostAuthorityEvent {
        seq,
        issuer_id: state.issuer_id.clone(),
        kind,
        timestamp_us,
        project_uid: project_uid.to_string(),
        principal_id: principal_id.to_string(),
        session_incarnation: session_incarnation.to_string(),
        canonical_rel_path,
        generation,
        expires_at_us,
        before_sha256,
        after_sha256,
        outcome: outcome.to_string(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI64;

    fn test_clock(start_us: i64) -> (Arc<AtomicI64>, MailboxClock) {
        let now = Arc::new(AtomicI64::new(start_us));
        let shared = Arc::clone(&now);
        let clock = MailboxClock::new(move || {
            let v = shared.load(Ordering::Acquire);
            (v > 0).then_some(v)
        });
        (now, clock)
    }

    #[test]
    fn gh430_display_name_reuse_and_foreign_renew_release_refused_without_ownership_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("project-a");
        fs::create_dir_all(proj.join("src")).expect("mkdir src");
        fs::write(proj.join("src/lib.rs"), b"initial\n").expect("seed file");

        let (_now, clock) = test_clock(1_700_000_000_000_000);
        let auth = HostLeaseAuthority::open(dir.path().join("auth"), "issuer-alpha", clock)
            .expect("open authority");
        assert_eq!(auth.enforcement_mode(), LeaseEnforcementMode::HostEnforced);

        let sess_a = auth
            .register_session(&proj, "principal-a", "inc-a-1", "BlueLake")
            .expect("register session A");

        // Second authenticated session attempting to reuse BlueLake must be refused.
        let reuse_err = auth
            .register_session(&proj, "principal-b", "inc-b-1", "BlueLake")
            .expect_err("display name reuse must fail closed");
        assert!(matches!(
            reuse_err,
            HostAuthorityError::DisplayNameBoundToOtherSession { .. }
        ));

        // Legitimate second session with its own display name registers cleanly.
        let sess_b = auth
            .register_session(&proj, "principal-b", "inc-b-1", "GreenCastle")
            .expect("register session B");

        let token_a = auth
            .acquire_lease(&sess_a, Path::new("src/lib.rs"), 60)
            .expect("A acquires lease");
        assert_eq!(token_a.generation, 1);

        // B cannot renew or release A's lease.
        let renew_err = auth
            .renew_lease(&sess_b, &token_a, 120)
            .expect_err("foreign renew must fail");
        assert!(matches!(
            renew_err,
            HostAuthorityError::ForeignPrincipal { .. }
        ));
        let release_err = auth
            .release_lease(&sess_b, &token_a)
            .expect_err("foreign release must fail");
        assert!(matches!(
            release_err,
            HostAuthorityError::ForeignPrincipal { .. }
        ));

        // A still owns the lease and commits cleanly.
        let prepared = auth.prepare_protected_write(
            token_a,
            Path::new("src/lib.rs"),
            b"written-by-a\n".to_vec(),
        );
        let receipt = auth
            .commit_protected_write(&sess_a, &prepared)
            .expect("A still owns lease");
        assert_eq!(receipt.generation, 1);
        assert_eq!(
            fs::read(proj.join("src/lib.rs")).unwrap(),
            b"written-by-a\n"
        );
    }

    #[test]
    fn gh430_expiry_boundary_reacquisition_restart_and_delayed_writer_fenced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("project-race");
        fs::create_dir_all(proj.join("src")).expect("mkdir src");
        let file = proj.join("src/state.txt");
        fs::write(&file, b"v0\n").expect("seed v0");

        let start = 1_700_000_000_000_000_i64;
        let (now, clock) = test_clock(start);
        let auth_dir = dir.path().join("auth");
        let auth = HostLeaseAuthority::open(&auth_dir, "issuer-race", clock).expect("open");

        let sess_a = auth
            .register_session(&proj, "principal-a", "inc-a-1", "Alpha")
            .expect("sess A");
        let sess_b = auth
            .register_session(&proj, "principal-b", "inc-b-1", "Beta")
            .expect("sess B");

        let token_a = auth
            .acquire_lease(&sess_a, Path::new("src/state.txt"), 10)
            .expect("A acquires gen 1");
        assert_eq!(token_a.generation, 1);
        assert_eq!(token_a.expires_at_us, start + 10_000_000);

        // Stage A's write and pause BEFORE commit!
        let delayed_write_a = auth.prepare_protected_write(
            token_a.clone(),
            Path::new("src/state.txt"),
            b"STALE-A\n".to_vec(),
        );

        // One microsecond before expiry, B still conflicts.
        now.store(token_a.expires_at_us - 1, Ordering::Release);
        assert!(matches!(
            auth.acquire_lease(&sess_b, Path::new("src/state.txt"), 30),
            Err(HostAuthorityError::LeaseConflict {
                holder_generation: 1,
                ..
            })
        ));

        // At exact expiry boundary (`now == expires_at_us`), A is expired and B reacquires gen 2.
        now.store(token_a.expires_at_us, Ordering::Release);
        let token_b = auth
            .acquire_lease(&sess_b, Path::new("src/state.txt"), 30)
            .expect("B acquires gen 2 at expiry");
        assert_eq!(token_b.generation, 2);

        // B writes v1 cleanly.
        let write_b = auth.prepare_protected_write(
            token_b.clone(),
            Path::new("src/state.txt"),
            b"v1-by-b\n".to_vec(),
        );
        let receipt_b = auth
            .commit_protected_write(&sess_b, &write_b)
            .expect("B commits v1");
        assert_eq!(receipt_b.generation, 2);
        drop(auth);

        // Simulate host restart with fresh authority instance loaded from disk.
        let (now2, clock2) = test_clock(token_a.expires_at_us + 500);
        let auth_restarted =
            HostLeaseAuthority::open(&auth_dir, "issuer-race", clock2).expect("reopen");
        // Delayed A resumes after restart -> MUST fail closed without modifying file!
        let stale_err = auth_restarted
            .commit_protected_write(&sess_a, &delayed_write_a)
            .expect_err("delayed writer A must be fenced after B reacquired & restart");
        assert!(matches!(
            stale_err,
            HostAuthorityError::ForeignPrincipal { generation: 2, .. }
                | HostAuthorityError::StaleGeneration { .. }
        ));
        assert_eq!(
            fs::read(&file).unwrap(),
            b"v1-by-b\n",
            "stale write must leave B's committed bytes untouched"
        );

        // Even if B releases and A reacquires, generation is 3 (never recycled to 1) and old token_a stays rejected.
        auth_restarted
            .release_lease(&sess_b, &token_b)
            .expect("B releases gen 2");
        let token_a_new = auth_restarted
            .acquire_lease(&sess_a, Path::new("src/state.txt"), 30)
            .expect("A reacquires gen 3");
        assert_eq!(token_a_new.generation, 3);
        let recycled_err = auth_restarted
            .commit_protected_write(&sess_a, &delayed_write_a)
            .expect_err("old gen 1 token must stay rejected even after A reacquires gen 3");
        assert!(matches!(
            recycled_err,
            HostAuthorityError::StaleGeneration {
                presented_generation: 1,
                current_generation: Some(3),
                ..
            }
        ));
        assert_eq!(fs::read(&file).unwrap(), b"v1-by-b\n");

        // Advance time slightly and commit with gen 3.
        now2.store(token_a.expires_at_us + 1000, Ordering::Release);
        let write_a3 = auth_restarted.prepare_protected_write(
            token_a_new,
            Path::new("src/state.txt"),
            b"v2-by-a-gen3\n".to_vec(),
        );
        let receipt_a3 = auth_restarted
            .commit_protected_write(&sess_a, &write_a3)
            .expect("gen 3 commits");

        let events = auth_restarted.audit_history().expect("history");
        let mut expected = BTreeMap::new();
        expected.insert(
            (sess_a.project_uid.clone(), "src/state.txt".to_string()),
            receipt_a3.after_sha256,
        );
        verify_host_fencing_history(&events, &expected).expect("valid audit history passes");
    }

    #[test]
    fn gh430_cross_issuer_same_generation_and_history_checker_negative_controls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("project-iss");
        fs::create_dir_all(proj.join("src")).expect("mkdir");
        fs::write(proj.join("src/data.txt"), b"orig\n").expect("seed");

        let (_now1, clock1) = test_clock(1_700_000_000_000_000);
        let (_now2, clock2) = test_clock(1_700_000_000_000_000);
        let auth1 =
            HostLeaseAuthority::open(dir.path().join("auth-1"), "issuer-one", clock1).expect("a1");
        let auth2 =
            HostLeaseAuthority::open(dir.path().join("auth-2"), "issuer-two", clock2).expect("a2");

        let s1 = auth1
            .register_session(&proj, "p1", "inc-1", "Worker")
            .expect("s1");
        let s2 = auth2
            .register_session(&proj, "p1", "inc-1", "Worker")
            .expect("s2");

        let t1 = auth1
            .acquire_lease(&s1, Path::new("src/data.txt"), 60)
            .expect("t1 gen 1");
        let t2 = auth2
            .acquire_lease(&s2, Path::new("src/data.txt"), 60)
            .expect("t2 gen 1");
        assert_eq!(t1.generation, 1);
        assert_eq!(t2.generation, 1);

        // Presenting issuer-one's gen 1 token against issuer-two MUST fail!
        let cross =
            auth2.prepare_protected_write(t1, Path::new("src/data.txt"), b"evil\n".to_vec());
        let err = auth2
            .commit_protected_write(&s2, &cross)
            .expect_err("same generation from different issuer must be rejected");
        assert!(matches!(
            err,
            HostAuthorityError::StaleGeneration {
                presented_generation: 1,
                ..
            }
        ));
        assert_eq!(fs::read(proj.join("src/data.txt")).unwrap(), b"orig\n");

        // History verifier negative control 1: denied write with changed bytes MUST fail even if final content matches.
        let mut bad_events = auth2.audit_history().expect("history");
        let denied = bad_events
            .iter_mut()
            .find(|e| e.kind == HostAuthorityEventKind::WriteDenied)
            .expect("denied event recorded");
        denied.after_sha256 = Some("deadbeef".to_string());
        let check_err = verify_host_fencing_history(&bad_events, &BTreeMap::new())
            .expect_err("denial with changed bytes must fail verifier");
        assert!(
            check_err.contains("denied operation mutated object bytes"),
            "{check_err}"
        );

        // History verifier negative control 2: fabricated WriteCommitted under stale generation MUST fail.
        let mut stale_events = auth2.audit_history().expect("history");
        stale_events.push(HostAuthorityEvent {
            seq: 999,
            issuer_id: "issuer-two".to_string(),
            kind: HostAuthorityEventKind::WriteCommitted,
            timestamp_us: 1_700_000_000_000_100,
            project_uid: s2.project_uid,
            principal_id: s2.principal_id,
            session_incarnation: s2.session_incarnation,
            canonical_rel_path: Some("src/data.txt".to_string()),
            generation: Some(99),
            expires_at_us: Some(t2.expires_at_us),
            before_sha256: None,
            after_sha256: Some("abc".to_string()),
            outcome: "committed".to_string(),
        });
        let stale_check = verify_host_fencing_history(&stale_events, &BTreeMap::new())
            .expect_err("stale generation commit in history must fail verifier");
        assert!(stale_check.contains("stale or mismatched"), "{stale_check}");
    }

    #[test]
    fn gh430_authority_loss_clock_loss_unsupported_and_alias_rename_semantics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("project-alias");
        let other_proj = dir.path().join("project-other");
        fs::create_dir_all(proj.join("src")).expect("mkdir src");
        fs::create_dir_all(other_proj.join("src")).expect("mkdir other");
        fs::write(proj.join("src/target.txt"), b"base\n").expect("seed target");
        fs::write(proj.join("src/other.txt"), b"other\n").expect("seed other");

        let (now, clock) = test_clock(1_700_000_000_000_000);
        let auth = HostLeaseAuthority::open(dir.path().join("auth"), "issuer-alias", clock.clone())
            .expect("open");

        let sess = auth
            .register_session(&proj, "p-main", "inc-1", "Main")
            .expect("sess");
        let sess_other_proj = auth
            .register_session(&other_proj, "p-main", "inc-1", "Main")
            .expect("same principal/name allowed in independent project");
        assert_ne!(sess.project_uid, sess_other_proj.project_uid);

        // Acquire via dotted alias; verify cross-project token fails closed.
        let tok = auth
            .acquire_lease(&sess, Path::new("./src/./target.txt"), 60)
            .expect("acquire via alias");
        assert_eq!(tok.canonical_rel_path, "src/target.txt");
        let cross_proj = auth.prepare_protected_write(
            tok.clone(),
            Path::new("src/target.txt"),
            b"cross\n".to_vec(),
        );
        assert!(matches!(
            auth.commit_protected_write(&sess_other_proj, &cross_proj),
            Err(HostAuthorityError::CrossProjectScope { .. })
        ));

        // Symlink alias resolves to same canonical object & conflicts with another principal.
        #[cfg(unix)]
        {
            let link = proj.join("alias-target.txt");
            std::os::unix::fs::symlink(proj.join("src/target.txt"), &link).expect("symlink");
            let sess2 = auth
                .register_session(&proj, "p-peer", "inc-2", "Peer")
                .expect("peer");
            assert!(matches!(
                auth.acquire_lease(&sess2, &link, 60),
                Err(HostAuthorityError::LeaseConflict { .. })
            ));

            // Swapping the symlink alias to point at another file BEFORE commit fails closed at boundary!
            let swapped_write = auth.prepare_protected_write(
                tok.clone(),
                &link,
                b"should-not-hit-other\n".to_vec(),
            );
            let link_tmp = proj.join("alias-target-new.txt");
            std::os::unix::fs::symlink(proj.join("src/other.txt"), &link_tmp)
                .expect("symlink other");
            fs::rename(&link_tmp, &link).expect("swap symlink atomically");
            let alias_err = auth
                .commit_protected_write(&sess, &swapped_write)
                .expect_err("symlink swap at commit boundary must fail closed");
            assert!(matches!(
                alias_err,
                HostAuthorityError::AliasOrTargetChanged { .. }
            ));
            assert_eq!(
                fs::read(proj.join("src/other.txt")).unwrap(),
                b"other\n",
                "swapped target must remain untouched"
            );
        }

        // Offline authority fails closed (never downgrades to advisory).
        auth.set_available(false);
        let offline_write = auth.prepare_protected_write(
            tok.clone(),
            Path::new("src/target.txt"),
            b"offline\n".to_vec(),
        );
        assert!(matches!(
            auth.commit_protected_write(&sess, &offline_write),
            Err(HostAuthorityError::AuthorityUnavailable { .. })
        ));
        assert_eq!(fs::read(proj.join("src/target.txt")).unwrap(), b"base\n");
        auth.set_available(true);

        // Unavailable clock fails closed (never falls back to wall clock or advisory).
        now.store(0, Ordering::Release);
        assert!(matches!(
            auth.commit_protected_write(&sess, &offline_write),
            Err(HostAuthorityError::ClockUnavailable { .. })
        ));
        assert_eq!(fs::read(proj.join("src/target.txt")).unwrap(), b"base\n");
        now.store(1_700_000_000_000_500, Ordering::Release);

        // Unsupported host enforcement handle fails closed and reports AdvisoryOnly.
        let unsup = HostLeaseAuthority::unsupported(dir.path().join("unsup"), clock);
        assert_eq!(unsup.enforcement_mode(), LeaseEnforcementMode::AdvisoryOnly);
        assert!(matches!(
            unsup.register_session(&proj, "p1", "inc-1", "X"),
            Err(HostAuthorityError::Unsupported { .. })
        ));

        // Authorized rename fences old token and issues fresh generation bound to new path.
        let renamed_tok = auth
            .rename_protected_object(
                &sess,
                &tok,
                Path::new("src/target.txt"),
                Path::new("src/renamed.txt"),
            )
            .expect("rename succeeds");
        assert_eq!(renamed_tok.canonical_rel_path, "src/renamed.txt");
        assert!(renamed_tok.generation > tok.generation);
        // Old token against old path is fenced.
        assert!(matches!(
            auth.commit_protected_write(&sess, &offline_write),
            Err(HostAuthorityError::LeaseRevoked { .. })
        ));
        // New token commits cleanly to renamed path.
        let renamed_write = auth.prepare_protected_write(
            renamed_tok,
            Path::new("src/renamed.txt"),
            b"after-rename\n".to_vec(),
        );
        auth.commit_protected_write(&sess, &renamed_write)
            .expect("write to renamed path succeeds");
        assert_eq!(
            fs::read(proj.join("src/renamed.txt")).unwrap(),
            b"after-rename\n"
        );
    }
}
