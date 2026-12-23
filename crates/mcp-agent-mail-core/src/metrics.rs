//! Lock-free metrics primitives + a small global metrics surface.
//!
//! Design goals:
//! - Hot-path recording: O(1), no allocations, no locks.
//! - Snapshotting: lock-free loads + derived quantiles (approx) for histograms.
//!
//! This is intentionally lightweight (std-only) so all crates can record metrics.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Counter {
    v: AtomicU64,
}

impl Counter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            v: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn inc(&self) {
        self.v.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn add(&self, delta: u64) {
        self.v.fetch_add(delta, Ordering::Relaxed);
    }

    #[inline]
    pub fn load(&self) -> u64 {
        self.v.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn store(&self, value: u64) {
        self.v.store(value, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
pub struct GaugeI64 {
    v: AtomicI64,
}

impl GaugeI64 {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            v: AtomicI64::new(0),
        }
    }

    #[inline]
    pub fn add(&self, delta: i64) {
        self.v.fetch_add(delta, Ordering::Relaxed);
    }

    #[inline]
    pub fn set(&self, value: i64) {
        self.v.store(value, Ordering::Relaxed);
    }

    #[inline]
    pub fn load(&self) -> i64 {
        self.v.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Default)]
pub struct GaugeU64 {
    v: AtomicU64,
}

impl GaugeU64 {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            v: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn add(&self, delta: u64) {
        self.v.fetch_add(delta, Ordering::Relaxed);
    }

    #[inline]
    pub fn set(&self, value: u64) {
        self.v.store(value, Ordering::Relaxed);
    }

    /// Saturating decrement. Unlike `set`, deltas commute across threads, so
    /// concurrent add/sub pairs can never strand the gauge at a stale value
    /// the way racing `set(computed)` mirrors can (GH#225).
    #[inline]
    pub fn sub_saturating(&self, delta: u64) {
        let _ = self
            .v
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(delta))
            });
    }

    #[inline]
    pub fn load(&self) -> u64 {
        self.v.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn fetch_max(&self, value: u64) {
        let mut cur = self.v.load(Ordering::Relaxed);
        while value > cur {
            match self
                .v
                .compare_exchange_weak(cur, value, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Histogram (fixed-bucket log2)
// ---------------------------------------------------------------------------

const LOG2_BUCKETS: usize = 64;

/// Width of one recent-window epoch.
///
/// [`Log2Histogram::recent_snapshot`] merges the current and previous
/// epochs, so "recent" covers the trailing 10–20 minutes. Chosen so a
/// single historical stall stops dominating reported percentiles within at
/// most two windows (GH#245: one 25s stall in 635 commits pinned the
/// lifetime p99 at 8.4s for a 2d8h process lifetime, and that stale figure
/// was displayed beside live timeout diagnostics as though current).
pub const RECENT_WINDOW_SECS: u64 = 600;

static PROCESS_EPOCH_START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

/// Coarse epoch index for recent-window rotation (process-relative, so it is
/// immune to wall-clock steps).
fn recent_epoch_now() -> u64 {
    PROCESS_EPOCH_START.elapsed().as_secs() / RECENT_WINDOW_SECS
}

#[derive(Debug)]
pub struct Log2Histogram {
    buckets: [AtomicU64; LOG2_BUCKETS],
    count: AtomicU64,
    sum: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
    /// Two-epoch rotating window backing [`Self::recent_snapshot`]. Slot
    /// `epoch % 2` is the live epoch; the other slot holds the previous
    /// epoch. Rotation is lazy (checked on record/snapshot) and clears the
    /// slot(s) that went stale; a racing record during a clear can lose or
    /// double-count a sample, which is acceptable for diagnostics.
    recent_buckets: [[AtomicU64; LOG2_BUCKETS]; 2],
    recent_count: [AtomicU64; 2],
    recent_max: [AtomicU64; 2],
    recent_epoch: AtomicU64,
}

/// Trailing-window view of a [`Log2Histogram`].
///
/// Covers roughly the last [`RECENT_WINDOW_SECS`]..=2×[`RECENT_WINDOW_SECS`]
/// seconds. Unlike the lifetime [`HistogramSnapshot`], percentiles here
/// decay: an old outlier falls out of the estimate within two windows.
/// `count == 0` means "no samples completed recently", not "no samples
/// ever".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecentHistogramSnapshot {
    pub window_secs: u64,
    pub count: u64,
    pub max: u64,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistogramSnapshot {
    pub count: u64,
    pub sum: u64,
    pub min: u64,
    pub max: u64,
    pub p50: u64,
    pub p95: u64,
    pub p99: u64,
}

impl Default for Log2Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Log2Histogram {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum: AtomicU64::new(0),
            min: AtomicU64::new(u64::MAX),
            max: AtomicU64::new(0),
            recent_buckets: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            recent_count: std::array::from_fn(|_| AtomicU64::new(0)),
            recent_max: std::array::from_fn(|_| AtomicU64::new(0)),
            recent_epoch: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record(&self, value: u64) {
        self.sum.fetch_add(value, Ordering::Relaxed);
        self.min.fetch_min(value, Ordering::Relaxed);
        self.max.fetch_max(value, Ordering::Relaxed);
        let idx = bucket_index(value);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        let slot = (self.rotate_recent() % 2) as usize;
        self.recent_buckets[slot][idx].fetch_add(1, Ordering::Relaxed);
        self.recent_max[slot].fetch_max(value, Ordering::Relaxed);
        self.recent_count[slot].fetch_add(1, Ordering::Relaxed);
        // count is written LAST with Release so that an Acquire load on count
        // in snapshot() establishes a happens-before edge for all prior writes.
        self.count.fetch_add(1, Ordering::Release);
    }

    /// Advance the recent window to the current epoch, clearing whichever
    /// slot(s) went stale. Returns the current epoch index.
    fn rotate_recent(&self) -> u64 {
        let now = recent_epoch_now();
        let seen = self.recent_epoch.load(Ordering::Acquire);
        if seen == now {
            return now;
        }
        if self
            .recent_epoch
            .compare_exchange(seen, now, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let cur = (now % 2) as usize;
            self.clear_recent_slot(cur);
            if now.saturating_sub(seen) >= 2 {
                // Skipped at least one full epoch: the other slot is stale too.
                self.clear_recent_slot(cur ^ 1);
            }
        }
        now
    }

    fn clear_recent_slot(&self, slot: usize) {
        for bucket in &self.recent_buckets[slot] {
            bucket.store(0, Ordering::Relaxed);
        }
        self.recent_count[slot].store(0, Ordering::Relaxed);
        self.recent_max[slot].store(0, Ordering::Relaxed);
    }

    /// Trailing-window percentiles (current + previous epoch; see
    /// [`RECENT_WINDOW_SECS`]). Used by timeout diagnostics so a historical
    /// outlier cannot masquerade as current health (GH#245).
    #[must_use]
    pub fn recent_snapshot(&self) -> RecentHistogramSnapshot {
        self.rotate_recent();
        let mut buckets = [0u64; LOG2_BUCKETS];
        let mut count = 0u64;
        let mut max = 0u64;
        for slot in 0..2 {
            for (merged, bucket) in buckets.iter_mut().zip(&self.recent_buckets[slot]) {
                *merged = merged.saturating_add(bucket.load(Ordering::Relaxed));
            }
            count = count.saturating_add(self.recent_count[slot].load(Ordering::Relaxed));
            max = max.max(self.recent_max[slot].load(Ordering::Relaxed));
        }
        if count == 0 {
            return RecentHistogramSnapshot {
                window_secs: RECENT_WINDOW_SECS,
                ..RecentHistogramSnapshot::default()
            };
        }
        RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count,
            max,
            p50: estimate_quantile_from_buckets(&buckets, count, 1, 2, max),
            p95: estimate_quantile_from_buckets(&buckets, count, 19, 20, max),
            p99: estimate_quantile_from_buckets(&buckets, count, 99, 100, max),
        }
    }

    /// Reset all counters to their initial state.
    pub fn reset(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
        self.count.store(0, Ordering::Relaxed);
        self.sum.store(0, Ordering::Relaxed);
        self.min.store(u64::MAX, Ordering::Relaxed);
        self.max.store(0, Ordering::Relaxed);
        self.clear_recent_slot(0);
        self.clear_recent_slot(1);
    }

    #[must_use]
    pub fn snapshot(&self) -> HistogramSnapshot {
        // Acquire on count pairs with Release in record(), ensuring all prior
        // writes (sum, min, max, buckets) are visible.
        let count = self.count.load(Ordering::Acquire);
        if count == 0 {
            return HistogramSnapshot {
                count: 0,
                sum: 0,
                min: 0,
                max: 0,
                p50: 0,
                p95: 0,
                p99: 0,
            };
        }

        let buckets: [u64; LOG2_BUCKETS] =
            std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed));

        let raw_min = self.min.load(Ordering::Relaxed);
        let max = self.max.load(Ordering::Relaxed);
        // Clamp min <= max to maintain invariant even under concurrent races.
        let min = raw_min.min(max);
        let p50 = estimate_quantile_from_buckets(&buckets, count, 1, 2, max);
        let p95 = estimate_quantile_from_buckets(&buckets, count, 19, 20, max);
        let p99 = estimate_quantile_from_buckets(&buckets, count, 99, 100, max);

        HistogramSnapshot {
            count,
            sum: self.sum.load(Ordering::Relaxed),
            min,
            max,
            p50,
            p95,
            p99,
        }
    }
}

#[inline]
const fn bucket_index(value: u64) -> usize {
    if value == 0 {
        return 0;
    }
    let lz = value.leading_zeros() as usize;
    // floor(log2(value)) in range 0..=63
    63usize.saturating_sub(lz)
}

const fn bucket_upper_bound(idx: usize) -> u64 {
    if idx >= 63 {
        return u64::MAX;
    }
    (1u64 << (idx + 1)).saturating_sub(1)
}

fn estimate_quantile_from_buckets(
    buckets: &[u64; LOG2_BUCKETS],
    count: u64,
    numerator: u64,
    denominator: u64,
    observed_max: u64,
) -> u64 {
    debug_assert!(denominator > 0);
    let denom = denominator.max(1);
    // Nearest-rank method: smallest value x such that F(x) >= q.
    // rank is 1-indexed, clamp to [1, count]
    let numerator = numerator.min(denom);
    let mut rank = count
        .saturating_mul(numerator)
        .saturating_add(denom.saturating_sub(1))
        / denom;
    rank = rank.clamp(1, count);

    let mut cumulative = 0u64;
    for (idx, c) in buckets.iter().copied().enumerate() {
        cumulative = cumulative.saturating_add(c);
        if cumulative >= rank {
            return bucket_upper_bound(idx).min(observed_max);
        }
    }
    // Should not happen unless counts race snapshot; return max as conservative fallback.
    observed_max
}

// ---------------------------------------------------------------------------
// Global metrics surface (minimal; expanded by dedicated beads).
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct HttpMetrics {
    pub requests_total: Counter,
    pub requests_inflight: GaugeI64,
    pub requests_2xx: Counter,
    pub requests_4xx: Counter,
    pub requests_5xx: Counter,
    pub latency_us: Log2Histogram,
    /// Total requests rejected by the rate limiter (HTTP 429).
    pub rate_limit_rejected_total: Counter,
    /// Total requests checked by the rate limiter (allowed + rejected).
    pub rate_limit_checked_total: Counter,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HttpMetricsSnapshot {
    pub requests_total: u64,
    pub requests_inflight: i64,
    pub requests_2xx: u64,
    pub requests_4xx: u64,
    pub requests_5xx: u64,
    pub latency_us: HistogramSnapshot,
    pub rate_limit_rejected_total: u64,
    pub rate_limit_checked_total: u64,
}

impl Default for HttpMetrics {
    fn default() -> Self {
        Self {
            requests_total: Counter::new(),
            requests_inflight: GaugeI64::new(),
            requests_2xx: Counter::new(),
            requests_4xx: Counter::new(),
            requests_5xx: Counter::new(),
            latency_us: Log2Histogram::new(),
            rate_limit_rejected_total: Counter::new(),
            rate_limit_checked_total: Counter::new(),
        }
    }
}

impl HttpMetrics {
    #[inline]
    pub fn record_response(&self, status: u16, latency_us: u64) {
        self.requests_total.inc();
        match status {
            200..=299 => self.requests_2xx.inc(),
            400..=499 => self.requests_4xx.inc(),
            500..=599 => self.requests_5xx.inc(),
            _ => {}
        }
        self.latency_us.record(latency_us);
    }

    /// Record a rate limit check result.
    #[inline]
    pub fn record_rate_limit_check(&self, allowed: bool) {
        self.rate_limit_checked_total.inc();
        if !allowed {
            self.rate_limit_rejected_total.inc();
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> HttpMetricsSnapshot {
        HttpMetricsSnapshot {
            requests_total: self.requests_total.load(),
            requests_inflight: self.requests_inflight.load(),
            requests_2xx: self.requests_2xx.load(),
            requests_4xx: self.requests_4xx.load(),
            requests_5xx: self.requests_5xx.load(),
            latency_us: self.latency_us.snapshot(),
            rate_limit_rejected_total: self.rate_limit_rejected_total.load(),
            rate_limit_checked_total: self.rate_limit_checked_total.load(),
        }
    }
}

#[derive(Debug)]
pub struct ToolsMetrics {
    pub tool_calls_total: Counter,
    pub tool_errors_total: Counter,
    pub tool_latency_us: Log2Histogram,
    /// Incremented when a contact enforcement DB query fails and the code
    /// falls back to empty results (fail-open). Allows alerting on silent
    /// enforcement degradation.
    pub contact_enforcement_bypass_total: Counter,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ToolsMetricsSnapshot {
    pub tool_calls_total: u64,
    pub tool_errors_total: u64,
    pub tool_latency_us: HistogramSnapshot,
    pub contact_enforcement_bypass_total: u64,
}

impl Default for ToolsMetrics {
    fn default() -> Self {
        Self {
            tool_calls_total: Counter::new(),
            tool_errors_total: Counter::new(),
            tool_latency_us: Log2Histogram::new(),
            contact_enforcement_bypass_total: Counter::new(),
        }
    }
}

impl ToolsMetrics {
    #[inline]
    pub fn record_call(&self, latency_us: u64, is_error: bool) {
        self.tool_calls_total.inc();
        if is_error {
            self.tool_errors_total.inc();
        }
        self.tool_latency_us.record(latency_us);
    }

    #[must_use]
    pub fn snapshot(&self) -> ToolsMetricsSnapshot {
        ToolsMetricsSnapshot {
            tool_calls_total: self.tool_calls_total.load(),
            tool_errors_total: self.tool_errors_total.load(),
            tool_latency_us: self.tool_latency_us.snapshot(),
            contact_enforcement_bypass_total: self.contact_enforcement_bypass_total.load(),
        }
    }
}

/// The background pool census normally runs every 250ms. Missing twenty
/// observations is degraded visibility, never proof of an idle database.
pub const POOL_STATS_STALE_AFTER_US: u64 = 5_000_000;

#[derive(Debug)]
pub struct DbMetrics {
    pub pool_acquires_total: Counter,
    pub pool_acquire_latency_us: Log2Histogram,
    pub pool_acquire_errors_total: Counter,
    /// Distinct engine pools in the last background census. Closed pools are
    /// retained until their actual connections and waiters have drained.
    /// Leases outliving their final engine-pool owner are outside this census.
    pub pool_count: GaugeU64,
    /// Sum of configured limits, separate from lazily opened connections.
    pub pool_max_connections: GaugeU64,
    pub pool_total_connections: GaugeU64,
    pub pool_idle_connections: GaugeU64,
    pub pool_active_connections: GaugeU64,
    pub pool_pending_requests: GaugeU64,
    pub pool_peak_active_connections: GaugeU64,
    /// Highest active/configured-capacity percentage of any observed pool.
    /// Spare capacity in another pool cannot satisfy a saturated pool's waiters.
    pub pool_utilization_pct: GaugeU64,
    pub pool_over_80_since_us: GaugeU64,
    /// Monitor startup time, so a blocked first census is distinguishable
    /// from a library caller that never starts background monitoring.
    pub pool_sampler_started_us: GaugeU64,
    /// Start time of the last completed background census, in epoch micros.
    /// Zero means no census has been published in this process.
    pub pool_last_sample_us: GaugeU64,
    pub integrity_failures_total: Counter,
    /// First background check's scheduled wall-clock time in microseconds.
    /// Zero means no live integrity worker has published a schedule.
    pub integrity_guard_first_check_due_us: GaugeU64,
    /// Count of runtime corruption triggers where file-level health probes
    /// (canonical `SQLite` `quick_check` + `integrity_check`) report healthy.
    /// These are bespoke-parser-only rejections: typically a record or page
    /// shape the frankensqlite parser refuses but canonical `SQLite` accepts.
    /// Each tick corresponds to a recovery attempt that was *skipped* (rather
    /// than re-spinning the futile recovery loop) so the caller surfaces a
    /// terminal error instead.
    pub bespoke_parser_only_rejections_total: Counter,
    /// Periodic maintenance op counts (bead K4): successful background
    /// passive WAL checkpoints, `ANALYZE` runs, and `VACUUM` runs.
    pub maintenance_checkpoint_runs_total: Counter,
    pub maintenance_analyze_runs_total: Counter,
    pub maintenance_vacuum_runs_total: Counter,
    /// Count of background maintenance ops that errored (logged + retried next
    /// cycle; never fatal to the request path).
    pub maintenance_failures_total: Counter,
    /// Wall-clock microsecond timestamp of the last successful run, per op, so
    /// operators can confirm maintenance is actually firing on schedule.
    pub maintenance_last_checkpoint_us: GaugeU64,
    pub maintenance_last_analyze_us: GaugeU64,
    pub maintenance_last_vacuum_us: GaugeU64,
    /// Duration distribution across maintenance ops (microseconds).
    pub maintenance_duration_us: Log2Histogram,
    /// Verified last-known-healthy snapshot lifecycle (bead K2): snapshots
    /// recorded as known-healthy (a full integrity check passed first), attempts
    /// where that pre-record check failed (nothing recorded), and recoveries
    /// served from a verified snapshot instead of an archive rebuild.
    pub snapshot_created_total: Counter,
    pub snapshot_verify_failures_total: Counter,
    pub snapshot_restored_total: Counter,
    /// Wall-clock microsecond timestamp of the last verified snapshot recorded.
    pub last_verified_snapshot_us: GaugeU64,
    /// I3 (br-bvq1x.9.3): count of `SQLite` connections dropped WITHOUT an
    /// explicit `close()` (the engine emits a `fsqlite::runtime` `drop_close`
    /// warning). A rising count is connection-lifecycle debt — the ts1 incident
    /// paired it with ATC tick-budget overruns. Incremented by a tracing layer
    /// in the server/CLI binaries; `0` until one is registered.
    pub drop_close_total: Counter,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DbMetricsSnapshot {
    pub pool_acquires_total: u64,
    pub pool_acquire_errors_total: u64,
    pub pool_acquire_latency_us: HistogramSnapshot,
    pub pool_count: u64,
    pub pool_max_connections: u64,
    pub pool_total_connections: u64,
    pub pool_idle_connections: u64,
    pub pool_active_connections: u64,
    pub pool_pending_requests: u64,
    pub pool_peak_active_connections: u64,
    pub pool_utilization_pct: u64,
    pub pool_over_80_since_us: u64,
    pub pool_sampler_started_us: u64,
    pub pool_last_sample_us: u64,
    pub integrity_failures_total: u64,
    pub integrity_guard_first_check_due_us: u64,
    pub bespoke_parser_only_rejections_total: u64,
    pub maintenance_checkpoint_runs_total: u64,
    pub maintenance_analyze_runs_total: u64,
    pub maintenance_vacuum_runs_total: u64,
    pub maintenance_failures_total: u64,
    pub maintenance_last_checkpoint_us: u64,
    pub maintenance_last_analyze_us: u64,
    pub maintenance_last_vacuum_us: u64,
    pub maintenance_duration_us: HistogramSnapshot,
    pub snapshot_created_total: u64,
    pub snapshot_verify_failures_total: u64,
    pub snapshot_restored_total: u64,
    pub last_verified_snapshot_us: u64,
    pub drop_close_total: u64,
}

impl Default for DbMetrics {
    fn default() -> Self {
        Self {
            pool_acquires_total: Counter::new(),
            pool_acquire_latency_us: Log2Histogram::new(),
            pool_acquire_errors_total: Counter::new(),
            pool_count: GaugeU64::new(),
            pool_max_connections: GaugeU64::new(),
            pool_total_connections: GaugeU64::new(),
            pool_idle_connections: GaugeU64::new(),
            pool_active_connections: GaugeU64::new(),
            pool_pending_requests: GaugeU64::new(),
            pool_peak_active_connections: GaugeU64::new(),
            pool_utilization_pct: GaugeU64::new(),
            pool_over_80_since_us: GaugeU64::new(),
            pool_sampler_started_us: GaugeU64::new(),
            pool_last_sample_us: GaugeU64::new(),
            integrity_failures_total: Counter::new(),
            integrity_guard_first_check_due_us: GaugeU64::new(),
            bespoke_parser_only_rejections_total: Counter::new(),
            maintenance_checkpoint_runs_total: Counter::new(),
            maintenance_analyze_runs_total: Counter::new(),
            maintenance_vacuum_runs_total: Counter::new(),
            maintenance_failures_total: Counter::new(),
            maintenance_last_checkpoint_us: GaugeU64::new(),
            maintenance_last_analyze_us: GaugeU64::new(),
            maintenance_last_vacuum_us: GaugeU64::new(),
            maintenance_duration_us: Log2Histogram::new(),
            snapshot_created_total: Counter::new(),
            snapshot_verify_failures_total: Counter::new(),
            snapshot_restored_total: Counter::new(),
            last_verified_snapshot_us: GaugeU64::new(),
            drop_close_total: Counter::new(),
        }
    }
}

impl DbMetrics {
    /// Record monitor startup without inspecting or retaining any pool.
    pub fn mark_pool_sampler_started(&self) {
        self.pool_sampler_started_us
            .set(u64::try_from(crate::now_micros_raw()).unwrap_or(0));
    }

    #[must_use]
    pub fn snapshot(&self) -> DbMetricsSnapshot {
        DbMetricsSnapshot {
            pool_acquires_total: self.pool_acquires_total.load(),
            pool_acquire_errors_total: self.pool_acquire_errors_total.load(),
            pool_acquire_latency_us: self.pool_acquire_latency_us.snapshot(),
            pool_count: self.pool_count.load(),
            pool_max_connections: self.pool_max_connections.load(),
            pool_total_connections: self.pool_total_connections.load(),
            pool_idle_connections: self.pool_idle_connections.load(),
            pool_active_connections: self.pool_active_connections.load(),
            pool_pending_requests: self.pool_pending_requests.load(),
            pool_peak_active_connections: self.pool_peak_active_connections.load(),
            pool_utilization_pct: self.pool_utilization_pct.load().min(100),
            pool_over_80_since_us: self.pool_over_80_since_us.load(),
            pool_sampler_started_us: self.pool_sampler_started_us.load(),
            pool_last_sample_us: self.pool_last_sample_us.load(),
            integrity_failures_total: self.integrity_failures_total.load(),
            integrity_guard_first_check_due_us: self.integrity_guard_first_check_due_us.load(),
            bespoke_parser_only_rejections_total: self.bespoke_parser_only_rejections_total.load(),
            maintenance_checkpoint_runs_total: self.maintenance_checkpoint_runs_total.load(),
            maintenance_analyze_runs_total: self.maintenance_analyze_runs_total.load(),
            maintenance_vacuum_runs_total: self.maintenance_vacuum_runs_total.load(),
            maintenance_failures_total: self.maintenance_failures_total.load(),
            maintenance_last_checkpoint_us: self.maintenance_last_checkpoint_us.load(),
            maintenance_last_analyze_us: self.maintenance_last_analyze_us.load(),
            maintenance_last_vacuum_us: self.maintenance_last_vacuum_us.load(),
            maintenance_duration_us: self.maintenance_duration_us.snapshot(),
            snapshot_created_total: self.snapshot_created_total.load(),
            snapshot_verify_failures_total: self.snapshot_verify_failures_total.load(),
            snapshot_restored_total: self.snapshot_restored_total.load(),
            last_verified_snapshot_us: self.last_verified_snapshot_us.load(),
            drop_close_total: self.drop_close_total.load(),
        }
    }
}

/// Always-on latency distribution for SQL statements that mutate database
/// state.
///
/// This is intentionally separate from the optional query tracker: a
/// timeout diagnostic cannot depend on instrumentation having been enabled
/// before the incident.
#[derive(Debug, Default)]
pub struct DatabaseWriteMetrics {
    pub latency_us: Log2Histogram,
}

/// Serializable view of [`DatabaseWriteMetrics`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct DatabaseWriteMetricsSnapshot {
    pub latency_us: HistogramSnapshot,
}

impl DatabaseWriteMetrics {
    #[must_use]
    pub fn snapshot(&self) -> DatabaseWriteMetricsSnapshot {
        DatabaseWriteMetricsSnapshot {
            latency_us: self.latency_us.snapshot(),
        }
    }
}

static DATABASE_WRITE_METRICS: LazyLock<DatabaseWriteMetrics> =
    LazyLock::new(DatabaseWriteMetrics::default);

/// Record one SQL write independently of the opt-in query tracker.
#[inline]
pub fn record_database_write_latency(duration_us: u64) {
    DATABASE_WRITE_METRICS.latency_us.record(duration_us);
}

/// Snapshot the always-on database-write latency distribution.
#[must_use]
pub fn database_write_metrics_snapshot() -> DatabaseWriteMetricsSnapshot {
    DATABASE_WRITE_METRICS.snapshot()
}

/// Live status of the blocking-dispatch handoff. The server owns admission,
/// but every health consumer needs to see this non-pool contention path.
#[derive(Debug, Default)]
pub struct BlockingDispatchMetrics {
    pub inflight: GaugeU64,
    pub zombies: GaugeU64,
    /// Zombies currently past the admission TTL: their threads are still
    /// alive (tracked in `zombies`) but they no longer consume an admission
    /// slot, so a stuck thread cannot 503 an idle server forever.
    pub zombies_expired: GaugeU64,
    /// Cumulative count of zombies that aged past the admission TTL.
    pub zombies_expired_total: Counter,
    pub timeouts_total: Counter,
}

/// Serializable view of [`BlockingDispatchMetrics`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct BlockingDispatchMetricsSnapshot {
    pub inflight: u64,
    pub zombies: u64,
    pub zombies_expired: u64,
    pub zombies_expired_total: u64,
    pub timeouts_total: u64,
}

impl BlockingDispatchMetrics {
    #[must_use]
    pub fn snapshot(&self) -> BlockingDispatchMetricsSnapshot {
        BlockingDispatchMetricsSnapshot {
            inflight: self.inflight.load(),
            zombies: self.zombies.load(),
            zombies_expired: self.zombies_expired.load(),
            zombies_expired_total: self.zombies_expired_total.load(),
            timeouts_total: self.timeouts_total.load(),
        }
    }
}

static BLOCKING_DISPATCH_METRICS: LazyLock<BlockingDispatchMetrics> =
    LazyLock::new(BlockingDispatchMetrics::default);

/// Access process-wide blocking-dispatch contention metrics.
#[must_use]
pub fn blocking_dispatch_metrics() -> &'static BlockingDispatchMetrics {
    &BLOCKING_DISPATCH_METRICS
}

/// The stage which the observed p99 supports as the timeout bottleneck.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TimeoutStage {
    PoolAcquire,
    DatabaseWrite,
    ArchiveWbq,
    ArchiveCommit,
    /// A request-path archive write (a reservation artifact, a direct
    /// fallback) waits for the process-wide archive publication fence.
    ArchiveFence,
    BlockingDispatch,
    NoMonitoredStage,
}

impl TimeoutStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PoolAcquire => "pool_acquire",
            Self::DatabaseWrite => "database_write",
            Self::ArchiveWbq => "archive_wbq",
            Self::ArchiveCommit => "archive_commit",
            Self::ArchiveFence => "archive_publication_fence",
            Self::BlockingDispatch => "blocking_dispatch_unattributed",
            Self::NoMonitoredStage => "no_monitored_stage_exceeded_budget",
        }
    }
}

