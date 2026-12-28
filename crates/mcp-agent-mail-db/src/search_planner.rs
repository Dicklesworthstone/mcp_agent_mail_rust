//! Global query planner for unified search across messages, agents, and projects.
//!
//! Converts a [`SearchQuery`] into SQL + params, supporting:
//! - Faceted filtering (importance, direction, time range, project, agent, thread)
//! - Stable SQL fallback ordering for searches handled outside the primary index
//! - Stable cursor-based pagination using (score, id)
//! - Query explain output for debugging/trust
//! - Permission-aware visibility with contact-policy enforcement
//! - Field-level redaction with deterministic audit events

#![allow(clippy::module_name_repetitions)]

use crate::queries::UNKNOWN_SENDER_DISPLAY;
use crate::query_assistance::QueryAssistance;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

// ────────────────────────────────────────────────────────────────────
// Facets & Filters
// ────────────────────────────────────────────────────────────────────

/// What kind of entity to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DocKind {
    #[default]
    Message,
    Agent,
    Project,
    Thread,
}

impl DocKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Agent => "agent",
            Self::Project => "project",
            Self::Thread => "thread",
        }
    }
}

/// Message importance levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Importance {
    Low,
    Normal,
    High,
    Urgent,
}

impl Importance {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }

    /// Parse from a string (case-insensitive).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }
}

/// Message direction relative to an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Inbox,
    Outbox,
}

/// Time range filter (inclusive bounds, microsecond timestamps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TimeRange {
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
}

impl TimeRange {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.min_ts.is_none() && self.max_ts.is_none()
    }
}

/// Ranking strategy for search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RankingMode {
    /// Backend relevance (default).
    #[default]
    Relevance,
    /// Most recent first.
    Recency,
    /// Oldest first: the oldest matches, not the newest page reversed.
    Oldest,
}

// ────────────────────────────────────────────────────────────────────
// Scope & Redaction
// ────────────────────────────────────────────────────────────────────

/// Visibility scope policy for search results.
///
/// Controls how aggressively the planner enforces contact-policy and
/// project-visibility rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScopePolicy {
    /// No visibility enforcement — return all matches.
    /// Suitable for operator/admin dashboards.
    #[default]
    Unrestricted,

    /// Restrict results to projects the caller belongs to.
    /// Messages from agents with `block_all` or `contacts_only` policy
    /// (when the caller lacks an approved contact link) are excluded.
    CallerScoped {
        /// The caller's agent name (used to resolve identity + links).
        caller_agent: String,
    },

    /// Restrict to an explicit set of project IDs.
    /// Useful for pre-computed access lists.
    ProjectSet { allowed_project_ids: Vec<i64> },
}

impl ScopePolicy {
    /// Whether this policy requires any visibility filtering.
    #[must_use]
    pub const fn is_restricted(&self) -> bool {
        !matches!(self, Self::Unrestricted)
    }
}

/// Controls which fields are redacted in search results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionConfig {
    /// Replace message body/snippet with placeholder text.
    pub redact_body: bool,
    /// Remove sender/recipient agent names from results.
    pub redact_agent_names: bool,
    /// Remove thread IDs from results.
    pub redact_thread_ids: bool,
    /// Placeholder text for redacted fields.
    pub placeholder: String,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            redact_body: false,
            redact_agent_names: false,
            redact_thread_ids: false,
            placeholder: "[redacted]".to_string(),
        }
    }
}

impl RedactionConfig {
    /// Standard redaction for cross-project results where contact policy blocks visibility.
    #[must_use]
    pub fn contact_blocked() -> Self {
        Self {
            redact_body: true,
            redact_agent_names: false,
            redact_thread_ids: true,
            placeholder: "[content hidden — contact policy]".to_string(),
        }
    }

    /// Strict redaction for results that should be almost entirely hidden.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            redact_body: true,
            redact_agent_names: true,
            redact_thread_ids: true,
            placeholder: "[redacted]".to_string(),
        }
    }

    /// Whether any redaction is configured.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.redact_body || self.redact_agent_names || self.redact_thread_ids
    }
}

/// Audit entry for a search result that was filtered or redacted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchAuditEntry {
    /// What happened to the result.
    pub action: AuditAction,
    /// The document kind that was affected.
    pub doc_kind: DocKind,
    /// The ID of the affected document (message/agent/project).
    pub doc_id: i64,
    /// The project ID where the document lives.
    pub project_id: Option<i64>,
    /// Why this action was taken.
    pub reason: String,
    /// The scope policy that triggered this.
    pub policy: String,
}

/// What happened to a search result during visibility enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    /// Result was completely excluded from response.
    Denied,
    /// Result was included but with redacted fields.
    Redacted,
}

impl AuditAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Redacted => "redacted",
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// SearchQuery
// ────────────────────────────────────────────────────────────────────

/// Maximum number of rows any single Search V3 planner request may materialize.
///
/// MCP tools can expose smaller returned-row caps while using the extra headroom
/// for offset pagination windows.
pub const SEARCH_QUERY_LIMIT_MAX: usize = 5_000;

/// Which message text fields the words of a query must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextFieldScope {
    /// Each word may match the subject or the body.
    #[default]
    SubjectAndBody,
    /// Every word must match the subject.
    Subject,
    /// Every word must match the body.
    Body,
}

/// A structured search query with optional facets, pagination, and ranking.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Free-text query string for the selected search backend or SQL fallback.
    pub text: String,

    /// Message fields the text must match. Semantic retrieval cannot honour
    /// a narrower scope, so a scoped query runs on the lexical tier.
    #[serde(default)]
    pub text_fields: TextFieldScope,

    /// Entity kind to search. Default: `Message`.
    #[serde(default)]
    pub doc_kind: DocKind,

    // ── Scope ──────────────────────────────────────────────────────
    /// Restrict to a single project.
    pub project_id: Option<i64>,

    /// Search across all projects linked to a product.
    pub product_id: Option<i64>,

    // ── Facets (message-specific) ──────────────────────────────────
    /// Filter by importance levels.
    #[serde(default)]
    pub importance: Vec<Importance>,

    /// Filter by message direction (requires `agent_name`).
    pub direction: Option<Direction>,

    /// Filter by agent name (sender for outbox, recipient for inbox).
    pub agent_name: Option<String>,

    /// Filter by thread ID.
    pub thread_id: Option<String>,

    /// Filter by `ack_required` flag.
    pub ack_required: Option<bool>,

    /// Filter by creation time range.
    #[serde(default)]
    pub time_range: TimeRange,

    // ── Ranking & Pagination ───────────────────────────────────────
    /// How to rank results.
    #[serde(default)]
    pub ranking: RankingMode,

    /// Maximum results to return (clamped to `1..=SEARCH_QUERY_LIMIT_MAX`).
    pub limit: Option<usize>,

    /// Cursor for stable pagination (opaque token from previous result).
    pub cursor: Option<String>,

    /// Whether to include explain metadata in results.
    #[serde(default)]
    pub explain: bool,

    // ── Visibility & Redaction ─────────────────────────────────────
    /// Scope policy controlling result visibility.
    #[serde(default)]
    pub scope: ScopePolicy,

    /// Redaction configuration for restricted results.
    /// If `None`, default redaction rules apply based on scope policy.
    pub redaction: Option<RedactionConfig>,
}

impl SearchQuery {
    /// Create a simple text search for messages within a project.
    #[must_use]
    pub fn messages(text: impl Into<String>, project_id: i64) -> Self {
        Self {
            text: text.into(),
            doc_kind: DocKind::Message,
            project_id: Some(project_id),
            ..Default::default()
        }
    }

    /// Create a product-wide message search.
    #[must_use]
    pub fn product_messages(text: impl Into<String>, product_id: i64) -> Self {
        Self {
            text: text.into(),
            doc_kind: DocKind::Message,
            product_id: Some(product_id),
            ..Default::default()
        }
    }

    /// Create an agent search within a project.
    #[must_use]
    pub fn agents(text: impl Into<String>, project_id: i64) -> Self {
        Self {
            text: text.into(),
            doc_kind: DocKind::Agent,
            project_id: Some(project_id),
            ..Default::default()
        }
    }

    /// Create a project search.
    #[must_use]
    pub fn projects(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            doc_kind: DocKind::Project,
            ..Default::default()
        }
    }

    /// Effective limit, clamped to `1..=SEARCH_QUERY_LIMIT_MAX` to support deep pagination offsets
    /// without risking `DoS` via massive result sets.
    #[must_use]
    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(50).clamp(1, SEARCH_QUERY_LIMIT_MAX)
    }

    /// Convert query facets to a [`SearchFilter`] for cache key construction.
    #[must_use]
    pub fn to_search_filter(&self) -> mcp_agent_mail_core::SearchFilter {
        use mcp_agent_mail_core::{DateRange, ImportanceFilter, SearchFilter};

        let importance = if self.importance.is_empty() {
            None
        } else {
            // Map the first importance level to the filter enum.
            // Multiple levels are rare; first element is the dominant filter.
            Some(match self.importance[0] {
                Importance::Low => ImportanceFilter::Low,
                Importance::Normal => ImportanceFilter::Normal,
                Importance::High => ImportanceFilter::High,
                Importance::Urgent => ImportanceFilter::Urgent,
            })
        };

        let date_range = if self.time_range.is_empty() {
            None
        } else {
            Some(DateRange {
                start: self.time_range.min_ts,
                end: self.time_range.max_ts,
            })
        };

        let mut filter = SearchFilter {
            sender: None,
            agent: None,
            project_id: self.project_id,
            date_range,
            importance,
            thread_id: self.thread_id.clone(),
            doc_kind: None, // doc_kind is part of the query text normalization, not filter
        };

        // If direction is Outbox, agent_name refers to the sender.
        // Otherwise (Inbox or None), it refers to an agent identity generally.
        if let Some(ref name) = self.agent_name {
            if self.direction == Some(Direction::Outbox) {
                filter.sender = Some(name.clone());
            } else {
                filter.agent = Some(name.clone());
            }
        }

        filter
    }
}

// ────────────────────────────────────────────────────────────────────
// SearchCursor — stable pagination token
// ────────────────────────────────────────────────────────────────────

/// Cursor for stable pagination, encoding the last-seen (score, id) pair.
///
/// Format: `s<score_bits_hex>:i<id>` where score is the IEEE 754 bits of the f64.
/// This makes the cursor deterministic and order-preserving.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchCursor {
    pub score: f64,
    pub id: i64,
}

impl SearchCursor {
    /// Encode as an opaque string token.
    #[must_use]
    pub fn encode(&self) -> String {
        let bits = self.score.to_bits();
        format!("s{bits:016x}:i{}", self.id)
    }

    /// Decode from an opaque string token.
    #[must_use]
    pub fn decode(token: &str) -> Option<Self> {
        if token.len() > 128 {
            return None;
        }
        let (score_part, id_part) = token.split_once(":i")?;
        let hex = score_part.strip_prefix('s')?;
        let bits = u64::from_str_radix(hex, 16).ok()?;
        let score = f64::from_bits(bits);
        // Reject non-finite scores (NaN/Infinity from crafted tokens) —
        // they cause silent pagination failure in SQL comparisons.
        if !score.is_finite() {
            return None;
        }
        let id = id_part.parse::<i64>().ok()?;
        Some(Self { score, id })
    }
}

/// Binds a public message-search cursor to its request and mailbox read route.
///
/// The tag prevents accidental replay in another scope. Result authorization
/// still comes from the resolved project and the search query.
pub struct MessageSearchCursorScope {
    route: &'static str,
    tag: String,
}

impl MessageSearchCursorScope {
    /// Capability announced by servers that validate scoped continuations.
    pub const CAPABILITY: &'static str = "scoped_query_v2";

    const LIVE: &'static str = "ml2";
    const SNAPSHOT: &'static str = "ms2";
    const PRODUCT_LIVE: &'static str = "pl2";
    const PRODUCT_SNAPSHOT: &'static str = "ps2";

    #[must_use]
    pub fn live(
        project_id: i64,
        database_path: &Path,
        query: &SearchQuery,
        recipient_kind: Option<&str>,
    ) -> Self {
        Self::new(Self::LIVE, project_id, database_path, query, recipient_kind)
    }

    #[must_use]
    pub fn snapshot(
        project_id: i64,
        project_slug: &str,
        database_path: &Path,
        storage_root: &Path,
        source_kind: &str,
        query: &SearchQuery,
        recipient_kind: Option<&str>,
    ) -> Self {
        let mut scope = Self::new(
            Self::SNAPSHOT,
            project_id,
            database_path,
            query,
            recipient_kind,
        );
        // Legacy archive reconstruction can assign this numeric ID to a
        // different project on the next read. The resolved slug must agree.
        let identity = serde_json::json!({
            "project_slug": project_slug,
            "source_kind": source_kind,
        });
        let mut hash = Sha256::new();
        hash.update(scope.tag.as_bytes());
        hash.update(Sha256::digest(storage_root.as_os_str().as_encoded_bytes()));
        hash.update(identity.to_string().as_bytes());
        scope.tag = hex::encode(hash.finalize());
        scope
    }

