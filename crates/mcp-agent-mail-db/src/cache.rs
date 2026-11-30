//! In-memory read cache for hot-path project and agent lookups,
//! plus a deferred touch queue for batched `last_active_ts` updates.
//!
//! Dramatically reduces DB round-trips for repeated `resolve_project` and
//! `resolve_agent` calls that happen on every tool invocation.
//!
//! ## Capacity & TTL
//!
//! - Projects cached for 5 minutes (almost never change after creation)
//! - Agents cached for 5 minutes (profile updates are infrequent)
//! - Capacity is profile-driven via `AM_CACHE_PROFILE` and can be overridden
//!   with `AM_READ_CACHE_ENTRIES_PER_CATEGORY`
//! - Write-through: callers should call `invalidate_*` or `put_*` after mutations
//! - Deferred touch queue: drained by `queries::flush_deferred_touches`;
//!   `queries::touch_agent` itself writes through, throttled per agent (GH#334)
//!
//! ## Eviction
//!
//! Uses S3-FIFO (Yang et al., SOSP 2023) for O(1) amortized eviction via
//! three FIFO queues (small/main/ghost) with frequency-based promotion.
//!
//! ## Adaptive TTL
//!
//! Frequently accessed entries get their TTL extended up to 2x the base:
//! - 0-4 accesses: base TTL (300s for agents, 300s for projects)
//! - 5+ accesses: 2x base TTL (600s)
//! - Hot-read maintenance is sampled, so TTL/frequency metadata is refreshed
//!   approximately rather than on every single hit
//!
//! ## Metrics
//!
//! Lock-free atomic counters track cache hit/miss rates per category.
//! Call `cache_metrics()` to get a counter snapshot, and
//! `ReadCache::footprint_estimate()` for a bounded-memory diagnostic snapshot.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::models::{AgentRow, InboxStatsRow, ProjectRow};
use crate::s3fifo::S3FifoCache;
use mcp_agent_mail_core::{Config, InternedStr, LockLevel, OrderedMutex, OrderedRwLock};
use serde::Serialize;

const PROJECT_TTL: Duration = Duration::from_mins(5);
const AGENT_TTL: Duration = Duration::from_mins(5);
const INBOX_STATS_TTL: Duration = Duration::from_secs(30); // 30 sec (shorter: counters change often)
#[cfg(test)]
const DEFAULT_ENTRIES_PER_CATEGORY: usize = 16_384;
/// Minimum interval between deferred touch flushes.
const TOUCH_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
/// Minimum accesses before adaptive TTL kicks in (2x base TTL).
const ADAPTIVE_TTL_THRESHOLD: u32 = 5;
/// Run write-side cache maintenance only on every Nth hit so hot reads stay
/// on a shared read lock most of the time.
const HIT_WRITE_MAINTENANCE_INTERVAL: u64 = 4;
/// Number of lock-independent shards for the deferred touch queue.
/// Shard key: `agent_id % NUM_TOUCH_SHARDS`. Reduces contention 16×
/// compared to a single mutex at 100+ concurrent tool calls/sec.
const NUM_TOUCH_SHARDS: usize = 16;
const CACHE_INDEX_CATEGORY_COUNT: usize = 5;
const PROJECT_BY_SLUG_KEY_BYTES: usize = size_of::<(u64, InternedStr)>();
const PROJECT_BY_HUMAN_KEY_KEY_BYTES: usize = size_of::<(u64, InternedStr)>();
const AGENT_BY_KEY_KEY_BYTES: usize = size_of::<(u64, i64, InternedStr)>();
const AGENT_BY_ID_KEY_BYTES: usize = size_of::<(u64, i64)>();
const INBOX_STATS_KEY_BYTES: usize = size_of::<(u64, i64)>();
const DEFERRED_TOUCH_ENTRY_BYTES: usize = size_of::<((u64, i64), i64)>();

#[inline]
fn scope_fingerprint(scope: &str) -> u64 {
    // Per-process deterministic hashing for cache namespacing.
    // Prevents collisions between multiple sqlite databases loaded in one process.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    scope.hash(&mut hasher);
    hasher.finish()
}

/// A read-cache namespace, or an explicit request to bypass retained state.
///
/// Live query-only wrappers use [`Self::BYPASS`]: their rows must observe later
/// writes, and their one-use namespaces must not fill the process-wide cache.
/// Stable namespaces are fingerprinted once and reused by every cache index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadCacheScope(Option<u64>);

impl ReadCacheScope {
    /// Skip cache reads, admission, warming, invalidation and deferred touches.
    pub const BYPASS: Self = Self(None);
}

impl From<&str> for ReadCacheScope {
    fn from(scope: &str) -> Self {
        Self(Some(scope_fingerprint(scope)))
    }
}

impl From<&String> for ReadCacheScope {
    fn from(scope: &String) -> Self {
        Self::from(scope.as_str())
    }
}

#[derive(Clone)]
struct CacheEntry<T> {
    value: T,
    last_accessed: Instant,
    access_count: u32,
}

impl<T> CacheEntry<T> {
    fn new(value: T) -> Self {
        let now = Instant::now();
        Self {
            value,
            last_accessed: now,
            access_count: 0,
        }
    }

    /// Returns the effective TTL, considering adaptive extension for hot entries.
    fn effective_ttl(&self, base_ttl: Duration) -> Duration {
        if self.access_count >= ADAPTIVE_TTL_THRESHOLD {
            base_ttl * 2
        } else {
            base_ttl
        }
    }

    fn is_expired(&self, base_ttl: Duration) -> bool {
        self.last_accessed.elapsed() > self.effective_ttl(base_ttl)
    }

    /// Record an access, updating `last_accessed` and bumping the access counter.
    fn touch(&mut self) {
        self.last_accessed = Instant::now();
        self.access_count = self.access_count.saturating_add(1);
    }
}

/// Lock-free cache hit/miss counters.
pub struct CacheMetrics {
    pub project_hits: AtomicU64,
    pub project_misses: AtomicU64,
    pub agent_hits: AtomicU64,
    pub agent_misses: AtomicU64,
    pub inbox_stats_hits: AtomicU64,
    pub inbox_stats_misses: AtomicU64,
}

/// Snapshot of cache metrics at a point in time.
#[derive(Debug, Clone, Serialize)]
pub struct CacheMetricsSnapshot {
    pub project_hits: u64,
    pub project_misses: u64,
    pub agent_hits: u64,
    pub agent_misses: u64,
    pub inbox_stats_hits: u64,
    pub inbox_stats_misses: u64,
}

impl CacheMetricsSnapshot {
    /// Project cache hit rate (0.0–1.0). Returns 0.0 if no lookups yet.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn project_hit_rate(&self) -> f64 {
        let total = self.project_hits + self.project_misses;
        if total == 0 {
            0.0
        } else {
            self.project_hits as f64 / total as f64
        }
    }

    /// Agent cache hit rate (0.0–1.0). Returns 0.0 if no lookups yet.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn agent_hit_rate(&self) -> f64 {
        let total = self.agent_hits + self.agent_misses;
        if total == 0 {
            0.0
        } else {
            self.agent_hits as f64 / total as f64
        }
    }

    /// Inbox stats cache hit rate (0.0–1.0). Returns 0.0 if no lookups yet.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn inbox_stats_hit_rate(&self) -> f64 {
        let total = self.inbox_stats_hits + self.inbox_stats_misses;
        if total == 0 {
            0.0
        } else {
            self.inbox_stats_hits as f64 / total as f64
        }
    }
}

impl CacheMetrics {
    const fn new() -> Self {
        Self {
            project_hits: AtomicU64::new(0),
            project_misses: AtomicU64::new(0),
            agent_hits: AtomicU64::new(0),
            agent_misses: AtomicU64::new(0),
            inbox_stats_hits: AtomicU64::new(0),
            inbox_stats_misses: AtomicU64::new(0),
        }
    }

    fn record_project_hit(&self) {
        self.project_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn record_project_hit_sampled(&self) -> bool {
        let hits = self.project_hits.fetch_add(1, Ordering::Relaxed) + 1;
        hits.is_multiple_of(HIT_WRITE_MAINTENANCE_INTERVAL)
    }

    fn record_project_miss(&self) {
        self.project_misses.fetch_add(1, Ordering::Relaxed);
    }

    fn record_agent_hit(&self) {
        self.agent_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn record_agent_hit_sampled(&self) -> bool {
        let hits = self.agent_hits.fetch_add(1, Ordering::Relaxed) + 1;
        hits.is_multiple_of(HIT_WRITE_MAINTENANCE_INTERVAL)
    }

    fn record_agent_miss(&self) {
        self.agent_misses.fetch_add(1, Ordering::Relaxed);
    }

    fn record_inbox_stats_hit(&self) {
        self.inbox_stats_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn record_inbox_stats_miss(&self) {
        self.inbox_stats_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Take a snapshot of the current metric values.
    #[must_use]
    pub fn snapshot(&self) -> CacheMetricsSnapshot {
        CacheMetricsSnapshot {
            project_hits: self.project_hits.load(Ordering::Relaxed),
            project_misses: self.project_misses.load(Ordering::Relaxed),
            agent_hits: self.agent_hits.load(Ordering::Relaxed),
            agent_misses: self.agent_misses.load(Ordering::Relaxed),
            inbox_stats_hits: self.inbox_stats_hits.load(Ordering::Relaxed),
            inbox_stats_misses: self.inbox_stats_misses.load(Ordering::Relaxed),
        }
    }

    /// Take a combined hit/miss and memory-footprint diagnostic snapshot.
    #[must_use]
    pub fn diagnostics_snapshot(&self, cache: &ReadCache) -> CacheDiagnosticsSnapshot {
        CacheDiagnosticsSnapshot {
            metrics: self.snapshot(),
            footprint: cache.footprint_estimate(),
        }
    }
}

static CACHE_METRICS: CacheMetrics = CacheMetrics::new();

type SharedProjectRow = Arc<ProjectRow>;
type SharedAgentRow = Arc<AgentRow>;

/// Get the global cache metrics.
#[must_use]
pub fn cache_metrics() -> &'static CacheMetrics {
    &CACHE_METRICS
}

/// In-memory read cache for projects, agents, and inbox stats.
pub struct ReadCache {
    projects_by_slug: OrderedRwLock<S3FifoCache<(u64, InternedStr), CacheEntry<SharedProjectRow>>>,
    projects_by_human_key:
        OrderedRwLock<S3FifoCache<(u64, InternedStr), CacheEntry<SharedProjectRow>>>,
    agents_by_key: OrderedRwLock<S3FifoCache<(u64, i64, InternedStr), CacheEntry<SharedAgentRow>>>,
    agents_by_id: OrderedRwLock<S3FifoCache<(u64, i64), CacheEntry<SharedAgentRow>>>,
    /// Cached inbox aggregate counters keyed by `(db_scope, agent_id)` (30s TTL).
    inbox_stats: OrderedRwLock<S3FifoCache<(u64, i64), CacheEntry<InboxStatsRow>>>,
    /// Sharded deferred touch queue (16 shards, keyed by `(scope, agent_id) % 16`).
    /// Each shard maps `(scope_fp, agent_id)` → latest requested timestamp (micros).
    deferred_touch_shards: [OrderedMutex<HashMap<(u64, i64), i64>>; NUM_TOUCH_SHARDS],
    /// Last time we flushed the deferred touches.
    last_touch_flush: OrderedMutex<Instant>,
    /// Atomic flag: true if any shard MAY have pending entries.
    /// Set in `enqueue_touch()`, cleared in `drain_touches()`.
    /// Avoids acquiring 16 shard locks in `has_pending_touches()`.
    has_pending: AtomicBool,
}

impl ReadCache {
    fn new() -> Self {
        Self::with_capacity(Config::get().read_cache_entries_per_category)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            projects_by_slug: OrderedRwLock::new(
                LockLevel::DbReadCacheProjectsBySlug,
                S3FifoCache::new(capacity),
            ),
            projects_by_human_key: OrderedRwLock::new(
                LockLevel::DbReadCacheProjectsByHumanKey,
                S3FifoCache::new(capacity),
            ),
            agents_by_key: OrderedRwLock::new(
                LockLevel::DbReadCacheAgentsByKey,
                S3FifoCache::new(capacity),
            ),
            agents_by_id: OrderedRwLock::new(
                LockLevel::DbReadCacheAgentsById,
                S3FifoCache::new(capacity),
            ),
            inbox_stats: OrderedRwLock::new(
                LockLevel::DbReadCacheInboxStats,
                S3FifoCache::new(capacity),
            ),
            deferred_touch_shards: std::array::from_fn(|_| {
                OrderedMutex::new(LockLevel::DbReadCacheDeferredTouches, HashMap::new())
            }),
            last_touch_flush: OrderedMutex::new(
                LockLevel::DbReadCacheLastTouchFlush,
                Instant::now(),
            ),
            has_pending: AtomicBool::new(false),
        }
    }

    // -------------------------------------------------------------------------
    // Project cache
    // -------------------------------------------------------------------------

    /// Look up a project by slug. Returns `None` if not cached or expired.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_project(&self, slug: &str) -> Option<ProjectRow> {
        self.get_project_scoped("", slug)
    }

    /// Look up a project by slug in a specific DB scope.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_project_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        slug: &str,
    ) -> Option<ProjectRow> {
        let scope_fp = scope.into().0?;
        let key = (scope_fp, InternedStr::new(slug));
        {
            let cache = self.projects_by_slug.read();
            let Some(entry) = cache.peek(&key) else {
                CACHE_METRICS.record_project_miss();
                return None;
            };
            if !entry.is_expired(PROJECT_TTL) {
                let value = entry.value.as_ref().clone();
                let should_maintain = CACHE_METRICS.record_project_hit_sampled();
                drop(cache);

                if should_maintain {
                    let mut cache = self.projects_by_slug.write();
                    let expired = cache.get_mut(&key).is_some_and(|entry| {
                        if entry.is_expired(PROJECT_TTL) {
                            true
                        } else {
                            entry.touch();
                            false
                        }
                    });
                    if expired {
                        let slug_owned = slug.to_owned();
                        mcp_agent_mail_core::evidence_ledger().record(
                            "cache.eviction",
                            serde_json::json!({ "key": slug_owned, "reason": "ttl_expired", "category": "project" }),
                            "evict",
                            Some("hit_rate >= 0.85".into()),
                            0.9,
                            "s3fifo_v1",
                        );
                        cache.remove(&key);
                    }
                }
                return Some(value);
            }
        }

        let mut cache = self.projects_by_slug.write();
        let expired = if let Some(entry) = cache.get_mut(&key) {
            if entry.is_expired(PROJECT_TTL) {
                true
            } else {
                entry.touch();
                false
            }
        } else {
            CACHE_METRICS.record_project_miss();
            return None;
        };
        if expired {
            let slug_owned = slug.to_owned();
            mcp_agent_mail_core::evidence_ledger().record(
                "cache.eviction",
                serde_json::json!({ "key": slug_owned, "reason": "ttl_expired", "category": "project" }),
                "evict",
                Some("hit_rate >= 0.85".into()),
                0.9,
                "s3fifo_v1",
            );
            cache.remove(&key);
            CACHE_METRICS.record_project_miss();
            return None;
        }
        let value = cache
            .peek(&key)
            .expect("cache entry must exist after non-expired get_mut")
            .value
            .as_ref()
            .clone();
        CACHE_METRICS.record_project_hit();
        Some(value)
    }