/// Timeout evidence shared by the HTTP dispatch error and `health_check`.
///
/// `stage_exceeded_budget` is deliberately separate from `stage`: a live
/// blocking dispatch can be reported without inventing a deeper root cause
/// when no measured stage reached the client deadline.
#[derive(Debug, Clone, Serialize)]
pub struct TimeoutDiagnosticsSnapshot {
    pub client_deadline_us: u64,
    pub stage: TimeoutStage,
    pub stage_exceeded_budget: bool,
    /// Width of the trailing window the p99 evidence below is drawn from
    /// (see [`RECENT_WINDOW_SECS`]): these are recent percentiles, not
    /// process-lifetime ones, so a historical stall cannot masquerade as
    /// current health (GH#245).
    pub p99_window_secs: u64,
    pub pool_acquire_p99_us: u64,
    pub database_write_p99_us: u64,
    /// Archive write-behind queue latency. Off the request path since the
    /// ack-fast change: archive lag cannot cause a tool timeout.
    pub archive_wbq_p99_us: u64,
    /// Enqueue-to-durable latency of the archive commit QUEUE
    /// (`storage.commit_queue_latency_us`) — not pure git work, and off the
    /// request path since the ack-fast change.
    pub archive_commit_queue_p99_us: u64,
    /// Pure git commit latency (`storage.git_commit_latency_us`), exposed so
    /// queue latency is never mistaken for git being slow (GH#245).
    pub git_commit_p99_us: u64,
    /// Age of the oldest archive-publication-fence wait still in progress at
    /// the snapshot (zero when no thread waits). Live, not a percentile.
    pub archive_fence_wait_us: u64,
    pub blocking_dispatch: BlockingDispatchMetricsSnapshot,
}

/// A live archive-fence wait at least this old names the fence as the stage
/// of a timeout that no stage's p99 explains (br-9bwnb). The archive fence
/// reports contended waits from the same age.
pub const ARCHIVE_FENCE_WAIT_ATTRIBUTION_US: u64 = 2_000_000;

/// Classify timeout evidence from p99 samples and the live archive-fence wait.
///
/// The slowest stage at or beyond the client deadline wins. If none crossed
/// the deadline, a fence wait of [`ARCHIVE_FENCE_WAIT_ATTRIBUTION_US`] or
/// more names the fence, without claiming it exceeded the budget. Otherwise
/// dispatch contention is surfaced as explicitly unattributed rather than
/// being mislabeled as DB contention.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn timeout_diagnostics_from_samples(
    client_deadline_us: u64,
    pool_acquire_p99_us: u64,
    database_write_p99_us: u64,
    archive_wbq_p99_us: u64,
    archive_commit_queue_p99_us: u64,
    git_commit_p99_us: u64,
    archive_fence_wait_us: u64,
    blocking_dispatch: BlockingDispatchMetricsSnapshot,
) -> TimeoutDiagnosticsSnapshot {
    let mut stage = TimeoutStage::NoMonitoredStage;
    let mut slowest_p99_us = 0;
    if client_deadline_us > 0 {
        for (candidate, p99_us) in [
            (TimeoutStage::PoolAcquire, pool_acquire_p99_us),
            (TimeoutStage::DatabaseWrite, database_write_p99_us),
            (TimeoutStage::ArchiveWbq, archive_wbq_p99_us),
            (TimeoutStage::ArchiveCommit, archive_commit_queue_p99_us),
            (TimeoutStage::ArchiveFence, archive_fence_wait_us),
        ] {
            if p99_us >= client_deadline_us && p99_us > slowest_p99_us {
                stage = candidate;
                slowest_p99_us = p99_us;
            }
        }
    }
    let stage_exceeded_budget = slowest_p99_us > 0;
    if !stage_exceeded_budget {
        if archive_fence_wait_us >= ARCHIVE_FENCE_WAIT_ATTRIBUTION_US {
            stage = TimeoutStage::ArchiveFence;
        } else if blocking_dispatch.inflight > 0 || blocking_dispatch.zombies > 0 {
            stage = TimeoutStage::BlockingDispatch;
        }
    }

    TimeoutDiagnosticsSnapshot {
        client_deadline_us,
        stage,
        stage_exceeded_budget,
        p99_window_secs: RECENT_WINDOW_SECS,
        pool_acquire_p99_us,
        database_write_p99_us,
        archive_wbq_p99_us,
        archive_commit_queue_p99_us,
        git_commit_p99_us,
        archive_fence_wait_us,
        blocking_dispatch,
    }
}

/// File-descriptor pressure for the current process, sampled live from the OS.
///
/// Unlike the pool gauges in [`DbMetricsSnapshot`] (which accumulate over a
/// process's lifetime), these are read on demand — from `/proc/self/limits`
/// and `/proc/self/fd` on Linux — so they stay meaningful even in a fresh,
/// short-lived CLI process. The soft/hard limits reflect the inherited
/// `ulimit -n` of the environment, so they are useful even when this
/// particular process holds few descriptors. On non-Linux platforms the
/// fields are `None` (the readers are best-effort and never fatal).
#[derive(Debug, Clone, Default, Serialize)]
pub struct FdMetricsSnapshot {
    /// Soft `RLIMIT_NOFILE` — the limit that actually bites. `None` if unknown.
    pub soft_limit: Option<u64>,
    /// Hard `RLIMIT_NOFILE` ceiling. `None` if unknown.
    pub hard_limit: Option<u64>,
    /// Approximate count of open file descriptors for this process.
    pub open_fds: Option<u64>,
    /// `open_fds / soft_limit` as a 0..=100 percentage. `None` when either
    /// input is unavailable or the soft limit is zero.
    pub utilization_pct: Option<u64>,
}

/// Read the soft/hard `RLIMIT_NOFILE` for the current process.
///
/// Linux parses `/proc/self/limits`; other platforms (and unreadable files)
/// return `(None, None)`.
#[must_use]
#[cfg(target_os = "linux")]
pub fn read_fd_limits() -> (Option<u64>, Option<u64>) {
    let Ok(limits) = std::fs::read_to_string("/proc/self/limits") else {
        return (None, None);
    };
    for line in limits.lines() {
        if let Some(rest) = line.strip_prefix("Max open files") {
            let mut fields = rest.split_whitespace();
            let soft = fields.next().and_then(|v| v.parse().ok());
            let hard = fields.next().and_then(|v| v.parse().ok());
            return (soft, hard);
        }
    }
    (None, None)
}

/// Read the soft/hard `RLIMIT_NOFILE` for the current process (non-Linux stub).
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn read_fd_limits() -> (Option<u64>, Option<u64>) {
    (None, None)
}

/// Soft `RLIMIT_NOFILE` a server process requests at startup (br-kp1in.17).
///
/// The systemd user-unit default soft limit is 1,024; on 2026-09-23 a v0.3.36
/// server exhausted it within a minute of mixed load and a long-lived daemon
/// exhausted 2,048 within a day. Raising toward the (usually far higher) hard
/// limit is defense in depth, not a fix for a leak.
pub const SERVER_FD_SOFT_LIMIT_TARGET: u64 = 65_536;

/// Soft limit to request: raise toward `target`, never above `hard`, and never
/// lower an already higher soft limit.
#[must_use]
pub const fn desired_fd_soft_limit(soft: u64, hard: u64, target: u64) -> u64 {
    let capped = if target < hard { target } else { hard };
    if soft >= capped { soft } else { capped }
}

/// Raise this process's soft `RLIMIT_NOFILE` toward `target`.
///
/// Returns `(before, after)` soft limits, or `None` when the limit cannot be
/// read or no increase could be applied.
#[cfg(unix)]
#[must_use]
pub fn raise_fd_soft_limit(target: u64) -> Option<(u64, u64)> {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};

    /// macOS rejects soft limits above `OPEN_MAX` even when hard is unlimited.
    const MACOS_OPEN_MAX: u64 = 10_240;

    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).ok()?;
    let desired = desired_fd_soft_limit(soft, hard, target);
    if desired == soft {
        return Some((soft, soft));
    }
    if setrlimit(Resource::RLIMIT_NOFILE, desired, hard).is_ok() {
        return Some((soft, desired));
    }
    let fallback = desired_fd_soft_limit(soft, hard, MACOS_OPEN_MAX);
    if fallback > soft && setrlimit(Resource::RLIMIT_NOFILE, fallback, hard).is_ok() {
        return Some((soft, fallback));
    }
    None
}

/// Raise this process's soft `RLIMIT_NOFILE` (unsupported platform stub).
#[cfg(not(unix))]
#[must_use]
pub const fn raise_fd_soft_limit(_target: u64) -> Option<(u64, u64)> {
    None
}