    #[must_use]
    pub fn product_live(
        product_uid: &str,
        project_slug: Option<&str>,
        linked_projects: &[crate::ProjectRow],
        database_path: &Path,
        storage_root: &Path,
        query: &SearchQuery,
    ) -> Self {
        Self::new_product(
            Self::PRODUCT_LIVE,
            product_uid,
            project_slug,
            linked_projects,
            database_path,
            storage_root,
            query,
        )
    }

    #[must_use]
    pub fn product_snapshot(
        product_uid: &str,
        project_slug: Option<&str>,
        linked_projects: &[crate::ProjectRow],
        database_path: &Path,
        storage_root: &Path,
        query: &SearchQuery,
    ) -> Self {
        Self::new_product(
            Self::PRODUCT_SNAPSHOT,
            product_uid,
            project_slug,
            linked_projects,
            database_path,
            storage_root,
            query,
        )
    }

    fn new_product(
        route: &'static str,
        product_uid: &str,
        project_slug: Option<&str>,
        linked_projects: &[crate::ProjectRow],
        database_path: &Path,
        storage_root: &Path,
        query: &SearchQuery,
    ) -> Self {
        let mut scope = Self::new(
            route,
            query.product_id.unwrap_or_default(),
            database_path,
            query,
            None,
        );
        // A newly linked project's matches can sort before the saved position.
        // The link query has no ordering guarantee, and reconstruction can
        // assign the same numeric ID to a different project.
        let mut members: Vec<_> = linked_projects
            .iter()
            .map(|project| (project.id, project.slug.as_str()))
            .collect();
        members.sort_unstable();
        members.dedup();
        let identities = serde_json::json!({
            "product_uid": product_uid,
            "project_slug": project_slug,
            "members": members,
        });
        let mut hash = Sha256::new();
        hash.update(scope.tag.as_bytes());
        hash.update(Sha256::digest(storage_root.as_os_str().as_encoded_bytes()));
        hash.update(identities.to_string().as_bytes());
        scope.tag = hex::encode(hash.finalize());
        scope
    }

    fn new(
        route: &'static str,
        project_id: i64,
        database_path: &Path,
        query: &SearchQuery,
        recipient_kind: Option<&str>,
    ) -> Self {
        // Bind every membership, visibility and ordering input. Page size and
        // presentation may change; the position must not enter its own scope.
        // Preserve inline hints, case and quoted whitespace in the query text.
        let mut request = query.clone();
        request.text = request.text.trim().to_string();
        request.limit = None;
        request.cursor = None;
        request.explain = false;
        request
            .importance
            .sort_unstable_by_key(|value| value.as_str());
        request.importance.dedup();
        if let ScopePolicy::ProjectSet {
            allowed_project_ids,
        } = &mut request.scope
        {
            allowed_project_ids.sort_unstable();
            allowed_project_ids.dedup();
        }
        let request = serde_json::json!({
            "query": request,
            "recipient_kind": recipient_kind,
        });
        let mut hash = Sha256::new();
        hash.update(route.as_bytes());
        hash.update(project_id.to_be_bytes());
        // A fixed-width path digest separates the path from the request.
        hash.update(Sha256::digest(database_path.as_os_str().as_encoded_bytes()));
        hash.update(request.to_string().as_bytes());
        Self {
            route,
            tag: hex::encode(hash.finalize()),
        }
    }

    // Detect accidental edits to a valid score or ID as well as scope changes.
    // This checksum is not an authorization check.
    fn position_tag(&self, position: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(self.tag.as_bytes());
        hash.update(position.as_bytes());
        hex::encode(hash.finalize())
    }

    #[must_use]
    pub fn bind(&self, position: &str) -> String {
        format!("{}:{}:{position}", self.route, self.position_tag(position))
    }

    #[must_use]
    pub fn accepts_syntax(token: &str) -> bool {
        Self::parts(token).is_some_and(|(route, _, _)| matches!(route, Self::LIVE | Self::SNAPSHOT))
    }

    #[must_use]
    pub fn accepts_product_syntax(token: &str) -> bool {
        Self::parts(token).is_some_and(|(route, _, _)| {
            matches!(route, Self::PRODUCT_LIVE | Self::PRODUCT_SNAPSHOT)
        })
    }

    #[must_use]
    pub fn is_snapshot_token(token: &str) -> bool {
        Self::parts(token).is_some_and(|(route, _, _)| route == Self::SNAPSHOT)
    }

    #[must_use]
    pub fn position<'a>(&self, token: &'a str) -> Option<&'a str> {
        let (route, tag, position) = Self::parts(token)?;
        (route == self.route && tag == self.position_tag(position)).then_some(position)
    }

    fn parts(token: &str) -> Option<(&str, &str, &str)> {
        if token.len() > 128 {
            return None;
        }
        let (route, rest) = token.split_once(':')?;
        let (tag, position) = rest.split_once(':')?;
        if matches!(
            route,
            Self::LIVE | Self::SNAPSHOT | Self::PRODUCT_LIVE | Self::PRODUCT_SNAPSHOT
        ) && tag.len() == 64
            && tag.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            SearchCursor::decode(position).map(|_| (route, tag, position))
        } else {
            None
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// SearchResult
// ────────────────────────────────────────────────────────────────────

/// A single search result with optional score and explain metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub doc_kind: DocKind,
    pub id: i64,
    pub project_id: Option<i64>,
    pub title: String,
    pub body: String,

    /// Backend-specific relevance score, when the selected engine provides one.
    pub score: Option<f64>,

    // ── Message-specific fields ────────────────────────────────────
    pub importance: Option<String>,
    pub ack_required: Option<bool>,
    pub created_ts: Option<i64>,
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub from_agent: Option<String>,
    pub from_agent_id: Option<i64>,

    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bcc: Option<Vec<String>>,

    // ── Explain metadata (only populated when explain=true) ──────
    /// Concise reason codes explaining why this result ranked here.
    /// Machine-stable identifiers (e.g. `lexical_bm25`, `semantic_cosine`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reason_codes: Vec<String>,

    /// Top score factors with contributions, sorted by abs magnitude.
    /// Each entry: { key, contribution, summary }.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub score_factors: Vec<ScoreFactorSummary>,

    // ── Redaction metadata ────────────────────────────────────────
    /// Whether any fields in this result were redacted.
    #[serde(default)]
    pub redacted: bool,
    /// Human-readable reason for redaction (displayed to user).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction_reason: Option<String>,
}

impl Default for SearchResult {
    fn default() -> Self {
        Self {
            doc_kind: DocKind::Message,
            id: 0,
            project_id: None,
            title: String::new(),
            body: String::new(),
            score: None,
            importance: None,
            ack_required: None,
            created_ts: None,
            thread_id: None,
            topic: None,
            from_agent: None,
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }
    }
}

/// Concise score factor summary for per-result explain output.
/// Designed to be small and safe for JSON response payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreFactorSummary {
    /// Stable key (e.g. `bm25`, `term_coverage`, `cosine`).
    pub key: String,
    /// Numeric contribution to this result's score.
    pub contribution: f64,
    /// Human-readable one-line summary.
    pub summary: String,
}

/// Response from the search planner, including results and pagination info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    /// Ranking actually used, including filter-only queries rewritten to recency.
    #[serde(default)]
    pub ranking: RankingMode,
    pub next_cursor: Option<String>,
    pub explain: Option<QueryExplain>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistance: Option<QueryAssistance>,

    /// Zero-result recovery guidance (populated when results are empty or very low).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<ZeroResultGuidance>,

    /// Audit log of denied/redacted results (empty when scope is unrestricted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit: Vec<SearchAuditEntry>,
}

// ────────────────────────────────────────────────────────────────────
// Zero-result recovery guidance
// ────────────────────────────────────────────────────────────────────

/// Actionable guidance for recovering from zero or low-result searches.
///
/// Generated deterministically from query facets — never leaks restricted data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZeroResultGuidance {
    /// Human-readable summary of why results may be empty.
    pub summary: String,
    /// Ordered list of concrete recovery suggestions.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub suggestions: Vec<RecoverySuggestion>,
}

/// A single actionable suggestion for recovering from a failed search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverySuggestion {
    /// Machine-stable kind (e.g. `broaden_date_range`, `drop_filter`, `switch_mode`).
    pub kind: String,
    /// Human-readable label for the suggestion.
    pub label: String,
    /// Optional description with more detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

// ────────────────────────────────────────────────────────────────────
// QueryExplain — debugging/trust metadata
// ────────────────────────────────────────────────────────────────────

/// Explains how the query was planned and executed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryExplain {
    /// The plan method chosen.
    pub method: String,
    /// The normalized backend query, when one was produced.
    pub normalized_query: Option<String>,
    /// Whether LIKE fallback was used.
    pub used_like_fallback: bool,
    /// Number of active facet filters.
    pub facet_count: usize,
    /// Which facets were applied.
    pub facets_applied: Vec<String>,
    /// The raw SQL executed (for debugging).
    pub sql: String,

    /// Scope policy that was applied.
    #[serde(default = "default_scope_label")]
    pub scope_policy: String,
    /// How many results were denied by visibility rules.
    #[serde(default)]
    pub denied_count: usize,
    /// How many results were redacted (included but with hidden fields).
    #[serde(default)]
    pub redacted_count: usize,
}

fn default_scope_label() -> String {
    "unrestricted".to_string()
}

// ────────────────────────────────────────────────────────────────────
// SearchPlan — intermediate representation
// ────────────────────────────────────────────────────────────────────

/// Intermediate plan produced by the planner before execution.
#[derive(Debug, Clone)]
pub struct SearchPlan {
    pub sql: String,
    pub params: Vec<PlanParam>,
    /// The steps that read the page of a message search in place of `sql`.
    pub(crate) message_keys: Option<MessageKeys>,
    pub method: PlanMethod,
    pub normalized_query: Option<String>,
    pub facets_applied: Vec<String>,
    /// Whether the plan includes scope-enforcement SQL.
    pub scope_enforced: bool,
    /// Label for the scope policy applied.
    pub scope_label: String,
}

/// How the page of a message search is read: first the keys of every match,
/// then, sorted and cut to the page, the messages themselves by their ids.
///
/// `SearchPlan::sql` defines the same page in one statement. The engine sorts
/// whole messages for it and joins the sender of each, about one second for a
/// page out of 15,000 messages; their keys take 15 to 130 milliseconds.
#[derive(Debug, Clone)]
pub(crate) struct MessageKeys {
    /// Yields id, creation time, sender and whether the message is addressed
    /// to `sender` as well.
    pub(crate) sql: String,
    pub(crate) params: Vec<PlanParam>,
    /// Keep only what an agent of this name sent or, where the statement says
    /// so, received.
    pub(crate) sender: Option<String>,
    /// Run the statement for each project of this product, whose number is one
    /// more parameter at its end: without it the engine would search the text
    /// of every message in the mailbox.
    pub(crate) product_id: Option<i64>,
}

/// Whether a message is addressed to an agent, given as a JSON string.
const ADDRESSED_SQL: &str = "instr(lower(COALESCE(m.recipients_json, '')), lower(?)) > 0";

/// Parameter value for a planned SQL query.
#[derive(Debug, Clone)]
pub enum PlanParam {
    Int(i64),
    Text(String),
    Float(f64),
}

/// What query strategy the planner chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMethod {
    /// Text-matched search with relevance ranking in the primary search backend.
    TextMatch,
    /// LIKE fallback (query was malformed or empty after sanitization).
    Like,
    /// No text search, just filter/sort.
    FilterOnly,
    /// Empty query → empty results.
    Empty,
}

impl PlanMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TextMatch => "text_match",
            Self::Like => "like_fallback",
            Self::FilterOnly => "filter_only",
            Self::Empty => "empty",
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// Planner implementation
// ────────────────────────────────────────────────────────────────────

use crate::queries::extract_like_terms;

const SUBJECT_COLUMN: &[&str] = &["m.subject"];
const BODY_COLUMN: &[&str] = &["m.body_md"];
const SUBJECT_AND_BODY_COLUMNS: &[&str] = &["m.subject", "m.body_md"];

/// One condition of a LIKE-planned text query: `needle` must appear (or,
/// when `negated`, must not appear) in at least one of `columns`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LikeCondition {
    needle: String,
    columns: &'static [&'static str],
    negated: bool,
}

impl LikeCondition {
    fn sql(&self, mut bind: impl FnMut(String)) -> String {
        // SQLite LIKE folds ASCII only. For non-ASCII text, use literal GLOB
        // character classes for single-code-point case variants. Escape the
        // query's glob metacharacters before adding the substring wildcards.
        let (operator, pattern) = if self.needle.is_ascii() {
            (
                "LIKE ? ESCAPE '\\'",
                format!("%{}%", crate::queries::like_escape(&self.needle)),
            )
        } else {
            let mut pattern = String::from("*");
            for ch in self.needle.chars() {
                match ch {
                    '*' => pattern.push_str("[*]"),
                    '?' => pattern.push_str("[?]"),
                    '[' => pattern.push_str("[[]"),
                    c => {
                        let (lo, hi, original) = crate::queries::like_case_variants(c);
                        if lo == hi && original.is_none() {
                            pattern.push(c);
                        } else {
                            pattern.push('[');
                            pattern.extend([lo, hi]);
                            pattern.extend(original);
                            pattern.push(']');
                        }
                    }
                }
            }
            pattern.push('*');
            ("GLOB ?", pattern)
        };
        let columns = self
            .columns
            .iter()
            .map(|column| {
                bind(pattern.clone());
                format!("{column} {operator}")
            })
            .collect::<Vec<_>>();
        format!("({})", columns.join(" OR "))
    }
}