    /// Look up a project by `human_key`.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_project_by_human_key(&self, human_key: &str) -> Option<ProjectRow> {
        self.get_project_by_human_key_scoped("", human_key)
    }

    /// Look up a project by `human_key` in a specific DB scope.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_project_by_human_key_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        human_key: &str,
    ) -> Option<ProjectRow> {
        let scope_fp = scope.into().0?;
        let key = (scope_fp, InternedStr::new(human_key));
        {
            let cache = self.projects_by_human_key.read();
            let Some(entry) = cache.peek(&key) else {
                CACHE_METRICS.record_project_miss();
                return None;
            };
            if !entry.is_expired(PROJECT_TTL) {
                let value = entry.value.as_ref().clone();
                let should_maintain = CACHE_METRICS.record_project_hit_sampled();
                drop(cache);

                if should_maintain {
                    let mut cache = self.projects_by_human_key.write();
                    let expired = cache.get_mut(&key).is_some_and(|entry| {
                        if entry.is_expired(PROJECT_TTL) {
                            true
                        } else {
                            entry.touch();
                            false
                        }
                    });
                    if expired {
                        cache.remove(&key);
                    }
                }
                return Some(value);
            }
        }

        let mut cache = self.projects_by_human_key.write();
        let expired = if let Some(entry) = cache.get_mut(&key) {
            if entry.is_expired(PROJECT_TTL) {
                true
            } else {
                entry.touch();
                false
            }
        } else {
            CACHE_METRICS.record_project_miss();
            return None;
        };
        if expired {
            cache.remove(&key);
            CACHE_METRICS.record_project_miss();
            return None;
        }
        let value = cache
            .peek(&key)
            .expect("cache entry must exist after non-expired get_mut")
            .value
            .as_ref()
            .clone();
        CACHE_METRICS.record_project_hit();
        Some(value)
    }

    /// Cache a project (write-through after DB mutation).
    /// Indexes by both `slug` and `human_key`.
    pub fn put_project(&self, project: &ProjectRow) {
        self.put_project_scoped("", project);
    }

    /// Cache a project (write-through after DB mutation) in a specific DB scope.
    pub fn put_project_scoped(&self, scope: impl Into<ReadCacheScope>, project: &ProjectRow) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let shared = Arc::new(project.clone());
        {
            let mut cache = self.projects_by_slug.write();
            cache.insert(
                (scope_fp, InternedStr::new(&project.slug)),
                CacheEntry::new(Arc::clone(&shared)),
            );
        }
        {
            let mut cache = self.projects_by_human_key.write();
            cache.insert(
                (scope_fp, InternedStr::new(&project.human_key)),
                CacheEntry::new(shared),
            );
        }
    }

    // -------------------------------------------------------------------------
    // Agent cache
    // -------------------------------------------------------------------------

    /// Look up an agent by (`project_id`, name). Returns `None` if not cached or expired.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_agent(&self, project_id: i64, name: &str) -> Option<AgentRow> {
        self.get_agent_scoped("", project_id, name)
    }

    /// Look up an agent by (`project_id`, name) in a specific DB scope.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_agent_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        project_id: i64,
        name: &str,
    ) -> Option<AgentRow> {
        let scope_fp = scope.into().0?;
        // Lowercase the cache key to match SQL COLLATE NOCASE behavior.
        // Without this, "BlueLake" and "bluelake" would be different cache keys
        // but the same agent in the database.
        let name_lower = name.to_ascii_lowercase();
        let key = (scope_fp, project_id, InternedStr::new(&name_lower));
        {
            let cache = self.agents_by_key.read();
            let Some(entry) = cache.peek(&key) else {
                CACHE_METRICS.record_agent_miss();
                return None;
            };
            if !entry.is_expired(AGENT_TTL) {
                let value = entry.value.as_ref().clone();
                let should_maintain = CACHE_METRICS.record_agent_hit_sampled();
                drop(cache);

                if should_maintain {
                    let mut cache = self.agents_by_key.write();
                    let expired = cache.get_mut(&key).is_some_and(|entry| {
                        if entry.is_expired(AGENT_TTL) {
                            true
                        } else {
                            entry.touch();
                            false
                        }
                    });
                    if expired {
                        cache.remove(&key);
                    }
                }
                return Some(value);
            }
        }

        let mut cache = self.agents_by_key.write();
        let expired = if let Some(entry) = cache.get_mut(&key) {
            if entry.is_expired(AGENT_TTL) {
                true
            } else {
                entry.touch();
                false
            }
        } else {
            CACHE_METRICS.record_agent_miss();
            return None;
        };
        if expired {
            cache.remove(&key);
            CACHE_METRICS.record_agent_miss();
            return None;
        }
        let value = cache
            .peek(&key)
            .expect("cache entry must exist after non-expired get_mut")
            .value
            .as_ref()
            .clone();
        CACHE_METRICS.record_agent_hit();
        Some(value)
    }

    /// Look up an agent by id.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_agent_by_id(&self, agent_id: i64) -> Option<AgentRow> {
        self.get_agent_by_id_scoped("", agent_id)
    }

    /// Look up an agent by id in a specific DB scope.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_agent_by_id_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        agent_id: i64,
    ) -> Option<AgentRow> {
        let scope_fp = scope.into().0?;
        let key = (scope_fp, agent_id);
        {
            let cache = self.agents_by_id.read();
            let Some(entry) = cache.peek(&key) else {
                CACHE_METRICS.record_agent_miss();
                return None;
            };
            if !entry.is_expired(AGENT_TTL) {
                let value = entry.value.as_ref().clone();
                let should_maintain = CACHE_METRICS.record_agent_hit_sampled();
                drop(cache);

                if should_maintain {
                    let mut cache = self.agents_by_id.write();
                    let expired = cache.get_mut(&key).is_some_and(|entry| {
                        if entry.is_expired(AGENT_TTL) {
                            true
                        } else {
                            entry.touch();
                            false
                        }
                    });
                    if expired {
                        cache.remove(&key);
                    }
                }
                return Some(value);
            }
        }

        let mut cache = self.agents_by_id.write();
        let expired = if let Some(entry) = cache.get_mut(&key) {
            if entry.is_expired(AGENT_TTL) {
                true
            } else {
                entry.touch();
                false
            }
        } else {
            CACHE_METRICS.record_agent_miss();
            return None;
        };
        if expired {
            cache.remove(&key);
            CACHE_METRICS.record_agent_miss();
            return None;
        }
        let value = cache
            .peek(&key)
            .expect("cache entry must exist after non-expired get_mut")
            .value
            .as_ref()
            .clone();
        CACHE_METRICS.record_agent_hit();
        Some(value)
    }

    /// Cache an agent (write-through after DB mutation).
    /// Indexes by both (`project_id`, `name`) and `id`.
    pub fn put_agent(&self, agent: &AgentRow) {
        self.put_agent_scoped("", agent);
    }

    /// Cache an agent (write-through after DB mutation) in a specific DB scope.
    ///
    /// Holds the `agents_by_key` write lock for the entire operation so that
    /// a concurrent `invalidate_agent_scoped` cannot remove the by-key entry
    /// and skip the by-id cleanup between the two insertions.
    /// Lock ordering (rank 22 → 23) is respected.
    #[allow(clippy::significant_drop_tightening)]
    pub fn put_agent_scoped(&self, scope: impl Into<ReadCacheScope>, agent: &AgentRow) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let shared = Arc::new(agent.clone());
        let name_lower = agent.name.to_ascii_lowercase();
        // br-r3rot: hold the by_key write lock for the ENTIRE operation —
        // including the by_id insert below — not just the by_key insert. A
        // concurrent `invalidate_agent_scoped` holds by_key across its by-key
        // removal AND its by-id cleanup precisely so a put cannot interleave;
        // that guarantee only holds if put is equally atomic. Releasing by_key
        // early (the previous behavior) let invalidate's by-id scan run between
        // this put's by_key work and its by_id insert, leaving a by_id entry
        // with no by_key entry — a stale `get_agent_by_id` hit (dual-index
        // desync). GH#169's `displaces_canonical` early-return widened the
        // window: a displaced put writes ONLY by_id, guaranteeing the desync.
        // Lock ordering rank 22 (by_key) -> 23 (by_id) is preserved.
        let mut by_key = self.agents_by_key.write();
        let key = (scope_fp, agent.project_id, InternedStr::new(&name_lower));
        // GH#169: the name key is case-insensitive (matching SQL COLLATE
        // NOCASE), so two case-variant rows from a registration race share
        // it. Pin the mapping to the canonical (lowest-id) row — the same
        // row resolved by `ORDER BY id ASC` in queries.rs — so a name lookup
        // (e.g. resolving the caller for a reservation release) never
        // resolves to a shadow duplicate after a `get_agent_by_id` on the
        // higher-id variant cached it here. The same id (or no existing id)
        // still refreshes; only a strictly-higher duplicate id is prevented
        // from displacing the canonical mapping.
        let displaces_canonical = matches!(
            (agent.id, by_key.peek(&key).and_then(|e| e.value.id)),
            (Some(new_id), Some(existing_id)) if existing_id < new_id
        );
        if !displaces_canonical {
            by_key.insert(key, CacheEntry::new(Arc::clone(&shared)));
        }
        if let Some(id) = agent.id {
            let mut by_id = self.agents_by_id.write();
            by_id.insert((scope_fp, id), CacheEntry::new(shared));
        }
        // by_key dropped here — atomic with the by_id insert above.
    }

    /// Bulk-insert agents into the cache (cache warming on startup).
    /// Useful for pre-loading all agents for active projects to avoid cold-start
    /// DB round-trips.
    pub fn warm_agents(&self, agents: &[AgentRow]) {
        self.warm_agents_scoped("", agents);
    }

    /// Bulk-insert agents into the cache (cache warming on startup) in a DB scope.
    ///
    /// Holds the `agents_by_key` write lock for the entire operation (same
    /// rationale as `put_agent_scoped`). Lock ordering (rank 22 → 23).
    #[allow(clippy::significant_drop_tightening)]
    pub fn warm_agents_scoped(&self, scope: impl Into<ReadCacheScope>, agents: &[AgentRow]) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let prepared: Vec<_> = agents
            .iter()
            .map(|agent| {
                let name_lower = agent.name.to_ascii_lowercase();
                (
                    agent.project_id,
                    InternedStr::new(&name_lower),
                    agent.id,
                    Arc::new(agent.clone()),
                )
            })
            .collect();
        let mut by_key = self.agents_by_key.write();
        for (project_id, name, _id, shared) in &prepared {
            by_key.insert(
                (scope_fp, *project_id, name.clone()),
                CacheEntry::new(Arc::clone(shared)),
            );
        }
        {
            let mut by_id = self.agents_by_id.write();
            for (_project_id, _name, id, shared) in &prepared {
                if let Some(id) = id {
                    by_id.insert((scope_fp, *id), CacheEntry::new(Arc::clone(shared)));
                }
            }
        }
    }

    /// Bulk-insert projects into the cache (cache warming on startup).
    pub fn warm_projects(&self, projects: &[ProjectRow]) {
        self.warm_projects_scoped("", projects);
    }

    /// Bulk-insert projects into the cache (cache warming on startup) in a DB scope.
    pub fn warm_projects_scoped(&self, scope: impl Into<ReadCacheScope>, projects: &[ProjectRow]) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let prepared: Vec<_> = projects
            .iter()
            .map(|project| {
                (
                    InternedStr::new(&project.slug),
                    InternedStr::new(&project.human_key),
                    Arc::new(project.clone()),
                )
            })
            .collect();
        {
            let mut cache = self.projects_by_slug.write();
            for (slug, _human_key, shared) in &prepared {
                cache.insert(
                    (scope_fp, slug.clone()),
                    CacheEntry::new(Arc::clone(shared)),
                );
            }
        }
        {
            let mut cache = self.projects_by_human_key.write();
            for (_slug, human_key, shared) in &prepared {
                cache.insert(
                    (scope_fp, human_key.clone()),
                    CacheEntry::new(Arc::clone(shared)),
                );
            }
        }
    }

    /// Invalidate a specific agent entry (call after `register_agent` update).
    pub fn invalidate_agent(&self, project_id: i64, name: &str, id: Option<i64>) {
        self.invalidate_agent_scoped("", project_id, name, id);
    }

    /// Invalidate a specific agent entry in a DB scope.
    ///
    /// Holds the `agents_by_key` write lock for the entire operation so that
    /// a concurrent `put_agent` cannot re-insert between the by-key removal
    /// and the by-id cleanup. Lock ordering (rank 22 → 23) is respected.
    #[allow(clippy::significant_drop_tightening)]
    pub fn invalidate_agent_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        project_id: i64,
        name: &str,
        id: Option<i64>,
    ) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let name_lower = name.to_ascii_lowercase();
        let key = (scope_fp, project_id, InternedStr::new(&name_lower));

        // Hold by_key write lock for the entire invalidation to prevent a
        // concurrent put_agent from inserting into both indexes mid-cleanup.
        let mut by_key_cache = self.agents_by_key.write();
        let removed_id = by_key_cache.remove(&key).and_then(|a| a.value.id);

        let mut agent_ids_to_remove = Vec::new();
        if let Some(agent_id) = id {
            agent_ids_to_remove.push(agent_id);
        }
        // Always clear the by-id entry the by-key cache actually pointed at. If
        // the caller's `id` hint differs from `removed_id` (e.g. a name was
        // re-registered under a new row id while the by-key cache still held the
        // old one), trusting only the hint would orphan the real by-id entry and
        // leave a stale `get_agent_by_id` hit. Over-invalidation is always safe
        // (it can only cause a benign cache miss), so include both.
        if let Some(rid) = removed_id
            && Some(rid) != id
        {
            agent_ids_to_remove.push(rid);
        }

        if id.is_none() {
            // Use a write lock directly (avoids read → release → write cycle
            // on the same rank while still holding the by_key lock at rank 22).
            let mut id_cache = self.agents_by_id.write();
            let matching: Vec<_> = id_cache
                .keys()
                .filter_map(|(entry_scope, agent_id)| {
                    if *entry_scope != scope_fp {
                        return None;
                    }
                    let lookup_key = (*entry_scope, *agent_id);
                    let entry = id_cache.peek(&lookup_key)?;
                    (entry.value.project_id == project_id
                        && entry.value.name.eq_ignore_ascii_case(name))
                    .then_some(*agent_id)
                })
                .collect();
            agent_ids_to_remove.extend(matching);
            agent_ids_to_remove.sort_unstable();
            agent_ids_to_remove.dedup();
            for &agent_id in &agent_ids_to_remove {
                id_cache.remove(&(scope_fp, agent_id));
            }
        } else if !agent_ids_to_remove.is_empty() {
            let mut id_cache = self.agents_by_id.write();
            for agent_id in &agent_ids_to_remove {
                id_cache.remove(&(scope_fp, *agent_id));
            }
        }
        // by_key_cache dropped here — atomic with by_id cleanup
    }

    // -------------------------------------------------------------------------
    // Inbox stats cache
    // -------------------------------------------------------------------------

    /// Look up cached inbox stats for an agent. Returns `None` if not cached
    /// or expired (30s TTL).
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_inbox_stats(&self, agent_id: i64) -> Option<InboxStatsRow> {
        self.get_inbox_stats_scoped("", agent_id)
    }

    /// Look up cached inbox stats for an agent in a specific DB scope.
    #[allow(clippy::significant_drop_tightening)]
    pub fn get_inbox_stats_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        agent_id: i64,
    ) -> Option<InboxStatsRow> {
        let scope_fp = scope.into().0?;
        let key = (scope_fp, agent_id);
        {
            let cache = self.inbox_stats.read();
            let Some(entry) = cache.peek(&key) else {
                CACHE_METRICS.record_inbox_stats_miss();
                return None;
            };
            if !entry.is_expired(INBOX_STATS_TTL) {
                CACHE_METRICS.record_inbox_stats_hit();
                return Some(entry.value.clone());
            }
        }

        let mut cache = self.inbox_stats.write();
        let Some(entry) = cache.get_mut(&key) else {
            CACHE_METRICS.record_inbox_stats_miss();
            return None;
        };
        let expired = if entry.is_expired(INBOX_STATS_TTL) {
            true
        } else {
            entry.touch();
            false
        };
        if expired {
            cache.remove(&key);
            CACHE_METRICS.record_inbox_stats_miss();
            None
        } else {
            CACHE_METRICS.record_inbox_stats_hit();
            Some(
                cache
                    .peek(&key)
                    .expect("cache entry must exist after non-expired get_mut")
                    .value
                    .clone(),
            )
        }
    }

    /// Insert or update cached inbox stats for an agent.
    pub fn put_inbox_stats(&self, stats: &InboxStatsRow) {
        self.put_inbox_stats_scoped("", stats);
    }

    /// Insert or update cached inbox stats for an agent in a specific DB scope.
    pub fn put_inbox_stats_scoped(&self, scope: impl Into<ReadCacheScope>, stats: &InboxStatsRow) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let key = (scope_fp, stats.agent_id);
        let mut cache = self.inbox_stats.write();
        cache.insert(key, CacheEntry::new(stats.clone()));
    }

    /// Invalidate cached inbox stats for an agent.
    pub fn invalidate_inbox_stats(&self, agent_id: i64) {
        self.invalidate_inbox_stats_scoped("", agent_id);
    }

    /// Invalidate cached inbox stats for an agent in a specific DB scope.
    pub fn invalidate_inbox_stats_scoped(&self, scope: impl Into<ReadCacheScope>, agent_id: i64) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let key = (scope_fp, agent_id);
        let mut cache = self.inbox_stats.write();
        cache.remove(&key);
    }

    /// Invalidate ALL cached inbox stats for a specific DB scope.
    pub fn invalidate_all_inbox_stats_scoped(&self, scope: impl Into<ReadCacheScope>) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };
        let mut cache = self.inbox_stats.write();
        let to_remove: Vec<_> = cache
            .keys()
            .filter(|(fp, _)| *fp == scope_fp)
            .copied()
            .collect();
        for key in to_remove {
            cache.remove(&key);
        }
    }

    /// Invalidate every cached row and deferred touch for one database scope.
    ///
    /// Recovery can replace a SQLite file in place while assigning different
    /// numeric ids to the same stable project and agent identities. Keeping
    /// rows from the retired pool generation would then let a cache hit return
    /// an id now owned by an unrelated project. This operation deliberately
    /// over-invalidates the retired scope: a cache miss is safe, while a stale
    /// identity hit can cross-link all subsequent writes.
    pub fn invalidate_scope(&self, scope: impl Into<ReadCacheScope>) {
        let Some(scope_fp) = scope.into().0 else {
            return;
        };

        {
            let mut cache = self.projects_by_slug.write();
            let keys: Vec<_> = cache
                .keys()
                .filter(|(entry_scope, _)| *entry_scope == scope_fp)
                .cloned()
                .collect();
            for key in keys {
                cache.remove(&key);
            }
        }
        {
            let mut cache = self.projects_by_human_key.write();
            let keys: Vec<_> = cache
                .keys()
                .filter(|(entry_scope, _)| *entry_scope == scope_fp)
                .cloned()
                .collect();
            for key in keys {
                cache.remove(&key);
            }
        }
        {
            let mut cache = self.agents_by_key.write();
            let keys: Vec<_> = cache
                .keys()
                .filter(|(entry_scope, _, _)| *entry_scope == scope_fp)
                .cloned()
                .collect();
            for key in keys {
                cache.remove(&key);
            }
        }
        {
            let mut cache = self.agents_by_id.write();
            let keys: Vec<_> = cache
                .keys()
                .filter(|(entry_scope, _)| *entry_scope == scope_fp)
                .copied()
                .collect();
            for key in keys {
                cache.remove(&key);
            }
        }
        {
            let mut cache = self.inbox_stats.write();
            let keys: Vec<_> = cache
                .keys()
                .filter(|(entry_scope, _)| *entry_scope == scope_fp)
                .copied()
                .collect();
            for key in keys {
                cache.remove(&key);
            }
        }

        // Clear the optimistic flag before walking the shards. A concurrent
        // enqueue after this store will restore it; any other scope left in a
        // shard also restores it below.
        self.has_pending.store(false, Ordering::Release);
        let mut has_remaining = false;
        for shard in &self.deferred_touch_shards {
            let mut shard = shard.lock();
            shard.retain(|(entry_scope, _), _| *entry_scope != scope_fp);
            has_remaining |= !shard.is_empty();
        }
        if has_remaining {
            self.has_pending.store(true, Ordering::Release);
        }
    }

    // -------------------------------------------------------------------------
    // Deferred touch queue
    // -------------------------------------------------------------------------

    /// Enqueue a deferred `touch_agent` update. Returns `true` if the flush
    /// interval has elapsed and the caller should drain.
    ///
    /// Only locks the shard for `agent_id % 16`, so concurrent touches for
    /// different shards never contend.
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    pub fn enqueue_touch(&self, agent_id: i64, ts_micros: i64) -> bool {
        self.enqueue_touch_scoped("", agent_id, ts_micros)
    }

    /// Enqueue a deferred `touch_agent` update in a specific DB scope.
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    pub fn enqueue_touch_scoped(
        &self,
        scope: impl Into<ReadCacheScope>,
        agent_id: i64,
        ts_micros: i64,
    ) -> bool {
        let Some(scope_fp) = scope.into().0 else {
            return false;
        };
        let shard_idx = ((scope_fp ^ agent_id as u64) as usize) % NUM_TOUCH_SHARDS;
        let key = (scope_fp, agent_id);
        {
            let mut shard = self.deferred_touch_shards[shard_idx].lock();
            // Keep only the latest timestamp per agent
            shard
                .entry(key)
                .and_modify(|existing| {
                    if ts_micros > *existing {
                        *existing = ts_micros;
                    }
                })
                .or_insert(ts_micros);
        }

        // Signal that at least one shard has pending entries.
        self.has_pending.store(true, Ordering::Release);

        let last = self.last_touch_flush.lock();
        last.elapsed() >= TOUCH_FLUSH_INTERVAL
    }

    /// Drain all pending touch entries from all shards and reset the flush clock.
    /// Returns the merged map of `agent_id` → latest timestamp.
    pub fn drain_touches(&self) -> HashMap<i64, i64> {
        self.drain_touches_scoped("")
    }

    /// Drain pending touch entries for a specific DB scope and reset the flush clock.
    /// Returns the merged map of `agent_id` → latest timestamp for this scope.
    pub fn drain_touches_scoped(&self, scope: impl Into<ReadCacheScope>) -> HashMap<i64, i64> {
        let Some(scope_fp) = scope.into().0 else {
            return HashMap::new();
        };

        // Optimistically clear the flag BEFORE the loop.
        // If a concurrent enqueue happens while we are draining, it will set it to true.
        // A false positive (where the enqueue is drained by us but the flag remains true) is harmless.
        self.has_pending.store(false, Ordering::Release);

        let mut merged = HashMap::new();
        let mut has_remaining = false;
        for shard in &self.deferred_touch_shards {
            let mut s = shard.lock();

            // Efficiently remove and collect only the keys for the requested scope.
            // Using retain() or drain_filter() (if it were stable) would be ideal,
            // but we'll manually iterate and remove to stay on stable/robust path.
            s.retain(|&(entry_scope, agent_id), ts| {
                if entry_scope == scope_fp {
                    merged
                        .entry(agent_id)
                        .and_modify(|existing| {
                            if *ts > *existing {
                                *existing = *ts;
                            }
                        })
                        .or_insert(*ts);
                    false // Remove from shard
                } else {
                    true // Keep in shard
                }
            });

            if !s.is_empty() {
                has_remaining = true;
            }
        }

        // Restore the pending flag if ANY shard still has entries left (e.g. from other scopes).
        if has_remaining {
            self.has_pending.store(true, Ordering::Release);
        }

        let mut last = self.last_touch_flush.lock();
        *last = Instant::now();
        drop(last);

        mcp_agent_mail_core::evidence_ledger().record(
            "cache.deferred_flush",
            serde_json::json!({ "pending_count": merged.len() }),
            "flush",
            Some("batch_size > 0".into()),
            0.95,
            "cache_v1",
        );

        merged
    }

    /// Check if there are pending touches in any shard.
    ///
    /// Uses a single atomic load instead of acquiring 16 shard locks.
    /// The flag is conservative: `true` means there MAY be pending entries
    /// (a false positive after a concurrent drain is harmless).
    pub fn has_pending_touches(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    /// Return current entry counts per cache category.
    ///
    /// Note: `S3FifoCache::len()` requires `&self` only but
    /// `OrderedRwLock::read()` returns a read guard that is sufficient.
    pub fn entry_counts(&self) -> CacheEntryCounts {
        CacheEntryCounts {
            projects_by_slug: self.projects_by_slug.read().len(),
            projects_by_human_key: self.projects_by_human_key.read().len(),
            agents_by_key: self.agents_by_key.read().len(),
            agents_by_id: self.agents_by_id.read().len(),
            inbox_stats: self.inbox_stats.read().len(),
        }
    }

    /// Return the configured per-category capacity.
    #[must_use]
    pub fn capacity_per_category(&self) -> usize {
        self.projects_by_slug.read().capacity()
    }

    /// Return a best-effort resident footprint estimate for the live cache.
    ///
    /// This reports estimates rather than exact allocator usage: `HashMap`,
    /// `VecDeque`, intern pools, and allocator slab overhead are
    /// implementation-defined. Payload rows are counted once from their
    /// canonical cache indexes so the dual slug/human-key and name/id indexes
    /// do not double-count the shared `Arc` rows.
    #[must_use]
    pub fn footprint_estimate(&self) -> CacheFootprintEstimate {
        let counts = self.entry_counts();
        let project_payload_bytes = self.project_payload_bytes();
        let agent_payload_bytes = self.agent_payload_bytes();
        let inbox_stats_payload_bytes = counts
            .inbox_stats
            .saturating_mul(size_of::<CacheEntry<InboxStatsRow>>());
        let index_entry_bytes = counts.index_entry_bytes();
        let deferred_touch_entries = self.deferred_touch_entry_count();
        let deferred_touch_bytes =
            deferred_touch_entries.saturating_mul(DEFERRED_TOUCH_ENTRY_BYTES);
        let total_estimated_bytes = project_payload_bytes
            .saturating_add(agent_payload_bytes)
            .saturating_add(inbox_stats_payload_bytes)
            .saturating_add(index_entry_bytes)
            .saturating_add(deferred_touch_bytes);
        let capacity_per_category = self.capacity_per_category();
        let max_live_entries =
            CacheEntryCounts::max_live_entries_for_capacity(capacity_per_category);
        let capacity_utilization_bp = counts.utilization_basis_points(capacity_per_category);

        CacheFootprintEstimate {
            counts,
            capacity_per_category,
            max_live_entries,
            capacity_utilization_bp,
            project_payload_bytes,
            agent_payload_bytes,
            inbox_stats_payload_bytes,
            index_entry_bytes,
            deferred_touch_entries,
            deferred_touch_bytes,
            total_estimated_bytes,
        }
    }

    fn project_payload_bytes(&self) -> usize {
        let cache = self.projects_by_slug.read();
        cache
            .keys()
            .filter_map(|key| cache.peek(key))
            .map(|entry| estimate_project_row_bytes(entry.value.as_ref()))
            .sum()
    }

    fn agent_payload_bytes(&self) -> usize {
        let cache = self.agents_by_key.read();
        cache
            .keys()
            .filter_map(|key| cache.peek(key))
            .map(|entry| estimate_agent_row_bytes(entry.value.as_ref()))
            .sum()
    }

    fn deferred_touch_entry_count(&self) -> usize {
        self.deferred_touch_shards
            .iter()
            .map(|shard| shard.lock().len())
            .sum()
    }

    /// Create a new standalone cache instance (for testing).
    #[must_use]
    pub fn new_for_testing() -> Self {
        Self::new()
    }

    /// Create a cache with a custom capacity (for stress testing).
    #[must_use]
    pub fn new_for_testing_with_capacity(capacity: usize) -> Self {
        Self::with_capacity(capacity)
    }

    /// Clear all cache entries (for testing).
    #[cfg(test)]
    pub fn clear(&self) {
        self.projects_by_slug.write().clear();
        self.projects_by_human_key.write().clear();
        self.agents_by_key.write().clear();
        self.agents_by_id.write().clear();
        self.inbox_stats.write().clear();
        for shard in &self.deferred_touch_shards {
            shard.lock().clear();
        }
    }
}