/// Count open file descriptors for the current process.
///
/// Linux counts `/proc/self/fd` entries; other platforms (and unreadable
/// directories) return `None`.
#[must_use]
#[cfg(target_os = "linux")]
pub fn count_open_fds() -> Option<u64> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .and_then(|entries| u64::try_from(entries.count()).ok())
}

/// Count open file descriptors for the current process (non-Linux stub).
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn count_open_fds() -> Option<u64> {
    None
}

/// Sample live file-descriptor pressure for the current process.
#[must_use]
pub fn fd_metrics_snapshot() -> FdMetricsSnapshot {
    let (soft_limit, hard_limit) = read_fd_limits();
    let open_fds = count_open_fds();
    let utilization_pct = match (open_fds, soft_limit) {
        (Some(open), Some(soft)) if soft > 0 => Some(percentage_clamped(open, soft)),
        _ => None,
    };
    FdMetricsSnapshot {
        soft_limit,
        hard_limit,
        open_fds,
        utilization_pct,
    }
}

/// Length of one descriptor-floor window (br-kp1in.17 leak detector).
pub const DESCRIPTOR_FLOOR_WINDOW: std::time::Duration = std::time::Duration::from_mins(30);
/// Consecutive windows whose floors must all rise before growth is reported.
pub const DESCRIPTOR_FLOOR_WINDOWS: usize = 6;
/// Minimum total rise of the floor across those windows.
pub const DESCRIPTOR_FLOOR_MIN_RISE: u64 = 64;

/// A descriptor floor that rose in every recent window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DescriptorFloorGrowth {
    /// Floors (minimum open descriptors) of the last windows, oldest first.
    pub floors: Vec<u64>,
    /// Elapsed microseconds between the observations of the first and last
    /// minima. Sampling jitter must not inflate the inferred growth rate.
    pub observed_span_us: u64,
    /// Growth of the floor per hour across those observations, rounded down.
    pub per_hour: u64,
}

impl DescriptorFloorGrowth {
    /// Project seconds until the soft descriptor limit at the observed rate.
    ///
    /// This is a linear extrapolation of a rising floor, not a leak diagnosis
    /// or a statistical confidence bound. Unknown/unlimited headroom or invalid
    /// observations yield no estimate. Use the unrounded rate so a slow leak
    /// can still have an estimate when `per_hour` rounds to zero.
    #[must_use]
    pub fn projected_exhaustion_seconds(
        &self,
        open_fds: Option<u64>,
        soft_limit: Option<u64>,
    ) -> Option<u64> {
        let open_fds = open_fds?;
        let soft_limit = soft_limit.filter(|limit| *limit > 0 && *limit != u64::MAX)?;
        let rise = self.floors.last()?.checked_sub(*self.floors.first()?)?;
        if rise == 0
            || self.observed_span_us == 0
            || !self.floors.windows(2).all(|pair| pair[1] > pair[0])
        {
            return None;
        }
        let headroom = u128::from(soft_limit.saturating_sub(open_fds));
        let numerator = headroom * u128::from(self.observed_span_us);
        let denominator = u128::from(rise) * 1_000_000;
        u64::try_from(numerator.div_ceil(denominator)).ok()
    }
}

#[derive(Debug, Clone, Copy)]
struct DescriptorFloorObservation {
    count: u64,
    observed_us: u64,
}

/// Floors of one process's open-descriptor count over consecutive windows.
///
/// The count churns with pooled connections, Git children and HTTP sockets,
/// so single samples say little; a leak raises the floor, the minimum seen in
/// each window. Growth is reported when the last `windows` floors rise
/// strictly and by at least `min_rise` in total. The v0.3.36 leak (~2,000
/// descriptors a day) took a live daemon down before anything flagged it.
#[derive(Debug)]
pub struct DescriptorFloorTracker {
    window_us: u64,
    windows: usize,
    min_rise: u64,
    /// Monotonic window number and the earliest observation of its minimum.
    current: Option<(u64, DescriptorFloorObservation)>,
    last_sample_us: Option<u64>,
    floors: std::collections::VecDeque<DescriptorFloorObservation>,
}

impl DescriptorFloorTracker {
    #[must_use]
    pub fn new(window: std::time::Duration, windows: usize, min_rise: u64) -> Self {
        Self {
            window_us: u64::try_from(window.as_micros()).unwrap_or(u64::MAX).max(1),
            windows: windows.max(2),
            min_rise,
            current: None,
            last_sample_us: None,
            floors: std::collections::VecDeque::new(),
        }
    }

    // A clock rollback or an entirely unsampled window breaks the series.
    const fn follows_last_sample(&self, now_us: u64, last_us: u64) -> bool {
        now_us >= last_us && now_us / self.window_us <= (last_us / self.window_us).saturating_add(1)
    }

    /// Record one sample taken at `now_us` on a monotonic microsecond clock.
    pub fn record(&mut self, now_us: u64, open_fds: u64) {
        let window = now_us / self.window_us;
        let observation = DescriptorFloorObservation {
            count: open_fds,
            observed_us: now_us,
        };
        if self
            .last_sample_us
            .is_some_and(|last| !self.follows_last_sample(now_us, last))
        {
            self.floors.clear();
            self.current = None;
        }
        self.last_sample_us = Some(now_us);
        self.current = match self.current {
            Some((previous, floor)) if window == previous => Some((
                window,
                if open_fds < floor.count {
                    observation
                } else {
                    floor
                },
            )),
            Some((_, floor)) => {
                self.floors.push_back(floor);
                while self.floors.len() > self.windows {
                    self.floors.pop_front();
                }
                Some((window, observation))
            }
            None => Some((window, observation)),
        };
    }

    /// The rising floor series as of the most recent recorded sample.
    #[must_use]
    pub fn growth(&self) -> Option<DescriptorFloorGrowth> {
        if self.floors.len() < self.windows {
            return None;
        }
        let rising = self
            .floors
            .iter()
            .zip(self.floors.iter().skip(1))
            .all(|(earlier, later)| later.count > earlier.count);
        if !rising {
            return None;
        }
        let first = self.floors.front()?;
        let last = self.floors.back()?;
        let rise = last.count.checked_sub(first.count)?;
        // A new low invalidates the warning immediately, without waiting for
        // several more completed windows after descriptors have been released.
        if rise < self.min_rise || self.current?.1.count <= last.count {
            return None;
        }
        let span_us = last.observed_us.checked_sub(first.observed_us)?;
        if span_us == 0 {
            return None;
        }
        let per_hour = u64::try_from(u128::from(rise) * 3_600_000_000 / u128::from(span_us))
            .unwrap_or(u64::MAX);
        Some(DescriptorFloorGrowth {
            floors: self.floors.iter().map(|floor| floor.count).collect(),
            observed_span_us: span_us,
            per_hour,
        })
    }

    /// The rising floor series at `now_us`, on the same clock as the samples.
    ///
    /// Once an entire sampling window elapses without observations, the
    /// earlier windows no longer provide evidence of current growth.
    #[must_use]
    pub fn growth_at(&self, now_us: u64) -> Option<DescriptorFloorGrowth> {
        let last_us = self.last_sample_us?;
        if !self.follows_last_sample(now_us, last_us) {
            return None;
        }
        self.growth()
    }
}

static DESCRIPTOR_FLOORS: LazyLock<Mutex<DescriptorFloorTracker>> = LazyLock::new(|| {
    Mutex::new(DescriptorFloorTracker::new(
        DESCRIPTOR_FLOOR_WINDOW,
        DESCRIPTOR_FLOOR_WINDOWS,
        DESCRIPTOR_FLOOR_MIN_RISE,
    ))
});

fn descriptor_clock_us() -> u64 {
    static ORIGIN: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    u64::try_from(ORIGIN.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Feed this process's open-descriptor count to the leak detector.
pub fn record_descriptor_sample(open_fds: u64) {
    DESCRIPTOR_FLOORS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .record(descriptor_clock_us(), open_fds);
}

/// This process's rising descriptor floor, if supported by recent samples.
#[must_use]
pub fn descriptor_floor_growth() -> Option<DescriptorFloorGrowth> {
    DESCRIPTOR_FLOORS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .growth_at(descriptor_clock_us())
}

#[inline]
pub(crate) fn percentage_clamped(value: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }

    let pct = (u128::from(value) * 100).saturating_div(u128::from(total));
    u64::try_from(pct.min(100)).unwrap_or(100)
}

#[derive(Debug)]
pub struct StorageMetrics {
    pub wbq_enqueued_total: Counter,
    pub wbq_drained_total: Counter,
    pub wbq_errors_total: Counter,
    pub wbq_fallbacks_total: Counter,
    pub wbq_depth: GaugeU64,
    pub wbq_capacity: GaugeU64,
    pub wbq_peak_depth: GaugeU64,
    pub wbq_over_80_since_us: GaugeU64,
    pub wbq_queue_latency_us: Log2Histogram,
    /// Microsecond timestamp of the most recent WBQ op that failed after
    /// every retry was exhausted (i.e. the row enqueued via the API never
    /// reached storage). Zero means "never". This is sticky — a later
    /// successful drain does NOT clear it, because exhausted-retry means
    /// a row was already lost and operator attention is required before
    /// new writes should be accepted. Cleared by `am doctor` repair paths
    /// only, after the operator confirms recovery. See #122.
    pub wbq_last_unrecoverable_error_us: GaugeU64,
    /// Monotonically-increasing count of WBQ ops that exhausted their
    /// retry budget. Distinct from `wbq_errors_total`, which counts every
    /// individual op failure (including transient ones that succeed on
    /// retry). See #122.
    pub wbq_unrecoverable_errors_total: Counter,
    /// Ops salvaged from a dead drain thread's channel and re-enqueued into
    /// the fresh channel at WBQ respawn (br-b9x63).
    pub wbq_respawn_salvaged_total: Counter,
    /// Ops known lost across a WBQ respawn: they were counted in the queue
    /// depth before the drain thread died but could not be salvaged into the
    /// fresh channel (br-b9x63).
    pub wbq_respawn_lost_total: Counter,

    /// Archive ops executed synchronously on the caller thread — the direct
    /// reservation path (`write_op_sync_direct`) plus the WBQ-unavailable
    /// fallback (`write_op_sync`). These never enter the queue, so they are
    /// invisible to the `wbq_*` depth/queue-latency series (br-spy9z).
    pub archive_direct_writes_total: Counter,
    /// Direct/synchronous archive ops that failed after exhausting retries.
    pub archive_direct_write_errors_total: Counter,
    /// Caller-thread execution latency of direct/synchronous archive ops.
    pub archive_direct_write_latency_us: Log2Histogram,
    /// Direct archive ops skipped because disk pressure was critical
    /// (reconcile-on-read heals the artifact once pressure clears).
    pub archive_direct_skips_disk_critical_total: Counter,

    pub commit_enqueued_total: Counter,
    pub commit_drained_total: Counter,
    pub commit_errors_total: Counter,
    /// Requests this process parked after durably recording their unresolved
    /// Git publication. Each contributes once, separately from successful drains.
    pub commit_retired_requests_total: Counter,
    pub commit_sync_fallbacks_total: Counter,
    pub commit_pending_requests: GaugeU64,
    pub commit_soft_cap: GaugeU64,
    pub commit_peak_pending_requests: GaugeU64,
    pub commit_over_80_since_us: GaugeU64,
    pub commit_queue_latency_us: Log2Histogram,
    /// The part of each commit queue wait beyond the rest the coalescer takes
    /// on purpose to batch requests (one second by default). The rest is not
    /// pressure; what comes on top of it is.
    pub commit_queue_overdue_us: Log2Histogram,

    /// Count of DB rows missing corresponding archive files (set at startup).
    pub needs_reindex_total: Counter,

    // -- Git/archive IO metrics --
    /// Time spent waiting to acquire the project advisory lock (`.archive.lock`).
    pub archive_lock_wait_us: Log2Histogram,
    /// Start (µs since the epoch) of the oldest contended wait for the archive
    /// publication fence still in progress; zero when no thread waits. A
    /// request that timed out behind the fence has not finished the wait a
    /// histogram would record, so timeout diagnostics read this age
    /// (br-9bwnb).
    pub archive_fence_wait_since_us: GaugeU64,
    /// Time spent waiting for the commit/index lock in `commit_paths_with_retry`.
    pub commit_lock_wait_us: Log2Histogram,
    /// Time spent performing `commit_paths` (git index update + commit).
    pub git_commit_latency_us: Log2Histogram,
    /// Number of git index.lock retries across all `commit_paths_with_retry` calls.
    pub git_index_lock_retries_total: Counter,
    /// Number of git index.lock exhaustion failures (all retries failed).
    pub git_index_lock_failures_total: Counter,
    /// Total `commit_paths_with_retry` invocations.
    pub commit_attempts_total: Counter,
    /// Total `commit_paths_with_retry` failures (any error, not just index.lock).
    pub commit_failures_total: Counter,
    /// Number of `rel_paths` in the most recent commit call.
    pub commit_batch_size_last: GaugeU64,
    /// Successful lock-free (plumbing-based) commits that bypassed index.lock.
    pub lockfree_commits_total: Counter,
    /// Lock-free commit attempts that failed and fell back to index-based commit.
    pub lockfree_commit_fallbacks_total: Counter,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StorageMetricsSnapshot {
    pub wbq_enqueued_total: u64,
    pub wbq_drained_total: u64,
    pub wbq_errors_total: u64,
    pub wbq_fallbacks_total: u64,
    pub wbq_depth: u64,
    pub wbq_capacity: u64,
    pub wbq_peak_depth: u64,
    pub wbq_over_80_since_us: u64,
    pub wbq_queue_latency_us: HistogramSnapshot,
    /// Trailing-window WBQ queue-wait view. Backpressure classification reads
    /// this instead of the lifetime histogram so a historical stall cannot
    /// resurrect a red `health_level` once traffic is healthy again (GH#272).
    pub wbq_queue_latency_recent_us: RecentHistogramSnapshot,
    pub wbq_last_unrecoverable_error_us: u64,
    pub wbq_unrecoverable_errors_total: u64,
    pub wbq_respawn_salvaged_total: u64,
    pub wbq_respawn_lost_total: u64,

    pub archive_direct_writes_total: u64,
    pub archive_direct_write_errors_total: u64,
    pub archive_direct_write_latency_us: HistogramSnapshot,
    pub archive_direct_skips_disk_critical_total: u64,

    pub commit_enqueued_total: u64,
    pub commit_drained_total: u64,
    pub commit_errors_total: u64,
    pub commit_retired_requests_total: u64,
    pub commit_sync_fallbacks_total: u64,
    pub commit_pending_requests: u64,
    pub commit_soft_cap: u64,
    pub commit_peak_pending_requests: u64,
    pub commit_over_80_since_us: u64,
    pub commit_queue_latency_us: HistogramSnapshot,
    /// Trailing-window commit queue-wait view (see
    /// `wbq_queue_latency_recent_us`; GH#272).
    pub commit_queue_latency_recent_us: RecentHistogramSnapshot,
    /// Trailing-window view of the commit queue wait beyond the coalescer's
    /// batching rest.
    pub commit_queue_overdue_recent_us: RecentHistogramSnapshot,

    pub needs_reindex_total: u64,

    pub archive_lock_wait_us: HistogramSnapshot,
    pub commit_lock_wait_us: HistogramSnapshot,
    pub git_commit_latency_us: HistogramSnapshot,
    pub git_index_lock_retries_total: u64,
    pub git_index_lock_failures_total: u64,
    pub commit_attempts_total: u64,
    pub commit_failures_total: u64,
    pub commit_batch_size_last: u64,
    pub lockfree_commits_total: u64,
    pub lockfree_commit_fallbacks_total: u64,
}

#[derive(Debug)]
pub struct SystemMetrics {
    pub disk_storage_free_bytes: GaugeU64,
    pub disk_db_free_bytes: GaugeU64,
    pub disk_effective_free_bytes: GaugeU64,
    pub disk_pressure_level: GaugeU64,
    pub disk_last_sample_us: GaugeU64,
    pub disk_sample_errors_total: Counter,

    // Memory pressure (RSS-based)
    pub memory_rss_bytes: GaugeU64,
    pub memory_pressure_level: GaugeU64,
    pub memory_last_sample_us: GaugeU64,
    pub memory_sample_errors_total: Counter,

    // Disk I/O bytes (from /proc/self/io on Linux)
    // See: https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/17
    pub disk_io_write_bytes: GaugeU64,
    pub disk_io_read_bytes: GaugeU64,

    // TUI spin watchdog (startup protection)
    pub tui_spin_watchdog_trips_total: Counter,
    pub tui_spin_watchdog_last_cpu_pct_x100: GaugeU64,
    pub tui_spin_watchdog_last_trip_us: GaugeU64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SystemMetricsSnapshot {
    pub disk_storage_free_bytes: u64,
    pub disk_db_free_bytes: u64,
    pub disk_effective_free_bytes: u64,
    pub disk_pressure_level: u64,
    pub disk_last_sample_us: u64,
    pub disk_sample_errors_total: u64,

    pub memory_rss_bytes: u64,
    pub memory_pressure_level: u64,
    pub memory_last_sample_us: u64,
    pub memory_sample_errors_total: u64,

    /// Cumulative bytes written by this process (from `/proc/self/io`).
    /// Always 0 on non-Linux platforms.
    pub disk_io_write_bytes: u64,
    /// Cumulative bytes read by this process (from `/proc/self/io`).
    /// Always 0 on non-Linux platforms.
    pub disk_io_read_bytes: u64,

    pub tui_spin_watchdog_trips_total: u64,
    pub tui_spin_watchdog_last_cpu_pct_x100: u64,
    pub tui_spin_watchdog_last_trip_us: u64,
}

impl Default for SystemMetrics {
    fn default() -> Self {
        Self {
            disk_storage_free_bytes: GaugeU64::new(),
            disk_db_free_bytes: GaugeU64::new(),
            disk_effective_free_bytes: GaugeU64::new(),
            disk_pressure_level: GaugeU64::new(),
            disk_last_sample_us: GaugeU64::new(),
            disk_sample_errors_total: Counter::new(),

            memory_rss_bytes: GaugeU64::new(),
            memory_pressure_level: GaugeU64::new(),
            memory_last_sample_us: GaugeU64::new(),
            memory_sample_errors_total: Counter::new(),

            disk_io_write_bytes: GaugeU64::new(),
            disk_io_read_bytes: GaugeU64::new(),

            tui_spin_watchdog_trips_total: Counter::new(),
            tui_spin_watchdog_last_cpu_pct_x100: GaugeU64::new(),
            tui_spin_watchdog_last_trip_us: GaugeU64::new(),
        }
    }
}

impl SystemMetrics {
    #[must_use]
    pub fn snapshot(&self) -> SystemMetricsSnapshot {
        SystemMetricsSnapshot {
            disk_storage_free_bytes: self.disk_storage_free_bytes.load(),
            disk_db_free_bytes: self.disk_db_free_bytes.load(),
            disk_effective_free_bytes: self.disk_effective_free_bytes.load(),
            disk_pressure_level: self.disk_pressure_level.load(),
            disk_last_sample_us: self.disk_last_sample_us.load(),
            disk_sample_errors_total: self.disk_sample_errors_total.load(),

            memory_rss_bytes: self.memory_rss_bytes.load(),
            memory_pressure_level: self.memory_pressure_level.load(),
            memory_last_sample_us: self.memory_last_sample_us.load(),
            memory_sample_errors_total: self.memory_sample_errors_total.load(),

            disk_io_write_bytes: self.disk_io_write_bytes.load(),
            disk_io_read_bytes: self.disk_io_read_bytes.load(),

            tui_spin_watchdog_trips_total: self.tui_spin_watchdog_trips_total.load(),
            tui_spin_watchdog_last_cpu_pct_x100: self.tui_spin_watchdog_last_cpu_pct_x100.load(),
            tui_spin_watchdog_last_trip_us: self.tui_spin_watchdog_last_trip_us.load(),
        }
    }
}

// ---------------------------------------------------------------------------
// Corruption-class metrics (br-bvq1x.1.5 / A5)
// ---------------------------------------------------------------------------

/// Where a corruption/integrity signal was detected.
///
/// These are the probe sources that can surface a corruption-class condition.
/// Counters are keyed by source so operators can tell a quick-check trip from
/// an open-failure or a WAL/SHM mismatch instead of seeing one opaque total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorruptionDetectionSource {
    /// `PRAGMA quick_check` reported a problem.
    QuickCheck,
    /// `PRAGMA integrity_check` (incremental or full) reported a problem.
    IntegrityCheck,
    /// Schema smoke probe (required tables/columns) failed.
    SchemaSmoke,
    /// A connection/open attempt failed in a way that looks like damage.
    OpenFailure,
    /// WAL/SHM sidecar state was inconsistent with the main DB.
    WalShmMismatch,
    /// `PRAGMA foreign_key_check` reported orphaned/inconsistent rows.
    FkCheck,
    /// FTS / search-index integrity check failed.
    FtsCheck,
}

impl CorruptionDetectionSource {
    /// Stable machine string for JSON/metric keys.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuickCheck => "quick_check",
            Self::IntegrityCheck => "integrity_check",
            Self::SchemaSmoke => "schema_smoke",
            Self::OpenFailure => "open_failure",
            Self::WalShmMismatch => "wal_shm_mismatch",
            Self::FkCheck => "fk_check",
            Self::FtsCheck => "fts_check",
        }
    }
}