/// The legacy candidate scan matches any positive keyword, but an excluded
/// term disqualifies a message even when it also matches a positive keyword.
pub(crate) fn legacy_candidate_like_clause(
    text: &str,
    max_terms: usize,
) -> crate::DbResult<Option<(String, Vec<String>)>> {
    // Preserve the positive keyword cap, but keep scanning for an exclusion
    // after it. Reject excess exclusions explicitly instead of broadening the
    // query or constructing an unbounded SQL expression.
    let mut positive = Vec::new();
    let mut negative = Vec::new();
    let within_budget = visit_like_conditions(text, SUBJECT_AND_BODY_COLUMNS, max_terms, |c| {
        if c.negated {
            push_distinct_condition(&mut negative, c);
            return negative.len() <= max_terms;
        }
        // The legacy API has always admitted any positive keyword, including
        // words inside quotes. A phrase split across lines must stay eligible.
        for needle in extract_like_terms(&c.needle, max_terms) {
            if positive.len() >= max_terms {
                break;
            }
            push_distinct_condition(&mut positive, LikeCondition { needle, ..c });
        }
        true
    });
    if !within_budget {
        return Err(crate::DbError::invalid(
            "query",
            format!("at most {max_terms} excluded terms are supported by SQL search"),
        ));
    }
    if positive.is_empty() {
        return Ok(None);
    }
    let mut patterns = Vec::new();
    let mut bind = |value| patterns.push(value);
    let positives = positive
        .iter()
        .map(|c| c.sql(&mut bind))
        .collect::<Vec<_>>();
    let mut clauses = vec![format!("({})", positives.join(" OR "))];
    for excluded in negative {
        clauses.push(format!("NOT {}", excluded.sql(&mut bind)));
    }
    Ok(Some((clauses.join(" AND "), patterns)))
}

fn push_distinct_condition(terms: &mut Vec<LikeCondition>, condition: LikeCondition) {
    if !terms.iter().any(|seen| {
        seen.columns == condition.columns
            && seen.negated == condition.negated
            && crate::queries::same_like_term(&seen.needle, &condition.needle)
    }) {
        terms.push(condition);
    }
}

/// The Query Help syntax the index honours, for the LIKE plan: `subject:` and
/// `body:` prefixes, `"quoted phrases"`, `NOT x` / `-x`, `AND` (implicit) and
/// a trailing `*` (a substring match already covers a prefix). Other words
/// split on punctuation, as before, each its own condition. `OR` is not
/// supported here and is dropped, as before.
/// Keep scanning for exclusions after the positive keyword budget is full.
/// Exclusions have their own bounded budget; an incomplete exclusion list
/// produces no usable conditions rather than a broader partial query.
fn like_conditions(
    text: &str,
    default_columns: &'static [&'static str],
    max_terms: usize,
) -> Vec<LikeCondition> {
    let mut conditions = Vec::new();
    if max_terms > 0 {
        let mut positive_count = 0;
        let mut negative_count = 0;
        let complete = visit_like_conditions(text, default_columns, max_terms, |c| {
            let negated = c.negated;
            if !negated && positive_count == max_terms {
                return true;
            }
            let previous_len = conditions.len();
            push_distinct_condition(&mut conditions, c);
            if conditions.len() > previous_len {
                if negated {
                    negative_count += 1;
                } else {
                    positive_count += 1;
                }
            }
            negative_count <= max_terms
        });
        if !complete {
            conditions.clear();
        }
    }
    conditions
}

fn visit_like_conditions(
    text: &str,
    default_columns: &'static [&'static str],
    max_terms: usize,
    mut visit: impl FnMut(LikeCondition) -> bool,
) -> bool {
    let mut chars = text.chars().peekable();
    let mut negate_next = false;
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        if chars.peek() == Some(&'-') {
            chars.next();
            negate_next = true;
            continue;
        }
        let mut raw = String::new();
        let mut in_quotes = false;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() && !in_quotes {
                break;
            }
            if c == '"' {
                in_quotes = !in_quotes;
            }
            raw.push(c);
            chars.next();
        }
        match raw.as_str() {
            "NOT" => {
                negate_next = true;
                continue;
            }
            "AND" | "OR" | "NEAR" | "&&" | "||" => continue,
            _ => {}
        }
        let negated = std::mem::take(&mut negate_next);
        let (columns, value) = match raw.split_once(':') {
            Some((field, value)) if field.eq_ignore_ascii_case("subject") => {
                (SUBJECT_COLUMN, value)
            }
            Some((field, value))
                if field.eq_ignore_ascii_case("body") || field.eq_ignore_ascii_case("body_md") =>
            {
                (BODY_COLUMN, value)
            }
            _ => (default_columns, raw.as_str()),
        };
        let needles: Vec<String> = if value.starts_with('"') {
            let phrase = value
                .trim_matches('"')
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            vec![phrase]
        } else {
            extract_like_terms(
                value.trim_end_matches('*'),
                max_terms.saturating_add(usize::from(negated)),
            )
        };
        for needle in needles {
            if needle.chars().count() < 2 {
                continue;
            }
            if !visit(LikeCondition {
                needle,
                columns,
                negated,
            }) {
                return false;
            }
        }
    }
    true
}

/// Plan a search query into SQL + params.
///
/// This function does NOT execute the query — it produces a [`SearchPlan`]
/// that the caller can execute against a database connection.
///
/// **Note:** As of Search V3, this planner only generates LIKE-based SQL
/// for fallback scenarios. Primary text search is handled by the Tantivy
/// engine. The planner is still used for facet-only, cursor pagination,
/// and agent/project searches.
///
/// Scope enforcement via SQL WHERE clauses is applied when the query has
/// a `ProjectSet` scope policy. `CallerScoped` enforcement is deferred
/// to post-processing via [`apply_visibility()`] since it requires
/// agent-identity resolution that the pure planner cannot perform.
#[must_use]
pub fn plan_search(query: &SearchQuery) -> SearchPlan {
    let mut plan = match query.doc_kind {
        DocKind::Message | DocKind::Thread => plan_message_search(query, None),
        DocKind::Agent => plan_agent_search(query),
        DocKind::Project => plan_project_search(query),
    };

    // Use a deterministic "empty result" query for Empty plans with non-empty input.
    if plan.method == PlanMethod::Empty && plan.sql.is_empty() {
        let is_hostile = !query.text.is_empty();
        if is_hostile || has_any_message_facet(query) {
            plan.sql = empty_plan_sql(query.doc_kind).to_string();
        }
    }

    deny_empty_project_set(query, plan)
}

/// An empty allowlist grants nothing, so its plan reads no table. The engine
/// drops a condition that a literal decides before it numbers the
/// placeholders: with `... LIKE ? AND 0 ... LIMIT ?` the limit was given the
/// search text, and the search failed.
fn deny_empty_project_set(query: &SearchQuery, mut plan: SearchPlan) -> SearchPlan {
    if let ScopePolicy::ProjectSet {
        allowed_project_ids,
    } = &query.scope
        && allowed_project_ids.is_empty()
        && !plan.sql.is_empty()
    {
        plan.sql = empty_plan_sql(query.doc_kind).to_string();
        plan.params.clear();
        plan.message_keys = None;
    }

    plan
}

const fn empty_plan_sql(kind: DocKind) -> &'static str {
    match kind {
        DocKind::Message | DocKind::Thread => {
            "SELECT \
                0 AS id, \
                '' AS subject, \
                '' AS importance, \
                0 AS ack_required, \
                0 AS created_ts, \
                '' AS thread_id, \
                '' AS from_name, \
                0 AS from_agent_id, \
                '' AS body_md, \
                0 AS project_id, \
                0.0 AS score, \
                NULL AS topic \
             WHERE 0"
        }
        DocKind::Agent => {
            "SELECT \
                0 AS id, \
                '' AS name, \
                '' AS task_description, \
                0 AS project_id, \
                0.0 AS score \
             WHERE 0"
        }
        DocKind::Project => {
            "SELECT \
                0 AS id, \
                '' AS slug, \
                '' AS human_key, \
                0.0 AS score \
             WHERE 0"
        }
    }
}

pub(crate) fn plan_legacy_message_search(query: &SearchQuery) -> crate::DbResult<SearchPlan> {
    match crate::queries::message_candidate_predicate(&query.text)? {
        Some(predicate) => Ok(deny_empty_project_set(
            query,
            plan_message_search(query, Some(predicate)),
        )),
        None => Ok(SearchPlan::empty(scope_policy_label(&query.scope))),
    }
}

/// Apply the same allowlist before LIMIT for every searchable document kind.
fn push_project_set_filter(
    scope: &ScopePolicy,
    project_column: &str,
    where_clauses: &mut Vec<String>,
    params: &mut Vec<PlanParam>,
    facets_applied: &mut Vec<String>,
) -> bool {
    let ScopePolicy::ProjectSet {
        allowed_project_ids,
    } = scope
    else {
        return false;
    };
    if allowed_project_ids.is_empty() {
        where_clauses.push("0".to_string());
    } else {
        let placeholders = vec!["?"; allowed_project_ids.len()].join(", ");
        where_clauses.push(format!("{project_column} IN ({placeholders})"));
        params.extend(allowed_project_ids.iter().copied().map(PlanParam::Int));
    }
    facets_applied.push("scope_project_set".to_string());
    true
}