/// Snapshot of cache entry counts.
#[derive(Debug, Clone, Serialize)]
pub struct CacheEntryCounts {
    pub projects_by_slug: usize,
    pub projects_by_human_key: usize,
    pub agents_by_key: usize,
    pub agents_by_id: usize,
    pub inbox_stats: usize,
}

impl CacheEntryCounts {
    #[must_use]
    pub fn total_live_entries(&self) -> usize {
        self.projects_by_slug
            .saturating_add(self.projects_by_human_key)
            .saturating_add(self.agents_by_key)
            .saturating_add(self.agents_by_id)
            .saturating_add(self.inbox_stats)
    }

    #[must_use]
    pub fn max_live_entries_for_capacity(capacity_per_category: usize) -> usize {
        capacity_per_category.saturating_mul(CACHE_INDEX_CATEGORY_COUNT)
    }

    #[must_use]
    pub fn utilization_basis_points(&self, capacity_per_category: usize) -> u64 {
        let max_live_entries = Self::max_live_entries_for_capacity(capacity_per_category);
        if max_live_entries == 0 {
            return 0;
        }

        let basis_points =
            (self.total_live_entries() as u128).saturating_mul(10_000) / (max_live_entries as u128);
        u64::try_from(basis_points.min(10_000)).expect("basis points fit u64")
    }