/// Corruption/integrity detection and classification counters.
///
/// All counters are process-global atomics, so they accumulate over the life
/// of one process (most usefully the long-running server). Detection-source
/// counters answer "where did we trip?"; per-class counters mirror the A1
/// `DbErrorClass` taxonomy and answer "how do classified failures break
/// down?"; the `last_*_us` gauges answer "when did this last happen?" (0 means
/// never). These feed operator/agent trend visibility and the K3 circuit
/// breaker instead of one-shot scary strings.
#[derive(Debug, Default)]
pub struct CorruptionMetrics {
    // -- Detection-source counters --
    pub quick_check_failures_total: Counter,
    pub integrity_check_failures_total: Counter,
    pub schema_smoke_failures_total: Counter,
    pub open_failures_total: Counter,
    pub wal_shm_mismatch_total: Counter,
    pub fk_check_failures_total: Counter,
    pub fts_check_failures_total: Counter,

    // -- Per-typed-class (A1 `DbErrorClass`) counters --
    pub class_main_db_btree_corruption_total: Counter,
    pub class_wal_sidecar_corruption_total: Counter,
    pub class_schema_drift_or_missing_tables_total: Counter,
    pub class_engine_probe_limitation_total: Counter,
    pub class_foreign_key_inconsistency_total: Counter,
    pub class_fts_index_corruption_total: Counter,
    pub class_connection_or_config_error_total: Counter,
    pub class_busy_retryable_total: Counter,
    pub class_fd_exhaustion_total: Counter,
    pub class_pool_exhaustion_total: Counter,
    pub class_live_owner_no_activity_lock_total: Counter,
    pub class_host_pressure_total: Counter,
    /// Classified error whose class string did not match any known A1 class
    /// (guards against silent drift if the taxonomy grows).
    pub class_unknown_total: Counter,

    // -- Last-corruption timestamps (micros since epoch; 0 = never) --
    /// Last time any detection source tripped.
    pub last_detection_us: GaugeU64,
    /// Last time any error was classified through `record_class`.
    pub last_classified_us: GaugeU64,
    /// Last time a class that blocks edits / indicates real corruption fired
    /// (main-db / WAL-sidecar / schema-drift / FK / FTS corruption classes).
    pub last_corruption_class_us: GaugeU64,
}

/// Serializable snapshot of [`CorruptionMetrics`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct CorruptionMetricsSnapshot {
    pub quick_check_failures_total: u64,
    pub integrity_check_failures_total: u64,
    pub schema_smoke_failures_total: u64,
    pub open_failures_total: u64,
    pub wal_shm_mismatch_total: u64,
    pub fk_check_failures_total: u64,
    pub fts_check_failures_total: u64,

    pub class_main_db_btree_corruption_total: u64,
    pub class_wal_sidecar_corruption_total: u64,
    pub class_schema_drift_or_missing_tables_total: u64,
    pub class_engine_probe_limitation_total: u64,
    pub class_foreign_key_inconsistency_total: u64,
    pub class_fts_index_corruption_total: u64,
    pub class_connection_or_config_error_total: u64,
    pub class_busy_retryable_total: u64,
    pub class_fd_exhaustion_total: u64,
    pub class_pool_exhaustion_total: u64,
    pub class_live_owner_no_activity_lock_total: u64,
    pub class_host_pressure_total: u64,
    pub class_unknown_total: u64,

    pub last_detection_us: u64,
    pub last_classified_us: u64,
    pub last_corruption_class_us: u64,

    /// Convenience rollup: sum of all detection-source counters.
    pub detections_total: u64,
    /// Convenience rollup: sum of the classes that indicate real corruption
    /// (main-db / WAL-sidecar / schema-drift / FK / FTS) — i.e. edit-blocking
    /// damage, excluding transient busy/pool/FD/host-pressure classes.
    pub corruption_class_total: u64,
}

impl CorruptionMetrics {
    /// Record a corruption/integrity detection from a specific source.
    pub fn record_detection(&self, source: CorruptionDetectionSource) {
        self.record_detection_at(source, now_us_for_metrics());
    }

    /// [`Self::record_detection`] with an explicit timestamp (for tests).
    pub fn record_detection_at(&self, source: CorruptionDetectionSource, now_us: u64) {
        let counter = match source {
            CorruptionDetectionSource::QuickCheck => &self.quick_check_failures_total,
            CorruptionDetectionSource::IntegrityCheck => &self.integrity_check_failures_total,
            CorruptionDetectionSource::SchemaSmoke => &self.schema_smoke_failures_total,
            CorruptionDetectionSource::OpenFailure => &self.open_failures_total,
            CorruptionDetectionSource::WalShmMismatch => &self.wal_shm_mismatch_total,
            CorruptionDetectionSource::FkCheck => &self.fk_check_failures_total,
            CorruptionDetectionSource::FtsCheck => &self.fts_check_failures_total,
        };
        counter.inc();
        self.last_detection_us.set(now_us);
    }

    /// Record a classified error by its A1 `DbErrorClass::as_str()` value.
    ///
    /// Accepts the stable class string so the zero-dependency `core` crate
    /// does not need to depend on the `db` crate that owns the enum.
    pub fn record_class(&self, class: &str) {
        self.record_class_at(class, now_us_for_metrics());
    }

    /// [`Self::record_class`] with an explicit timestamp (for tests).
    pub fn record_class_at(&self, class: &str, now_us: u64) {
        let (counter, is_corruption) = match class {
            "main_db_btree_corruption" => (&self.class_main_db_btree_corruption_total, true),
            "wal_sidecar_corruption" => (&self.class_wal_sidecar_corruption_total, true),
            "schema_drift_or_missing_tables" => {
                (&self.class_schema_drift_or_missing_tables_total, true)
            }
            "engine_probe_limitation" => (&self.class_engine_probe_limitation_total, false),
            "foreign_key_inconsistency" => (&self.class_foreign_key_inconsistency_total, true),
            "fts_index_corruption" => (&self.class_fts_index_corruption_total, true),
            "connection_or_config_error" => (&self.class_connection_or_config_error_total, false),
            "busy_retryable" => (&self.class_busy_retryable_total, false),
            "fd_exhaustion" => (&self.class_fd_exhaustion_total, false),
            "pool_exhaustion" => (&self.class_pool_exhaustion_total, false),
            "live_owner_no_activity_lock" => (&self.class_live_owner_no_activity_lock_total, false),
            "host_pressure" => (&self.class_host_pressure_total, false),
            _ => (&self.class_unknown_total, false),
        };
        counter.inc();
        self.last_classified_us.set(now_us);
        if is_corruption {
            self.last_corruption_class_us.set(now_us);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> CorruptionMetricsSnapshot {
        let detections_total = self.quick_check_failures_total.load()
            + self.integrity_check_failures_total.load()
            + self.schema_smoke_failures_total.load()
            + self.open_failures_total.load()
            + self.wal_shm_mismatch_total.load()
            + self.fk_check_failures_total.load()
            + self.fts_check_failures_total.load();
        let corruption_class_total = self.class_main_db_btree_corruption_total.load()
            + self.class_wal_sidecar_corruption_total.load()
            + self.class_schema_drift_or_missing_tables_total.load()
            + self.class_foreign_key_inconsistency_total.load()
            + self.class_fts_index_corruption_total.load();
        CorruptionMetricsSnapshot {
            quick_check_failures_total: self.quick_check_failures_total.load(),
            integrity_check_failures_total: self.integrity_check_failures_total.load(),
            schema_smoke_failures_total: self.schema_smoke_failures_total.load(),
            open_failures_total: self.open_failures_total.load(),
            wal_shm_mismatch_total: self.wal_shm_mismatch_total.load(),
            fk_check_failures_total: self.fk_check_failures_total.load(),
            fts_check_failures_total: self.fts_check_failures_total.load(),

            class_main_db_btree_corruption_total: self.class_main_db_btree_corruption_total.load(),
            class_wal_sidecar_corruption_total: self.class_wal_sidecar_corruption_total.load(),
            class_schema_drift_or_missing_tables_total: self
                .class_schema_drift_or_missing_tables_total
                .load(),
            class_engine_probe_limitation_total: self.class_engine_probe_limitation_total.load(),
            class_foreign_key_inconsistency_total: self
                .class_foreign_key_inconsistency_total
                .load(),
            class_fts_index_corruption_total: self.class_fts_index_corruption_total.load(),
            class_connection_or_config_error_total: self
                .class_connection_or_config_error_total
                .load(),
            class_busy_retryable_total: self.class_busy_retryable_total.load(),
            class_fd_exhaustion_total: self.class_fd_exhaustion_total.load(),
            class_pool_exhaustion_total: self.class_pool_exhaustion_total.load(),
            class_live_owner_no_activity_lock_total: self
                .class_live_owner_no_activity_lock_total
                .load(),
            class_host_pressure_total: self.class_host_pressure_total.load(),
            class_unknown_total: self.class_unknown_total.load(),

            last_detection_us: self.last_detection_us.load(),
            last_classified_us: self.last_classified_us.load(),
            last_corruption_class_us: self.last_corruption_class_us.load(),

            detections_total,
            corruption_class_total,
        }
    }
}

/// Current wall-clock micros for metric timestamps, saturating to `u64`.
fn now_us_for_metrics() -> u64 {
    u64::try_from(crate::timestamps::now_micros()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Search V3 Metrics
// ---------------------------------------------------------------------------

/// Search V3 telemetry and operational metrics.
///
/// Tracks query volumes, latencies, engine selection, shadow comparison results,
/// and fallback behavior for safe rollout validation.
#[derive(Debug)]
pub struct SearchMetrics {
    // -- Query volume counters --
    /// Total search queries executed (all engines).
    pub queries_total: Counter,
    /// Queries routed to V3 (Tantivy lexical or hybrid).
    pub queries_v3_total: Counter,
    /// Queries routed to legacy `SQLite` FTS5.
    pub queries_legacy_total: Counter,
    /// Shadow mode comparisons executed (both engines run).
    pub shadow_comparisons_total: Counter,
    /// Queries that encountered errors (any engine).
    pub queries_errors_total: Counter,

    // -- Latency histograms --
    /// All query latencies (microseconds).
    pub query_latency_us: Log2Histogram,
    /// V3-specific query latencies (microseconds).
    pub v3_latency_us: Log2Histogram,
    /// Legacy FTS query latencies (microseconds).
    pub legacy_latency_us: Log2Histogram,

    // -- Shadow mode metrics --
    /// Shadow comparisons where results were equivalent (≥80% overlap).
    pub shadow_equivalent_total: Counter,
    /// Shadow comparisons where V3 had errors.
    pub shadow_v3_errors_total: Counter,
    /// Shadow comparisons with significant result divergence.
    pub shadow_divergent_total: Counter,
    /// Cumulative latency delta (V3 - legacy) in shadow mode (for averaging).
    /// Stored with +1M offset to handle negative deltas in atomic u64.
    shadow_latency_delta_sum_us: AtomicU64,
    /// Count for shadow latency delta averaging.
    shadow_latency_delta_count: AtomicU64,

    // -- Fallback and degradation --
    /// V3 errors that triggered fallback to legacy FTS.
    pub fallback_to_legacy_total: Counter,
    /// Semantic tier disabled via kill switch during query.
    pub semantic_killswitch_hits: Counter,
    /// Rerank tier disabled via kill switch during query.
    pub rerank_killswitch_hits: Counter,

    // -- Index health gauges --
    /// Estimated Tantivy index size in bytes (updated periodically).
    pub tantivy_index_size_bytes: GaugeU64,
    /// Documents in Tantivy index (updated periodically).
    pub tantivy_doc_count: GaugeU64,
    /// Last index update timestamp (micros since epoch).
    pub tantivy_last_update_us: GaugeU64,
}

/// Point-in-time snapshot of search metrics.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchMetricsSnapshot {
    // Query volumes
    pub queries_total: u64,
    pub queries_v3_total: u64,
    pub queries_legacy_total: u64,
    pub shadow_comparisons_total: u64,
    pub queries_errors_total: u64,

    // Latencies
    pub query_latency_us: HistogramSnapshot,
    pub v3_latency_us: HistogramSnapshot,
    pub legacy_latency_us: HistogramSnapshot,

    // Shadow mode
    pub shadow_equivalent_total: u64,
    pub shadow_equivalent_pct: f64,
    pub shadow_v3_errors_total: u64,
    pub shadow_divergent_total: u64,
    pub shadow_avg_latency_delta_us: i64,

    // Fallback/degradation
    pub fallback_to_legacy_total: u64,
    pub semantic_killswitch_hits: u64,
    pub rerank_killswitch_hits: u64,

    // Index health
    pub tantivy_index_size_bytes: u64,
    pub tantivy_doc_count: u64,
    pub tantivy_last_update_us: u64,
}

// ---------------------------------------------------------------------------
// ATC observability metrics
// ---------------------------------------------------------------------------

/// Maximum labels retained by each in-memory heavy-hitter counter sketch.
///
/// The exact ATC experience rows remain in the persistence layer for forensic
/// reads. This metrics surface is an operator rollup, so high-cardinality label
/// sets are intentionally capped here.
pub const LABELED_COUNTER_SKETCH_CAPACITY: usize = 64;

const LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT: usize = 16;
const BITS_PER_WORD: usize = 64;
const DISTINCT_LABEL_SKETCH_BITS: usize = 1024;
const DISTINCT_LABEL_SKETCH_WORDS: usize = DISTINCT_LABEL_SKETCH_BITS / BITS_PER_WORD;

#[derive(Debug, Clone, Default, Serialize)]
pub struct LabeledCounterSketchEntry {
    pub label: String,
    pub estimate: u64,
    pub error: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LabeledCounterSketchSnapshot {
    pub total: u64,
    pub capacity: usize,
    pub tracked_labels: usize,
    pub distinct_labels_estimate: u64,
    pub distinct_labels_saturated: bool,
    pub not_tracked_labels_estimate: u64,
    pub additive_error_bound: u64,
    pub entries: Vec<LabeledCounterSketchEntry>,
}

#[derive(Debug, Clone, Default)]
struct LabeledCounterSketchBucket {
    estimate: u64,
    error: u64,
}

#[derive(Debug, Clone)]
struct DistinctLabelSketch {
    bits: [u64; DISTINCT_LABEL_SKETCH_WORDS],
}

impl Default for DistinctLabelSketch {
    fn default() -> Self {
        Self {
            bits: [0; DISTINCT_LABEL_SKETCH_WORDS],
        }
    }
}

impl DistinctLabelSketch {
    fn observe(&mut self, label: &str) {
        let bit_count = u64::try_from(DISTINCT_LABEL_SKETCH_BITS).unwrap_or(u64::MAX);
        let bit = usize::try_from(fnv1a64(label.as_bytes()) % bit_count).unwrap_or_default();
        let word = bit / BITS_PER_WORD;
        let offset = bit % BITS_PER_WORD;
        self.bits[word] |= 1u64 << offset;
    }

    fn occupied_bits(&self) -> u32 {
        self.bits.iter().map(|word| word.count_ones()).sum()
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    fn estimate(&self) -> (u64, bool) {
        let occupied = self.occupied_bits();
        let zeros = DISTINCT_LABEL_SKETCH_BITS.saturating_sub(occupied as usize);
        if zeros == 0 {
            return (DISTINCT_LABEL_SKETCH_BITS as u64, true);
        }

        let m = DISTINCT_LABEL_SKETCH_BITS as f64;
        let zero_ratio = zeros as f64 / m;
        let estimate = (-m * zero_ratio.ln()).round();
        (estimate.max(0.0) as u64, false)
    }
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

#[derive(Debug)]
struct LabeledCounterSketch {
    capacity: usize,
    total: u64,
    entries: BTreeMap<String, LabeledCounterSketchBucket>,
    distinct: DistinctLabelSketch,
}

impl Default for LabeledCounterSketch {
    fn default() -> Self {
        Self::with_capacity(LABELED_COUNTER_SKETCH_CAPACITY)
    }
}

impl LabeledCounterSketch {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            total: 0,
            entries: BTreeMap::new(),
            distinct: DistinctLabelSketch::default(),
        }
    }

    fn add(&mut self, label: String, delta: u64) {
        self.distinct.observe(&label);
        self.total = self.total.saturating_add(delta);

        if let Some(entry) = self.entries.get_mut(&label) {
            entry.estimate = entry.estimate.saturating_add(delta);
            return;
        }

        if self.entries.len() < self.capacity {
            self.entries.insert(
                label,
                LabeledCounterSketchBucket {
                    estimate: delta,
                    error: 0,
                },
            );
            return;
        }

        if self.capacity == 0 || delta == 0 {
            return;
        }

        let Some((victim_label, victim)) = self
            .entries
            .iter()
            .min_by(|(left_label, left), (right_label, right)| {
                left.estimate
                    .cmp(&right.estimate)
                    .then_with(|| left_label.cmp(right_label))
            })
            .map(|(entry_label, entry)| (entry_label.clone(), entry.clone()))
        else {
            return;
        };

        self.entries.remove(&victim_label);
        self.entries.insert(
            label,
            LabeledCounterSketchBucket {
                estimate: victim.estimate.saturating_add(delta),
                error: victim.estimate,
            },
        );
    }

    fn snapshot(&self) -> BTreeMap<String, u64> {
        self.entries
            .iter()
            .map(|(label, entry)| (label.clone(), entry.estimate))
            .collect()
    }

    fn summary(&self, limit: usize) -> LabeledCounterSketchSnapshot {
        let mut entries: Vec<_> = self
            .entries
            .iter()
            .map(|(label, entry)| LabeledCounterSketchEntry {
                label: label.clone(),
                estimate: entry.estimate,
                error: entry.error,
            })
            .collect();
        entries.sort_by(|left, right| {
            right
                .estimate
                .cmp(&left.estimate)
                .then_with(|| left.label.cmp(&right.label))
        });
        entries.truncate(limit);

        let (distinct_labels_estimate, distinct_labels_saturated) = self.distinct.estimate();
        let tracked_labels = self.entries.len();
        let tracked_labels_u64 = u64::try_from(tracked_labels).unwrap_or(u64::MAX);
        let capacity_u64 = u64::try_from(self.capacity).unwrap_or(u64::MAX).max(1);

        LabeledCounterSketchSnapshot {
            total: self.total,
            capacity: self.capacity,
            tracked_labels,
            distinct_labels_estimate,
            distinct_labels_saturated,
            not_tracked_labels_estimate: distinct_labels_estimate
                .saturating_sub(tracked_labels_u64),
            additive_error_bound: self.total.div_ceil(capacity_u64),
            entries,
        }
    }
}

#[derive(Debug)]
pub struct LabeledCounterMap {
    inner: Mutex<LabeledCounterSketch>,
}

impl Default for LabeledCounterMap {
    fn default() -> Self {
        Self {
            inner: Mutex::new(LabeledCounterSketch::default()),
        }
    }
}

impl LabeledCounterMap {
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(LabeledCounterSketch::with_capacity(capacity)),
        }
    }

    pub fn add(&self, label: impl Into<String>, delta: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add(label.into(), delta);
    }

    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    #[must_use]
    pub fn summary(&self, limit: usize) -> LabeledCounterSketchSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .summary(limit)
    }
}

#[derive(Debug, Default)]
pub struct LabeledGaugeMap {
    inner: Mutex<BTreeMap<String, u64>>,
}

impl LabeledGaugeMap {
    pub fn add(&self, label: impl Into<String>, delta: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(label.into())
            .and_modify(|v| *v = v.saturating_add(delta))
            .or_insert(delta);
    }