#[allow(clippy::too_many_lines)]
fn plan_message_search(
    query: &SearchQuery,
    legacy_predicate: Option<(String, Vec<String>)>,
) -> SearchPlan {
    let limit = query.effective_limit();
    let mut facets_applied = Vec::new();
    let legacy_keywords = legacy_predicate.is_some();

    // Determine method — LIKE-based SQL only (Tantivy handles relevance search).
    let method = if !query.text.is_empty() {
        let terms = extract_like_terms(&query.text, 5);
        if terms.is_empty() {
            PlanMethod::Empty
        } else {
            PlanMethod::Like
        }
    } else if has_any_message_facet(query) {
        PlanMethod::FilterOnly
    } else {
        PlanMethod::Empty
    };

    let scope_label = scope_policy_label(&query.scope);

    if method == PlanMethod::Empty {
        return SearchPlan::empty(scope_label);
    }

    let mut params: Vec<PlanParam> = Vec::new();
    let mut where_clauses: Vec<String> = Vec::new();
    // Conditions on other tables. `MessageKeys` checks them outside its statement.
    let mut joined_clauses: Vec<String> = Vec::new();
    let mut joined_params: Vec<PlanParam> = Vec::new();
    // created_ts is NOT NULL in both the live and recovery schemas. Keep the
    // indexed column bare so a chronological page can stop at its LIMIT;
    // COALESCE forced a full project scan and sort even for a 20-row page.
    let message_order_clause = match query.ranking {
        RankingMode::Recency => "ORDER BY m.created_ts DESC, m.id ASC",
        RankingMode::Oldest => "ORDER BY m.created_ts ASC, m.id ASC",
        RankingMode::Relevance => "ORDER BY score ASC, m.id ASC",
    };

    // ── SELECT + FROM + JOIN ───────────────────────────────────────
    // NOTE: FTS5 MATCH SQL was removed in Search V3 decommission (br-2tnl.8.4).
    // The planner now only generates LIKE-based SQL for fallback.
    let (select_cols, mut from_clause, order_clause) = match method {
        PlanMethod::Like => {
            if let Some((predicate, values)) = legacy_predicate {
                where_clauses.push(predicate);
                params.extend(values.into_iter().map(PlanParam::Text));
            } else {
                let default_columns = match query.text_fields {
                    TextFieldScope::SubjectAndBody => SUBJECT_AND_BODY_COLUMNS,
                    TextFieldScope::Subject => SUBJECT_COLUMN,
                    TextFieldScope::Body => BODY_COLUMN,
                };
                let conditions = like_conditions(&query.text, default_columns, 5);
                if conditions.is_empty() {
                    // Nonempty text can yield no usable condition (subject:x,
                    // for example), or exceed the exclusion budget. It must
                    // never turn into an unfiltered message scan.
                    return SearchPlan::empty(scope_label);
                }
                let mut like_parts = Vec::new();
                for condition in conditions {
                    let any_column = condition.sql(|value| params.push(PlanParam::Text(value)));
                    like_parts.push(if condition.negated {
                        format!("NOT {any_column}")
                    } else {
                        any_column
                    });
                }
                where_clauses.push(like_parts.join(" AND "));
            }

            (
                format!(
                    "m.id, m.subject, m.importance, m.ack_required, m.created_ts, \
                     m.thread_id, COALESCE(a.name, '{UNKNOWN_SENDER_DISPLAY}') AS from_name, \
                     a.id AS from_agent_id, m.body_md, m.project_id, 0.0 AS score, m.topic"
                ),
                "messages m LEFT JOIN agents a ON a.id = m.sender_id".to_string(),
                message_order_clause.to_string(),
            )
        }
        PlanMethod::FilterOnly => (
            format!(
                "m.id, m.subject, m.importance, m.ack_required, m.created_ts, \
                 m.thread_id, COALESCE(a.name, '{UNKNOWN_SENDER_DISPLAY}') AS from_name, \
                 a.id AS from_agent_id, m.body_md, m.project_id, 0.0 AS score, m.topic"
            ),
            "messages m LEFT JOIN agents a ON a.id = m.sender_id".to_string(),
            message_order_clause.to_string(),
        ),
        PlanMethod::Empty | PlanMethod::TextMatch => unreachable!(),
    };

    // ── Scope filters ──────────────────────────────────────────────
    if let Some(pid) = query.project_id {
        where_clauses.push("m.project_id = ?".to_string());
        params.push(PlanParam::Int(pid));
        facets_applied.push("project_id".to_string());
    }
    // Product membership is live. An explicit project or a project: hint
    // narrows this set and must not replace the membership predicate.
    if let Some(prod_id) = query.product_id {
        from_clause.push_str(" JOIN product_project_links ppl ON ppl.project_id = m.project_id");
        joined_clauses.push("ppl.product_id = ?".to_string());
        joined_params.push(PlanParam::Int(prod_id));
        facets_applied.push("product_id".to_string());
    }

    let scope_enforced = push_project_set_filter(
        &query.scope,
        "m.project_id",
        &mut where_clauses,
        &mut params,
        &mut facets_applied,
    );

    // ── Facet filters ──────────────────────────────────────────────
    if !query.importance.is_empty() {
        let placeholders: Vec<&str> = query.importance.iter().map(|_| "?").collect();
        // Legacy candidate hydration has always matched stored values
        // case-insensitively. Keep that behavior when filtering before LIMIT.
        let field = if legacy_keywords {
            "m.importance COLLATE NOCASE"
        } else {
            "m.importance"
        };
        where_clauses.push(format!("{field} IN ({})", placeholders.join(", ")));
        for imp in &query.importance {
            params.push(PlanParam::Text(imp.as_str().to_string()));
        }
        facets_applied.push("importance".to_string());
    }

    if let Some(thread) = &query.thread_id {
        // A numeric thread id names its root message, which carries no
        // thread_id of its own; the thread view includes it, so does this.
        if let Ok(root_id) = thread.parse::<i64>() {
            where_clauses.push("(m.thread_id = ? OR m.id = ?)".to_string());
            params.push(PlanParam::Text(thread.clone()));
            params.push(PlanParam::Int(root_id));
        } else {
            where_clauses.push("m.thread_id = ?".to_string());
            params.push(PlanParam::Text(thread.clone()));
        }
        facets_applied.push("thread_id".to_string());
    }

    if let Some(ack) = query.ack_required {
        where_clauses.push("m.ack_required = ?".to_string());
        params.push(PlanParam::Int(i64::from(ack)));
        facets_applied.push("ack_required".to_string());
    }

    if let Some(min) = query.time_range.min_ts {
        where_clauses.push("m.created_ts >= ?".to_string());
        params.push(PlanParam::Int(min));
        facets_applied.push("time_range_min".to_string());
    }
    if let Some(max) = query.time_range.max_ts {
        where_clauses.push("m.created_ts <= ?".to_string());
        params.push(PlanParam::Int(max));
        facets_applied.push("time_range_max".to_string());
    }

    // Direction filter must survive recipient metadata drift. The message
    // envelope (`recipients_json`) remains durable even if `agents` rows are
    // missing, so planner filtering uses that payload instead of inner-joining
    // recipient identities.
    let mut sender = None;
    let mut addressed = "0";
    let mut key_params = Vec::new();
    if let Some(agent) = &query.agent_name {
        let name = PlanParam::Text(agent.clone());
        let token = PlanParam::Text(
            serde_json::to_string(agent).unwrap_or_else(|_| format!("\"{agent}\"")),
        );
        match query.direction {
            Some(Direction::Inbox) => {
                where_clauses.push(ADDRESSED_SQL.to_string());
                params.push(token);
            }
            Some(Direction::Outbox) => {
                joined_clauses.push("a.name = ? COLLATE NOCASE".to_string());
                joined_params.push(name);
                sender = Some(agent.clone());
            }
            None => {
                joined_clauses.push(format!("(a.name = ? COLLATE NOCASE OR {ADDRESSED_SQL})"));
                joined_params.extend([name, token.clone()]);
                sender = Some(agent.clone());
                addressed = ADDRESSED_SQL;
                key_params.push(token);
            }
        }
        let facet = if query.direction.is_some() {
            "direction"
        } else {
            "agent_name"
        };
        facets_applied.push(facet.to_string());
    }

    // ── Cursor-based pagination ────────────────────────────────────
    if let Some(ref cursor_str) = query.cursor
        && let Some(cursor) = SearchCursor::decode(cursor_str)
    {
        // Cursor means: continue after the last emitted (score, id) pair,
        // where `score` is ranking-dependent. Relevance-mode SQL fallback
        // assigns every row score 0.0, so comparing the literal score can make
        // stale or cross-path cursors duplicate/suppress whole pages. In that
        // mode, the SQL order is effectively id-only.
        // Time-ordered cursors carry created_ts, negated for Recency, so
        // ascending score order is the page order either way.
        // Seek to the cursor's timestamp before evaluating its exact score/id
        // predicate. Existing cursors encode a float, so adjacent large i64
        // timestamps can share a score. One outward float step keeps that
        // whole rounding interval eligible; the predicate below still decides
        // membership. A raw bound at the score itself would drop valid ties.
        let time_cursor_bound = match query.ranking {
            RankingMode::Recency => Some(("m.created_ts <= ?", (-cursor.score).next_up())),
            RankingMode::Oldest => Some(("m.created_ts >= ?", cursor.score.next_down())),
            RankingMode::Relevance => None,
        };
        if let Some((predicate, bound)) = time_cursor_bound
            && bound.is_finite()
        {
            where_clauses.push(predicate.to_string());
            params.push(PlanParam::Float(bound));
        }
        let time_cursor_expr = match query.ranking {
            RankingMode::Recency => Some("-CAST(m.created_ts AS REAL)"),
            RankingMode::Oldest => Some("CAST(m.created_ts AS REAL)"),
            RankingMode::Relevance => None,
        };
        if let Some(cursor_score_expr) = time_cursor_expr {
            where_clauses.push(format!(
                "({cursor_score_expr} > ? OR ({cursor_score_expr} = ? AND m.id > ?))"
            ));
            params.push(PlanParam::Float(cursor.score));
            params.push(PlanParam::Float(cursor.score));
        } else {
            where_clauses.push("m.id > ?".to_string());
        }
        params.push(PlanParam::Int(cursor.id));
        facets_applied.push("cursor".to_string());
    }

    // ── Assemble SQL ───────────────────────────────────────────────
    let where_sql = |clauses: &[String]| {
        if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        }
    };
    key_params.extend(params.iter().cloned());
    let mut key_clauses = where_clauses.clone();
    if query.product_id.is_some() {
        key_clauses.push("m.project_id = ?".to_string());
    }
    let message_keys = Some(MessageKeys {
        sql: format!(
            "SELECT m.id, m.created_ts, m.sender_id, {addressed} FROM messages m{}",
            where_sql(&key_clauses)
        ),
        params: key_params,
        sender,
        product_id: query.product_id,
    });

    where_clauses.extend(joined_clauses);
    params.extend(joined_params);
    let where_str = where_sql(&where_clauses);
    let sql = format!("SELECT {select_cols} FROM {from_clause}{where_str} {order_clause} LIMIT ?");
    params.push(PlanParam::Int(i64::try_from(limit).unwrap_or(50)));

    SearchPlan {
        sql,
        params,
        message_keys,
        method,
        normalized_query: None,
        facets_applied,
        scope_enforced,
        scope_label,
    }
}

// Metadata results have a constant score and are ordered by their numeric ID.
// Apply membership and continuation before LIMIT, as for message results.
fn push_metadata_filters(
    query: &SearchQuery,
    project_column: &str,
    id_column: &str,
    where_clauses: &mut Vec<String>,
    params: &mut Vec<PlanParam>,
    facets_applied: &mut Vec<String>,
) -> bool {
    if let Some(id) = query.project_id {
        where_clauses.push(format!("{project_column} = ?"));
        params.push(PlanParam::Int(id));
        facets_applied.push("project_id".to_string());
    }
    if let Some(id) = query.product_id {
        where_clauses.push(format!(
            "{project_column} IN (SELECT project_id FROM product_project_links WHERE product_id = ?)"
        ));
        params.push(PlanParam::Int(id));
        facets_applied.push("product_id".to_string());
    }
    if let Some(cursor) = query.cursor.as_deref().and_then(SearchCursor::decode) {
        where_clauses.push(format!("{id_column} > ?"));
        params.push(PlanParam::Int(cursor.id));
        facets_applied.push("cursor".to_string());
    }
    push_project_set_filter(
        &query.scope,
        project_column,
        where_clauses,
        params,
        facets_applied,
    )
}

fn plan_agent_search(query: &SearchQuery) -> SearchPlan {
    let limit = query.effective_limit();
    let scope_label = scope_policy_label(&query.scope);

    let terms = extract_like_terms(&query.text, 5);

    // Identity FTS tables (fts_agents) are dropped at runtime by
    // enforce_runtime_identity_fts_cleanup, so always use LIKE fallback.
    let method = if query.text.is_empty() || terms.is_empty() {
        PlanMethod::Empty
    } else {
        PlanMethod::Like
    };

    if method == PlanMethod::Empty {
        return SearchPlan::empty(scope_label);
    }

    let mut params: Vec<PlanParam> = Vec::new();
    let mut where_clauses: Vec<String> = Vec::new();
    let mut facets_applied: Vec<String> = Vec::new();

    let (select_cols, from_clause, order_clause) = {
        let mut like_parts = Vec::new();
        for term in &terms {
            let escaped = term
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            like_parts.push(
                "(a.name LIKE ? ESCAPE '\\' OR a.task_description LIKE ? ESCAPE '\\')".to_string(),
            );
            let pattern = format!("%{escaped}%");
            params.push(PlanParam::Text(pattern.clone()));
            params.push(PlanParam::Text(pattern));
        }
        where_clauses.push(like_parts.join(" AND "));
        (
            "a.id, a.name, a.task_description, a.project_id, 0.0 AS score".to_string(),
            "agents a".to_string(),
            "ORDER BY a.id ASC".to_string(),
        )
    };

    let scope_enforced = push_metadata_filters(
        query,
        "a.project_id",
        "a.id",
        &mut where_clauses,
        &mut params,
        &mut facets_applied,
    );

    let where_str = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_clauses.join(" AND "))
    };

    let sql = format!("SELECT {select_cols} FROM {from_clause}{where_str} {order_clause} LIMIT ?");
    params.push(PlanParam::Int(i64::try_from(limit).unwrap_or(50)));

    SearchPlan {
        message_keys: None,
        sql,
        params,
        method,
        normalized_query: None,
        facets_applied,
        scope_enforced,
        scope_label,
    }
}

fn plan_project_search(query: &SearchQuery) -> SearchPlan {
    let limit = query.effective_limit();
    let scope_label = scope_policy_label(&query.scope);

    let terms = extract_like_terms(&query.text, 5);

    // Identity FTS tables (fts_projects) are dropped at runtime by
    // enforce_runtime_identity_fts_cleanup, so always use LIKE fallback.
    let method = if query.text.is_empty() || terms.is_empty() {
        PlanMethod::Empty
    } else {
        PlanMethod::Like
    };

    if method == PlanMethod::Empty {
        return SearchPlan::empty(scope_label);
    }

    let mut params: Vec<PlanParam> = Vec::new();
    let mut where_clauses: Vec<String> = Vec::new();
    let mut facets_applied: Vec<String> = Vec::new();

    let (select_cols, from_clause, order_clause) = {
        let mut like_parts = Vec::new();
        for term in &terms {
            let escaped = term
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            like_parts
                .push("(p.slug LIKE ? ESCAPE '\\' OR p.human_key LIKE ? ESCAPE '\\')".to_string());
            let pattern = format!("%{escaped}%");
            params.push(PlanParam::Text(pattern.clone()));
            params.push(PlanParam::Text(pattern));
        }
        where_clauses.push(like_parts.join(" AND "));
        (
            "p.id, p.slug, p.human_key, 0.0 AS score".to_string(),
            "projects p".to_string(),
            "ORDER BY p.id ASC".to_string(),
        )
    };

    let scope_enforced = push_metadata_filters(
        query,
        "p.id",
        "p.id",
        &mut where_clauses,
        &mut params,
        &mut facets_applied,
    );

    let where_str = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_clauses.join(" AND "))
    };

    let sql = format!("SELECT {select_cols} FROM {from_clause}{where_str} {order_clause} LIMIT ?");
    params.push(PlanParam::Int(i64::try_from(limit).unwrap_or(50)));

    SearchPlan {
        message_keys: None,
        sql,
        params,
        method,
        normalized_query: None,
        facets_applied,
        scope_enforced,
        scope_label,
    }
}