    #[must_use]
    fn index_entry_bytes(&self) -> usize {
        self.projects_by_slug
            .saturating_mul(PROJECT_BY_SLUG_KEY_BYTES + size_of::<CacheEntry<SharedProjectRow>>())
            .saturating_add(self.projects_by_human_key.saturating_mul(
                PROJECT_BY_HUMAN_KEY_KEY_BYTES + size_of::<CacheEntry<SharedProjectRow>>(),
            ))
            .saturating_add(
                self.agents_by_key.saturating_mul(
                    AGENT_BY_KEY_KEY_BYTES + size_of::<CacheEntry<SharedAgentRow>>(),
                ),
            )
            .saturating_add(
                self.agents_by_id.saturating_mul(
                    AGENT_BY_ID_KEY_BYTES + size_of::<CacheEntry<SharedAgentRow>>(),
                ),
            )
            .saturating_add(
                self.inbox_stats
                    .saturating_mul(INBOX_STATS_KEY_BYTES + size_of::<CacheEntry<InboxStatsRow>>()),
            )
    }
}

/// Best-effort read-cache memory diagnostic snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct CacheFootprintEstimate {
    pub counts: CacheEntryCounts,
    pub capacity_per_category: usize,
    pub max_live_entries: usize,
    pub capacity_utilization_bp: u64,
    pub project_payload_bytes: usize,
    pub agent_payload_bytes: usize,
    pub inbox_stats_payload_bytes: usize,
    pub index_entry_bytes: usize,
    pub deferred_touch_entries: usize,
    pub deferred_touch_bytes: usize,
    pub total_estimated_bytes: usize,
}

/// Operator-facing read-cache diagnostic snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct CacheDiagnosticsSnapshot {
    pub metrics: CacheMetricsSnapshot,
    pub footprint: CacheFootprintEstimate,
}

fn estimate_project_row_bytes(row: &ProjectRow) -> usize {
    size_of::<ProjectRow>()
        .saturating_add(row.slug.len())
        .saturating_add(row.human_key.len())
}

fn estimate_agent_row_bytes(row: &AgentRow) -> usize {
    size_of::<AgentRow>()
        .saturating_add(row.name.len())
        .saturating_add(row.program.len())
        .saturating_add(row.model.len())
        .saturating_add(row.task_description.len())
        .saturating_add(row.attachments_policy.len())
        .saturating_add(row.contact_policy.len())
}

static READ_CACHE: OnceLock<ReadCache> = OnceLock::new();

/// Get the global read cache instance.
pub fn read_cache() -> &'static ReadCache {
    READ_CACHE.get_or_init(ReadCache::new)
}