    pub fn sub(&self, label: impl Into<String>, delta: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = label.into();
        let remove = guard.get_mut(&key).is_some_and(|entry| {
            *entry = entry.saturating_sub(delta);
            *entry == 0
        });
        if remove {
            guard.remove(&key);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Default)]
pub struct LabeledHistogramMap {
    inner: Mutex<BTreeMap<String, Log2Histogram>>,
}

impl LabeledHistogramMap {
    pub fn record(&self, label: impl Into<String>, value: u64) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(label.into())
            .or_default()
            .record(value);
    }

    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, HistogramSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(label, histogram)| (label.clone(), histogram.snapshot()))
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct AtcMetrics {
    pub experiences_written_total: Counter,
    pub experiences_written_by_kind: LabeledCounterMap,
    pub experiences_resolved_total: Counter,
    pub experiences_resolved_by_outcome: LabeledCounterMap,
    pub experiences_open_by_stratum: LabeledGaugeMap,
    pub sweep_duration_micros: LabeledHistogramMap,
    pub sweep_rows_resolved_total: LabeledCounterMap,
    pub rollup_refresh_latency_micros: Log2Histogram,
    pub retention_rows_deleted_total: Counter,
    pub kill_switch_enabled_gauge: GaugeU64,
    pub decision_latency_micros: LabeledHistogramMap,
    pub safe_mode_transitions_total: LabeledCounterMap,
    pub shadow_events_total: LabeledCounterMap,
    pub derivation_errors_total: LabeledCounterMap,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AtcMetricsSnapshot {
    pub experiences_written_total: u64,
    pub experiences_written_by_kind: BTreeMap<String, u64>,
    pub experiences_written_by_kind_sketch: LabeledCounterSketchSnapshot,
    pub experiences_resolved_total: u64,
    pub experiences_resolved_by_outcome: BTreeMap<String, u64>,
    pub experiences_resolved_by_outcome_sketch: LabeledCounterSketchSnapshot,
    pub experiences_open_by_stratum: BTreeMap<String, u64>,
    pub sweep_duration_micros: BTreeMap<String, HistogramSnapshot>,
    pub sweep_rows_resolved_total: BTreeMap<String, u64>,
    pub sweep_rows_resolved_total_sketch: LabeledCounterSketchSnapshot,
    pub rollup_refresh_latency_micros: HistogramSnapshot,
    pub retention_rows_deleted_total: u64,
    pub kill_switch_enabled_gauge: u64,
    pub decision_latency_micros: BTreeMap<String, HistogramSnapshot>,
    pub safe_mode_transitions_total: BTreeMap<String, u64>,
    pub safe_mode_transitions_total_sketch: LabeledCounterSketchSnapshot,
    pub shadow_events_total: BTreeMap<String, u64>,
    pub shadow_events_total_sketch: LabeledCounterSketchSnapshot,
    pub derivation_errors_total: BTreeMap<String, u64>,
    pub derivation_errors_total_sketch: LabeledCounterSketchSnapshot,
}

impl AtcMetrics {
    pub fn record_experience_written(&self, event_kind: &str, stratum: &str) {
        self.experiences_written_total.inc();
        self.experiences_written_by_kind.add(event_kind, 1);
        self.experiences_open_by_stratum.add(stratum, 1);
    }

    pub fn record_experience_resolved(&self, outcome: &str, stratum: &str) {
        self.experiences_resolved_total.inc();
        self.experiences_resolved_by_outcome.add(outcome, 1);
        self.experiences_open_by_stratum.sub(stratum, 1);
    }

    pub fn record_sweep(&self, sweep_kind: &str, duration_micros: u64, rows_resolved: u64) {
        self.sweep_duration_micros
            .record(sweep_kind, duration_micros);
        self.sweep_rows_resolved_total
            .add(sweep_kind, rows_resolved);
    }

    pub fn record_rollup_refresh(&self, latency_micros: u64) {
        self.rollup_refresh_latency_micros.record(latency_micros);
    }

    pub fn record_retention_deleted(&self, rows_deleted: u64) {
        self.retention_rows_deleted_total.add(rows_deleted);
    }

    pub fn set_kill_switch_enabled(&self, enabled: bool) {
        self.kill_switch_enabled_gauge.set(u64::from(enabled));
    }

    pub fn record_decision_latency(&self, decision_kind: &str, latency_micros: u64) {
        self.decision_latency_micros
            .record(decision_kind, latency_micros);
    }

    pub fn record_safe_mode_transition(&self, entered: bool) {
        let direction = if entered { "enter" } else { "exit" };
        self.safe_mode_transitions_total.add(direction, 1);
    }

    pub fn record_shadow_event(&self, event_kind: &str) {
        self.shadow_events_total.add(event_kind, 1);
    }

    pub fn record_derivation_error(&self, error_kind: &str) {
        self.derivation_errors_total.add(error_kind, 1);
    }

    #[must_use]
    pub fn snapshot(&self) -> AtcMetricsSnapshot {
        AtcMetricsSnapshot {
            experiences_written_total: self.experiences_written_total.load(),
            experiences_written_by_kind: self.experiences_written_by_kind.snapshot(),
            experiences_written_by_kind_sketch: self
                .experiences_written_by_kind
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
            experiences_resolved_total: self.experiences_resolved_total.load(),
            experiences_resolved_by_outcome: self.experiences_resolved_by_outcome.snapshot(),
            experiences_resolved_by_outcome_sketch: self
                .experiences_resolved_by_outcome
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
            experiences_open_by_stratum: self.experiences_open_by_stratum.snapshot(),
            sweep_duration_micros: self.sweep_duration_micros.snapshot(),
            sweep_rows_resolved_total: self.sweep_rows_resolved_total.snapshot(),
            sweep_rows_resolved_total_sketch: self
                .sweep_rows_resolved_total
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
            rollup_refresh_latency_micros: self.rollup_refresh_latency_micros.snapshot(),
            retention_rows_deleted_total: self.retention_rows_deleted_total.load(),
            kill_switch_enabled_gauge: self.kill_switch_enabled_gauge.load(),
            decision_latency_micros: self.decision_latency_micros.snapshot(),
            safe_mode_transitions_total: self.safe_mode_transitions_total.snapshot(),
            safe_mode_transitions_total_sketch: self
                .safe_mode_transitions_total
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
            shadow_events_total: self.shadow_events_total.snapshot(),
            shadow_events_total_sketch: self
                .shadow_events_total
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
            derivation_errors_total: self.derivation_errors_total.snapshot(),
            derivation_errors_total_sketch: self
                .derivation_errors_total
                .summary(LABELED_COUNTER_SKETCH_SNAPSHOT_LIMIT),
        }
    }
}

impl Default for SearchMetrics {
    fn default() -> Self {
        Self {
            queries_total: Counter::new(),
            queries_v3_total: Counter::new(),
            queries_legacy_total: Counter::new(),
            shadow_comparisons_total: Counter::new(),
            queries_errors_total: Counter::new(),

            query_latency_us: Log2Histogram::new(),
            v3_latency_us: Log2Histogram::new(),
            legacy_latency_us: Log2Histogram::new(),

            shadow_equivalent_total: Counter::new(),
            shadow_v3_errors_total: Counter::new(),
            shadow_divergent_total: Counter::new(),
            shadow_latency_delta_sum_us: AtomicU64::new(0),
            shadow_latency_delta_count: AtomicU64::new(0),

            fallback_to_legacy_total: Counter::new(),
            semantic_killswitch_hits: Counter::new(),
            rerank_killswitch_hits: Counter::new(),

            tantivy_index_size_bytes: GaugeU64::new(),
            tantivy_doc_count: GaugeU64::new(),
            tantivy_last_update_us: GaugeU64::new(),
        }
    }
}

/// Offset for storing signed latency deltas in unsigned atomics.
const LATENCY_DELTA_OFFSET: i64 = 1_000_000;

impl SearchMetrics {
    /// Record a V3 query execution.
    #[inline]
    pub fn record_v3_query(&self, latency_us: u64, is_error: bool) {
        self.queries_total.inc();
        self.queries_v3_total.inc();
        self.query_latency_us.record(latency_us);
        self.v3_latency_us.record(latency_us);
        if is_error {
            self.queries_errors_total.inc();
        }
    }

    /// Record a legacy FTS query execution.
    #[inline]
    pub fn record_legacy_query(&self, latency_us: u64, is_error: bool) {
        self.queries_total.inc();
        self.queries_legacy_total.inc();
        self.query_latency_us.record(latency_us);
        self.legacy_latency_us.record(latency_us);
        if is_error {
            self.queries_errors_total.inc();
        }
    }

    /// Record a shadow mode comparison result.
    #[allow(clippy::cast_sign_loss)]
    pub fn record_shadow_comparison(
        &self,
        is_equivalent: bool,
        v3_had_error: bool,
        latency_delta_us: i64,
    ) {
        self.shadow_comparisons_total.inc();

        if is_equivalent {
            self.shadow_equivalent_total.inc();
        } else {
            self.shadow_divergent_total.inc();
        }

        if v3_had_error {
            self.shadow_v3_errors_total.inc();
        }

        // Store latency delta with offset to handle negatives.
        // Clamp to avoid underflow when delta is extremely negative (< -OFFSET).
        let delta_offset = latency_delta_us.saturating_add(LATENCY_DELTA_OFFSET).max(0) as u64;
        self.shadow_latency_delta_sum_us
            .fetch_add(delta_offset, Ordering::Relaxed);
        self.shadow_latency_delta_count
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Record a fallback from V3 to legacy due to error.
    #[inline]
    pub fn record_fallback(&self) {
        self.fallback_to_legacy_total.inc();
    }

    /// Record semantic kill switch activation.
    #[inline]
    pub fn record_semantic_killswitch(&self) {
        self.semantic_killswitch_hits.inc();
    }

    /// Record rerank kill switch activation.
    #[inline]
    pub fn record_rerank_killswitch(&self) {
        self.rerank_killswitch_hits.inc();
    }

    /// Update Tantivy index health gauges.
    pub fn update_index_health(&self, size_bytes: u64, doc_count: u64) {
        self.tantivy_index_size_bytes.set(size_bytes);
        self.tantivy_doc_count.set(doc_count);
        self.tantivy_last_update_us
            .set(u64::try_from(crate::timestamps::now_micros_raw()).unwrap_or_default());
    }

    #[allow(clippy::cast_precision_loss)]
    #[allow(clippy::cast_possible_wrap)]
    #[must_use]
    pub fn snapshot(&self) -> SearchMetricsSnapshot {
        let shadow_total = self.shadow_comparisons_total.load();
        let shadow_equiv = self.shadow_equivalent_total.load();
        let shadow_equiv_pct = if shadow_total > 0 {
            shadow_equiv as f64 / shadow_total as f64 * 100.0
        } else {
            0.0
        };

        let delta_count = self.shadow_latency_delta_count.load(Ordering::Relaxed);
        let delta_sum = self.shadow_latency_delta_sum_us.load(Ordering::Relaxed);
        let avg_delta = if delta_count > 0 {
            (delta_sum as i64 / delta_count as i64) - LATENCY_DELTA_OFFSET
        } else {
            0
        };

        SearchMetricsSnapshot {
            queries_total: self.queries_total.load(),
            queries_v3_total: self.queries_v3_total.load(),
            queries_legacy_total: self.queries_legacy_total.load(),
            shadow_comparisons_total: shadow_total,
            queries_errors_total: self.queries_errors_total.load(),

            query_latency_us: self.query_latency_us.snapshot(),
            v3_latency_us: self.v3_latency_us.snapshot(),
            legacy_latency_us: self.legacy_latency_us.snapshot(),

            shadow_equivalent_total: shadow_equiv,
            shadow_equivalent_pct: shadow_equiv_pct,
            shadow_v3_errors_total: self.shadow_v3_errors_total.load(),
            shadow_divergent_total: self.shadow_divergent_total.load(),
            shadow_avg_latency_delta_us: avg_delta,

            fallback_to_legacy_total: self.fallback_to_legacy_total.load(),
            semantic_killswitch_hits: self.semantic_killswitch_hits.load(),
            rerank_killswitch_hits: self.rerank_killswitch_hits.load(),

            tantivy_index_size_bytes: self.tantivy_index_size_bytes.load(),
            tantivy_doc_count: self.tantivy_doc_count.load(),
            tantivy_last_update_us: self.tantivy_last_update_us.load(),
        }
    }
}

impl Default for StorageMetrics {
    fn default() -> Self {
        Self {
            wbq_enqueued_total: Counter::new(),
            wbq_drained_total: Counter::new(),
            wbq_errors_total: Counter::new(),
            wbq_fallbacks_total: Counter::new(),
            wbq_depth: GaugeU64::new(),
            wbq_capacity: GaugeU64::new(),
            wbq_peak_depth: GaugeU64::new(),
            wbq_over_80_since_us: GaugeU64::new(),
            wbq_queue_latency_us: Log2Histogram::new(),
            wbq_last_unrecoverable_error_us: GaugeU64::new(),
            wbq_unrecoverable_errors_total: Counter::new(),
            wbq_respawn_salvaged_total: Counter::new(),
            wbq_respawn_lost_total: Counter::new(),

            archive_direct_writes_total: Counter::new(),
            archive_direct_write_errors_total: Counter::new(),
            archive_direct_write_latency_us: Log2Histogram::new(),
            archive_direct_skips_disk_critical_total: Counter::new(),

            commit_enqueued_total: Counter::new(),
            commit_drained_total: Counter::new(),
            commit_errors_total: Counter::new(),
            commit_retired_requests_total: Counter::new(),
            commit_sync_fallbacks_total: Counter::new(),
            commit_pending_requests: GaugeU64::new(),
            commit_soft_cap: GaugeU64::new(),
            commit_peak_pending_requests: GaugeU64::new(),
            commit_over_80_since_us: GaugeU64::new(),
            commit_queue_latency_us: Log2Histogram::new(),
            commit_queue_overdue_us: Log2Histogram::new(),

            needs_reindex_total: Counter::new(),

            archive_lock_wait_us: Log2Histogram::new(),
            archive_fence_wait_since_us: GaugeU64::new(),
            commit_lock_wait_us: Log2Histogram::new(),
            git_commit_latency_us: Log2Histogram::new(),
            git_index_lock_retries_total: Counter::new(),
            git_index_lock_failures_total: Counter::new(),
            commit_attempts_total: Counter::new(),
            commit_failures_total: Counter::new(),
            commit_batch_size_last: GaugeU64::new(),
            lockfree_commits_total: Counter::new(),
            lockfree_commit_fallbacks_total: Counter::new(),
        }
    }
}

impl StorageMetrics {
    #[must_use]
    pub fn snapshot(&self) -> StorageMetricsSnapshot {
        StorageMetricsSnapshot {
            wbq_enqueued_total: self.wbq_enqueued_total.load(),
            wbq_drained_total: self.wbq_drained_total.load(),
            wbq_errors_total: self.wbq_errors_total.load(),
            wbq_fallbacks_total: self.wbq_fallbacks_total.load(),
            wbq_depth: self.wbq_depth.load(),
            wbq_capacity: self.wbq_capacity.load(),
            wbq_peak_depth: self.wbq_peak_depth.load(),
            wbq_over_80_since_us: self.wbq_over_80_since_us.load(),
            wbq_queue_latency_us: self.wbq_queue_latency_us.snapshot(),
            wbq_queue_latency_recent_us: self.wbq_queue_latency_us.recent_snapshot(),
            wbq_last_unrecoverable_error_us: self.wbq_last_unrecoverable_error_us.load(),
            wbq_unrecoverable_errors_total: self.wbq_unrecoverable_errors_total.load(),
            wbq_respawn_salvaged_total: self.wbq_respawn_salvaged_total.load(),
            wbq_respawn_lost_total: self.wbq_respawn_lost_total.load(),

            archive_direct_writes_total: self.archive_direct_writes_total.load(),
            archive_direct_write_errors_total: self.archive_direct_write_errors_total.load(),
            archive_direct_write_latency_us: self.archive_direct_write_latency_us.snapshot(),
            archive_direct_skips_disk_critical_total: self
                .archive_direct_skips_disk_critical_total
                .load(),

            commit_enqueued_total: self.commit_enqueued_total.load(),
            commit_drained_total: self.commit_drained_total.load(),
            commit_errors_total: self.commit_errors_total.load(),
            commit_retired_requests_total: self.commit_retired_requests_total.load(),
            commit_sync_fallbacks_total: self.commit_sync_fallbacks_total.load(),
            commit_pending_requests: self.commit_pending_requests.load(),
            commit_soft_cap: self.commit_soft_cap.load(),
            commit_peak_pending_requests: self.commit_peak_pending_requests.load(),
            commit_over_80_since_us: self.commit_over_80_since_us.load(),
            commit_queue_latency_us: self.commit_queue_latency_us.snapshot(),
            commit_queue_latency_recent_us: self.commit_queue_latency_us.recent_snapshot(),
            commit_queue_overdue_recent_us: self.commit_queue_overdue_us.recent_snapshot(),

            needs_reindex_total: self.needs_reindex_total.load(),

            archive_lock_wait_us: self.archive_lock_wait_us.snapshot(),
            commit_lock_wait_us: self.commit_lock_wait_us.snapshot(),
            git_commit_latency_us: self.git_commit_latency_us.snapshot(),
            git_index_lock_retries_total: self.git_index_lock_retries_total.load(),
            git_index_lock_failures_total: self.git_index_lock_failures_total.load(),
            commit_attempts_total: self.commit_attempts_total.load(),
            commit_failures_total: self.commit_failures_total.load(),
            commit_batch_size_last: self.commit_batch_size_last.load(),
            lockfree_commits_total: self.lockfree_commits_total.load(),
            lockfree_commit_fallbacks_total: self.lockfree_commit_fallbacks_total.load(),
        }
    }
}

// ---------------------------------------------------------------------------
// Canary metrics — isolated counters for synthetic durability canaries
// ---------------------------------------------------------------------------

/// Metrics surface for synthetic durability canaries.
///
/// These counters are intentionally separate from the production `DbMetrics`
/// and `StorageMetrics` so that canary traffic never pollutes operator
/// dashboards, aggregate health signals, or alert streams.
///
/// Every counter is prefixed with `canary_` to make structured-log queries
/// trivially filterable even if logs are co-mingled.
#[derive(Debug)]
pub struct CanaryMetrics {
    /// Total canary probe executions (success + failure).
    pub canary_probes_total: Counter,
    /// Canary probes that completed successfully.
    pub canary_probes_ok: Counter,
    /// Canary probes that failed (assertion mismatch, timeout, I/O error).
    pub canary_probes_failed: Counter,
    /// Canary probe latency in microseconds.
    pub canary_probe_latency_us: Log2Histogram,
    /// Number of canary mailboxes currently active (gauge).
    pub canary_mailboxes_active: GaugeU64,
    /// Total canary mailboxes created over process lifetime.
    pub canary_mailboxes_created_total: Counter,
    /// Total canary mailboxes torn down over process lifetime.
    pub canary_mailboxes_destroyed_total: Counter,
    /// Canary-specific integrity check failures (never increments
    /// `DbMetrics::integrity_failures_total`).
    pub canary_integrity_failures_total: Counter,
    /// Canary recovery attempts (exercises the recovery path on disposable
    /// mailboxes without affecting production recovery admission control).
    pub canary_recovery_attempts_total: Counter,
    /// Canary recovery successes.
    pub canary_recovery_successes_total: Counter,
}

impl Default for CanaryMetrics {
    fn default() -> Self {
        Self {
            canary_probes_total: Counter::new(),
            canary_probes_ok: Counter::new(),
            canary_probes_failed: Counter::new(),
            canary_probe_latency_us: Log2Histogram::new(),
            canary_mailboxes_active: GaugeU64::new(),
            canary_mailboxes_created_total: Counter::new(),
            canary_mailboxes_destroyed_total: Counter::new(),
            canary_integrity_failures_total: Counter::new(),
            canary_recovery_attempts_total: Counter::new(),
            canary_recovery_successes_total: Counter::new(),
        }
    }
}

/// Snapshot of [`CanaryMetrics`] for JSON serialization.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CanaryMetricsSnapshot {
    pub canary_probes_total: u64,
    pub canary_probes_ok: u64,
    pub canary_probes_failed: u64,
    pub canary_probe_latency_us: HistogramSnapshot,
    pub canary_mailboxes_active: u64,
    pub canary_mailboxes_created_total: u64,
    pub canary_mailboxes_destroyed_total: u64,
    pub canary_integrity_failures_total: u64,
    pub canary_recovery_attempts_total: u64,
    pub canary_recovery_successes_total: u64,
}

impl CanaryMetrics {
    #[must_use]
    pub fn snapshot(&self) -> CanaryMetricsSnapshot {
        CanaryMetricsSnapshot {
            canary_probes_total: self.canary_probes_total.load(),
            canary_probes_ok: self.canary_probes_ok.load(),
            canary_probes_failed: self.canary_probes_failed.load(),
            canary_probe_latency_us: self.canary_probe_latency_us.snapshot(),
            canary_mailboxes_active: self.canary_mailboxes_active.load(),
            canary_mailboxes_created_total: self.canary_mailboxes_created_total.load(),
            canary_mailboxes_destroyed_total: self.canary_mailboxes_destroyed_total.load(),
            canary_integrity_failures_total: self.canary_integrity_failures_total.load(),
            canary_recovery_attempts_total: self.canary_recovery_attempts_total.load(),
            canary_recovery_successes_total: self.canary_recovery_successes_total.load(),
        }
    }
}

#[derive(Debug, Default)]
pub struct GlobalMetrics {
    pub http: HttpMetrics,
    pub tools: ToolsMetrics,
    pub db: DbMetrics,
    pub storage: StorageMetrics,
    pub system: SystemMetrics,
    pub search: SearchMetrics,
    pub atc: AtcMetrics,
    pub canary: CanaryMetrics,
    pub corruption: CorruptionMetrics,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GlobalMetricsSnapshot {
    pub http: HttpMetricsSnapshot,
    pub tools: ToolsMetricsSnapshot,
    pub db: DbMetricsSnapshot,
    pub storage: StorageMetricsSnapshot,
    pub system: SystemMetricsSnapshot,
    pub search: SearchMetricsSnapshot,
    pub atc: AtcMetricsSnapshot,
    pub canary: CanaryMetricsSnapshot,
    pub corruption: CorruptionMetricsSnapshot,
}

impl GlobalMetrics {
    #[must_use]
    pub fn snapshot(&self) -> GlobalMetricsSnapshot {
        GlobalMetricsSnapshot {
            http: self.http.snapshot(),
            tools: self.tools.snapshot(),
            db: self.db.snapshot(),
            storage: self.storage.snapshot(),
            system: self.system.snapshot(),
            search: self.search.snapshot(),
            atc: self.atc.snapshot(),
            canary: self.canary.snapshot(),
            corruption: self.corruption.snapshot(),
        }
    }
}

static GLOBAL_METRICS: LazyLock<GlobalMetrics> = LazyLock::new(GlobalMetrics::default);

#[must_use]
pub fn global_metrics() -> &'static GlobalMetrics {
    &GLOBAL_METRICS
}

/// Capture all stage evidence needed to explain a client-side dispatch timeout.
///
/// Stage p99 evidence comes from the trailing recent window (see
/// [`RECENT_WINDOW_SECS`]), not process-lifetime histograms, so one
/// historical stall cannot pin the reported percentiles for the rest of the
/// process lifetime (GH#245).
#[must_use]
pub fn timeout_diagnostics_snapshot(client_deadline_us: u64) -> TimeoutDiagnosticsSnapshot {
    let live = global_metrics();
    let fence_wait_since_us = live.storage.archive_fence_wait_since_us.load();
    let archive_fence_wait_us = if fence_wait_since_us == 0 {
        0
    } else {
        u64::try_from(crate::timestamps::now_micros_raw())
            .unwrap_or(0)
            .saturating_sub(fence_wait_since_us)
    };
    timeout_diagnostics_from_samples(
        client_deadline_us,
        live.db.pool_acquire_latency_us.recent_snapshot().p99,
        DATABASE_WRITE_METRICS.latency_us.recent_snapshot().p99,
        live.storage.wbq_queue_latency_us.recent_snapshot().p99,
        live.storage.commit_queue_latency_us.recent_snapshot().p99,
        live.storage.git_commit_latency_us.recent_snapshot().p99,
        archive_fence_wait_us,
        blocking_dispatch_metrics().snapshot(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desired_fd_soft_limit_raises_toward_target_within_hard_and_never_lowers() {
        assert_eq!(desired_fd_soft_limit(1_024, 1_048_576, 65_536), 65_536);
        assert_eq!(
            desired_fd_soft_limit(1_024, 4_096, 65_536),
            4_096,
            "capped by hard"
        );
        assert_eq!(
            desired_fd_soft_limit(100_000, 1_048_576, 65_536),
            100_000,
            "an already higher soft limit is never lowered"
        );
        assert_eq!(desired_fd_soft_limit(65_536, 65_536, 65_536), 65_536);
    }

    /// br-kp1in.17: the real syscall path raises the soft limit by one step and
    /// reports it; asking for less than the current soft limit changes nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn raise_fd_soft_limit_applies_and_never_lowers() {
        let (Some(soft), Some(hard)) = read_fd_limits() else {
            panic!("/proc/self/limits must expose Max open files on Linux");
        };
        assert_eq!(
            raise_fd_soft_limit(soft.saturating_sub(1)),
            Some((soft, soft))
        );
        if soft < hard {
            assert_eq!(raise_fd_soft_limit(soft + 1), Some((soft, soft + 1)));
            assert_eq!(read_fd_limits().0, Some(soft + 1));
        }
    }

    #[test]
    fn timeout_diagnostics_names_only_a_stage_that_exceeded_the_budget() {
        let diagnostics = timeout_diagnostics_from_samples(
            30_000_000,
            9_000,
            0,
            0,
            32_000_000,
            700,
            // A live sub-budget fence wait never outranks an over-budget stage.
            5_000_000,
            BlockingDispatchMetricsSnapshot {
                inflight: 4,
                zombies: 0,
                zombies_expired: 0,
                zombies_expired_total: 0,
                timeouts_total: 1,
            },
        );

        assert_eq!(diagnostics.stage, TimeoutStage::ArchiveCommit);
        assert!(diagnostics.stage_exceeded_budget);
        assert_eq!(diagnostics.stage.as_str(), "archive_commit");
    }

    #[test]
    fn timeout_diagnostics_leaves_sub_budget_stalls_unattributed_to_the_database() {
        let diagnostics = timeout_diagnostics_from_samples(
            30_000_000,
            9_000,
            12_000,
            2_000,
            16_000_000,
            600,
            // Just under the attribution age: no fence is named.
            ARCHIVE_FENCE_WAIT_ATTRIBUTION_US - 1,
            BlockingDispatchMetricsSnapshot {
                inflight: 1,
                zombies: 0,
                zombies_expired: 0,
                zombies_expired_total: 0,
                timeouts_total: 1,
            },
        );

        assert_eq!(diagnostics.stage, TimeoutStage::BlockingDispatch);
        assert!(!diagnostics.stage_exceeded_budget);
        assert_eq!(diagnostics.stage.as_str(), "blocking_dispatch_unattributed");
    }

    /// br-9bwnb: a request blocked behind the archive publication fence is
    /// still waiting when it times out, so no p99 records it. A live fence
    /// wait names the stage; it claims the budget only once the wait itself
    /// reaches the client deadline.
    #[test]
    fn timeout_diagnostics_name_a_live_archive_fence_wait() {
        let dispatch = BlockingDispatchMetricsSnapshot {
            inflight: 1,
            zombies: 0,
            zombies_expired: 0,
            zombies_expired_total: 0,
            timeouts_total: 1,
        };
        let sub_budget = timeout_diagnostics_from_samples(
            30_000_000,
            9_000,
            12_000,
            2_000,
            16_000_000,
            600,
            ARCHIVE_FENCE_WAIT_ATTRIBUTION_US,
            dispatch.clone(),
        );
        assert_eq!(sub_budget.stage, TimeoutStage::ArchiveFence);
        assert!(!sub_budget.stage_exceeded_budget);
        assert_eq!(sub_budget.stage.as_str(), "archive_publication_fence");
        assert_eq!(
            sub_budget.archive_fence_wait_us,
            ARCHIVE_FENCE_WAIT_ATTRIBUTION_US
        );

        let over_budget = timeout_diagnostics_from_samples(
            30_000_000, 9_000, 12_000, 2_000, 16_000_000, 600, 31_000_000, dispatch,
        );
        assert_eq!(over_budget.stage, TimeoutStage::ArchiveFence);
        assert!(over_budget.stage_exceeded_budget);
    }

    #[test]
    fn fd_metrics_snapshot_shape_and_consistency() {
        // K5 (br-bvq1x.11.5): the FD pressure snapshot feeds `am robot metrics`;
        // keep its JSON shape stable and its utilization internally consistent.
        let snap = fd_metrics_snapshot();
        let json = serde_json::to_value(&snap).expect("serialize FdMetricsSnapshot");
        for key in ["soft_limit", "hard_limit", "open_fds", "utilization_pct"] {
            assert!(
                json.get(key).is_some(),
                "FdMetricsSnapshot must expose `{key}`: {json}"
            );
        }
        if let (Some(open), Some(soft), Some(util)) =
            (snap.open_fds, snap.soft_limit, snap.utilization_pct)
        {
            assert!(soft > 0, "a present soft limit must be positive");
            assert_eq!(util, percentage_clamped(open, soft));
            assert!(util <= 100, "utilization is a clamped percentage");
        }
    }

    #[test]
    fn fd_metrics_snapshot_default_is_all_none() {
        let snap = FdMetricsSnapshot::default();
        assert!(snap.soft_limit.is_none());
        assert!(snap.hard_limit.is_none());
        assert!(snap.open_fds.is_none());
        assert!(snap.utilization_pct.is_none());
    }

    /// Feed one-minute windows of 10 s samples: window `i` churns between
    /// `floors[i]` and `floors[i] + 300`.
    fn feed_floor_windows(tracker: &mut DescriptorFloorTracker, floors: &[u64]) {
        const WINDOW_US: u64 = 60_000_000;
        let mut now = 0;
        for floor in floors {
            let end = now + WINDOW_US;
            while now < end {
                let churn = (now / 10_000_000) % 4 * 100;
                tracker.record(now, floor + churn);
                now += 10_000_000;
            }
        }
        // The first sample of the next window closes the last one.
        tracker.record(now, 10_000);
    }

    fn floor_tracker() -> DescriptorFloorTracker {
        DescriptorFloorTracker::new(std::time::Duration::from_secs(60), 4, 64)
    }

    /// br-kp1in.17: a leak raises the floor under heavy churn.
    #[test]
    fn descriptor_floor_tracker_reports_a_floor_rising_in_every_window() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 130, 170, 220]);
        let growth = tracker.growth().expect("rising floor is growth");
        assert_eq!(growth.floors, vec![100, 130, 170, 220]);
        // The churn fixture observes its first minimum at 0s and its last
        // minimum at 200s. Nominal bucket boundaries would overstate the rate.
        assert_eq!(growth.observed_span_us, 200_000_000);
        assert_eq!(growth.per_hour, 2_160);
    }