/// Check if the query has any message-specific facet filters.
const fn has_any_message_facet(query: &SearchQuery) -> bool {
    !query.importance.is_empty()
        || query.direction.is_some()
        || query.agent_name.is_some()
        || query.thread_id.is_some()
        || query.ack_required.is_some()
        || !query.time_range.is_empty()
        || query.project_id.is_some()
        || query.product_id.is_some()
}

impl SearchPlan {
    /// Build a [`QueryExplain`] from this plan.
    #[must_use]
    pub fn explain(&self) -> QueryExplain {
        QueryExplain {
            method: self.method.as_str().to_string(),
            normalized_query: self.normalized_query.clone(),
            used_like_fallback: self.method == PlanMethod::Like,
            facet_count: self.facets_applied.len(),
            facets_applied: self.facets_applied.clone(),
            sql: self.sql.clone(),
            scope_policy: self.scope_label.clone(),
            denied_count: 0,
            redacted_count: 0,
        }
    }

    /// Create an empty plan for zero-result queries.
    const fn empty(scope_label: String) -> Self {
        Self {
            sql: String::new(),
            params: Vec::new(),
            message_keys: None,
            method: PlanMethod::Empty,
            normalized_query: None,
            facets_applied: Vec::new(),
            scope_enforced: false,
            scope_label,
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// Visibility — post-processing redaction and filtering
// ────────────────────────────────────────────────────────────────────

/// Context for evaluating visibility of a single result.
/// Populated from the caller's agent identity and contact links.
pub struct VisibilityContext {
    /// Project IDs the caller belongs to.
    pub caller_project_ids: Vec<i64>,
    /// Agent IDs the caller has approved contact links with.
    /// (The other end's `agent_id` for each approved link.)
    pub approved_contact_ids: Vec<i64>,
    /// The scope policy in effect.
    pub policy: ScopePolicy,
    /// Redaction configuration for restricted results.
    /// If `None`, default redaction rules apply based on scope policy.
    pub redaction: RedactionConfig,
}

impl VisibilityContext {
    /// Check if the caller can see a result from the given project.
    #[must_use]
    pub fn can_see_project(&self, project_id: i64) -> bool {
        match &self.policy {
            ScopePolicy::Unrestricted => true,
            ScopePolicy::CallerScoped { .. } => self.caller_project_ids.contains(&project_id),
            ScopePolicy::ProjectSet {
                allowed_project_ids,
            } => allowed_project_ids.contains(&project_id),
        }
    }
}

/// Apply visibility rules to search results, producing redacted/filtered output
/// and audit entries.
///
/// Results from projects the caller can see are included as-is.
/// Results from other projects are either denied or redacted based on policy.
#[must_use]
pub fn apply_visibility(
    results: Vec<SearchResult>,
    ctx: &VisibilityContext,
) -> (Vec<SearchResult>, Vec<SearchAuditEntry>) {
    if !ctx.policy.is_restricted() {
        return (results, Vec::new());
    }

    let mut visible = Vec::with_capacity(results.len());
    let mut audit = Vec::new();

    for result in results {
        let project_id = result.project_id.unwrap_or(0);

        if ctx.can_see_project(project_id) {
            visible.push(result);
            continue;
        }

        // Not in caller's projects — check redaction config
        if ctx.redaction.is_active() {
            // Include but redact
            let reason = ctx.redaction.placeholder.clone();
            audit.push(SearchAuditEntry {
                action: AuditAction::Redacted,
                doc_kind: result.doc_kind,
                doc_id: result.id,
                project_id: result.project_id,
                reason: reason.clone(),
                policy: scope_policy_label(&ctx.policy),
            });
            visible.push(redact_result(result, &ctx.redaction));
        } else {
            // Deny entirely
            audit.push(SearchAuditEntry {
                action: AuditAction::Denied,
                doc_kind: result.doc_kind,
                doc_id: result.id,
                project_id: result.project_id,
                reason: "project not visible to caller".to_string(),
                policy: scope_policy_label(&ctx.policy),
            });
        }
    }

    (visible, audit)
}

/// Apply redaction to a single search result.
fn redact_result(mut result: SearchResult, config: &RedactionConfig) -> SearchResult {
    result.redacted = true;
    result.redaction_reason = Some(config.placeholder.clone());

    if config.redact_body {
        result.body.clone_from(&config.placeholder);
        result.title.clone_from(&config.placeholder);
    }
    if config.redact_agent_names {
        result.from_agent = Some(config.placeholder.clone());
    }
    if config.redact_thread_ids {
        result.thread_id = None;
    }

    result
}

/// Human-readable label for a scope policy.
fn scope_policy_label(policy: &ScopePolicy) -> String {
    match policy {
        ScopePolicy::Unrestricted => "unrestricted".to_string(),
        ScopePolicy::CallerScoped { caller_agent } => {
            format!("caller_scoped:{caller_agent}")
        }
        ScopePolicy::ProjectSet {
            allowed_project_ids,
        } => {
            format!("project_set:{}", allowed_project_ids.len())
        }
    }
}

// ────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── SearchCursor ───────────────────────────────────────────────

    #[test]
    fn cursor_roundtrip() {
        let cursor = SearchCursor {
            score: -1.5,
            id: 42,
        };
        let encoded = cursor.encode();
        let decoded = SearchCursor::decode(&encoded).unwrap();
        assert!((decoded.score - cursor.score).abs() < 1e-12);
        assert_eq!(decoded.id, cursor.id);
    }

    #[test]
    fn cursor_zero_score() {
        let cursor = SearchCursor { score: 0.0, id: 1 };
        let encoded = cursor.encode();
        let decoded = SearchCursor::decode(&encoded).unwrap();
        assert!(decoded.score.abs() < 1e-12);
        assert_eq!(decoded.id, 1);
    }

    #[test]
    fn cursor_decode_invalid() {
        assert!(SearchCursor::decode("").is_none());
        assert!(SearchCursor::decode("garbage").is_none());
        assert!(SearchCursor::decode("s:i").is_none());
        assert!(SearchCursor::decode("snotahex:i1").is_none());
        assert!(SearchCursor::decode("s0000000000000000:inotanumber").is_none());
    }

    #[test]
    fn message_page_cursor_binds_project_mailbox_and_read_route() {
        let db = Path::new("storage.sqlite3");
        let query = SearchQuery::messages("needle", 7);
        let scope = MessageSearchCursorScope::live(7, db, &query, None);
        let position = SearchCursor {
            score: -2.5,
            id: 42,
        }
        .encode();
        let token = scope.bind(&position);
        assert!(MessageSearchCursorScope::accepts_syntax(&token));
        assert_eq!(scope.position(&token), Some(position.as_str()));
        for changed in [
            SearchCursor {
                score: -2.5,
                id: 43,
            },
            SearchCursor {
                score: -2.0,
                id: 42,
            },
        ] {
            let edited = token.replace(&position, &changed.encode());
            assert!(MessageSearchCursorScope::accepts_syntax(&edited));
            assert!(scope.position(&edited).is_none());
        }
        assert!(scope.position(&position).is_none());
        assert!(
            MessageSearchCursorScope::live(8, db, &query, None)
                .position(&token)
                .is_none()
        );
        assert!(
            MessageSearchCursorScope::live(7, Path::new("other.sqlite3"), &query, None)
                .position(&token)
                .is_none()
        );
        let archive = Path::new("archive");
        let snapshot = MessageSearchCursorScope::snapshot(
            7,
            "z-project",
            db,
            archive,
            "archive_snapshot",
            &query,
            None,
        );
        assert!(snapshot.position(&token).is_none());
        assert!(!MessageSearchCursorScope::is_snapshot_token(&token));
        let snapshot_token = snapshot.bind(&position);
        assert!(MessageSearchCursorScope::is_snapshot_token(&snapshot_token));
        assert_eq!(snapshot.position(&snapshot_token), Some(position.as_str()));
        assert!(
            MessageSearchCursorScope::snapshot(
                7,
                "a-project",
                db,
                archive,
                "archive_snapshot",
                &query,
                None,
            )
            .position(&snapshot_token)
            .is_none(),
            "a rebuilt archive must not rebind the cursor to a different project with the same ID"
        );
        for (root, kind) in [
            (Path::new("other-archive"), "archive_snapshot"),
            (archive, "live_snapshot"),
        ] {
            assert!(
                MessageSearchCursorScope::snapshot(7, "z-project", db, root, kind, &query, None)
                    .position(&snapshot_token)
                    .is_none(),
                "the acquired archive and source kind must remain bound"
            );
        }
        assert!(scope.position(&snapshot_token).is_none());
        assert!(
            scope
                .position(&scope.bind("s7ff0000000000000:i42"))
                .is_none()
        );
        assert!(
            scope
                .position(&scope.bind(&format!("s0:i{}42", "0".repeat(60))))
                .is_none()
        );
    }

    #[test]
    fn message_page_cursor_rejects_changed_query_filters_and_order() {
        let db = Path::new("storage.sqlite3");
        let query = SearchQuery::messages("needle", 7);
        let token = MessageSearchCursorScope::live(7, db, &query, Some("cc"))
            .bind(&SearchCursor { score: 1.5, id: 42 }.encode());
        let variants = [
            SearchQuery {
                text: "different".into(),
                ..query.clone()
            },
            SearchQuery {
                text: "needle from:BlueFox".into(),
                ..query.clone()
            },
            SearchQuery {
                text_fields: TextFieldScope::Subject,
                ..query.clone()
            },
            SearchQuery {
                doc_kind: DocKind::Thread,
                ..query.clone()
            },
            SearchQuery {
                project_id: Some(8),
                ..query.clone()
            },
            SearchQuery {
                product_id: Some(1),
                ..query.clone()
            },
            SearchQuery {
                importance: vec![Importance::Urgent],
                ..query.clone()
            },
            SearchQuery {
                direction: Some(Direction::Outbox),
                agent_name: Some("BlueFox".into()),
                ..query.clone()
            },
            SearchQuery {
                thread_id: Some("thread-2".into()),
                ..query.clone()
            },
            SearchQuery {
                ack_required: Some(true),
                ..query.clone()
            },
            SearchQuery {
                time_range: TimeRange {
                    min_ts: Some(1),
                    max_ts: None,
                },
                ..query.clone()
            },
            SearchQuery {
                time_range: TimeRange {
                    min_ts: None,
                    max_ts: Some(2),
                },
                ..query.clone()
            },
            SearchQuery {
                ranking: RankingMode::Recency,
                ..query.clone()
            },
            SearchQuery {
                scope: ScopePolicy::CallerScoped {
                    caller_agent: "BlueFox".into(),
                },
                ..query.clone()
            },
        ];
        for changed in variants {
            assert!(
                MessageSearchCursorScope::live(7, db, &changed, Some("cc"))
                    .position(&token)
                    .is_none(),
                "changed request must not reuse the previous position: {changed:?}"
            );
        }
        for kind in [None, Some("to"), Some("bcc")] {
            assert!(
                MessageSearchCursorScope::live(7, db, &query, kind)
                    .position(&token)
                    .is_none(),
                "recipient kind must remain bound: {kind:?}"
            );
        }
        for route in ["ml1", "ms1"] {
            let old = format!("{route}:{}", token.split_once(':').unwrap().1);
            assert!(!MessageSearchCursorScope::accepts_syntax(&old));
        }
    }

    #[test]
    fn message_page_cursor_preserves_normalized_filters_and_page_controls() {
        let db = Path::new("storage.sqlite3");
        let mut query = SearchQuery::messages("  needle \"two  words\"  ", 7);
        query.importance = vec![Importance::Urgent, Importance::Normal];
        query.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![7, 8],
        };
        let position = SearchCursor { score: 1.5, id: 42 }.encode();
        let archive = Path::new("archive");
        let token = MessageSearchCursorScope::snapshot(
            7,
            "project",
            db,
            archive,
            "archive_snapshot",
            &query,
            None,
        )
        .bind(&position);
        query.text = query.text.trim().to_string();
        query.importance = vec![Importance::Normal, Importance::Urgent, Importance::Normal];
        query.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![8, 7, 8],
        };
        query.limit = Some(100);
        query.cursor = Some(position.clone());
        query.explain = true;
        assert_eq!(
            MessageSearchCursorScope::snapshot(
                7,
                "project",
                db,
                archive,
                "archive_snapshot",
                &query,
                None,
            )
            .position(&token),
            Some(position.as_str())
        );
        query.text = "needle \"two words\"".into();
        assert!(
            MessageSearchCursorScope::snapshot(
                7,
                "project",
                db,
                archive,
                "archive_snapshot",
                &query,
                None,
            )
            .position(&token)
            .is_none(),
            "whitespace within quoted text must not be normalized"
        );
    }