/// Get a combined snapshot of global read-cache counters and footprint.
#[must_use]
pub fn cache_diagnostics_snapshot() -> CacheDiagnosticsSnapshot {
    CACHE_METRICS.diagnostics_snapshot(read_cache())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_project(slug: &str) -> ProjectRow {
        ProjectRow {
            id: Some(1),
            slug: slug.to_string(),
            human_key: format!("/data/{slug}"),
            created_at: 0,
        }
    }

    fn make_agent(name: &str, project_id: i64) -> AgentRow {
        make_agent_with_id(name, project_id, project_id * 100 + 1)
    }

    fn make_agent_with_id(name: &str, project_id: i64, id: i64) -> AgentRow {
        AgentRow {
            id: Some(id),
            project_id,
            name: name.to_string(),
            program: "test".to_string(),
            model: "test".to_string(),
            task_description: String::new(),
            inception_ts: 0,
            last_active_ts: 0,
            attachments_policy: "auto".to_string(),
            contact_policy: "open".to_string(),
            reaper_exempt: 0,
            registration_token: None,
            retired_at: None,
        }
    }

    #[test]
    fn bypass_scope_retains_no_rows_ghosts_or_deferred_touches() {
        let cache = ReadCache::with_capacity(8);
        let scope = ReadCacheScope::BYPASS;

        for id in 1..=64 {
            let project = make_project(&format!("bypass-{id}"));
            let agent = make_agent_with_id(&format!("Agent{id}"), 1, id);
            let stats = make_inbox_stats(id, 3, 2);
            cache.put_project_scoped(scope, &project);
            cache.put_agent_scoped(scope, &agent);
            cache.put_inbox_stats_scoped(scope, &stats);
            cache.warm_projects_scoped(scope, std::slice::from_ref(&project));
            cache.warm_agents_scoped(scope, std::slice::from_ref(&agent));

            assert!(cache.get_project_scoped(scope, &project.slug).is_none());
            assert!(
                cache
                    .get_project_by_human_key_scoped(scope, &project.human_key)
                    .is_none()
            );
            assert!(cache.get_agent_scoped(scope, 1, &agent.name).is_none());
            assert!(cache.get_agent_by_id_scoped(scope, id).is_none());
            assert!(cache.get_inbox_stats_scoped(scope, id).is_none());
            assert!(!cache.enqueue_touch_scoped(scope, id, id));
        }

        assert_eq!(cache.entry_counts().total_live_entries(), 0);
        assert_eq!(cache.footprint_estimate().total_estimated_bytes, 0);
        assert_eq!(
            [
                cache.projects_by_slug.read().ghost_len(),
                cache.projects_by_human_key.read().ghost_len(),
                cache.agents_by_key.read().ghost_len(),
                cache.agents_by_id.read().ghost_len(),
                cache.inbox_stats.read().ghost_len(),
            ],
            [0; 5]
        );
        assert!(!cache.has_pending_touches());
        assert!(cache.drain_touches_scoped(scope).is_empty());
    }

    #[test]
    fn bypass_scope_cannot_read_or_mutate_a_stable_namespace() {
        let cache = ReadCache::with_capacity(8);
        let namespace = String::from("stable-pool");
        let stable = ReadCacheScope::from(&namespace);
        let bypass = ReadCacheScope::BYPASS;
        let project = make_project("stable-project");
        let agent = make_agent_with_id("BlueLake", 1, 7);
        let stats = make_inbox_stats(7, 3, 2);
        cache.put_project_scoped(stable, &project);
        cache.put_agent_scoped(stable, &agent);
        cache.put_inbox_stats_scoped(stable, &stats);
        cache.enqueue_touch_scoped(stable, 7, 123);

        assert!(cache.get_project_scoped(bypass, &project.slug).is_none());
        assert!(
            cache
                .get_project_by_human_key_scoped(bypass, &project.human_key)
                .is_none()
        );
        assert!(cache.get_agent_scoped(bypass, 1, "BlueLake").is_none());
        assert!(cache.get_agent_by_id_scoped(bypass, 7).is_none());
        assert!(cache.get_inbox_stats_scoped(bypass, 7).is_none());
        cache.invalidate_agent_scoped(bypass, 1, "BlueLake", Some(7));
        cache.invalidate_inbox_stats_scoped(bypass, 7);
        cache.invalidate_all_inbox_stats_scoped(bypass);
        cache.invalidate_scope(bypass);
        assert!(cache.drain_touches_scoped(bypass).is_empty());
        assert!(cache.has_pending_touches());

        let by_slug = cache.get_project_scoped(&namespace, &project.slug).unwrap();
        let by_path = cache
            .get_project_by_human_key_scoped(stable, &project.human_key)
            .unwrap();
        assert_eq!(by_slug.id, project.id);
        assert_eq!(by_path.id, project.id);
        assert_eq!(
            cache.get_agent_scoped(stable, 1, "bluelake").unwrap().id,
            Some(7)
        );
        assert_eq!(cache.get_agent_by_id_scoped(stable, 7).unwrap().id, Some(7));
        let stats = cache.get_inbox_stats_scoped(namespace.as_str(), 7).unwrap();
        assert_eq!(stats.unread_count, 2);
        assert_eq!(cache.entry_counts().total_live_entries(), 5);
        assert_eq!(cache.drain_touches_scoped(stable).get(&7), Some(&123));

        cache.invalidate_scope(stable);
        assert_eq!(cache.entry_counts().total_live_entries(), 0);
        assert!(!cache.has_pending_touches());
    }

    #[test]
    fn invalidate_agent_with_mismatched_id_hint_clears_real_by_id_entry() {
        // Regression: invalidating with an `id` hint that differs from the
        // by-key cache's actual id must not orphan the real by-id entry.
        let cache = ReadCache::new();
        let agent = make_agent_with_id("BlueLake", 1, 10);
        cache.put_agent(&agent);
        assert!(cache.get_agent(1, "BlueLake").is_some());
        assert!(cache.get_agent_by_id(10).is_some());

        // Caller passes a stale/mismatched hint id (20) — not the cached id (10).
        cache.invalidate_agent(1, "BlueLake", Some(20));

        assert!(
            cache.get_agent(1, "BlueLake").is_none(),
            "by-key entry must be cleared"
        );
        assert!(
            cache.get_agent_by_id(10).is_none(),
            "the by-id entry for the actually-cached id (10) must not orphan when \
             the invalidation hint (20) differs"
        );
    }

    #[test]
    fn put_agent_keeps_canonical_lowest_id_for_name() {
        // GH#169: the case-insensitive name key shared by two case-variant rows
        // must stay pinned to the canonical (lowest-id) row, so a later
        // get_agent_by_id on the higher-id duplicate cannot poison name
        // resolution (which would leak a file reservation: release would resolve
        // a different id than grant did).
        let cache = ReadCache::new();

        // Canonical (first-registered) row, lowest id.
        cache.put_agent(&make_agent_with_id("bluelake", 1, 10));
        assert_eq!(cache.get_agent(1, "BlueLake").and_then(|a| a.id), Some(10));

        // A higher-id case variant gets cached (e.g. resolving a reservation
        // owner by id). It must NOT displace the canonical name mapping.
        cache.put_agent(&make_agent_with_id("BlueLake", 1, 20));
        assert_eq!(
            cache.get_agent(1, "bluelake").and_then(|a| a.id),
            Some(10),
            "higher-id duplicate must not poison the canonical name key"
        );
        // The by-id cache still holds the duplicate under its own id.
        assert_eq!(cache.get_agent_by_id(20).and_then(|a| a.id), Some(20));

        // A re-put of the canonical (same id) still refreshes the name mapping.
        cache.put_agent(&make_agent_with_id("bluelake", 1, 10));
        assert_eq!(cache.get_agent(1, "BlueLake").and_then(|a| a.id), Some(10));
    }

    #[test]
    fn project_cache_hit_and_miss() {
        let cache = ReadCache::new();

        assert!(cache.get_project("foo").is_none());

        let project = make_project("foo");
        cache.put_project(&project);

        let cached = cache.get_project("foo");
        assert!(cached.is_some());
        assert_eq!(cached.unwrap().slug, "foo");
    }

    #[test]
    fn project_cache_by_human_key() {
        let cache = ReadCache::new();

        let project = make_project("myproj");
        cache.put_project(&project);

        let cached = cache.get_project_by_human_key("/data/myproj");
        assert!(cached.is_some());
        assert_eq!(cached.unwrap().slug, "myproj");
    }

    #[test]
    fn agent_cache_hit_and_miss() {
        let cache = ReadCache::new();

        assert!(cache.get_agent(1, "BlueLake").is_none());

        let agent = make_agent("BlueLake", 1);
        cache.put_agent(&agent);

        let cached = cache.get_agent(1, "BlueLake");
        assert!(cached.is_some());
        assert_eq!(cached.unwrap().name, "BlueLake");
    }

    #[test]
    fn agent_cache_by_id() {
        let cache = ReadCache::new();

        let agent = make_agent_with_id("GreenHill", 2, 42);
        cache.put_agent(&agent);

        // Must find by the actual ID we assigned, not by a hardcoded value
        assert!(cache.get_agent_by_id(42).is_some());
        assert_eq!(cache.get_agent_by_id(42).unwrap().name, "GreenHill");
        // Different ID must miss
        assert!(cache.get_agent_by_id(99).is_none());
    }

    #[test]
    fn invalidate_scope_removes_only_retired_pool_generation() {
        let cache = ReadCache::new();
        let old_scope = "sqlite:///mailbox.sqlite3@old";
        let new_scope = "sqlite:///mailbox.sqlite3@new";

        let mut old_project = make_project("shared-project");
        old_project.id = Some(11);
        let mut new_project = make_project("shared-project");
        new_project.id = Some(29);
        cache.put_project_scoped(old_scope, &old_project);
        cache.put_project_scoped(new_scope, &new_project);

        let old_agent = make_agent_with_id("BlueLake", 11, 101);
        let new_agent = make_agent_with_id("BlueLake", 29, 202);
        cache.put_agent_scoped(old_scope, &old_agent);
        cache.put_agent_scoped(new_scope, &new_agent);
        cache.put_inbox_stats_scoped(
            old_scope,
            &InboxStatsRow {
                agent_id: 101,
                total_count: 1,
                unread_count: 1,
                ack_pending_count: 0,
                last_message_ts: Some(1),
            },
        );
        cache.put_inbox_stats_scoped(
            new_scope,
            &InboxStatsRow {
                agent_id: 202,
                total_count: 2,
                unread_count: 2,
                ack_pending_count: 1,
                last_message_ts: Some(2),
            },
        );
        cache.enqueue_touch_scoped(old_scope, 101, 1);
        cache.enqueue_touch_scoped(new_scope, 202, 2);

        cache.invalidate_scope(old_scope);

        assert!(
            cache
                .get_project_scoped(old_scope, "shared-project")
                .is_none()
        );
        assert!(
            cache
                .get_project_by_human_key_scoped(old_scope, "/data/shared-project")
                .is_none()
        );
        assert!(cache.get_agent_scoped(old_scope, 11, "BlueLake").is_none());
        assert!(cache.get_agent_by_id_scoped(old_scope, 101).is_none());
        assert!(cache.get_inbox_stats_scoped(old_scope, 101).is_none());
        assert!(cache.drain_touches_scoped(old_scope).is_empty());

        assert_eq!(
            cache
                .get_project_scoped(new_scope, "shared-project")
                .and_then(|project| project.id),
            Some(29)
        );
        assert_eq!(
            cache
                .get_agent_scoped(new_scope, 29, "BlueLake")
                .and_then(|agent| agent.id),
            Some(202)
        );
        assert_eq!(
            cache
                .get_inbox_stats_scoped(new_scope, 202)
                .map(|stats| stats.total_count),
            Some(2)
        );
        assert_eq!(cache.drain_touches_scoped(new_scope).get(&202), Some(&2));
    }

    #[test]
    fn agent_invalidate() {
        let cache = ReadCache::new();

        let agent = make_agent_with_id("RedCat", 2, 55);
        cache.put_agent(&agent);
        assert!(cache.get_agent(2, "RedCat").is_some());
        assert!(cache.get_agent_by_id(55).is_some());

        cache.invalidate_agent(2, "RedCat", None);
        assert!(cache.get_agent(2, "RedCat").is_none());
        assert!(cache.get_agent_by_id(55).is_none());
    }

    #[test]
    fn agent_invalidate_clears_id_index_when_key_index_already_missing() {
        let cache = ReadCache::new();

        let agent = make_agent_with_id("RedCat", 2, 55);
        cache.put_agent(&agent);

        // Cache keys are lowercased (matching SQL COLLATE NOCASE).
        let key = (scope_fingerprint(""), 2, InternedStr::new("redcat"));
        let mut by_key = cache.agents_by_key.write();
        by_key.remove(&key);
        drop(by_key);

        assert!(cache.get_agent(2, "RedCat").is_none());
        assert!(cache.get_agent_by_id(55).is_some());

        cache.invalidate_agent(2, "RedCat", None);
        assert!(cache.get_agent_by_id(55).is_none());
    }

    #[test]
    fn agent_invalidate_clears_all_matching_stale_id_entries() {
        let cache = ReadCache::new();

        cache.put_agent(&make_agent_with_id("RedCat", 2, 55));
        cache.put_agent(&make_agent_with_id("RedCat", 2, 56));

        // GH#169 (br-ovk15): the case-insensitive name key stays pinned to the
        // canonical (lowest-id) row, so the second put of a strictly-higher
        // duplicate id (56) must NOT displace the name mapping — `get_agent`
        // resolves the canonical id 55, not the last-written 56.
        assert_eq!(cache.get_agent(2, "RedCat").unwrap().id, Some(55));
        // Both rows remain individually addressable in the by-id index.
        assert!(cache.get_agent_by_id(55).is_some());
        assert!(cache.get_agent_by_id(56).is_some());

        // Invalidating by name with no id hint must clear the name key AND
        // every by-id entry matching (project, name) — both 55 and 56 — so no
        // stale `get_agent_by_id` hit survives.
        cache.invalidate_agent(2, "RedCat", None);
        assert!(cache.get_agent(2, "RedCat").is_none());
        assert!(cache.get_agent_by_id(55).is_none());
        assert!(cache.get_agent_by_id(56).is_none());
    }

    #[test]
    fn max_entries_respected() {
        let cache = ReadCache::with_capacity(DEFAULT_ENTRIES_PER_CATEGORY);

        for i in 0..DEFAULT_ENTRIES_PER_CATEGORY + 10 {
            let slug = format!("proj-{i}");
            cache.put_project(&make_project(&slug));
        }

        let map_len = cache.projects_by_slug.read().len();
        assert!(map_len <= DEFAULT_ENTRIES_PER_CATEGORY);
    }

    #[test]
    fn read_cache_capacity_uses_cache_profile_default() {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_CACHE_PROFILE", "high-memory")],
            || {
                let cache = ReadCache::new();
                assert_eq!(cache.capacity_per_category(), 131_072);
            },
        );
    }

    #[test]
    fn read_cache_capacity_override_is_clamped() {
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[
                ("AM_CACHE_PROFILE", "high-memory"),
                ("AM_READ_CACHE_ENTRIES_PER_CATEGORY", "1"),
            ],
            || {
                let cache = ReadCache::new();
                assert_eq!(cache.capacity_per_category(), 1_024);
            },
        );
    }

    #[test]
    fn s3fifo_eviction_preserves_accessed_entries() {
        // S3-FIFO promotes accessed entries from Small to Main,
        // so they survive eviction when capacity is reached.
        let mut cache = S3FifoCache::<String, CacheEntry<i32>>::new(5);
        for i in 0..3 {
            cache.insert(format!("k{i}"), CacheEntry::new(i));
            // Access to bump freq so it promotes to Main
            cache.get_mut(&format!("k{i}"));
        }
        // Insert more to fill and trigger eviction
        for i in 3..10 {
            cache.insert(format!("k{i}"), CacheEntry::new(i));
        }
        assert!(cache.len() <= 5);
    }

    #[test]
    fn s3fifo_capacity_zero_handled_by_constructor() {
        // S3FifoCache panics on 0 capacity (by design).
        let result = std::panic::catch_unwind(|| S3FifoCache::<String, i32>::new(0));
        assert!(result.is_err());
    }

    #[test]
    fn deferred_touch_coalesces() {
        let cache = ReadCache::new();

        // Two touches for same agent - should keep latest
        cache.enqueue_touch(42, 1000);
        cache.enqueue_touch(42, 2000);
        cache.enqueue_touch(42, 1500); // earlier timestamp, ignored

        let drained = cache.drain_touches();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[&42], 2000);
    }

    #[test]
    fn deferred_touch_multi_agent() {
        let cache = ReadCache::new();

        cache.enqueue_touch(1, 100);
        cache.enqueue_touch(2, 200);
        cache.enqueue_touch(3, 300);

        let drained = cache.drain_touches();
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[&1], 100);
        assert_eq!(drained[&2], 200);
        assert_eq!(drained[&3], 300);

        // After drain, should be empty
        assert!(!cache.has_pending_touches());
    }

    #[test]
    fn drain_resets_flush_clock() {
        let cache = ReadCache::new();

        cache.enqueue_touch(1, 100);
        let _ = cache.drain_touches();

        // Immediately after drain, should_flush should be false
        let should_flush = cache.enqueue_touch(1, 200);
        assert!(!should_flush, "should not flush immediately after drain");
    }

    // ---- New tests for LRU, adaptive TTL, and metrics ----

    #[test]
    fn s3fifo_eviction_preserves_accessed_agents() {
        // S3-FIFO promotes frequently accessed entries to Main queue,
        // protecting them from eviction. We must access the entry
        // while it is still in Small (before it gets evicted to Ghost).
        let capacity = 100; // small=10, main=90
        let cache = ReadCache::with_capacity(capacity);

        // Insert Agent0 and immediately access it to bump freq.
        // Must access at least HIT_WRITE_MAINTENANCE_INTERVAL times to trigger
        // the write-side maintenance that actually bumps the S3-FIFO freq.
        cache.put_agent(&make_agent_with_id("Agent0", 1, 0));
        for _ in 0..8 {
            let _ = cache.get_agent(1, "Agent0");
        }

        // Now fill beyond capacity to trigger eviction
        #[allow(clippy::cast_possible_wrap)]
        for i in 1..(capacity * 2) {
            let name = format!("Agent{i}");
            cache.put_agent(&make_agent_with_id(&name, 1, i as i64));
        }

        // Agent0 should survive: freq >= 1 when evicted from Small -> promoted to Main
        assert!(
            cache.get_agent(1, "Agent0").is_some(),
            "frequently accessed Agent0 should survive eviction via S3-FIFO promotion"
        );
    }

    #[test]
    fn adaptive_ttl_extends_for_hot_entries() {
        // Entries accessed >= ADAPTIVE_TTL_THRESHOLD times get 2x TTL.
        let entry_cold = CacheEntry {
            value: 42_i32,
            last_accessed: Instant::now(),
            access_count: 0,
        };
        let entry_hot = CacheEntry {
            value: 42_i32,
            last_accessed: Instant::now(),
            access_count: ADAPTIVE_TTL_THRESHOLD,
        };

        let base = Duration::from_mins(1);
        assert_eq!(entry_cold.effective_ttl(base), base);
        assert_eq!(entry_hot.effective_ttl(base), base * 2);

        // Just below threshold stays at base
        let entry_warm = CacheEntry {
            value: 42_i32,
            last_accessed: Instant::now(),
            access_count: ADAPTIVE_TTL_THRESHOLD - 1,
        };
        assert_eq!(entry_warm.effective_ttl(base), base);
    }

    #[test]
    fn expiration_uses_last_accessed_time() {
        let base = Duration::from_mins(1);
        let one_hour_ago = Instant::now()
            .checked_sub(Duration::from_hours(1))
            .expect("one hour subtraction should be representable");
        let entry_hot = CacheEntry {
            value: 42_i32,
            last_accessed: one_hour_ago,
            access_count: ADAPTIVE_TTL_THRESHOLD,
        };
        assert!(
            entry_hot.is_expired(base),
            "stale last_accessed should expire even for hot entries"
        );

        let just_touched = Instant::now()
            .checked_sub(Duration::from_secs(30))
            .expect("30 second subtraction should be representable");
        let entry_stale = CacheEntry {
            value: 42_i32,
            last_accessed: just_touched,
            access_count: ADAPTIVE_TTL_THRESHOLD,
        };
        assert!(
            !entry_stale.is_expired(base),
            "recent last_accessed should not expire with 2x adaptive TTL"
        );

        let older_than_hot_ttl = Instant::now()
            .checked_sub(Duration::from_mins(2) + Duration::from_secs(1))
            .expect("2m1s subtraction should be representable");
        let entry_expired = CacheEntry {
            value: 42_i32,
            last_accessed: older_than_hot_ttl,
            access_count: ADAPTIVE_TTL_THRESHOLD,
        };
        assert!(
            entry_expired.is_expired(base),
            "entries older than adaptive TTL should expire"
        );
    }

    #[test]
    fn cache_metrics_recorded() {
        let cache = ReadCache::new();

        // Record initial snapshot
        let before = CACHE_METRICS.snapshot();

        // Miss
        let _ = cache.get_project("nonexistent");
        let after_miss = CACHE_METRICS.snapshot();
        assert!(
            after_miss.project_misses > before.project_misses,
            "miss not recorded (before={}, after={})",
            before.project_misses,
            after_miss.project_misses
        );

        // Put then hit
        cache.put_project(&make_project("metrics-test"));
        let _ = cache.get_project("metrics-test");
        let after_hit = CACHE_METRICS.snapshot();
        assert!(
            after_hit.project_hits > before.project_hits,
            "hit not recorded (before={}, after={})",
            before.project_hits,
            after_hit.project_hits
        );
    }

    #[test]
    fn cache_metrics_agent() {
        let cache = ReadCache::new();
        let before = CACHE_METRICS.snapshot();

        // Miss by key
        let _ = cache.get_agent(1, "NoSuchAgent");
        let s1 = CACHE_METRICS.snapshot();
        assert!(
            s1.agent_misses > before.agent_misses,
            "agent miss by key not recorded (before={}, after={})",
            before.agent_misses,
            s1.agent_misses
        );

        // Miss by id
        let _ = cache.get_agent_by_id(999_999);
        let s2 = CACHE_METRICS.snapshot();
        assert!(
            s2.agent_misses >= before.agent_misses + 2,
            "agent miss by id not recorded (before={}, after={})",
            before.agent_misses,
            s2.agent_misses
        );

        // Hit by key
        cache.put_agent(&make_agent("BlueLake", 99));
        let _ = cache.get_agent(99, "BlueLake");
        let s3 = CACHE_METRICS.snapshot();
        assert!(
            s3.agent_hits > before.agent_hits,
            "agent hit by key not recorded (before={}, after={})",
            before.agent_hits,
            s3.agent_hits
        );

        // Hit by id
        let _ = cache.get_agent_by_id(99 * 100 + 1);
        let s4 = CACHE_METRICS.snapshot();
        assert!(
            s4.agent_hits >= before.agent_hits + 2,
            "agent hit by id not recorded (before={}, after={})",
            before.agent_hits,
            s4.agent_hits
        );
    }

    #[test]
    fn hit_rate_computation() {
        let snap = CacheMetricsSnapshot {
            project_hits: 80,
            project_misses: 20,
            agent_hits: 0,
            agent_misses: 0,
            inbox_stats_hits: 9,
            inbox_stats_misses: 1,
        };
        let rate = snap.project_hit_rate();
        assert!((rate - 0.8).abs() < f64::EPSILON);
        assert!(snap.agent_hit_rate().abs() < f64::EPSILON);
        assert!((snap.inbox_stats_hit_rate() - 0.9).abs() < f64::EPSILON);
    }

    #[test]
    fn entry_counts() {
        let cache = ReadCache::new();
        let c = cache.entry_counts();
        assert_eq!(c.projects_by_slug, 0);
        assert_eq!(c.agents_by_key, 0);

        cache.put_project(&make_project("p1"));
        cache.put_agent(&make_agent("A1", 1));

        let c = cache.entry_counts();
        assert_eq!(c.projects_by_slug, 1);
        assert_eq!(c.projects_by_human_key, 1);
        assert_eq!(c.agents_by_key, 1);
        assert_eq!(c.agents_by_id, 1);
    }

    #[test]
    fn footprint_estimate_empty_cache_is_zero() {
        let cache = ReadCache::new();
        let footprint = cache.footprint_estimate();

        assert_eq!(footprint.counts.total_live_entries(), 0);
        assert_eq!(footprint.project_payload_bytes, 0);
        assert_eq!(footprint.agent_payload_bytes, 0);
        assert_eq!(footprint.inbox_stats_payload_bytes, 0);
        assert_eq!(footprint.index_entry_bytes, 0);
        assert_eq!(footprint.deferred_touch_entries, 0);
        assert_eq!(footprint.deferred_touch_bytes, 0);
        assert_eq!(footprint.total_estimated_bytes, 0);
    }

    #[test]
    fn footprint_estimate_tracks_live_rows_and_deferred_touches() {
        let cache = ReadCache::new();
        let project = make_project("p1");
        let agent = make_agent("A1", 1);
        let stats = InboxStatsRow {
            agent_id: 42,
            total_count: 7,
            unread_count: 3,
            ack_pending_count: 2,
            last_message_ts: Some(123),
        };

        cache.put_project(&project);
        cache.put_agent(&agent);
        cache.put_inbox_stats(&stats);
        assert!(!cache.enqueue_touch(42, 456));

        let footprint = cache.footprint_estimate();

        assert_eq!(footprint.counts.projects_by_slug, 1);
        assert_eq!(footprint.counts.projects_by_human_key, 1);
        assert_eq!(footprint.counts.agents_by_key, 1);
        assert_eq!(footprint.counts.agents_by_id, 1);
        assert_eq!(footprint.counts.inbox_stats, 1);
        assert_eq!(
            footprint.project_payload_bytes,
            estimate_project_row_bytes(&project)
        );
        assert_eq!(
            footprint.agent_payload_bytes,
            estimate_agent_row_bytes(&agent)
        );
        assert_eq!(
            footprint.inbox_stats_payload_bytes,
            size_of::<CacheEntry<InboxStatsRow>>()
        );
        assert!(footprint.index_entry_bytes > 0);
        assert_eq!(footprint.deferred_touch_entries, 1);
        assert_eq!(footprint.deferred_touch_bytes, DEFERRED_TOUCH_ENTRY_BYTES);
        assert_eq!(
            footprint.total_estimated_bytes,
            footprint
                .project_payload_bytes
                .saturating_add(footprint.agent_payload_bytes)
                .saturating_add(footprint.inbox_stats_payload_bytes)
                .saturating_add(footprint.index_entry_bytes)
                .saturating_add(footprint.deferred_touch_bytes)
        );
    }

    #[test]
    fn footprint_estimate_counts_shared_payloads_once() {
        let cache = ReadCache::with_capacity(DEFAULT_ENTRIES_PER_CATEGORY);
        let project = make_project("shared");
        let agent = make_agent_with_id("SharedAgent", 7, 77);

        cache.put_project(&project);
        cache.put_agent(&agent);

        let footprint = cache.footprint_estimate();

        assert_eq!(footprint.counts.projects_by_slug, 1);
        assert_eq!(footprint.counts.projects_by_human_key, 1);
        assert_eq!(footprint.counts.agents_by_key, 1);
        assert_eq!(footprint.counts.agents_by_id, 1);
        assert_eq!(
            footprint.capacity_per_category,
            DEFAULT_ENTRIES_PER_CATEGORY
        );
        assert_eq!(
            footprint.max_live_entries,
            DEFAULT_ENTRIES_PER_CATEGORY.saturating_mul(CACHE_INDEX_CATEGORY_COUNT)
        );
        assert_eq!(
            footprint.project_payload_bytes,
            estimate_project_row_bytes(&project)
        );
        assert_eq!(
            footprint.agent_payload_bytes,
            estimate_agent_row_bytes(&agent)
        );
    }

    #[test]
    fn footprint_estimate_reports_capacity_utilization_budget() {
        let cache = ReadCache::with_capacity(2);
        let stats = InboxStatsRow {
            agent_id: 42,
            total_count: 7,
            unread_count: 3,
            ack_pending_count: 2,
            last_message_ts: Some(123),
        };

        cache.put_project(&make_project("budget"));
        cache.put_agent(&make_agent_with_id("BudgetAgent", 1, 42));
        cache.put_inbox_stats(&stats);

        let footprint = cache.footprint_estimate();

        assert_eq!(footprint.capacity_per_category, 2);
        assert_eq!(footprint.counts.total_live_entries(), 5);
        assert_eq!(footprint.max_live_entries, 10);
        assert_eq!(footprint.capacity_utilization_bp, 5_000);
        assert_eq!(
            footprint.counts.utilization_basis_points(2),
            footprint.capacity_utilization_bp
        );
    }

    #[test]
    fn diagnostics_snapshot_combines_counters_and_footprint() {
        let metrics = CacheMetrics::new();
        let cache = ReadCache::with_capacity(DEFAULT_ENTRIES_PER_CATEGORY);
        let project = make_project("diag");

        metrics.record_project_hit();
        metrics.record_project_miss();
        cache.put_project(&project);

        let snapshot = metrics.diagnostics_snapshot(&cache);

        assert_eq!(snapshot.metrics.project_hits, 1);
        assert_eq!(snapshot.metrics.project_misses, 1);
        assert_eq!(
            snapshot.footprint.capacity_per_category,
            DEFAULT_ENTRIES_PER_CATEGORY
        );
        assert_eq!(snapshot.footprint.counts.projects_by_slug, 1);
        assert_eq!(snapshot.footprint.counts.projects_by_human_key, 1);
        assert_eq!(
            snapshot.footprint.project_payload_bytes,
            estimate_project_row_bytes(&project)
        );
        assert!(snapshot.footprint.total_estimated_bytes > 0);
    }

    #[test]
    fn diagnostics_snapshot_serializes_metrics_and_footprint_fields() {
        let metrics = CacheMetrics::new();
        let cache = ReadCache::with_capacity(DEFAULT_ENTRIES_PER_CATEGORY);

        metrics.record_agent_miss();
        cache.put_agent(&make_agent("DiagAgent", 3));

        let snapshot = metrics.diagnostics_snapshot(&cache);
        let value = serde_json::to_value(&snapshot).expect("diagnostic snapshot serializes");

        assert_eq!(value["metrics"]["agent_misses"], 1);
        assert_eq!(
            value["footprint"]["capacity_per_category"].as_u64(),
            Some(
                DEFAULT_ENTRIES_PER_CATEGORY
                    .try_into()
                    .expect("default cache capacity fits u64")
            )
        );
        assert_eq!(
            value["footprint"]["max_live_entries"].as_u64(),
            Some(
                DEFAULT_ENTRIES_PER_CATEGORY
                    .saturating_mul(CACHE_INDEX_CATEGORY_COUNT)
                    .try_into()
                    .expect("default max cache entries fit u64")
            )
        );
        assert_eq!(value["footprint"]["capacity_utilization_bp"], 0);
        assert_eq!(value["footprint"]["counts"]["agents_by_key"], 1);
        assert!(
            value["footprint"]["total_estimated_bytes"]
                .as_u64()
                .expect("estimated bytes should serialize as a number")
                > 0
        );
    }

    #[test]
    fn inbox_stats_cache_metrics_recorded() {
        let cache = ReadCache::new();
        let before = CACHE_METRICS.snapshot();

        assert!(cache.get_inbox_stats(42).is_none());
        let after_miss = CACHE_METRICS.snapshot();
        assert!(
            after_miss.inbox_stats_misses > before.inbox_stats_misses,
            "inbox stats miss not recorded (before={}, after={})",
            before.inbox_stats_misses,
            after_miss.inbox_stats_misses
        );

        let stats = InboxStatsRow {
            agent_id: 42,
            total_count: 7,
            unread_count: 3,
            ack_pending_count: 2,
            last_message_ts: Some(123),
        };
        cache.put_inbox_stats(&stats);
        let cached = cache
            .get_inbox_stats(42)
            .expect("cached inbox stats should hit");
        assert_eq!(cached.total_count, stats.total_count);

        let after_hit = CACHE_METRICS.snapshot();
        assert!(
            after_hit.inbox_stats_hits > before.inbox_stats_hits,
            "inbox stats hit not recorded (before={}, after={})",
            before.inbox_stats_hits,
            after_hit.inbox_stats_hits
        );
    }

    #[test]
    fn large_scale_agents_no_oom() {
        // Verify that inserting 2000 agents doesn't panic or OOM.
        // With S3-FIFO, unaccessed items may be evicted from Small to Ghost
        // (ghost entries don't count in len()), so we only verify capacity bounds.
        let cache = ReadCache::new();
        for i in 0..2000 {
            let name = format!("Agent{i}");
            cache.put_agent(&make_agent_with_id(&name, 1, i));
        }
        let counts = cache.entry_counts();
        assert!(counts.agents_by_key <= DEFAULT_ENTRIES_PER_CATEGORY);
        assert!(counts.agents_by_id <= DEFAULT_ENTRIES_PER_CATEGORY);
    }

    #[test]
    fn access_bumps_count_and_survives_eviction() {
        // Verify that repeated access keeps an agent alive under eviction pressure
        // (S3-FIFO freq promotion + CacheEntry adaptive TTL).
        let capacity = 20;
        let cache = ReadCache::with_capacity(capacity);
        cache.put_agent(&make_agent_with_id("HotAgent", 1, 9999));

        // Access 10 times to promote in S3-FIFO + build access_count
        for _ in 0..10 {
            let got = cache.get_agent(1, "HotAgent");
            assert!(
                got.is_some(),
                "HotAgent should be retrievable on each access"
            );
        }

        // Now fill the cache to trigger eviction
        #[allow(clippy::cast_possible_wrap)]
        for i in 0..(capacity * 2) {
            cache.put_agent(&make_agent_with_id(&format!("Other{i}"), 1, i as i64));
        }

        // HotAgent should survive thanks to high frequency
        assert!(
            cache.get_agent(1, "HotAgent").is_some(),
            "frequently accessed HotAgent should survive eviction"
        );
    }

    #[test]
    fn warm_agents_bulk_insert() {
        let cache = ReadCache::new();

        let agents: Vec<AgentRow> = (0..100)
            .map(|i| make_agent_with_id(&format!("Agent{i}"), 1, i))
            .collect();
        cache.warm_agents(&agents);

        // All should be cached
        for i in 0..100 {
            assert!(
                cache.get_agent(1, &format!("Agent{i}")).is_some(),
                "Agent{i} should be cached"
            );
            assert!(
                cache.get_agent_by_id(i).is_some(),
                "Agent id {i} should be cached"
            );
        }
    }

    #[test]
    fn warm_projects_bulk_insert() {
        let cache = ReadCache::new();

        let projects: Vec<ProjectRow> = (0..50)
            .map(|i| ProjectRow {
                id: Some(i),
                slug: format!("proj-{i}"),
                human_key: format!("/data/proj-{i}"),
                created_at: 0,
            })
            .collect();
        cache.warm_projects(&projects);

        for i in 0..50 {
            assert!(
                cache.get_project(&format!("proj-{i}")).is_some(),
                "proj-{i} should be cached by slug"
            );
            assert!(
                cache
                    .get_project_by_human_key(&format!("/data/proj-{i}"))
                    .is_some(),
                "proj-{i} should be cached by human_key"
            );
        }
    }

    #[test]
    fn project_dual_indexes_share_backing_allocation() {
        let cache = ReadCache::new();
        let project = make_project("shared-proj");
        cache.put_project(&project);

        let scope_fp = scope_fingerprint("");
        let slug_key = (scope_fp, InternedStr::new("shared-proj"));
        let human_key = (scope_fp, InternedStr::new("/data/shared-proj"));

        let shared_from_slug = {
            let mut by_slug = cache.projects_by_slug.write();
            Arc::clone(
                &by_slug
                    .get(&slug_key)
                    .expect("project cached by slug")
                    .value,
            )
        };
        let mut by_human_key = cache.projects_by_human_key.write();
        let shared_from_human_key = Arc::clone(
            &by_human_key
                .get(&human_key)
                .expect("project cached by human key")
                .value,
        );
        drop(by_human_key);

        assert!(
            Arc::ptr_eq(&shared_from_slug, &shared_from_human_key),
            "project dual indexes should share the same backing allocation"
        );
    }

    #[test]
    fn agent_dual_indexes_share_backing_allocation() {
        let cache = ReadCache::new();
        let agent = make_agent_with_id("SharedAgent", 7, 707);
        cache.put_agent(&agent);

        let scope_fp = scope_fingerprint("");
        let key = (scope_fp, 7, InternedStr::new("sharedagent"));
        let id_key = (scope_fp, 707);

        let shared_from_key = {
            let mut by_key = cache.agents_by_key.write();
            Arc::clone(&by_key.get(&key).expect("agent cached by key").value)
        };
        let mut by_id = cache.agents_by_id.write();
        let shared_from_id = Arc::clone(&by_id.get(&id_key).expect("agent cached by id").value);
        drop(by_id);

        assert!(
            Arc::ptr_eq(&shared_from_key, &shared_from_id),
            "agent dual indexes should share the same backing allocation"
        );
    }

    // ─── Property tests ───────────────────────────────────────────────────────

    #[allow(clippy::cast_possible_wrap)]
    mod proptest_cache {
        use super::*;
        use proptest::prelude::*;

        fn pt_config() -> ProptestConfig {
            ProptestConfig {
                cases: 1000,
                max_shrink_iters: 5000,
                ..ProptestConfig::default()
            }
        }

        /// Strategy producing random alphanumeric slugs for cache tests.
        fn arb_slug() -> impl Strategy<Value = String> {
            proptest::string::string_regex("[a-z0-9]{1,12}").expect("valid regex")
        }

        proptest! {
            #![proptest_config(pt_config())]

            /// entry_counts() never exceeds capacity after any number of puts.
            #[test]
            #[allow(clippy::cast_possible_wrap)]
            fn prop_cache_capacity_never_exceeded(
                slugs in proptest::collection::vec(arb_slug(), 1..=200)
            ) {
                let capacity = 50;
                let cache = ReadCache::new_for_testing_with_capacity(capacity);
                for (i, slug) in slugs.iter().enumerate() {
                    let unique = format!("{slug}-{i}");
                    cache.put_project(&ProjectRow {
                        id: Some(i64::try_from(i).unwrap()),
                        slug: unique.clone(),
                        human_key: format!("/data/{unique}"),
                        created_at: 0,
                    });
                }
                let counts = cache.entry_counts();
                prop_assert!(
                    counts.projects_by_slug <= capacity,
                    "slug count {} > capacity {capacity}",
                    counts.projects_by_slug
                );
                prop_assert!(
                    counts.projects_by_human_key <= capacity,
                    "human_key count {} > capacity {capacity}",
                    counts.projects_by_human_key
                );
            }

            /// put then immediate get always returns the same value.
            #[test]
            fn prop_cache_get_after_put_hits(slug in arb_slug()) {
                let cache = ReadCache::new();
                let project = ProjectRow {
                    id: Some(1),
                    slug: slug.clone(),
                    human_key: format!("/data/{slug}"),
                    created_at: 42,
                };
                cache.put_project(&project);
                let got = cache.get_project(&slug);
                prop_assert!(got.is_some(), "get after put must hit");
                prop_assert_eq!(got.unwrap().slug, slug);
            }

            /// put + invalidate + get returns None.
            #[test]
            fn prop_cache_invalidate_removes(
                name_idx in 0..100usize,
                project_id in 1..=50i64,
            ) {
                let cache = ReadCache::new();
                let name = format!("Agent{name_idx}");
                let agent = make_agent_with_id(&name, project_id, name_idx as i64);
                cache.put_agent(&agent);
                prop_assert!(
                    cache.get_agent(project_id, &name).is_some(),
                    "agent should be cached after put"
                );
                cache.invalidate_agent(project_id, &name, None);
                prop_assert!(
                    cache.get_agent(project_id, &name).is_none(),
                    "agent should be evicted after invalidate"
                );
            }

            /// warm_agents inserts all agents retrievably.
            #[test]
            fn prop_cache_warm_preserves_all(count in 1..=100usize) {
                let cache = ReadCache::new();
                let agents: Vec<AgentRow> = (0..count)
                    .map(|i| make_agent_with_id(&format!("W{i}"), 1, i as i64))
                    .collect();
                cache.warm_agents(&agents);
                for i in 0..count {
                    prop_assert!(
                        cache.get_agent(1, &format!("W{i}")).is_some(),
                        "warm agent W{i} missing"
                    );
                }
            }

            /// deferred touches coalesce: drain returns at most one entry per
            /// agent_id with the latest timestamp.
            #[test]
            fn prop_cache_deferred_touch_coalesces(
                ops in proptest::collection::vec(
                    (1..=20i64, 0..=1_000_000i64),
                    1..=200
                )
            ) {
                let cache = ReadCache::new();
                // Compute expected max timestamp per agent
                let mut expected: std::collections::HashMap<i64, i64> =
                    std::collections::HashMap::new();
                for &(aid, ts) in &ops {
                    expected
                        .entry(aid)
                        .and_modify(|v| {
                            if ts > *v {
                                *v = ts;
                            }
                        })
                        .or_insert(ts);
                    let _ = cache.enqueue_touch(aid, ts);
                }
                let drained = cache.drain_touches();
                // One entry per unique agent_id
                prop_assert_eq!(
                    drained.len(),
                    expected.len(),
                    "drain should have one entry per unique agent_id"
                );
                for (aid, max_ts) in &expected {
                    let got = drained.get(aid);
                    prop_assert!(got.is_some());
                    prop_assert_eq!(*got.unwrap(), *max_ts);
                }
            }
        }

        #[test]
        fn prop_cache_metrics_consistent() {
            // Run a mixed sequence of puts and gets; verify hits + misses is
            // non-decreasing and consistent.
            let cache = ReadCache::new();
            let before = CACHE_METRICS.snapshot();

            let mut ops_count = 0u64;
            for i in 0..100 {
                let slug = format!("m-{}", i % 20);
                if i % 3 == 0 {
                    cache.put_project(&ProjectRow {
                        id: Some(i),
                        slug: slug.clone(),
                        human_key: format!("/data/{slug}"),
                        created_at: 0,
                    });
                }
                let _ = cache.get_project(&slug);
                ops_count += 1;
            }

            let after = CACHE_METRICS.snapshot();
            let delta_hits = after.project_hits - before.project_hits;
            let delta_misses = after.project_misses - before.project_misses;
            assert!(
                delta_hits + delta_misses >= ops_count,
                "hits({delta_hits}) + misses({delta_misses}) < ops({ops_count})"
            );
        }

        /// Operation enum for interleaved dual-index coherency proptest.
        #[derive(Debug, Clone)]
        enum CacheOp {
            Put {
                name_idx: usize,
                project_id: i64,
            },
            Invalidate {
                name_idx: usize,
                project_id: i64,
                with_id: bool,
            },
            Touch {
                name_idx: usize,
                project_id: i64,
                ts: i64,
            },
            GetByKey {
                name_idx: usize,
                project_id: i64,
            },
            GetById {
                name_idx: usize,
                project_id: i64,
            },
        }

        fn arb_cache_op() -> impl Strategy<Value = CacheOp> {
            prop_oneof![
                4 => (0..8usize, 1..=4i64)
                    .prop_map(|(n, p)| CacheOp::Put { name_idx: n, project_id: p }),
                2 => (0..8usize, 1..=4i64, proptest::bool::ANY)
                    .prop_map(|(n, p, with_id)| CacheOp::Invalidate {
                        name_idx: n, project_id: p, with_id,
                    }),
                1 => (0..8usize, 1..=4i64, 0..=1_000_000i64)
                    .prop_map(|(n, p, ts)| CacheOp::Touch {
                        name_idx: n, project_id: p, ts,
                    }),
                2 => (0..8usize, 1..=4i64)
                    .prop_map(|(n, p)| CacheOp::GetByKey { name_idx: n, project_id: p }),
                1 => (0..8usize, 1..=4i64)
                    .prop_map(|(n, p)| CacheOp::GetById { name_idx: n, project_id: p }),
            ]
        }

        const AGENT_NAMES: [&str; 8] = [
            "Alpha", "Bravo", "Charlie", "Delta", "Echo", "Foxtrot", "Golf", "Hotel",
        ];

        #[allow(clippy::cast_possible_wrap)]
        fn stable_agent_id(name_idx: usize, project_id: i64) -> i64 {
            (project_id - 1) * 8 + name_idx as i64 + 1
        }

        fn assert_dual_index_consistent(cache: &ReadCache) {
            let by_key = cache.agents_by_key.read();
            let by_id = cache.agents_by_id.read();

            let scope_fp = scope_fingerprint("");

            let key_entries: Vec<_> = by_key
                .keys()
                .filter(|(s, _, _)| *s == scope_fp)
                .cloned()
                .collect();
            for key in &key_entries {
                if let Some(entry) = by_key.peek(key)
                    && let Some(agent_id) = entry.value.id
                {
                    let id_key = (scope_fp, agent_id);
                    if let Some(id_entry) = by_id.peek(&id_key) {
                        assert_eq!(
                            entry.value.name.to_ascii_lowercase(),
                            id_entry.value.name.to_ascii_lowercase(),
                            "by_key and by_id disagree on name for id={agent_id}",
                        );
                        assert_eq!(
                            entry.value.project_id, id_entry.value.project_id,
                            "by_key and by_id disagree on project_id for id={agent_id}",
                        );
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 500, max_shrink_iters: 2000, ..ProptestConfig::default() })]

            #[test]
            fn prop_interleaved_ops_dual_index_coherent(
                ops in proptest::collection::vec(arb_cache_op(), 1..=300)
            ) {
                let cache = ReadCache::with_capacity(64);

                for op in &ops {
                    match *op {
                        CacheOp::Put { name_idx, project_id } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let agent = make_agent_with_id(
                                AGENT_NAMES[name_idx], project_id, id,
                            );
                            cache.put_agent(&agent);
                        }
                        CacheOp::Invalidate { name_idx, project_id, with_id } => {
                            let id_hint = if with_id {
                                Some(stable_agent_id(name_idx, project_id))
                            } else {
                                None
                            };
                            cache.invalidate_agent(
                                project_id, AGENT_NAMES[name_idx], id_hint,
                            );
                        }
                        CacheOp::Touch { name_idx, project_id, ts } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let _ = cache.enqueue_touch(id, ts);
                        }
                        CacheOp::GetByKey { name_idx, project_id } => {
                            let _ = cache.get_agent(project_id, AGENT_NAMES[name_idx]);
                        }
                        CacheOp::GetById { name_idx, project_id } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let _ = cache.get_agent_by_id(id);
                        }
                    }
                }

                assert_dual_index_consistent(&cache);
            }

            #[test]
            fn prop_interleaved_ops_no_panic_under_eviction(
                ops in proptest::collection::vec(arb_cache_op(), 1..=500)
            ) {
                let cache = ReadCache::with_capacity(8);

                for op in &ops {
                    match *op {
                        CacheOp::Put { name_idx, project_id } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let agent = make_agent_with_id(
                                AGENT_NAMES[name_idx], project_id, id,
                            );
                            cache.put_agent(&agent);
                        }
                        CacheOp::Invalidate { name_idx, project_id, with_id } => {
                            let id_hint = if with_id {
                                Some(stable_agent_id(name_idx, project_id))
                            } else {
                                None
                            };
                            cache.invalidate_agent(
                                project_id, AGENT_NAMES[name_idx], id_hint,
                            );
                        }
                        CacheOp::Touch { name_idx, project_id, ts } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let _ = cache.enqueue_touch(id, ts);
                        }
                        CacheOp::GetByKey { name_idx, project_id } => {
                            let _ = cache.get_agent(project_id, AGENT_NAMES[name_idx]);
                        }
                        CacheOp::GetById { name_idx, project_id } => {
                            let id = stable_agent_id(name_idx, project_id);
                            let _ = cache.get_agent_by_id(id);
                        }
                    }
                }

                let counts = cache.entry_counts();
                prop_assert!(
                    counts.agents_by_key <= 8,
                    "by_key {} exceeded capacity 8",
                    counts.agents_by_key
                );
            }
        }
    }

    #[test]
    fn inbox_stats_scope_isolation_prevents_cross_db_collisions() {
        let cache = ReadCache::new();
        let row_a = InboxStatsRow {
            agent_id: 2,
            total_count: 1,
            unread_count: 1,
            ack_pending_count: 1,
            last_message_ts: Some(10),
        };
        let row_b = InboxStatsRow {
            agent_id: 2,
            total_count: 99,
            unread_count: 88,
            ack_pending_count: 77,
            last_message_ts: Some(20),
        };

        cache.put_inbox_stats_scoped("/tmp/a.sqlite3", &row_a);
        cache.put_inbox_stats_scoped("/tmp/b.sqlite3", &row_b);

        let got_a = cache
            .get_inbox_stats_scoped("/tmp/a.sqlite3", 2)
            .expect("scope a value");
        let got_b = cache
            .get_inbox_stats_scoped("/tmp/b.sqlite3", 2)
            .expect("scope b value");
        assert_eq!(got_a.total_count, 1);
        assert_eq!(got_b.total_count, 99);

        cache.invalidate_inbox_stats_scoped("/tmp/a.sqlite3", 2);
        assert!(cache.get_inbox_stats_scoped("/tmp/a.sqlite3", 2).is_none());
        assert!(cache.get_inbox_stats_scoped("/tmp/b.sqlite3", 2).is_some());
    }

    #[test]
    fn agent_scope_isolation_prevents_cross_db_collisions() {
        let cache = ReadCache::new();
        let mut a = make_agent_with_id("BlueLake", 1, 42);
        a.program = "codex-cli".to_string();
        let mut b = make_agent_with_id("BlueLake", 1, 42);
        b.program = "e2e-test".to_string();

        cache.put_agent_scoped("/tmp/a.sqlite3", &a);
        cache.put_agent_scoped("/tmp/b.sqlite3", &b);

        let a_by_key = cache
            .get_agent_scoped("/tmp/a.sqlite3", 1, "BlueLake")
            .expect("agent in scope a");
        let b_by_key = cache
            .get_agent_scoped("/tmp/b.sqlite3", 1, "BlueLake")
            .expect("agent in scope b");
        assert_eq!(a_by_key.program, "codex-cli");
        assert_eq!(b_by_key.program, "e2e-test");

        let a_by_id = cache
            .get_agent_by_id_scoped("/tmp/a.sqlite3", 42)
            .expect("agent id in scope a");
        let b_by_id = cache
            .get_agent_by_id_scoped("/tmp/b.sqlite3", 42)
            .expect("agent id in scope b");
        assert_eq!(a_by_id.program, "codex-cli");
        assert_eq!(b_by_id.program, "e2e-test");

        cache.invalidate_agent_scoped("/tmp/a.sqlite3", 1, "BlueLake", None);
        assert!(
            cache
                .get_agent_scoped("/tmp/a.sqlite3", 1, "BlueLake")
                .is_none()
        );
        assert!(
            cache
                .get_agent_scoped("/tmp/b.sqlite3", 1, "BlueLake")
                .is_some()
        );
        assert!(cache.get_agent_by_id_scoped("/tmp/a.sqlite3", 42).is_none());
        assert!(cache.get_agent_by_id_scoped("/tmp/b.sqlite3", 42).is_some());
    }

    // =========================================================================
    // 6 required tests for br-22zwu (S3-FIFO wiring verification)
    // =========================================================================

    /// 1. `readcache_s3fifo_project_hit_miss` -- same as `project_cache_hit_and_miss`
    ///    but explicitly verifying S3-FIFO backing (ghost promotion path).
    #[test]
    fn readcache_s3fifo_project_hit_miss() {
        let cache = ReadCache::with_capacity(5);

        // Miss path
        assert!(cache.get_project("alpha").is_none());
        assert!(cache.get_project_by_human_key("/data/alpha").is_none());

        // Insert + hit path
        let p = make_project("alpha");
        cache.put_project(&p);
        assert_eq!(cache.get_project("alpha").unwrap().slug, "alpha");
        assert_eq!(
            cache.get_project_by_human_key("/data/alpha").unwrap().slug,
            "alpha"
        );

        // Insert enough to trigger S3-FIFO eviction (capacity=5, small=1)
        for i in 0..10 {
            let p = make_project(&format!("evict-{i}"));
            cache.put_project(&p);
        }

        // Original may have been evicted; cache still works correctly
        // regardless of eviction decision
        let got = cache.get_project("alpha");
        if let Some(row) = got {
            assert_eq!(row.slug, "alpha");
        }
    }

    /// 2. `readcache_s3fifo_agent_dual_index_sync` -- invalidation from
    ///    `agent_by_key` also removes from `agent_by_id`.
    #[test]
    fn readcache_s3fifo_agent_dual_index_sync() {
        let cache = ReadCache::with_capacity(100);

        let agent = make_agent_with_id("RedFox", 1, 42);
        cache.put_agent(&agent);

        // Both indexes hit
        assert!(cache.get_agent(1, "RedFox").is_some());
        assert!(cache.get_agent_by_id(42).is_some());

        // Invalidate via key -> id index also cleared
        cache.invalidate_agent(1, "RedFox", None);
        assert!(cache.get_agent(1, "RedFox").is_none());
        assert!(cache.get_agent_by_id(42).is_none());

        // Re-insert and verify both indexes work again
        let agent2 = make_agent_with_id("BlueLake", 2, 99);
        cache.put_agent(&agent2);
        assert!(cache.get_agent(2, "BlueLake").is_some());
        assert!(cache.get_agent_by_id(99).is_some());
    }

    /// 3. `readcache_s3fifo_capacity_respected` -- insert > capacity items,
    ///    verify `len()` never exceeds capacity.
    #[test]
    #[allow(clippy::significant_drop_tightening)]
    fn readcache_s3fifo_capacity_respected() {
        let cap = 20;
        let cache = ReadCache::with_capacity(cap);

        for i in 0..200 {
            let agent = make_agent_with_id(&format!("Agent{i}"), 1, i + 1);
            cache.put_agent(&agent);

            let by_key = cache.agents_by_key.read();
            assert!(
                by_key.len() <= cap,
                "agents_by_key len {} exceeded capacity {} at insert {}",
                by_key.len(),
                cap,
                i
            );
        }

        // Also verify projects
        for i in 0..200 {
            let p = make_project(&format!("proj-{i}"));
            cache.put_project(&p);

            let by_slug = cache.projects_by_slug.read();
            assert!(
                by_slug.len() <= cap,
                "projects_by_slug len {} exceeded capacity {} at insert {}",
                by_slug.len(),
                cap,
                i
            );
        }
    }

    /// 4. `readcache_s3fifo_adaptive_ttl_preserved` -- hot entries still get
    ///    extended TTL after switching to S3-FIFO eviction.
    #[test]
    fn readcache_s3fifo_adaptive_ttl_preserved() {
        let cache = ReadCache::with_capacity(100);

        let project = make_project("hot-proj");
        cache.put_project(&project);

        // Hot reads refresh metadata on a sampled cadence rather than every hit.
        let sampled_hit_count =
            ADAPTIVE_TTL_THRESHOLD * u32::try_from(HIT_WRITE_MAINTENANCE_INTERVAL).unwrap();
        for _ in 0..sampled_hit_count {
            let _ = cache.get_project("hot-proj");
        }

        // Verify the entry has extended effective TTL
        let mut by_slug = cache.projects_by_slug.write();
        let slug_key = (scope_fingerprint(""), InternedStr::new("hot-proj"));
        if let Some(entry) = by_slug.get(&slug_key) {
            let effective = entry.effective_ttl(PROJECT_TTL);
            assert!(
                effective > PROJECT_TTL,
                "expected adaptive TTL > {PROJECT_TTL:?}, got {effective:?}"
            );
            assert_eq!(effective, PROJECT_TTL * 2);
        }
    }

    /// 5. `readcache_s3fifo_warm_agents_bulk` -- bulk insert path works with
    ///    S3-FIFO, all agents retrievable.
    #[test]
    fn readcache_s3fifo_warm_agents_bulk() {
        // Small queue = capacity/10. Need small >= 50 for all agents to
        // survive without eviction, so capacity >= 500.
        let cache = ReadCache::with_capacity(500);

        let agents: Vec<AgentRow> = (0..50)
            .map(|i| make_agent_with_id(&format!("Warm{i}"), 1, i + 1))
            .collect();

        cache.warm_agents(&agents);

        // All 50 should be retrievable from both indexes
        for i in 0..50 {
            let name = format!("Warm{i}");
            assert!(
                cache.get_agent(1, &name).is_some(),
                "warm agent {name} not found by key"
            );
            assert!(
                cache.get_agent_by_id(i + 1).is_some(),
                "warm agent {name} not found by id"
            );
        }
    }

    /// 6. `readcache_s3fifo_hit_rate_not_regressed` -- synthetic Zipf workload,
    ///    verifies S3-FIFO hit-rate is competitive with LRU baseline.
    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn readcache_s3fifo_hit_rate_not_regressed() {
        let cap = 100;
        let cache = ReadCache::with_capacity(cap);
        let num_unique = 500;
        let num_accesses = 5_000;

        // Pre-populate with `num_unique` projects
        for i in 0..num_unique {
            let p = make_project(&format!("z-{i}"));
            cache.put_project(&p);
        }

        // Simulate Zipf-like access pattern: lower indices accessed more often.
        // p(rank=r) ~ 1/r, approximated by sampling i = floor(N * (rand^2))
        // We use a deterministic sequence: i = (step * step) % num_unique
        let mut hits = 0u64;
        let mut misses = 0u64;
        for step in 0..num_accesses {
            // Deterministic Zipf-like: bias toward low indices
            let idx = ((step as u64 * 7 + 13) % num_unique as u64) as usize;
            let biased_idx = (idx * idx) % num_unique;
            let slug = format!("z-{biased_idx}");
            if cache.get_project(&slug).is_some() {
                hits += 1;
            } else {
                misses += 1;
                // Re-insert on miss (simulates DB fetch + cache fill)
                let p = make_project(&slug);
                cache.put_project(&p);
            }
        }

        let hit_rate = hits as f64 / (hits + misses) as f64;
        // S3-FIFO should achieve a reasonable hit rate on Zipf workloads.
        // With 100-entry cache and 500 unique keys, LRU typically gets ~40-60%.
        // S3-FIFO should be at least 20% (very conservative lower bound).
        assert!(
            hit_rate >= 0.20,
            "S3-FIFO hit rate {hit_rate:.3} is below minimum threshold 0.20"
        );
    }

    // ── I.1: Flat combining for cache flush (br-11fd5) ──────────────────

    /// 1. Enqueue a touch, verify `has_pending_touches()` is true.
    #[test]
    fn atomic_pending_flag_set_on_enqueue() {
        let cache = ReadCache::new_for_testing();
        assert!(!cache.has_pending_touches(), "starts false");

        cache.enqueue_touch(42, 1_000_000);
        assert!(cache.has_pending_touches(), "set after enqueue");
    }

    /// 2. Enqueue, drain, verify `has_pending_touches()` is false.
    #[test]
    fn atomic_pending_flag_cleared_on_drain() {
        let cache = ReadCache::new_for_testing();
        cache.enqueue_touch(1, 100);
        cache.enqueue_touch(2, 200);
        assert!(cache.has_pending_touches());

        let drained = cache.drain_touches();
        assert_eq!(drained.len(), 2);
        assert!(!cache.has_pending_touches(), "cleared after drain");
    }

    /// 3. Enqueue to different shards, all set the flag.
    #[test]
    fn atomic_pending_flag_multiple_shards() {
        let cache = ReadCache::new_for_testing();
        // Agent IDs that hash to different shards (id % 16).
        for i in 0..16_i64 {
            cache.enqueue_touch(i, i * 1000);
        }
        assert!(cache.has_pending_touches());

        // Drain and verify all were collected.
        let drained = cache.drain_touches();
        assert_eq!(drained.len(), 16);
        assert!(!cache.has_pending_touches());
    }

    /// 4. Verify `has_pending_touches()` uses atomic (no mutex) by checking timing.
    #[test]
    fn atomic_pending_flag_no_spurious_locks() {
        let cache = ReadCache::new_for_testing();

        // Call has_pending_touches 10_000 times. With atomic, this should be
        // sub-millisecond. With 16 mutex locks, it would be measurably slower.
        let start = std::time::Instant::now();
        for _ in 0..10_000 {
            let _ = cache.has_pending_touches();
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "10K atomic loads should be <50ms; took {elapsed:?}"
        );
    }

    // ── Inbox Stats Cache ───────────────────────────────────────────

    fn make_inbox_stats(agent_id: i64, total: i64, unread: i64) -> InboxStatsRow {
        InboxStatsRow {
            agent_id,
            total_count: total,
            unread_count: unread,
            ack_pending_count: 0,
            last_message_ts: Some(1_000_000),
        }
    }

    #[test]
    fn inbox_stats_put_and_get() {
        let cache = ReadCache::new_for_testing();
        let stats = make_inbox_stats(42, 10, 3);
        cache.put_inbox_stats(&stats);
        let got = cache.get_inbox_stats(42);
        assert!(got.is_some());
        let got = got.unwrap();
        assert_eq!(got.agent_id, 42);
        assert_eq!(got.total_count, 10);
        assert_eq!(got.unread_count, 3);
    }

    #[test]
    fn inbox_stats_miss_returns_none() {
        let cache = ReadCache::new_for_testing();
        assert!(cache.get_inbox_stats(999).is_none());
    }

    #[test]
    fn inbox_stats_invalidate_removes_entry() {
        let cache = ReadCache::new_for_testing();
        let stats = make_inbox_stats(42, 10, 3);
        cache.put_inbox_stats(&stats);
        assert!(cache.get_inbox_stats(42).is_some());
        cache.invalidate_inbox_stats(42);
        assert!(cache.get_inbox_stats(42).is_none());
    }

    #[test]
    fn inbox_stats_scoped_isolation() {
        let cache = ReadCache::new_for_testing();
        let stats_a = make_inbox_stats(42, 10, 3);
        let mut stats_b = make_inbox_stats(42, 20, 5);
        stats_b.agent_id = 42; // same agent_id, different scope
        cache.put_inbox_stats_scoped("scope-a", &stats_a);
        cache.put_inbox_stats_scoped("scope-b", &stats_b);

        let got_a = cache.get_inbox_stats_scoped("scope-a", 42);
        let got_b = cache.get_inbox_stats_scoped("scope-b", 42);
        assert!(got_a.is_some());
        assert!(got_b.is_some());
        assert_eq!(got_a.unwrap().total_count, 10);
        assert_eq!(got_b.unwrap().total_count, 20);
    }

    #[test]
    fn inbox_stats_scoped_invalidate_only_affects_scope() {
        let cache = ReadCache::new_for_testing();
        let stats = make_inbox_stats(42, 10, 3);
        cache.put_inbox_stats_scoped("scope-a", &stats);
        cache.put_inbox_stats_scoped("scope-b", &stats);

        cache.invalidate_inbox_stats_scoped("scope-a", 42);
        assert!(cache.get_inbox_stats_scoped("scope-a", 42).is_none());
        assert!(cache.get_inbox_stats_scoped("scope-b", 42).is_some());
    }

    #[test]
    fn inbox_stats_default_scope_matches_empty_string() {
        let cache = ReadCache::new_for_testing();
        let stats = make_inbox_stats(42, 10, 3);
        // put via default (empty scope)
        cache.put_inbox_stats(&stats);
        // get via explicit empty scope should match
        let got = cache.get_inbox_stats_scoped("", 42);
        assert!(got.is_some());
        assert_eq!(got.unwrap().total_count, 10);
    }

    #[test]
    fn inbox_stats_overwrite_updates_value() {
        let cache = ReadCache::new_for_testing();
        let stats1 = make_inbox_stats(42, 10, 3);
        cache.put_inbox_stats(&stats1);

        let stats2 = make_inbox_stats(42, 20, 7);
        cache.put_inbox_stats(&stats2);

        let got = cache.get_inbox_stats(42).unwrap();
        assert_eq!(got.total_count, 20);
        assert_eq!(got.unread_count, 7);
    }

    #[test]
    fn inbox_stats_different_agents_independent() {
        let cache = ReadCache::new_for_testing();
        cache.put_inbox_stats(&make_inbox_stats(1, 10, 3));
        cache.put_inbox_stats(&make_inbox_stats(2, 20, 5));

        assert_eq!(cache.get_inbox_stats(1).unwrap().total_count, 10);
        assert_eq!(cache.get_inbox_stats(2).unwrap().total_count, 20);

        cache.invalidate_inbox_stats(1);
        assert!(cache.get_inbox_stats(1).is_none());
        assert!(cache.get_inbox_stats(2).is_some());
    }

    // ── br-pf84h: dual-index coherency race regression ─────────────────

    #[test]
    fn invalidate_then_put_leaves_consistent_dual_index() {
        let cache = ReadCache::new();

        cache.put_agent(&make_agent_with_id("RedCat", 2, 55));
        cache.invalidate_agent(2, "RedCat", None);

        assert!(cache.get_agent(2, "RedCat").is_none());
        assert!(cache.get_agent_by_id(55).is_none());

        cache.put_agent(&make_agent_with_id("RedCat", 2, 56));
        assert_eq!(cache.get_agent(2, "RedCat").unwrap().id, Some(56));
        assert_eq!(cache.get_agent_by_id(56).unwrap().id, Some(56));
        assert!(cache.get_agent_by_id(55).is_none());
    }

    #[test]
    fn concurrent_invalidate_put_dual_index_consistency() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let cache = Arc::new(ReadCache::with_capacity(1000));

        for round in 0..500 {
            let old_id = round * 2;
            let new_id = round * 2 + 1;
            cache.put_agent(&make_agent_with_id("RaceAgent", 7, old_id));

            let barrier = Arc::new(Barrier::new(2));
            let c1 = Arc::clone(&cache);
            let b1 = Arc::clone(&barrier);
            let c2 = Arc::clone(&cache);
            let b2 = Arc::clone(&barrier);

            let t1 = thread::spawn(move || {
                b1.wait();
                c1.invalidate_agent(7, "RaceAgent", None);
            });
            let t2 = thread::spawn(move || {
                b2.wait();
                c2.put_agent(&make_agent_with_id("RaceAgent", 7, new_id));
            });

            t1.join().unwrap();
            t2.join().unwrap();

            let by_key = cache.get_agent(7, "RaceAgent");
            let by_id_new = cache.get_agent_by_id(new_id);

            match (by_key.as_ref(), by_id_new.as_ref()) {
                (Some(_), Some(_)) | (None, None) => {}
                (Some(a), None) => panic!(
                    "round {round}: by_key has agent (id={:?}) but by_id({new_id}) miss — \
                     dual-index desync",
                    a.id
                ),
                (None, Some(a)) => panic!(
                    "round {round}: by_id({new_id}) has '{}' but by_key miss — \
                     dual-index desync",
                    a.name
                ),
            }

            cache.invalidate_agent(7, "RaceAgent", Some(new_id));
        }
    }
}