    #[test]
    fn descriptor_floor_tracker_ignores_churn_above_a_flat_floor() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 100, 100, 100]);
        assert_eq!(tracker.growth(), None);
    }

    #[test]
    fn descriptor_floor_tracker_needs_every_window_to_rise() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 180, 180, 260]);
        assert_eq!(tracker.growth(), None, "one flat window clears it");

        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 110, 120, 130]);
        assert_eq!(tracker.growth(), None, "a 30-descriptor rise is below 64");

        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 200, 300]);
        assert_eq!(tracker.growth(), None, "three windows are not enough");
    }

    #[test]
    fn descriptor_floor_tracker_accepts_recovery_without_panicking() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[400, 300, 200, 100]);
        assert_eq!(tracker.growth(), None, "releasing descriptors is recovery");
    }

    #[test]
    fn descriptor_floor_tracker_clears_growth_on_current_window_recovery() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 130, 170, 220]);
        assert!(tracker.growth().is_some());

        tracker.record(245_000_000, 110);
        assert_eq!(
            tracker.growth(),
            None,
            "fresh recovery supersedes old growth"
        );
    }

    #[test]
    fn descriptor_floor_tracker_restarts_after_a_backwards_clock() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 130, 170, 220]);
        assert!(tracker.growth().is_some());

        tracker.record(250_000_000, 300);
        tracker.record(245_000_000, 400);
        assert_eq!(
            tracker.growth(),
            None,
            "even an in-window rollback resets history"
        );

        feed_floor_windows(&mut tracker, &[200, 240, 280, 320]);
        assert_eq!(tracker.growth().unwrap().floors, vec![200, 240, 280, 320]);
    }

    #[test]
    fn descriptor_floor_tracker_does_not_bridge_unsampled_windows() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 130, 170, 220]);
        assert_eq!(tracker.growth_at(239_999_999), None, "before last sample");
        let growth = tracker.growth_at(240_000_000).expect("current growth");
        assert_eq!(growth.floors, vec![100, 130, 170, 220]);
        assert_eq!(tracker.growth_at(359_999_999), Some(growth));
        assert_eq!(
            tracker.growth_at(360_000_000),
            None,
            "reading after a completely missed window must expire growth without a new sample"
        );

        tracker.record(365_000_000, 400);
        assert_eq!(
            tracker.growth_at(365_000_000),
            None,
            "an unobserved window is not growth evidence"
        );
    }

    #[test]
    fn descriptor_floor_tracker_uses_observed_minimum_timestamps() {
        let mut tracker = DescriptorFloorTracker::new(std::time::Duration::from_secs(60), 3, 10);
        for (seconds, count) in [(55, 100), (65, 130), (119, 120), (125, 150), (180, 160)] {
            tracker.record(seconds * 1_000_000, count);
        }
        let growth = tracker.growth().expect("three consecutive rising minima");
        assert_eq!(growth.floors, vec![100, 120, 150]);
        assert_eq!(growth.observed_span_us, 70_000_000);
        assert_eq!(growth.per_hour, 2_571);
        assert_eq!(
            growth.projected_exhaustion_seconds(Some(160), Some(260)),
            Some(140)
        );
    }

    #[test]
    fn descriptor_floor_tracker_recovers_after_a_gap_with_bounded_history() {
        let mut tracker = floor_tracker();
        feed_floor_windows(&mut tracker, &[100, 130, 170, 220]);
        tracker.record(600_000_000, 200);
        for (seconds, count) in [(660, 240), (720, 280), (780, 320), (840, 360)] {
            tracker.record(seconds * 1_000_000, count);
        }
        assert_eq!(tracker.growth().unwrap().floors, vec![200, 240, 280, 320]);
        for seconds in (900..=1_500).step_by(60) {
            tracker.record(seconds * 1_000_000, seconds);
        }
        assert_eq!(tracker.floors.len(), 4);
    }

    #[test]
    fn descriptor_growth_projects_exact_headroom_and_handles_unknown_limits() {
        let growth = DescriptorFloorGrowth {
            floors: vec![100, 110, 120],
            observed_span_us: 200_000_000,
            per_hour: 360,
        };
        assert_eq!(
            growth.projected_exhaustion_seconds(Some(125), Some(225)),
            Some(1_000)
        );
        assert_eq!(
            growth.projected_exhaustion_seconds(Some(225), Some(225)),
            Some(0)
        );
        assert_eq!(
            growth.projected_exhaustion_seconds(Some(226), Some(225)),
            Some(0)
        );
        for limit in [None, Some(0), Some(u64::MAX)] {
            assert_eq!(growth.projected_exhaustion_seconds(Some(125), limit), None);
        }
        assert_eq!(growth.projected_exhaustion_seconds(None, Some(225)), None);

        let slow = DescriptorFloorGrowth {
            floors: vec![100, 101],
            observed_span_us: 7_200_000_001,
            per_hour: 0,
        };
        assert_eq!(
            slow.projected_exhaustion_seconds(Some(101), Some(102)),
            Some(7_201)
        );

        let declining = DescriptorFloorGrowth {
            floors: vec![200, 100],
            ..growth
        };
        assert_eq!(
            declining.projected_exhaustion_seconds(Some(100), Some(200)),
            None
        );
        let flat = DescriptorFloorGrowth {
            floors: vec![100, 100],
            ..growth
        };
        assert_eq!(
            flat.projected_exhaustion_seconds(Some(100), Some(200)),
            None
        );
        let interrupted = DescriptorFloorGrowth {
            floors: vec![100, 90, 120],
            ..growth
        };
        assert_eq!(
            interrupted.projected_exhaustion_seconds(Some(125), Some(225)),
            None
        );
        let no_time = DescriptorFloorGrowth {
            observed_span_us: 0,
            ..growth
        };
        assert_eq!(
            no_time.projected_exhaustion_seconds(Some(125), Some(225)),
            None
        );
    }

    #[test]
    fn descriptor_growth_projection_does_not_overflow_at_large_limits() {
        let growth = DescriptorFloorGrowth {
            floors: vec![0, u64::MAX],
            observed_span_us: u64::MAX,
            per_hour: 3_600_000_000,
        };
        assert_eq!(
            growth.projected_exhaustion_seconds(Some(0), Some(u64::MAX - 1)),
            Some((u64::MAX - 1).div_ceil(1_000_000)),
        );
    }

    #[test]
    fn recent_snapshot_tracks_current_window_and_decays_when_stale() {
        let h = Log2Histogram::new();
        h.record(25_000_000);
        h.record(1_000);

        let recent = h.recent_snapshot();
        assert_eq!(recent.count, 2, "fresh samples land in the recent window");
        assert_eq!(recent.window_secs, RECENT_WINDOW_SECS);
        assert!(recent.p99 >= 1_000);
        assert_eq!(h.snapshot().count, 2, "lifetime view sees them too");

        // Simulate epochs elapsing: mark the stored epoch stale so the next
        // rotation clears the live slot (and, for a >=2-epoch gap, both).
        // The samples above were recorded into the current slot, so after
        // rotation the recent view must be empty while lifetime is intact.
        let now = recent_epoch_now();
        h.recent_epoch.store(now.wrapping_sub(2), Ordering::Relaxed);
        let decayed = h.recent_snapshot();
        assert_eq!(decayed.count, 0, "stale window decays to empty (GH#245)");
        assert_eq!(decayed.p99, 0);
        assert_eq!(
            h.snapshot().count,
            2,
            "recent-window decay must never touch lifetime counters"
        );
    }

    #[test]
    fn log2_bucket_indexing_smoke() {
        assert_eq!(bucket_index(0), 0);
        assert_eq!(bucket_index(1), 0);
        assert_eq!(bucket_index(2), 1);
        assert_eq!(bucket_index(3), 1);
        assert_eq!(bucket_index(4), 2);
        assert_eq!(bucket_index(7), 2);
        assert_eq!(bucket_index(8), 3);
    }

    #[test]
    fn histogram_snapshot_empty_is_zeros() {
        let h = Log2Histogram::new();
        let snap = h.snapshot();
        assert_eq!(snap.count, 0);
        assert_eq!(snap.min, 0);
        assert_eq!(snap.p99, 0);
    }

    #[test]
    fn histogram_quantiles_are_monotonic() {
        let h = Log2Histogram::new();
        for v in [1u64, 2, 3, 4, 10, 100, 1000, 10_000] {
            h.record(v);
        }
        let snap = h.snapshot();
        assert!(snap.p50 <= snap.p95);
        assert!(snap.p95 <= snap.p99);
        assert!(snap.max >= snap.p99);
    }

    #[test]
    fn storage_io_metrics_snapshot_includes_new_fields() {
        let m = StorageMetrics::default();

        // Simulate some IO activity.
        m.archive_lock_wait_us.record(150);
        m.commit_lock_wait_us.record(80);
        m.git_commit_latency_us.record(5_000);
        m.git_index_lock_retries_total.add(3);
        m.git_index_lock_failures_total.inc();
        m.commit_attempts_total.add(10);
        m.commit_failures_total.inc();
        m.commit_retired_requests_total.add(2);
        m.commit_batch_size_last.set(7);
        m.lockfree_commits_total.add(5);
        m.lockfree_commit_fallbacks_total.add(2);

        let snap = m.snapshot();

        assert_eq!(snap.archive_lock_wait_us.count, 1);
        assert_eq!(snap.commit_lock_wait_us.count, 1);
        assert_eq!(snap.git_commit_latency_us.count, 1);
        assert_eq!(snap.git_index_lock_retries_total, 3);
        assert_eq!(snap.git_index_lock_failures_total, 1);
        assert_eq!(snap.commit_attempts_total, 10);
        assert_eq!(snap.commit_failures_total, 1);
        assert_eq!(snap.commit_retired_requests_total, 2);
        assert_eq!(snap.commit_drained_total, 0);
        assert_eq!(snap.commit_batch_size_last, 7);
        assert_eq!(snap.lockfree_commits_total, 5);
        assert_eq!(snap.lockfree_commit_fallbacks_total, 2);

        // Verify JSON serialization includes the new keys.
        let json = serde_json::to_value(&snap).expect("snapshot should be serializable");
        assert!(json.get("archive_lock_wait_us").is_some());
        assert!(json.get("commit_lock_wait_us").is_some());
        assert!(json.get("git_commit_latency_us").is_some());
        assert!(json.get("git_index_lock_retries_total").is_some());
        assert!(json.get("git_index_lock_failures_total").is_some());
        assert!(json.get("commit_attempts_total").is_some());
        assert!(json.get("commit_failures_total").is_some());
        assert_eq!(json["commit_retired_requests_total"], 2);
        assert!(json.get("commit_batch_size_last").is_some());
        assert!(json.get("lockfree_commits_total").is_some());
        assert!(json.get("lockfree_commit_fallbacks_total").is_some());
    }

    #[test]
    fn histogram_min_max_clamped_invariant() {
        use std::sync::Arc;
        use std::thread;

        let h = Arc::new(Log2Histogram::new());

        // Spawn threads to record interleaved values
        let h1 = Arc::clone(&h);
        let t1 = thread::spawn(move || {
            h1.record(1000);
        });
        let h2 = Arc::clone(&h);
        let t2 = thread::spawn(move || {
            h2.record(1);
        });
        t1.join().unwrap();
        t2.join().unwrap();

        // Snapshot must always have min <= max
        let snap = h.snapshot();
        assert!(
            snap.min <= snap.max,
            "Invariant violated: min={} > max={}",
            snap.min,
            snap.max
        );
        assert_eq!(snap.count, 2);
    }

    #[test]
    fn contact_enforcement_bypass_counter() {
        let m = ToolsMetrics::default();
        assert_eq!(m.contact_enforcement_bypass_total.load(), 0);

        m.contact_enforcement_bypass_total.inc();
        m.contact_enforcement_bypass_total.inc();
        m.contact_enforcement_bypass_total.add(3);

        let snap = m.snapshot();
        assert_eq!(snap.contact_enforcement_bypass_total, 5);

        let json = serde_json::to_value(&snap).expect("snapshot should be serializable");
        assert_eq!(json["contact_enforcement_bypass_total"], 5);
    }

    // ── br-1i11.3.6: histogram snapshot overhead benchmark ──────────────
    //
    // Quantifies the cost of Acquire/Release memory ordering on snapshot()
    // under concurrent load. Verifies that snapshot latency remains bounded
    // and that invariants hold under high contention.

    #[test]
    fn histogram_snapshot_benchmark_concurrent_recording() {
        use std::sync::Arc;
        use std::time::Instant;

        const NUM_WRITERS: usize = 8;
        const RECORDS_PER_WRITER: usize = 50_000;
        const SNAPSHOT_ITERATIONS: usize = 100;

        let h = Arc::new(Log2Histogram::new());

        // Phase 1: concurrent recording
        let write_start = Instant::now();
        std::thread::scope(|s| {
            for tid in 0..NUM_WRITERS {
                let hist = Arc::clone(&h);
                s.spawn(move || {
                    for i in 0..RECORDS_PER_WRITER {
                        hist.record((tid as u64 * 1000) + (i as u64 % 10_000));
                    }
                });
            }
        });
        let write_elapsed = write_start.elapsed();

        let total_records = (NUM_WRITERS * RECORDS_PER_WRITER) as u64;
        let snap = h.snapshot();
        assert_eq!(snap.count, total_records, "all records should be visible");

        // Phase 2: snapshot overhead benchmark
        let mut snap_times = Vec::with_capacity(SNAPSHOT_ITERATIONS);
        for _ in 0..SNAPSHOT_ITERATIONS {
            let start = Instant::now();
            let s = h.snapshot();
            #[allow(clippy::cast_precision_loss)]
            snap_times.push(start.elapsed().as_nanos() as f64);
            // Invariants must hold on every snapshot
            assert!(s.min <= s.max, "min={} > max={}", s.min, s.max);
            assert!(s.p50 <= s.p95, "p50={} > p95={}", s.p50, s.p95);
            assert!(s.p95 <= s.p99, "p95={} > p99={}", s.p95, s.p99);
        }

        #[allow(clippy::cast_precision_loss)]
        let snap_mean = snap_times.iter().sum::<f64>() / SNAPSHOT_ITERATIONS as f64;
        let snap_max = snap_times.iter().copied().fold(0.0_f64, f64::max);

        eprintln!(
            "histogram_bench writers={NUM_WRITERS} records={total_records} \
             write_ms={:.1} snap_mean_ns={snap_mean:.0} snap_max_ns={snap_max:.0} \
             iterations={SNAPSHOT_ITERATIONS}",
            write_elapsed.as_secs_f64() * 1000.0,
        );

        // Snapshot should be sub-microsecond on modern hardware
        assert!(
            snap_mean < 50_000.0,
            "snapshot mean {snap_mean:.0}ns exceeds 50µs threshold"
        );
    }

    #[test]
    fn histogram_snapshot_benchmark_concurrent_read_write() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        const NUM_WRITERS: usize = 4;
        const NUM_READERS: usize = 4;
        const DURATION_MS: u64 = 200;

        let h = Arc::new(Log2Histogram::new());
        let running = Arc::new(AtomicBool::new(true));
        let invariant_violations = Arc::new(std::sync::atomic::AtomicU64::new(0));

        std::thread::scope(|s| {
            // Writers: continuously record values
            for tid in 0..NUM_WRITERS {
                let hist = Arc::clone(&h);
                let run = Arc::clone(&running);
                s.spawn(move || {
                    let mut count = 0u64;
                    while run.load(AtomicOrdering::Relaxed) {
                        hist.record((tid as u64) * 100 + (count % 1000));
                        count += 1;
                    }
                    eprintln!("histogram_bench writer={tid} records={count}");
                });
            }

            // Readers: continuously take snapshots and check invariants
            for rid in 0..NUM_READERS {
                let hist = Arc::clone(&h);
                let run = Arc::clone(&running);
                let violations = Arc::clone(&invariant_violations);
                s.spawn(move || {
                    let mut snap_count = 0u64;
                    while run.load(AtomicOrdering::Relaxed) {
                        let snap = hist.snapshot();
                        if snap.count > 0 && snap.min > snap.max {
                            violations.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                        if snap.p50 > snap.p95 || snap.p95 > snap.p99 {
                            violations.fetch_add(1, AtomicOrdering::Relaxed);
                        }
                        snap_count += 1;
                    }
                    eprintln!("histogram_bench reader={rid} snapshots={snap_count}");
                });
            }

            std::thread::sleep(std::time::Duration::from_millis(DURATION_MS));
            running.store(false, AtomicOrdering::Relaxed);
        });

        let violations = invariant_violations.load(AtomicOrdering::Relaxed);
        let final_snap = h.snapshot();
        eprintln!(
            "histogram_bench_rw total_records={} violations={violations}",
            final_snap.count
        );
        assert_eq!(
            violations, 0,
            "snapshot invariants violated {violations} times under concurrent read/write"
        );
    }

    #[test]
    fn histogram_snapshot_quantile_stability_under_load() {
        use std::sync::Arc;

        let h = Arc::new(Log2Histogram::new());

        // Record a known bimodal distribution across threads
        std::thread::scope(|s| {
            // Low-latency cluster: 10-100µs
            for _ in 0..4 {
                let hist = Arc::clone(&h);
                s.spawn(move || {
                    for v in 10..=100 {
                        for _ in 0..100 {
                            hist.record(v);
                        }
                    }
                });
            }
            // High-latency cluster: 10000-50000µs
            for _ in 0..2 {
                let hist = Arc::clone(&h);
                s.spawn(move || {
                    for v in (10_000..=50_000).step_by(100) {
                        for _ in 0..10 {
                            hist.record(v);
                        }
                    }
                });
            }
        });

        let snap = h.snapshot();
        eprintln!(
            "histogram_quantile_stability count={} min={} max={} p50={} p95={} p99={}",
            snap.count, snap.min, snap.max, snap.p50, snap.p95, snap.p99
        );

        assert!(snap.min <= snap.max);
        assert!(snap.p50 <= snap.p95);
        assert!(snap.p95 <= snap.p99);
        // p50 should be in the low-latency cluster (most records are there)
        assert!(
            snap.p50 <= 200,
            "p50={} should be in low-latency cluster (≤200)",
            snap.p50
        );
        // p99 should be in the high-latency cluster
        assert!(
            snap.p99 >= 1000,
            "p99={} should reflect high-latency tail (≥1000)",
            snap.p99
        );
    }

    // ── Search metrics tests ─────────────────────────────────────────────────

    #[test]
    fn search_metrics_record_v3_query() {
        let m = SearchMetrics::default();

        m.record_v3_query(1000, false);
        m.record_v3_query(2000, false);
        m.record_v3_query(5000, true); // error

        let snap = m.snapshot();
        assert_eq!(snap.queries_total, 3);
        assert_eq!(snap.queries_v3_total, 3);
        assert_eq!(snap.queries_legacy_total, 0);
        assert_eq!(snap.queries_errors_total, 1);
        assert_eq!(snap.v3_latency_us.count, 3);
    }

    #[test]
    fn search_metrics_record_legacy_query() {
        let m = SearchMetrics::default();

        m.record_legacy_query(500, false);
        m.record_legacy_query(1500, false);

        let snap = m.snapshot();
        assert_eq!(snap.queries_total, 2);
        assert_eq!(snap.queries_v3_total, 0);
        assert_eq!(snap.queries_legacy_total, 2);
        assert_eq!(snap.legacy_latency_us.count, 2);
    }

    #[test]
    fn search_metrics_shadow_comparison() {
        let m = SearchMetrics::default();

        // Equivalent result, V3 faster by 100µs
        m.record_shadow_comparison(true, false, -100);
        // Divergent result, V3 slower by 500µs
        m.record_shadow_comparison(false, false, 500);
        // V3 error
        m.record_shadow_comparison(false, true, 1000);

        let snap = m.snapshot();
        assert_eq!(snap.shadow_comparisons_total, 3);
        assert_eq!(snap.shadow_equivalent_total, 1);
        assert_eq!(snap.shadow_divergent_total, 2);
        assert_eq!(snap.shadow_v3_errors_total, 1);
        // Average delta: (-100 + 500 + 1000) / 3 = 466
        assert!(
            (snap.shadow_avg_latency_delta_us - 466).abs() <= 1,
            "avg_delta={} expected ~466",
            snap.shadow_avg_latency_delta_us
        );
        // Equivalent percentage: 1/3 * 100 = 33.33...
        assert!(
            (snap.shadow_equivalent_pct - 33.33).abs() < 1.0,
            "equiv_pct={} expected ~33.33",
            snap.shadow_equivalent_pct
        );
    }

    #[test]
    fn search_metrics_fallback_and_killswitch() {
        let m = SearchMetrics::default();

        m.record_fallback();
        m.record_fallback();
        m.record_semantic_killswitch();
        m.record_rerank_killswitch();
        m.record_rerank_killswitch();
        m.record_rerank_killswitch();

        let snap = m.snapshot();
        assert_eq!(snap.fallback_to_legacy_total, 2);
        assert_eq!(snap.semantic_killswitch_hits, 1);
        assert_eq!(snap.rerank_killswitch_hits, 3);
    }

    #[test]
    fn search_metrics_index_health() {
        let m = SearchMetrics::default();

        m.update_index_health(1024 * 1024 * 50, 10_000);

        let snap = m.snapshot();
        assert_eq!(snap.tantivy_index_size_bytes, 50 * 1024 * 1024);
        assert_eq!(snap.tantivy_doc_count, 10_000);
        assert!(snap.tantivy_last_update_us > 0);
    }

    #[test]
    fn search_metrics_snapshot_serialization() {
        let m = SearchMetrics::default();
        m.record_v3_query(1000, false);
        m.record_shadow_comparison(true, false, 50);

        let snap = m.snapshot();
        let json = serde_json::to_value(&snap).expect("should serialize");

        // Verify key fields present
        assert!(json.get("queries_total").is_some());
        assert!(json.get("queries_v3_total").is_some());
        assert!(json.get("shadow_comparisons_total").is_some());
        assert!(json.get("shadow_equivalent_pct").is_some());
        assert!(json.get("shadow_avg_latency_delta_us").is_some());
        assert!(json.get("v3_latency_us").is_some());
        assert!(json.get("tantivy_index_size_bytes").is_some());
    }

    #[test]
    fn global_metrics_includes_search() {
        let gm = GlobalMetrics::default();
        gm.search.record_v3_query(500, false);

        let snap = gm.snapshot();
        assert_eq!(snap.search.queries_total, 1);
        assert_eq!(snap.search.queries_v3_total, 1);

        // Verify JSON includes search section
        let json = serde_json::to_value(&snap).expect("should serialize");
        assert!(json.get("search").is_some());
    }

    // ── Counter primitive ─────────────────────────────────────────────

    #[test]
    fn counter_store_and_load() {
        let c = Counter::new();
        assert_eq!(c.load(), 0);
        c.store(42);
        assert_eq!(c.load(), 42);
        c.store(0);
        assert_eq!(c.load(), 0);
    }

    #[test]
    fn counter_inc_and_add() {
        let c = Counter::new();
        c.inc();
        c.inc();
        assert_eq!(c.load(), 2);
        c.add(10);
        assert_eq!(c.load(), 12);
    }

    // ── GaugeI64 primitive ────────────────────────────────────────────

    #[test]
    fn gauge_i64_add_set_load() {
        let g = GaugeI64::new();
        assert_eq!(g.load(), 0);
        g.set(100);
        assert_eq!(g.load(), 100);
        g.add(-30);
        assert_eq!(g.load(), 70);
        g.add(5);
        assert_eq!(g.load(), 75);
    }

    #[test]
    fn gauge_i64_negative_values() {
        let g = GaugeI64::new();
        g.set(-50);
        assert_eq!(g.load(), -50);
        g.add(-10);
        assert_eq!(g.load(), -60);
    }

    // ── GaugeU64 primitive ────────────────────────────────────────────

    #[test]
    fn gauge_u64_add() {
        let g = GaugeU64::new();
        g.add(5);
        g.add(3);
        assert_eq!(g.load(), 8);
    }

    #[test]
    fn gauge_u64_fetch_max() {
        let g = GaugeU64::new();
        g.set(10);
        g.fetch_max(5); // 5 < 10, no change
        assert_eq!(g.load(), 10);
        g.fetch_max(20); // 20 > 10, update
        assert_eq!(g.load(), 20);
        g.fetch_max(20); // equal, no change
        assert_eq!(g.load(), 20);
    }

    // ── Log2Histogram reset ───────────────────────────────────────────

    #[test]
    fn histogram_reset_clears_all_state() {
        let h = Log2Histogram::new();
        h.record(100);
        h.record(200);
        h.record(300);
        let snap = h.snapshot();
        assert_eq!(snap.count, 3);

        h.reset();
        let snap2 = h.snapshot();
        assert_eq!(snap2.count, 0);
        assert_eq!(snap2.sum, 0);
        assert_eq!(snap2.min, 0);
        assert_eq!(snap2.max, 0);
    }

    // ── HttpMetrics record + snapshot ─────────────────────────────────

    #[test]
    fn http_metrics_record_response_and_snapshot() {
        let m = HttpMetrics::default();
        m.record_response(200, 1000);
        m.record_response(201, 2000);
        m.record_response(404, 500);
        m.record_response(500, 3000);
        m.record_response(302, 100); // not 2xx/4xx/5xx

        let snap = m.snapshot();
        assert_eq!(snap.requests_total, 5);
        assert_eq!(snap.requests_2xx, 2);
        assert_eq!(snap.requests_4xx, 1);
        assert_eq!(snap.requests_5xx, 1);
        assert_eq!(snap.latency_us.count, 5);
    }

    #[test]
    fn http_metrics_inflight_tracking() {
        let m = HttpMetrics::default();
        m.requests_inflight.add(1);
        m.requests_inflight.add(1);
        m.requests_inflight.add(-1);
        let snap = m.snapshot();
        assert_eq!(snap.requests_inflight, 1);
    }

    // ── DbMetrics snapshot with utilization ───────────────────────────

    #[test]
    fn db_metrics_snapshot_utilization_pct() {
        let m = DbMetrics::default();
        m.pool_count.set(2);
        m.pool_max_connections.set(33);
        m.pool_total_connections.set(2);
        m.pool_active_connections.set(1);
        m.pool_utilization_pct.set(100);
        m.pool_last_sample_us.set(123_456);
        let snap = m.snapshot();
        assert_eq!(snap.pool_count, 2);
        assert_eq!(snap.pool_max_connections, 33);
        assert_eq!(snap.pool_last_sample_us, 123_456);
        assert_eq!(snap.pool_utilization_pct, 100);
    }

    #[test]
    fn db_metrics_snapshot_utilization_zero_total() {
        let m = DbMetrics::default();
        // No background census has published any pressure yet.
        let snap = m.snapshot();
        assert_eq!(snap.pool_utilization_pct, 0);
    }

    #[test]
    fn db_metrics_snapshot_utilization_handles_large_values() {
        let m = DbMetrics::default();

        m.pool_utilization_pct.set(u64::MAX);
        let snap = m.snapshot();
        assert_eq!(snap.pool_utilization_pct, 100);
    }

    // ── SystemMetrics snapshot ────────────────────────────────────────

    #[test]
    fn system_metrics_snapshot_round_trip() {
        let m = SystemMetrics::default();
        m.disk_storage_free_bytes.set(1_000_000);
        m.disk_pressure_level.set(2);
        let snap = m.snapshot();
        assert_eq!(snap.disk_storage_free_bytes, 1_000_000);
        assert_eq!(snap.disk_pressure_level, 2);
    }

    #[test]
    fn labeled_counter_sketch_is_exact_below_capacity() {
        let counters = LabeledCounterMap::with_capacity(4);
        counters.add("alpha", 2);
        counters.add("beta", 3);
        counters.add("alpha", 5);

        let snapshot = counters.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.get("alpha").copied(), Some(7));
        assert_eq!(snapshot.get("beta").copied(), Some(3));

        let summary = counters.summary(4);
        assert_eq!(summary.total, 10);
        assert_eq!(summary.capacity, 4);
        assert_eq!(summary.tracked_labels, 2);
        assert_eq!(summary.entries.len(), 2);
        assert!(summary.entries.iter().all(|entry| entry.error == 0));
        assert!(summary.distinct_labels_estimate >= 2);
        assert!(!summary.distinct_labels_saturated);
    }

    #[test]
    fn labeled_counter_sketch_caps_tracked_labels() {
        let counters = LabeledCounterMap::with_capacity(4);
        for i in 0..50 {
            counters.add(format!("cold-{i}"), 1);
        }

        let snapshot = counters.snapshot();
        assert!(snapshot.len() <= 4);

        let summary = counters.summary(4);
        assert_eq!(summary.total, 50);
        assert_eq!(summary.capacity, 4);
        assert!(summary.tracked_labels <= 4);
        assert!(summary.entries.len() <= 4);
        assert!(summary.distinct_labels_estimate >= 40);
        assert!(summary.not_tracked_labels_estimate > 0);
    }

    #[test]
    fn labeled_counter_sketch_keeps_heavy_hitters_with_error_bound() {
        let counters = LabeledCounterMap::with_capacity(4);
        for i in 0..40 {
            counters.add(format!("cold-{i}"), 1);
        }
        for _ in 0..40 {
            counters.add("hot-a", 1);
        }
        for _ in 0..25 {
            counters.add("hot-b", 1);
        }

        let summary = counters.summary(4);
        let hot_a = summary
            .entries
            .iter()
            .find(|entry| entry.label == "hot-a")
            .expect("hot-a should survive as a heavy hitter");
        let hot_b = summary
            .entries
            .iter()
            .find(|entry| entry.label == "hot-b")
            .expect("hot-b should survive as a heavy hitter");

        assert_eq!(summary.total, 105);
        assert!(hot_a.estimate >= 40);
        assert!(hot_b.estimate >= 25);
        assert!(hot_a.estimate.saturating_sub(40) <= summary.additive_error_bound);
        assert!(hot_b.estimate.saturating_sub(25) <= summary.additive_error_bound);
        assert!(hot_a.error <= summary.additive_error_bound);
        assert!(hot_b.error <= summary.additive_error_bound);
    }

    #[test]
    fn labeled_gauge_map_saturates_and_drops_zero_entries() {
        let gauges = LabeledGaugeMap::default();
        gauges.add("liveness:probe:0", 3);
        gauges.sub("liveness:probe:0", 1);
        gauges.sub("liveness:probe:0", 10);
        assert!(gauges.snapshot().is_empty());
    }

    #[test]
    fn atc_metrics_snapshot_tracks_labeled_counts() {
        let metrics = AtcMetrics::default();

        metrics.record_experience_written("probe", "liveness:probe:0");
        metrics.record_experience_written("probe", "liveness:probe:0");
        metrics.record_experience_resolved("later_activity", "liveness:probe:0");
        metrics.record_sweep("resolution_window", 42_000, 3);
        metrics.record_rollup_refresh(9_000);
        metrics.record_retention_deleted(5);
        metrics.set_kill_switch_enabled(true);
        metrics.record_decision_latency("probe_schedule", 13_000);
        metrics.record_safe_mode_transition(true);
        metrics.record_shadow_event("probe");
        metrics.record_derivation_error("append_experience");

        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.experiences_written_total, 2);
        assert_eq!(snapshot.experiences_resolved_total, 1);
        assert_eq!(
            snapshot.experiences_written_by_kind.get("probe").copied(),
            Some(2)
        );
        assert_eq!(snapshot.experiences_written_by_kind_sketch.total, 2);
        assert_eq!(
            snapshot
                .experiences_written_by_kind_sketch
                .entries
                .first()
                .map(|entry| (entry.label.as_str(), entry.estimate, entry.error)),
            Some(("probe", 2, 0))
        );
        assert_eq!(
            snapshot
                .experiences_resolved_by_outcome
                .get("later_activity")
                .copied(),
            Some(1)
        );
        assert_eq!(snapshot.experiences_resolved_by_outcome_sketch.total, 1);
        assert_eq!(
            snapshot
                .experiences_open_by_stratum
                .get("liveness:probe:0")
                .copied(),
            Some(1)
        );
        assert_eq!(snapshot.kill_switch_enabled_gauge, 1);
        assert_eq!(snapshot.retention_rows_deleted_total, 5);
        assert_eq!(
            snapshot.safe_mode_transitions_total.get("enter").copied(),
            Some(1)
        );
        assert_eq!(snapshot.safe_mode_transitions_total_sketch.total, 1);
        assert_eq!(snapshot.shadow_events_total.get("probe").copied(), Some(1));
        assert_eq!(snapshot.shadow_events_total_sketch.total, 1);
        assert_eq!(
            snapshot
                .derivation_errors_total
                .get("append_experience")
                .copied(),
            Some(1)
        );
        assert_eq!(snapshot.derivation_errors_total_sketch.total, 1);
        assert_eq!(
            snapshot
                .sweep_rows_resolved_total
                .get("resolution_window")
                .copied(),
            Some(3)
        );
        assert_eq!(snapshot.sweep_rows_resolved_total_sketch.total, 3);
        assert_eq!(
            snapshot
                .sweep_duration_micros
                .get("resolution_window")
                .map(|hist| hist.count),
            Some(1)
        );
        assert_eq!(
            snapshot
                .decision_latency_micros
                .get("probe_schedule")
                .map(|hist| hist.count),
            Some(1)
        );
        assert_eq!(snapshot.rollup_refresh_latency_micros.count, 1);
    }

    // ── global_metrics() singleton ────────────────────────────────────

    #[test]
    fn global_metrics_returns_consistent_reference() {
        let gm1 = super::global_metrics();
        let gm2 = super::global_metrics();
        assert!(std::ptr::eq(gm1, gm2));
    }

    // ── A5 (br-bvq1x.1.5): corruption-class metrics ───────────────────

    #[test]
    fn corruption_metrics_record_detection_by_source() {
        let m = CorruptionMetrics::default();
        m.record_detection_at(CorruptionDetectionSource::QuickCheck, 1_000);
        m.record_detection_at(CorruptionDetectionSource::QuickCheck, 2_000);
        m.record_detection_at(CorruptionDetectionSource::IntegrityCheck, 3_000);
        m.record_detection_at(CorruptionDetectionSource::FkCheck, 4_000);

        let snap = m.snapshot();
        assert_eq!(snap.quick_check_failures_total, 2);
        assert_eq!(snap.integrity_check_failures_total, 1);
        assert_eq!(snap.fk_check_failures_total, 1);
        assert_eq!(snap.schema_smoke_failures_total, 0);
        assert_eq!(snap.detections_total, 4);
        // Last detection timestamp tracks the most recent record.
        assert_eq!(snap.last_detection_us, 4_000);
    }

    #[test]
    fn corruption_metrics_record_class_increments_typed_counters() {
        let m = CorruptionMetrics::default();
        // Real corruption classes feed corruption_class_total + the timestamp.
        m.record_class_at("main_db_btree_corruption", 10);
        m.record_class_at("fts_index_corruption", 20);
        m.record_class_at("foreign_key_inconsistency", 30);
        // Transient classes increment their counter but are NOT corruption.
        m.record_class_at("busy_retryable", 40);
        m.record_class_at("pool_exhaustion", 50);
        // Unknown class string is captured separately (drift guard).
        m.record_class_at("some_future_class", 60);

        let snap = m.snapshot();
        assert_eq!(snap.class_main_db_btree_corruption_total, 1);
        assert_eq!(snap.class_fts_index_corruption_total, 1);
        assert_eq!(snap.class_foreign_key_inconsistency_total, 1);
        assert_eq!(snap.class_busy_retryable_total, 1);
        assert_eq!(snap.class_pool_exhaustion_total, 1);
        assert_eq!(snap.class_unknown_total, 1);

        // corruption_class_total counts only the edit-blocking corruption
        // classes (3), not the transient/unknown ones.
        assert_eq!(snap.corruption_class_total, 3);
        // last_classified tracks every record; last_corruption_class only the
        // real-corruption ones (most recent was fk at ts=30).
        assert_eq!(snap.last_classified_us, 60);
        assert_eq!(snap.last_corruption_class_us, 30);
    }

    #[test]
    fn corruption_metrics_snapshot_serializes_with_stable_keys() {
        let m = CorruptionMetrics::default();
        m.record_detection_at(CorruptionDetectionSource::WalShmMismatch, 1);
        m.record_class_at("schema_drift_or_missing_tables", 2);
        let snap = m.snapshot();
        let json = serde_json::to_value(&snap).expect("snapshot serializes");
        assert_eq!(json["wal_shm_mismatch_total"], 1);
        assert_eq!(json["class_schema_drift_or_missing_tables_total"], 1);
        assert_eq!(json["detections_total"], 1);
        assert_eq!(json["corruption_class_total"], 1);
        assert!(json.get("last_detection_us").is_some());
    }

    #[test]
    fn corruption_detection_source_strings_are_stable() {
        assert_eq!(
            CorruptionDetectionSource::QuickCheck.as_str(),
            "quick_check"
        );
        assert_eq!(
            CorruptionDetectionSource::IntegrityCheck.as_str(),
            "integrity_check"
        );
        assert_eq!(
            CorruptionDetectionSource::SchemaSmoke.as_str(),
            "schema_smoke"
        );
        assert_eq!(
            CorruptionDetectionSource::OpenFailure.as_str(),
            "open_failure"
        );
        assert_eq!(
            CorruptionDetectionSource::WalShmMismatch.as_str(),
            "wal_shm_mismatch"
        );
        assert_eq!(CorruptionDetectionSource::FkCheck.as_str(), "fk_check");
        assert_eq!(CorruptionDetectionSource::FtsCheck.as_str(), "fts_check");
    }

    #[test]
    fn global_metrics_snapshot_includes_corruption_section() {
        // The aggregate snapshot must carry the corruption section so it
        // reaches `am robot metrics` / `tooling/metrics_core`.
        let snap = GlobalMetrics::default().snapshot();
        let json = serde_json::to_value(&snap).expect("global snapshot serializes");
        assert!(
            json.get("corruption").is_some(),
            "global metrics snapshot must expose a corruption section"
        );
        assert_eq!(json["corruption"]["detections_total"], 0);
    }
}