    #[test]
    fn product_page_cursor_binds_resolved_entities_archive_and_route() {
        let db = Path::new("storage.sqlite3");
        let archive = Path::new("archive");
        let mut query = SearchQuery::product_messages("needle", 7);
        query.project_id = Some(11);
        let members = [crate::ProjectRow {
            id: Some(11),
            slug: "alpha".into(),
            ..Default::default()
        }];
        let scope = MessageSearchCursorScope::product_live(
            "product-uid",
            Some("alpha"),
            &members,
            db,
            archive,
            &query,
        );
        let position = SearchCursor { score: 1.5, id: 42 }.encode();
        let token = scope.bind(&position);
        assert!(MessageSearchCursorScope::accepts_product_syntax(&token));
        assert!(!MessageSearchCursorScope::accepts_syntax(&token));
        assert_eq!(scope.position(&token), Some(position.as_str()));
        assert!(!MessageSearchCursorScope::accepts_product_syntax(&position));
        for foreign in [
            MessageSearchCursorScope::product_live(
                "different-product",
                Some("alpha"),
                &members,
                db,
                archive,
                &query,
            ),
            MessageSearchCursorScope::product_live(
                "product-uid",
                Some("beta"),
                &members,
                db,
                archive,
                &query,
            ),
            MessageSearchCursorScope::product_live(
                "product-uid",
                Some("alpha"),
                &members,
                Path::new("other.sqlite3"),
                archive,
                &query,
            ),
            MessageSearchCursorScope::product_live(
                "product-uid",
                Some("alpha"),
                &members,
                db,
                Path::new("other-archive"),
                &query,
            ),
            MessageSearchCursorScope::product_snapshot(
                "product-uid",
                Some("alpha"),
                &members,
                db,
                archive,
                &query,
            ),
            MessageSearchCursorScope::live(11, db, &query, None),
            MessageSearchCursorScope::snapshot(
                11,
                "alpha",
                db,
                archive,
                "archive_snapshot",
                &query,
                None,
            ),
        ] {
            assert!(foreign.position(&token).is_none());
        }
        let snapshot = MessageSearchCursorScope::product_snapshot(
            "product-uid",
            Some("alpha"),
            &members,
            db,
            archive,
            &query,
        );
        let snapshot_token = snapshot.bind(&position);
        assert!(MessageSearchCursorScope::accepts_product_syntax(
            &snapshot_token
        ));
        assert!(!MessageSearchCursorScope::accepts_syntax(&snapshot_token));
        assert!(!MessageSearchCursorScope::is_snapshot_token(
            &snapshot_token
        ));
        assert!(scope.position(&snapshot_token).is_none());
        assert!(!MessageSearchCursorScope::accepts_product_syntax(
            &MessageSearchCursorScope::live(11, db, &query, None).bind(&position)
        ));
        query.limit = Some(100);
        query.cursor = Some(position.clone());
        query.explain = true;
        assert_eq!(
            MessageSearchCursorScope::product_live(
                "product-uid",
                Some("alpha"),
                &members,
                db,
                archive,
                &query,
            )
            .position(&token),
            Some(position.as_str())
        );
    }

    #[test]
    fn product_page_cursor_binds_membership_independently_of_link_order() {
        let query = SearchQuery::product_messages("needle", 7);
        let scope = |members: &[crate::ProjectRow]| {
            MessageSearchCursorScope::product_snapshot(
                "product-uid",
                None,
                members,
                Path::new("storage.sqlite3"),
                Path::new("archive"),
                &query,
            )
        };
        let project = |id, slug: &str| crate::ProjectRow {
            id: Some(id),
            slug: slug.to_owned(),
            ..Default::default()
        };
        let mut members = [project(11, "alpha"), project(12, "beta")];
        let position = SearchCursor { score: 1.5, id: 42 }.encode();
        let token = scope(&members).bind(&position);
        members.reverse();
        assert_eq!(scope(&members).position(&token), Some(position.as_str()));
        assert!(scope(&members[..1]).position(&token).is_none());
        members[0] = project(12, "gamma");
        assert!(scope(&members).position(&token).is_none());
        members[0] = project(13, "beta");
        assert!(scope(&members).position(&token).is_none());
    }

    // ── DocKind ────────────────────────────────────────────────────

    #[test]
    fn doc_kind_as_str() {
        assert_eq!(DocKind::Message.as_str(), "message");
        assert_eq!(DocKind::Agent.as_str(), "agent");
        assert_eq!(DocKind::Project.as_str(), "project");
    }

    // ── Importance ─────────────────────────────────────────────────

    #[test]
    fn importance_parse_roundtrip() {
        for imp in [
            Importance::Low,
            Importance::Normal,
            Importance::High,
            Importance::Urgent,
        ] {
            assert_eq!(Importance::parse(imp.as_str()), Some(imp));
        }
    }

    #[test]
    fn importance_parse_case_insensitive() {
        assert_eq!(Importance::parse("URGENT"), Some(Importance::Urgent));
        assert_eq!(Importance::parse("Low"), Some(Importance::Low));
        assert_eq!(Importance::parse("unknown"), None);
    }

    // ── TimeRange ──────────────────────────────────────────────────

    #[test]
    fn time_range_empty() {
        let tr = TimeRange::default();
        assert!(tr.is_empty());
        let tr2 = TimeRange {
            min_ts: Some(100),
            max_ts: None,
        };
        assert!(!tr2.is_empty());
    }

    // ── SearchQuery builders ───────────────────────────────────────

    #[test]
    fn query_messages_builder() {
        let q = SearchQuery::messages("hello", 1);
        assert_eq!(q.text, "hello");
        assert_eq!(q.doc_kind, DocKind::Message);
        assert_eq!(q.project_id, Some(1));
    }

    #[test]
    fn query_product_builder() {
        let q = SearchQuery::product_messages("world", 5);
        assert_eq!(q.product_id, Some(5));
        assert_eq!(q.project_id, None);
    }

    #[test]
    fn query_agents_builder() {
        let q = SearchQuery::agents("test", 3);
        assert_eq!(q.doc_kind, DocKind::Agent);
        assert_eq!(q.project_id, Some(3));
    }

    #[test]
    fn query_projects_builder() {
        let q = SearchQuery::projects("myproj");
        assert_eq!(q.doc_kind, DocKind::Project);
        assert!(q.project_id.is_none());
    }

    #[test]
    fn effective_limit_clamping() {
        let mut q = SearchQuery::default();
        assert_eq!(q.effective_limit(), 50); // default
        q.limit = Some(0);
        assert_eq!(q.effective_limit(), 1); // clamp low
        q.limit = Some(999_999);
        assert_eq!(q.effective_limit(), 5000); // clamp high
        q.limit = Some(25);
        assert_eq!(q.effective_limit(), 25);
    }

    // ── plan_search: empty queries ─────────────────────────────────

    #[test]
    fn plan_empty_text_no_facets() {
        let q = SearchQuery::default();
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Empty);
        assert_eq!(plan.sql, "");
    }

    #[test]
    fn plan_unsearchable_text() {
        let q = SearchQuery::messages("***", 1);
        let plan = plan_search(&q);
        // "***" sanitizes to None → LIKE terms also empty → Empty
        assert_eq!(plan.method, PlanMethod::Empty);
    }

    // ── plan_search: text query (LIKE path) ─────────────────────────

    #[test]
    fn plan_text_message_search() {
        let q = SearchQuery::messages("hello world", 1);
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        assert!(plan.sql.contains("LIKE ?"));
        assert!(plan.sql.contains("m.project_id = ?"));
        assert!(
            plan.sql
                .contains("LEFT JOIN agents a ON a.id = m.sender_id")
        );
        assert!(
            plan.sql
                .contains("COALESCE(a.name, '[unknown sender]') AS from_name")
        );
    }

    #[test]
    fn plan_text_product_search() {
        let q = SearchQuery::product_messages("needle", 7);
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        assert!(
            plan.sql
                .contains("JOIN product_project_links ppl ON ppl.project_id = m.project_id")
        );
        assert!(plan.sql.contains("ppl.product_id = ?"));
        assert!(
            plan.sql
                .contains("LEFT JOIN agents a ON a.id = m.sender_id")
        );
        assert!(plan.facets_applied.contains(&"product_id".to_string()));
    }

    // ── plan_search: facets ────────────────────────────────────────

    #[test]
    fn plan_with_importance_facet() {
        let mut q = SearchQuery::messages("test", 1);
        q.importance = vec![Importance::Urgent, Importance::High];
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.importance IN (?, ?)"));
        assert!(plan.facets_applied.contains(&"importance".to_string()));
    }

    #[test]
    fn plan_with_thread_facet() {
        let mut q = SearchQuery::messages("test", 1);
        q.thread_id = Some("my-thread".to_string());
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.thread_id = ?"));
        assert!(!plan.sql.contains("m.id = ?"), "{}", plan.sql);
        assert!(plan.facets_applied.contains(&"thread_id".to_string()));
    }

    #[test]
    fn like_conditions_honour_the_query_help_syntax() {
        let both = SUBJECT_AND_BODY_COLUMNS;
        let cond = |needle: &str, columns: &'static [&'static str], negated: bool| LikeCondition {
            needle: needle.to_string(),
            columns,
            negated,
        };
        let parse = |text: &str| like_conditions(text, both, 5);

        assert_eq!(
            parse("error NOT timeout"),
            [cond("error", both, false), cond("timeout", both, true)]
        );
        assert_eq!(parse("-timeout"), [cond("timeout", both, true)]);
        assert_eq!(
            parse("login AND security"),
            [cond("login", both, false), cond("security", both, false)]
        );
        assert_eq!(
            parse("subject:authentication"),
            [cond("authentication", SUBJECT_COLUMN, false)]
        );
        assert_eq!(
            parse("body:\"API  key\""),
            [cond("API key", BODY_COLUMN, false)]
        );
        assert_eq!(
            parse("\"exact phrase\" deploy*"),
            [
                cond("exact phrase", both, false),
                cond("deploy", both, false)
            ]
        );
        // The old flattening required the literal word "subject".
        assert!(parse("subject:auth").iter().all(|c| c.needle != "subject"));
        // The facet's columns are the default for unprefixed words.
        assert_eq!(
            like_conditions("auth", BODY_COLUMN, 5),
            [cond("auth", BODY_COLUMN, false)]
        );
    }

    #[test]
    fn like_plan_negates_not_terms() {
        let plan = plan_search(&SearchQuery::messages("error NOT timeout", 1));
        assert!(
            plan.sql.contains(
                "(m.subject LIKE ? ESCAPE '\\' OR m.body_md LIKE ? ESCAPE '\\') AND \
                 NOT (m.subject LIKE ? ESCAPE '\\' OR m.body_md LIKE ? ESCAPE '\\')"
            ),
            "{}",
            plan.sql
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn sql_text_predicates_preserve_late_exclusions_and_refuse_empty_conditions() {
        use sqlmodel_core::Value;

        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let conn = crate::guard_db_conn(
                crate::DbConn::open_memory().unwrap(),
                "SQL search predicate regression",
            );
            for sql in [
                "CREATE TABLE agents (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
                "CREATE TABLE messages (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, \
                 sender_id INTEGER NOT NULL, subject TEXT NOT NULL, body_md TEXT NOT NULL, \
                 importance TEXT NOT NULL DEFAULT 'normal', ack_required INTEGER NOT NULL DEFAULT 0, \
                 created_ts INTEGER NOT NULL DEFAULT 1, thread_id TEXT, topic TEXT)",
                "CREATE TABLE product_project_links (product_id INTEGER NOT NULL, project_id INTEGER NOT NULL)",
                "INSERT INTO agents VALUES (1, 'BlueLake'), (2, 'RedPeak')",
                "INSERT INTO product_project_links VALUES (7, 1)",
            ] {
                conn.execute_raw(sql).unwrap();
            }
            for (id, project_id, subject, body) in [
                (1, 1, "alpha beta gamma delta epsilon", "clear"),
                (2, 1, "alpha beta gamma delta epsilon", "forbidden"),
                (3, 1, "alpha beta gamma delta epsilon forbidden", "clear"),
                (4, 1, "alpha beta gamma delta epsilon", "forbidden phrase"),
                (5, 2, "alpha beta gamma delta epsilon", "clear"),
                (6, 1, "unrelated", "clear"),
            ] {
                conn.execute_sync(
                    "INSERT INTO messages (id, project_id, sender_id, subject, body_md) \
                     VALUES (?, ?, ?, ?, ?)",
                    &[
                        Value::BigInt(id),
                        Value::BigInt(project_id),
                        Value::BigInt(project_id),
                        Value::Text(subject.to_string()),
                        Value::Text(body.to_string()),
                    ],
                )
                .unwrap();
            }

            let cases: &[(&str, &[i64])] = &[
                ("alpha beta gamma delta epsilon NOT forbidden", &[1]),
                (
                    "-uno -dos -tres -cuatro -forbidden alpha beta gamma delta epsilon",
                    &[1],
                ),
                (
                    "alpha beta gamma delta epsilon NOT forbidden NOT FORBIDDEN \
                     -forbidden NOT forbidden NOT FORBIDDEN -FORBIDDEN",
                    &[1],
                ),
                (
                    "alpha beta gamma delta epsilon NOT body:\"forbidden phrase\"",
                    &[1, 2, 3],
                ),
                (
                    "alpha beta gamma delta epsilon NOT subject:forbidden",
                    &[1, 2, 4],
                ),
                (
                    "alpha beta gamma delta epsilon -forbidden -blocked -hidden -denied -secret -retired",
                    &[],
                ),
                (
                    "alpha beta gamma delta epsilon -uno:dos:tres:cuatro:cinco:forbidden",
                    &[],
                ),
                ("subject:x", &[]),
                ("body:x", &[]),
                ("subject:\"\"", &[]),
                ("body:", &[]),
                ("\"!!\"", &[]),
                ("-forbidden", &[1, 6]),
                ("", &[1, 2, 3, 4, 6]),
            ];
            // Both product search and chronological project search use these
            // actual SQL predicates. The foreign project must stay excluded.
            for project_scope in [false, true] {
                for &(text, expected) in cases {
                    let query = SearchQuery {
                        text: text.to_string(),
                        project_id: project_scope.then_some(1),
                        product_id: (!project_scope).then_some(7),
                        ranking: if project_scope {
                            RankingMode::Recency
                        } else {
                            RankingMode::Relevance
                        },
                        ..Default::default()
                    };
                    let plan = plan_search(&query);
                    let params: Vec<Value> = plan
                        .params
                        .iter()
                        .map(|param| match param {
                            PlanParam::Int(value) => Value::BigInt(*value),
                            PlanParam::Text(value) => Value::Text(value.clone()),
                            PlanParam::Float(value) => Value::Double(*value),
                        })
                        .collect();
                    let ids: Vec<i64> = conn
                        .query_sync(&plan.sql, &params)
                        .unwrap()
                        .iter()
                        .map(|row| row.get_as::<i64>(0).unwrap())
                        .collect();
                    assert_eq!(ids, expected, "project_scope={project_scope}, query={text:?}");
                }
            }
        });
    }

    #[test]
    fn plan_with_numeric_thread_includes_the_root_message() {
        let mut q = SearchQuery::messages("test", 1);
        q.thread_id = Some("42".to_string());
        let plan = plan_search(&q);
        assert!(
            plan.sql.contains("(m.thread_id = ? OR m.id = ?)"),
            "{}",
            plan.sql
        );
        assert!(
            plan.params
                .iter()
                .any(|param| matches!(param, PlanParam::Int(42)))
        );
    }

    #[test]
    fn plan_with_ack_required() {
        let mut q = SearchQuery::messages("test", 1);
        q.ack_required = Some(true);
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.ack_required = ?"));
    }

    #[test]
    fn plan_with_time_range() {
        let mut q = SearchQuery::messages("test", 1);
        q.time_range = TimeRange {
            min_ts: Some(100),
            max_ts: Some(999),
        };
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.created_ts >= ?"));
        assert!(plan.sql.contains("m.created_ts <= ?"));
        assert!(plan.facets_applied.contains(&"time_range_min".to_string()));
        assert!(plan.facets_applied.contains(&"time_range_max".to_string()));
    }

    #[test]
    fn plan_with_direction_outbox() {
        let mut q = SearchQuery::messages("test", 1);
        q.direction = Some(Direction::Outbox);
        q.agent_name = Some("BlueLake".to_string());
        let plan = plan_search(&q);
        assert!(plan.sql.contains("a.name = ? COLLATE NOCASE"));
        assert!(plan.facets_applied.contains(&"direction".to_string()));
    }

    #[test]
    fn plan_with_direction_inbox() {
        let mut q = SearchQuery::messages("test", 1);
        q.direction = Some(Direction::Inbox);
        q.agent_name = Some("BlueLake".to_string());
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.recipients_json"));
        assert!(!plan.sql.contains("JOIN agents ra"));
        assert!(plan.facets_applied.contains(&"direction".to_string()));
    }

    #[test]
    fn plan_agent_name_without_direction() {
        let mut q = SearchQuery::messages("test", 1);
        q.agent_name = Some("BlueLake".to_string());
        let plan = plan_search(&q);
        // Should match sender OR recipient
        assert!(plan.sql.contains("a.name = ? COLLATE NOCASE"));
        assert!(plan.sql.contains("m.recipients_json"));
        assert!(!plan.sql.contains("JOIN agents ra"));
        assert!(plan.facets_applied.contains(&"agent_name".to_string()));
    }

    // ── plan_search: cursor pagination ─────────────────────────────

    #[test]
    fn plan_with_cursor() {
        let cursor = SearchCursor {
            score: -2.5,
            id: 100,
        };
        let mut q = SearchQuery::messages("test", 1);
        q.cursor = Some(cursor.encode());
        let plan = plan_search(&q);
        assert!(plan.sql.contains("m.id > ?"));
        assert!(!plan.sql.contains("0.0 > ?"));
        assert!(plan.facets_applied.contains(&"cursor".to_string()));
    }

    #[test]
    fn plan_with_cursor_recency_uses_created_ts_expression() {
        let cursor = SearchCursor {
            score: -1_700_000_000_000_000.0,
            id: 123,
        };
        let mut q = SearchQuery::messages("test", 1);
        q.ranking = RankingMode::Recency;
        q.cursor = Some(cursor.encode());
        let plan = plan_search(&q);
        assert!(plan.sql.contains("ORDER BY m.created_ts DESC, m.id ASC"));
        assert!(
            plan.sql
                .contains("m.created_ts <= ? AND (-CAST(m.created_ts AS REAL) > ?")
        );
        assert!(plan.facets_applied.contains(&"cursor".to_string()));
    }

    #[test]
    fn plan_with_cursor_oldest_orders_and_continues_ascending() {
        let cursor = SearchCursor {
            score: 1_700_000_000_000_000.0,
            id: 123,
        };
        let mut q = SearchQuery::messages("test", 1);
        q.ranking = RankingMode::Oldest;
        q.cursor = Some(cursor.encode());
        let plan = plan_search(&q);
        assert!(
            plan.sql.contains("ORDER BY m.created_ts ASC, m.id ASC"),
            "{}",
            plan.sql
        );
        assert!(
            plan.sql
                .contains("m.created_ts >= ? AND (CAST(m.created_ts AS REAL) > ?"),
            "{}",
            plan.sql
        );
        assert!(!plan.sql.contains("-CAST"), "{}", plan.sql);
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn chronological_cursor_range_preserves_rounded_timestamp_ties() {
        // Values above 2^53 are not all representable in the cursor's f64.
        // Test both sides of its rounding cells, signed limits, and epoch.
        let anchors = [
            i64::MIN + 4096,
            -(1_i64 << 54),
            -(1_i64 << 53),
            -1,
            0,
            1,
            1_i64 << 53,
            1_i64 << 54,
            i64::MAX - 4096,
        ];
        for ranking in [RankingMode::Recency, RankingMode::Oldest] {
            for anchor in anchors {
                let score = if ranking == RankingMode::Recency {
                    -(anchor as f64)
                } else {
                    anchor as f64
                };
                let query = SearchQuery {
                    ranking,
                    cursor: Some(SearchCursor { score, id: 10 }.encode()),
                    ..SearchQuery::messages("needle", 1)
                };
                let plan = plan_search(&query);
                let floats: Vec<_> = plan
                    .params
                    .iter()
                    .filter_map(|param| match param {
                        PlanParam::Float(value) => Some(*value),
                        _ => None,
                    })
                    .collect();
                assert_eq!(floats.len(), 3, "{ranking:?}: {}", plan.sql);
                assert_eq!(&floats[1..], &[score, score]);
                let bound = floats[0];
                for delta in -2048..=2048 {
                    let timestamp = anchor.saturating_add(delta);
                    let rounded = timestamp as f64;
                    let candidate_score = if ranking == RankingMode::Recency {
                        -rounded
                    } else {
                        rounded
                    };
                    // Include the equal-score case: a larger message ID may
                    // legally continue within this timestamp rounding cell.
                    if candidate_score >= score {
                        assert!(
                            if ranking == RankingMode::Recency {
                                rounded < bound
                            } else {
                                rounded > bound
                            },
                            "{ranking:?}: {timestamp} at {score} excluded by {bound}"
                        );
                    }
                }
            }
        }
    }

    // ── plan_search: filter-only (no text) ─────────────────────────

    #[test]
    fn plan_filter_only_with_facets() {
        let q = SearchQuery {
            doc_kind: DocKind::Message,
            project_id: Some(1),
            importance: vec![Importance::Urgent],
            ..Default::default()
        };
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::FilterOnly);
        assert!(plan.sql.contains("m.importance IN (?)"));
        assert!(plan.sql.contains("m.project_id = ?"));
        assert!(
            plan.sql
                .contains("LEFT JOIN agents a ON a.id = m.sender_id")
        );
        assert!(!plan.sql.contains("fts_messages"));
    }

    // ── plan_search: agent search ──────────────────────────────────

    #[test]
    fn plan_agent_uses_like_fallback() {
        // Identity FTS tables (fts_agents) are dropped at runtime, so agent
        // searches must always use LIKE fallback.
        let q = SearchQuery::agents("blue", 1);
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        assert!(plan.sql.contains("a.name LIKE ?"));
        assert!(plan.sql.contains("a.project_id = ?"));
    }

    #[test]
    fn plan_agent_empty() {
        let q = SearchQuery::agents("", 1);
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Empty);
    }

    // ── plan_search: project search ────────────────────────────────

    #[test]
    fn plan_project_uses_like_fallback() {
        // Identity FTS tables (fts_projects) are dropped at runtime, so project
        // searches must always use LIKE fallback.
        let q = SearchQuery::projects("my-proj");
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        assert!(plan.sql.contains("p.slug LIKE ?"));
    }

    #[test]
    fn plan_project_empty() {
        let q = SearchQuery::projects("");
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Empty);
    }

    // ── explain ────────────────────────────────────────────────────

    #[test]
    fn explain_output() {
        let q = SearchQuery::messages("test", 1);
        let plan = plan_search(&q);
        let explain = plan.explain();
        assert_eq!(explain.method, "like_fallback");
        assert!(explain.used_like_fallback);
        assert_ne!(explain.sql, "");
    }

    #[test]
    fn explain_like_fallback() {
        // Use a query that sanitize_fts_query would reject but has extractable terms
        // Parentheses without matching are tricky for FTS5, so let's use a term
        // that sanitize_fts_query passes but FTS5 would reject at runtime.
        // For this unit test, we just verify the plan chooses LIKE when sanitization fails.
        let q = SearchQuery::messages("***", 1);
        let plan = plan_search(&q);
        // *** sanitizes to None, and LIKE terms from *** are empty → Empty
        assert_eq!(plan.method, PlanMethod::Empty);
    }

    // ── PlanMethod ─────────────────────────────────────────────────

    #[test]
    fn plan_method_as_str() {
        assert_eq!(PlanMethod::TextMatch.as_str(), "text_match");
        assert_eq!(PlanMethod::Like.as_str(), "like_fallback");
        assert_eq!(PlanMethod::FilterOnly.as_str(), "filter_only");
        assert_eq!(PlanMethod::Empty.as_str(), "empty");
    }

    // ── Limit propagation ──────────────────────────────────────────

    #[test]
    fn plan_propagates_limit() {
        let mut q = SearchQuery::messages("hello", 1);
        q.limit = Some(25);
        let plan = plan_search(&q);
        // The last param should be the limit
        assert!(plan.sql.contains("LIMIT ?"));
        assert!(
            plan.sql.contains("m.topic"),
            "message search plans must project topic metadata"
        );
        if let Some(PlanParam::Int(v)) = plan.params.last() {
            assert_eq!(*v, 25);
        } else {
            panic!("last param should be Int limit");
        }
    }

    // ── Serde roundtrip ────────────────────────────────────────────

    #[test]
    fn search_query_serde_roundtrip() {
        let q = SearchQuery {
            text: "hello".to_string(),
            doc_kind: DocKind::Message,
            importance: vec![Importance::Urgent],
            time_range: TimeRange {
                min_ts: Some(100),
                max_ts: None,
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&q).unwrap();
        let q2: SearchQuery = serde_json::from_str(&json).unwrap();
        assert_eq!(q2.text, "hello");
        assert_eq!(q2.importance.len(), 1);
        assert_eq!(q2.time_range.min_ts, Some(100));
    }

    #[test]
    fn search_result_serde() {
        let r = SearchResult {
            doc_kind: DocKind::Message,
            id: 1,
            project_id: Some(2),
            title: "Subject".to_string(),
            body: "Body text".to_string(),
            score: Some(-1.5),
            importance: Some("urgent".to_string()),
            ack_required: Some(true),
            created_ts: Some(1000),
            thread_id: Some("t1".to_string()),
            topic: Some("br-abc.1".to_string()),
            from_agent: Some("Blue".to_string()),
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        let r2: SearchResult = serde_json::from_str(&json).unwrap();
        assert_eq!(r2.id, 1);
        assert_eq!(r2.score, Some(-1.5));
        assert_eq!(r2.topic.as_deref(), Some("br-abc.1"));
        assert!(!r2.redacted);
    }

    // ── Multiple facets combined ───────────────────────────────────

    #[test]
    fn plan_multiple_facets_combined() {
        let mut q = SearchQuery::messages("hello", 1);
        q.importance = vec![Importance::Urgent];
        q.thread_id = Some("my-thread".to_string());
        q.ack_required = Some(true);
        q.time_range = TimeRange {
            min_ts: Some(0),
            max_ts: Some(999),
        };
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        // All facets should be in the SQL
        assert!(plan.sql.contains("m.importance IN (?)"));
        assert!(plan.sql.contains("m.thread_id = ?"));
        assert!(plan.sql.contains("m.ack_required = ?"));
        assert!(plan.sql.contains("m.created_ts >= ?"));
        assert!(plan.sql.contains("m.created_ts <= ?"));
        assert!(plan.sql.contains("m.project_id = ?"));
        // 6 facets applied
        assert_eq!(plan.facets_applied.len(), 6);
    }

    // ── ScopePolicy ───────────────────────────────────────────────

    #[test]
    fn scope_policy_unrestricted_not_restricted() {
        assert!(!ScopePolicy::Unrestricted.is_restricted());
    }

    #[test]
    fn scope_policy_caller_scoped_is_restricted() {
        let policy = ScopePolicy::CallerScoped {
            caller_agent: "BlueLake".to_string(),
        };
        assert!(policy.is_restricted());
    }

    #[test]
    fn scope_policy_project_set_is_restricted() {
        let policy = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![1, 2],
        };
        assert!(policy.is_restricted());
    }

    #[test]
    fn scope_policy_serde_roundtrip() {
        let policy = ScopePolicy::CallerScoped {
            caller_agent: "TestAgent".to_string(),
        };
        let json = serde_json::to_string(&policy).unwrap();
        let p2: ScopePolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(p2, policy);
    }

    // ── RedactionConfig ───────────────────────────────────────────

    #[test]
    fn redaction_config_default_inactive() {
        let config = RedactionConfig::default();
        assert!(!config.is_active());
    }

    #[test]
    fn redaction_config_contact_blocked_active() {
        let config = RedactionConfig::contact_blocked();
        assert!(config.is_active());
        assert!(config.redact_body);
        assert!(!config.redact_agent_names);
        assert!(config.redact_thread_ids);
    }

    #[test]
    fn redaction_config_strict_all_active() {
        let config = RedactionConfig::strict();
        assert!(config.is_active());
        assert!(config.redact_body);
        assert!(config.redact_agent_names);
        assert!(config.redact_thread_ids);
    }

    // ── AuditAction ───────────────────────────────────────────────

    #[test]
    fn audit_action_as_str() {
        assert_eq!(AuditAction::Denied.as_str(), "denied");
        assert_eq!(AuditAction::Redacted.as_str(), "redacted");
    }

    // ── Plan with ProjectSet scope ────────────────────────────────

    #[test]
    fn plan_message_with_project_set_scope() {
        let mut q = SearchQuery::messages("hello", 1);
        q.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![1, 2, 3],
        };
        let plan = plan_search(&q);
        assert_eq!(plan.method, PlanMethod::Like);
        assert!(plan.sql.contains("m.project_id IN (?, ?, ?)"));
        assert!(plan.scope_enforced);
        assert!(
            plan.facets_applied
                .contains(&"scope_project_set".to_string())
        );
    }

    #[test]
    fn plan_agent_with_project_set_scope() {
        let mut q = SearchQuery::agents("blue", 1);
        q.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![5],
        };
        let plan = plan_search(&q);
        assert!(plan.sql.contains("a.project_id IN (?)"));
        assert!(plan.scope_enforced);
    }

    #[test]
    fn plan_project_with_project_set_scope() {
        let mut q = SearchQuery::projects("myproj");
        q.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![10, 20],
        };
        let plan = plan_search(&q);
        assert!(plan.sql.contains("p.id IN (?, ?)"));
        assert!(plan.scope_enforced);
    }

    #[test]
    fn plan_caller_scoped_not_sql_enforced() {
        // CallerScoped doesn't add SQL — relies on post-processing
        let mut q = SearchQuery::messages("hello", 1);
        q.scope = ScopePolicy::CallerScoped {
            caller_agent: "BlueLake".to_string(),
        };
        let plan = plan_search(&q);
        assert!(!plan.scope_enforced);
        assert!(plan.scope_label.starts_with("caller_scoped"));
    }

    #[test]
    fn plan_scope_label_in_explain() {
        let mut q = SearchQuery::messages("hello", 1);
        q.scope = ScopePolicy::ProjectSet {
            allowed_project_ids: vec![1],
        };
        let plan = plan_search(&q);
        let explain = plan.explain();
        assert!(explain.scope_policy.starts_with("project_set"));
    }

    // ── apply_visibility ──────────────────────────────────────────

    fn make_result(id: i64, project_id: i64) -> SearchResult {
        SearchResult {
            doc_kind: DocKind::Message,
            id,
            project_id: Some(project_id),
            title: format!("Subject {id}"),
            body: format!("Body {id}"),
            score: Some(-1.0),
            importance: Some("normal".to_string()),
            ack_required: None,
            created_ts: Some(1000),
            thread_id: Some("t1".to_string()),
            topic: None,
            from_agent: Some("BlueLake".to_string()),
            from_agent_id: None,
            to: None,
            cc: None,
            bcc: None,
            reason_codes: Vec::new(),
            score_factors: Vec::new(),
            redacted: false,
            redaction_reason: None,
        }
    }

    #[test]
    fn visibility_unrestricted_passes_all() {
        let results = vec![make_result(1, 10), make_result(2, 20)];
        let ctx = VisibilityContext {
            caller_project_ids: vec![10],
            approved_contact_ids: vec![],
            policy: ScopePolicy::Unrestricted,
            redaction: RedactionConfig::default(),
        };
        let (visible, audit) = apply_visibility(results, &ctx);
        assert_eq!(visible.len(), 2);
        assert!(audit.is_empty());
    }

    #[test]
    fn visibility_caller_scoped_denies_outside_projects() {
        let results = vec![make_result(1, 10), make_result(2, 20), make_result(3, 10)];
        let ctx = VisibilityContext {
            caller_project_ids: vec![10],
            approved_contact_ids: vec![],
            policy: ScopePolicy::CallerScoped {
                caller_agent: "BlueLake".to_string(),
            },
            redaction: RedactionConfig::default(), // not active → deny
        };
        let (visible, audit) = apply_visibility(results, &ctx);
        // Only results from project 10 are visible
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].id, 1);
        assert_eq!(visible[1].id, 3);
        // Result from project 20 was denied
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, AuditAction::Denied);
        assert_eq!(audit[0].doc_id, 2);
    }

    #[test]
    fn visibility_caller_scoped_redacts_when_configured() {
        let results = vec![make_result(1, 10), make_result(2, 20)];
        let ctx = VisibilityContext {
            caller_project_ids: vec![10],
            approved_contact_ids: vec![],
            policy: ScopePolicy::CallerScoped {
                caller_agent: "BlueLake".to_string(),
            },
            redaction: RedactionConfig::contact_blocked(),
        };
        let (visible, audit) = apply_visibility(results, &ctx);
        assert_eq!(visible.len(), 2);
        // First result unredacted
        assert!(!visible[0].redacted);
        assert_eq!(visible[0].body, "Body 1");
        // Second result redacted
        assert!(visible[1].redacted);
        assert_eq!(visible[1].body, "[content hidden — contact policy]");
        assert_eq!(visible[1].title, "[content hidden — contact policy]");
        assert!(visible[1].thread_id.is_none()); // thread_id redacted
        assert!(visible[1].from_agent.is_some()); // agent name NOT redacted in contact_blocked
        // Audit
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, AuditAction::Redacted);
    }

    #[test]
    fn visibility_strict_redaction_hides_agent_names() {
        let results = vec![make_result(1, 99)];
        let ctx = VisibilityContext {
            caller_project_ids: vec![10],
            approved_contact_ids: vec![],
            policy: ScopePolicy::CallerScoped {
                caller_agent: "BlueLake".to_string(),
            },
            redaction: RedactionConfig::strict(),
        };
        let (visible, audit) = apply_visibility(results, &ctx);
        assert_eq!(visible.len(), 1);
        assert!(visible[0].redacted);
        assert_eq!(visible[0].from_agent.as_deref(), Some("[redacted]"));
        assert!(visible[0].thread_id.is_none());
        assert_eq!(audit.len(), 1);
    }

    #[test]
    fn visibility_project_set_filters_by_allowed_ids() {
        let results = vec![make_result(1, 10), make_result(2, 20), make_result(3, 30)];
        let ctx = VisibilityContext {
            caller_project_ids: vec![],
            approved_contact_ids: vec![],
            policy: ScopePolicy::ProjectSet {
                allowed_project_ids: vec![10, 30],
            },
            redaction: RedactionConfig::default(),
        };
        let (visible, audit) = apply_visibility(results, &ctx);
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].id, 1);
        assert_eq!(visible[1].id, 3);
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].doc_id, 2);
    }

    // ── SearchAuditEntry serde ────────────────────────────────────

    #[test]
    fn audit_entry_serde_roundtrip() {
        let entry = SearchAuditEntry {
            action: AuditAction::Denied,
            doc_kind: DocKind::Message,
            doc_id: 42,
            project_id: Some(1),
            reason: "not visible".to_string(),
            policy: "caller_scoped:BlueLake".to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let e2: SearchAuditEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(e2.action, AuditAction::Denied);
        assert_eq!(e2.doc_id, 42);
    }

    // ── SearchResponse with audit ─────────────────────────────────

    #[test]
    fn search_response_audit_omitted_when_empty() {
        let resp = SearchResponse {
            results: vec![],
            ranking: RankingMode::Relevance,
            next_cursor: None,
            explain: None,
            assistance: None,
            guidance: None,
            audit: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("audit"));
    }

    #[test]
    fn search_response_audit_included_when_present() {
        let resp = SearchResponse {
            results: vec![],
            ranking: RankingMode::Relevance,
            next_cursor: None,
            explain: None,
            assistance: None,
            guidance: None,
            audit: vec![SearchAuditEntry {
                action: AuditAction::Redacted,
                doc_kind: DocKind::Message,
                doc_id: 1,
                project_id: Some(1),
                reason: "test".to_string(),
                policy: "test".to_string(),
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("audit"));
        assert!(json.contains("redacted"));
    }

    // ── ZeroResultGuidance serialization ─────────────────────────

    #[test]
    fn guidance_omitted_when_none() {
        let resp = SearchResponse {
            results: vec![],
            ranking: RankingMode::Relevance,
            next_cursor: None,
            explain: None,
            assistance: None,
            guidance: None,
            audit: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("guidance"));
    }

    #[test]
    fn guidance_included_when_present() {
        let resp = SearchResponse {
            results: vec![],
            ranking: RankingMode::Relevance,
            next_cursor: None,
            explain: None,
            assistance: None,
            guidance: Some(ZeroResultGuidance {
                summary: "No results found.".to_string(),
                suggestions: vec![RecoverySuggestion {
                    kind: "simplify_query".to_string(),
                    label: "Simplify search terms".to_string(),
                    detail: Some("Explanation here.".to_string()),
                }],
            }),
            audit: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("guidance"));
        assert!(json.contains("simplify_query"));
        assert!(json.contains("Simplify search terms"));
    }

    #[test]
    fn guidance_roundtrip_serde() {
        let original = ZeroResultGuidance {
            summary: "No results.".to_string(),
            suggestions: vec![
                RecoverySuggestion {
                    kind: "drop_filter".to_string(),
                    label: "Remove filter".to_string(),
                    detail: None,
                },
                RecoverySuggestion {
                    kind: "fix_typo".to_string(),
                    label: "Did you mean from:X?".to_string(),
                    detail: Some("Explanation here.".to_string()),
                },
            ],
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: ZeroResultGuidance = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.summary, original.summary);
        assert_eq!(restored.suggestions.len(), 2);
        assert_eq!(restored.suggestions[0].kind, "drop_filter");
        assert!(restored.suggestions[0].detail.is_none());
        assert_eq!(restored.suggestions[1].kind, "fix_typo");
        assert!(restored.suggestions[1].detail.is_some());
    }

    // ── SearchQuery with scope serde ──────────────────────────────

    #[test]
    fn search_query_with_scope_serde() {
        let q = SearchQuery {
            text: "test".to_string(),
            scope: ScopePolicy::CallerScoped {
                caller_agent: "BlueLake".to_string(),
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&q).unwrap();
        let q2: SearchQuery = serde_json::from_str(&json).unwrap();
        match q2.scope {
            ScopePolicy::CallerScoped { caller_agent } => {
                assert_eq!(caller_agent, "BlueLake");
            }
            _ => panic!("expected CallerScoped"),
        }
    }
}
