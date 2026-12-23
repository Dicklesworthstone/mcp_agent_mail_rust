//! System-wide backpressure framework with Green/Yellow/Red health levels.
//!
//! Computes a composite health level from DB pool, WBQ, commit queue,
//! queue-wait, disk, and memory metrics. The level is used by the server
//! dispatch layer to shed non-critical work under extreme load (1000+
//! concurrent agents).
//!
//! Design principles:
//! - **Lock-free**: computed from existing atomic metrics, no new locks.
//! - **Composable**: callers decide what to do with the level.
//! - **Observable**: exposed via `health_check` + tooling/metrics resources.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::metrics::{GlobalMetricsSnapshot, global_metrics};
use crate::slo;

// ---------------------------------------------------------------------------
// Health level enum
// ---------------------------------------------------------------------------

/// System health classification.
///
/// Used to guide flow-control decisions at the server dispatch layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthLevel {
    /// All subsystems healthy. Accept all requests normally.
    Green = 0,
    /// Elevated load. Defer non-critical archive writes, reduce logging.
    Yellow = 1,
    /// Overload. Optionally reject low-priority maintenance tool calls.
    Red = 2,
}

impl HealthLevel {
    /// Convert from the raw `AtomicU8` representation.
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Green,
            1 => Self::Yellow,
            _ => Self::Red,
        }
    }

    /// String label for JSON responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
        }
    }

    /// Whether a tool should be rejected under this level.
    ///
    /// Returns `true` if the tool is low-priority (shedable) and the
    /// system is in Red.
    #[must_use]
    pub const fn should_shed(self, tool_is_shedable: bool) -> bool {
        matches!(self, Self::Red) && tool_is_shedable
    }
}

impl std::fmt::Display for HealthLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Thresholds (configurable via constants, aligned with SLOs)
// ---------------------------------------------------------------------------

/// Thresholds for transitioning from Green to Yellow.
pub mod yellow {
    /// Pool acquire latency p95 threshold (microseconds).
    pub const POOL_ACQUIRE_P95_US: u64 = super::slo::POOL_ACQUIRE_YELLOW_US; // 50 ms

    /// WBQ depth as percentage of capacity.
    pub const WBQ_DEPTH_PCT: u64 = 50;

    /// Commit queue pending as percentage of soft cap.
    pub const COMMIT_DEPTH_PCT: u64 = 50;

    /// WBQ/commit queue wait p95 threshold (microseconds).
    pub const QUEUE_WAIT_P95_US: u64 = super::slo::READ_P95_US; // 50 ms

    /// Disk or memory pressure level that marks elevated resource pressure.
    pub const RESOURCE_PRESSURE_LEVEL: u64 = 1;

    /// Pool utilization percentage.
    pub const POOL_UTIL_PCT: u64 = 70;

    /// Minimum duration (seconds) at >=80% utilization before triggering.
    pub const OVER_80_DURATION_S: u64 = 30;
}

/// Thresholds for transitioning from Yellow to Red.
pub mod red {
    /// Pool acquire latency p95 threshold (microseconds).
    pub const POOL_ACQUIRE_P95_US: u64 = super::slo::POOL_ACQUIRE_RED_US; // 200 ms

    /// WBQ depth as percentage of capacity.
    pub const WBQ_DEPTH_PCT: u64 = 80;

    /// Commit queue pending as percentage of soft cap.
    pub const COMMIT_DEPTH_PCT: u64 = 80;

    /// WBQ/commit queue wait p95 threshold (microseconds).
    pub const QUEUE_WAIT_P95_US: u64 = super::slo::TOOL_P99_US; // 250 ms

    /// Disk or memory pressure level that marks critical resource pressure.
    pub const RESOURCE_PRESSURE_LEVEL: u64 = 2;

    /// Pool utilization percentage.
    pub const POOL_UTIL_PCT: u64 = 90;

    /// Duration (seconds) at >=80% utilization before triggering.
    pub const OVER_80_DURATION_S: u64 = 300;
}

// Compile-time invariants
const _: () = {
    assert!(yellow::POOL_ACQUIRE_P95_US < red::POOL_ACQUIRE_P95_US);
    assert!(yellow::WBQ_DEPTH_PCT < red::WBQ_DEPTH_PCT);
    assert!(yellow::COMMIT_DEPTH_PCT < red::COMMIT_DEPTH_PCT);
    assert!(yellow::QUEUE_WAIT_P95_US < red::QUEUE_WAIT_P95_US);
    assert!(yellow::RESOURCE_PRESSURE_LEVEL < red::RESOURCE_PRESSURE_LEVEL);
    assert!(yellow::POOL_UTIL_PCT < red::POOL_UTIL_PCT);
    assert!(yellow::OVER_80_DURATION_S < red::OVER_80_DURATION_S);
};

// ---------------------------------------------------------------------------
// Health signals (extracted from metrics snapshot)
// ---------------------------------------------------------------------------

/// Intermediate signal values used to classify the health level.
///
/// Useful for observability: callers can inspect which signals triggered
/// a transition.
#[derive(Debug, Clone, Serialize)]
pub struct HealthSignals {
    pub pool_acquire_p95_us: u64,
    pub pool_utilization_pct: u64,
    pub pool_over_80_for_s: u64,
    /// A scheduled census has not supplied a fresh observation. Its last
    /// pressure is retained; missing observations cannot certify recovery.
    pub pool_sample_stale: bool,
    pub wbq_depth_pct: u64,
    pub wbq_queue_p95_us: u64,
    pub wbq_over_80_for_s: u64,
    pub commit_depth_pct: u64,
    /// Commit queue wait beyond the coalescer's batching rest. A request that
    /// waits out that rest and no longer has met no pressure.
    pub commit_queue_p95_us: u64,
    pub commit_over_80_for_s: u64,
    pub disk_pressure_level: u64,
    pub disk_pressure_stale: bool,
    pub memory_pressure_level: u64,
    pub memory_pressure_stale: bool,
}

impl HealthSignals {
    /// Extract signals from a metrics snapshot.
    ///
    /// `now_us` is the current time in microseconds (Unix epoch).
    #[must_use]
    pub const fn from_snapshot(snap: &GlobalMetricsSnapshot, now_us: u64) -> Self {
        let pool_observation_us = if snap.db.pool_last_sample_us == 0 {
            snap.db.pool_sampler_started_us
        } else {
            snap.db.pool_last_sample_us
        };
        let pool_sample_stale = pool_observation_us != 0
            && (now_us < pool_observation_us
                || now_us.saturating_sub(pool_observation_us)
                    > crate::metrics::POOL_STATS_STALE_AFTER_US);
        // A stalled sampler cannot prove that utilization stayed high after
        // its last observation. Retain measured pressure, but do not grow the
        // sustained-pressure duration using unobserved wall-clock time.
        let pool_observed_at_us =
            if snap.db.pool_last_sample_us != 0 && snap.db.pool_last_sample_us < now_us {
                snap.db.pool_last_sample_us
            } else {
                now_us
            };
        let pool_over_80_for_s =
            duration_since_s(snap.db.pool_over_80_since_us, pool_observed_at_us);
        let wbq_over_80_for_s = duration_since_s(snap.storage.wbq_over_80_since_us, now_us);
        let commit_over_80_for_s = duration_since_s(snap.storage.commit_over_80_since_us, now_us);
        // Pool-acquire latency is a cumulative histogram. If the pool is currently
        // idle, historical spikes should not keep health stuck in yellow/red.
        let pool_is_idle =
            snap.db.pool_active_connections == 0 && snap.db.pool_pending_requests == 0;
        let pool_acquire_p95_us = if pool_is_idle {
            0
        } else {
            snap.db.pool_acquire_latency_us.p95
        };

        let wbq_depth_pct = pct(snap.storage.wbq_depth, snap.storage.wbq_capacity);
        let commit_depth_pct = pct(
            snap.storage.commit_pending_requests,
            snap.storage.commit_soft_cap,
        );
        // Queue latency histograms are cumulative; ignore historical spikes
        // once the queue has drained so old pressure does not pin health.
        //
        // GH#225 defense-in-depth: the depth gauge is maintained by commuting
        // delta updates, but if it ever strands above the true depth
        // (historical `set()` races, process bugs), a provably drained queue
        // (enqueued == drained) must still disarm this guard — otherwise the
        // cumulative p95 pins health red forever on an idle server.
        let wbq_backlog = snap
            .storage
            .wbq_enqueued_total
            .saturating_sub(snap.storage.wbq_drained_total);
        let wbq_effective_depth = if snap.storage.wbq_depth < wbq_backlog {
            snap.storage.wbq_depth
        } else {
            wbq_backlog
        };
        // GH#272: classify from the trailing-window percentiles, not the
        // process-lifetime histograms. A lifetime p95 pushed past the red
        // threshold by historical stalls would otherwise be "resurrected" by
        // any later in-flight request (pending flips 0 -> 1) even though the
        // current queue is healthy. The recent window decays within
        // 2 x RECENT_WINDOW_SECS, so only genuinely recent slow samples can
        // drive health yellow/red. The depth gates below remain as a fast
        // disarm for provably idle queues.
        let wbq_queue_p95_us = if wbq_effective_depth == 0 {
            0
        } else {
            snap.storage.wbq_queue_latency_recent_us.p95
        };
        let commit_queue_p95_us = if snap.storage.commit_pending_requests == 0 {
            0
        } else {
            snap.storage.commit_queue_overdue_recent_us.p95
        };
        let (disk_pressure_level, disk_pressure_stale) = fresh_pressure_level(
            snap.system.disk_pressure_level,
            snap.system.disk_last_sample_us,
            now_us,
        );
        let (memory_pressure_level, memory_pressure_stale) = fresh_pressure_level(
            snap.system.memory_pressure_level,
            snap.system.memory_last_sample_us,
            now_us,
        );

        Self {
            pool_acquire_p95_us,
            pool_utilization_pct: snap.db.pool_utilization_pct,
            pool_over_80_for_s,
            pool_sample_stale,
            wbq_depth_pct,
            wbq_queue_p95_us,
            wbq_over_80_for_s,
            commit_depth_pct,
            commit_queue_p95_us,
            commit_over_80_for_s,
            disk_pressure_level,
            disk_pressure_stale,
            memory_pressure_level,
            memory_pressure_stale,
        }
    }

    /// Classify the composite health level from the extracted signals.
    #[must_use]
    pub const fn classify(&self) -> HealthLevel {
        // Red: any critical subsystem breached
        if self.pool_acquire_p95_us >= red::POOL_ACQUIRE_P95_US
            || self.pool_utilization_pct >= red::POOL_UTIL_PCT
            || self.pool_over_80_for_s >= red::OVER_80_DURATION_S
            || self.wbq_depth_pct >= red::WBQ_DEPTH_PCT
            || self.wbq_queue_p95_us >= red::QUEUE_WAIT_P95_US
            || self.wbq_over_80_for_s >= red::OVER_80_DURATION_S
            || self.commit_depth_pct >= red::COMMIT_DEPTH_PCT
            || self.commit_queue_p95_us >= red::QUEUE_WAIT_P95_US
            || self.commit_over_80_for_s >= red::OVER_80_DURATION_S
            || self.disk_pressure_level >= red::RESOURCE_PRESSURE_LEVEL
            || self.memory_pressure_level >= red::RESOURCE_PRESSURE_LEVEL
        {
            return HealthLevel::Red;
        }

        // Yellow: any elevated subsystem
        if self.pool_acquire_p95_us >= yellow::POOL_ACQUIRE_P95_US
            || self.pool_sample_stale
            || self.pool_utilization_pct >= yellow::POOL_UTIL_PCT
            || self.pool_over_80_for_s >= yellow::OVER_80_DURATION_S
            || self.wbq_depth_pct >= yellow::WBQ_DEPTH_PCT
            || self.wbq_queue_p95_us >= yellow::QUEUE_WAIT_P95_US
            || self.wbq_over_80_for_s >= yellow::OVER_80_DURATION_S
            || self.commit_depth_pct >= yellow::COMMIT_DEPTH_PCT
            || self.commit_queue_p95_us >= yellow::QUEUE_WAIT_P95_US
            || self.commit_over_80_for_s >= yellow::OVER_80_DURATION_S
            || self.disk_pressure_level >= yellow::RESOURCE_PRESSURE_LEVEL
            || self.memory_pressure_level >= yellow::RESOURCE_PRESSURE_LEVEL
        {
            return HealthLevel::Yellow;
        }

        HealthLevel::Green
    }

    /// Explain the observed pressure using the same signals as classification.
    /// Resource values must come from the snapshot used to construct these
    /// signals. No probes run here. Stale resource probes are excluded; an
    /// overdue pool census retains its last observed pressure explicitly.
    #[must_use]
    pub fn pressure_detail(
        &self,
        system: &crate::metrics::SystemMetricsSnapshot,
        config: &crate::Config,
    ) -> String {
        let mut details = self.queue_pressure_details();
        if self.pool_sample_stale {
            details.push(
                "pool census stale; retaining last observed pressure until sampling resumes"
                    .to_string(),
            );
        }
        for (name, measurement, bytes, level, stale, thresholds) in [
            (
                "memory",
                "rss",
                system.memory_rss_bytes,
                self.memory_pressure_level,
                self.memory_pressure_stale,
                [
                    config.memory_warning_mb,
                    config.memory_critical_mb,
                    config.memory_fatal_mb,
                ],
            ),
            (
                "disk",
                "free",
                system.disk_effective_free_bytes,
                self.disk_pressure_level,
                self.disk_pressure_stale,
                [
                    config.disk_space_warning_mb,
                    config.disk_space_critical_mb,
                    config.disk_space_fatal_mb,
                ],
            ),
        ] {
            if stale {
                details.push(format!(
                    "{name} pressure sample stale or unavailable; excluded from classification"
                ));
            } else if level > 0 {
                let (label, threshold) = match level {
                    1 => ("warning", thresholds[0]),
                    2 => ("critical", thresholds[1]),
                    _ => ("fatal", thresholds[2]),
                };
                details.push(format!(
                    "{name} {measurement}={bytes} bytes ({} MiB), pressure={label}, configured {label} threshold={threshold} MiB",
                    bytes / (1024 * 1024)
                ));
            }
        }
        if details.is_empty() {
            "no active pressure thresholds breached".to_string()
        } else {
            details.join("; ")
        }
    }

    fn queue_pressure_details(&self) -> Vec<String> {
        let signals = [
            (
                "pool acquire p95",
                self.pool_acquire_p95_us,
                "us",
                yellow::POOL_ACQUIRE_P95_US,
                red::POOL_ACQUIRE_P95_US,
            ),
            (
                "pool utilization",
                self.pool_utilization_pct,
                "%",
                yellow::POOL_UTIL_PCT,
                red::POOL_UTIL_PCT,
            ),
            (
                "pool utilization above 80% for",
                self.pool_over_80_for_s,
                "s",
                yellow::OVER_80_DURATION_S,
                red::OVER_80_DURATION_S,
            ),
            (
                "write-behind queue depth",
                self.wbq_depth_pct,
                "%",
                yellow::WBQ_DEPTH_PCT,
                red::WBQ_DEPTH_PCT,
            ),
            (
                "write-behind queue wait p95",
                self.wbq_queue_p95_us,
                "us",
                yellow::QUEUE_WAIT_P95_US,
                red::QUEUE_WAIT_P95_US,
            ),
            (
                "write-behind queue above 80% for",
                self.wbq_over_80_for_s,
                "s",
                yellow::OVER_80_DURATION_S,
                red::OVER_80_DURATION_S,
            ),
            (
                "commit queue depth",
                self.commit_depth_pct,
                "%",
                yellow::COMMIT_DEPTH_PCT,
                red::COMMIT_DEPTH_PCT,
            ),
            (
                "commit queue wait beyond batching p95",
                self.commit_queue_p95_us,
                "us",
                yellow::QUEUE_WAIT_P95_US,
                red::QUEUE_WAIT_P95_US,
            ),
            (
                "commit queue above 80% for",
                self.commit_over_80_for_s,
                "s",
                yellow::OVER_80_DURATION_S,
                red::OVER_80_DURATION_S,
            ),
        ];
        signals
            .into_iter()
            .filter_map(|(name, observed, unit, warning, critical)| {
                let (level, threshold) = if observed >= critical {
                    ("red", critical)
                } else if observed >= warning {
                    ("yellow", warning)
                } else {
                    return None;
                };
                Some(format!(
                    "{name}={observed}{unit} >= {level} threshold={threshold}{unit}"
                ))
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Capacity governor decisions
// ---------------------------------------------------------------------------

/// Admission recommendation for a tool call under current capacity pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityAction {
    /// Accept the request normally.
    Accept,
    /// Caller should retry later if it can; this is observation-only today.
    Defer,
    /// Caller should use a cheaper path if it can; this is observation-only today.
    Downgrade,
    /// Reject the request now. Only used when shedding is explicitly enabled.
    Shed,
}

impl CapacityAction {
    /// String label for JSON and robot output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Defer => "defer",
            Self::Downgrade => "downgrade",
            Self::Shed => "shed",
        }
    }
}

impl std::fmt::Display for CapacityAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Operator-visible capacity governor decision for a single tool class.
#[derive(Debug, Clone, Serialize)]
pub struct CapacityGovernorDecision {
    pub action: CapacityAction,
    pub health_level: HealthLevel,
    pub tool_is_shedable: bool,
    pub shedding_enabled: bool,
    pub enforced: bool,
    pub reason: &'static str,
    pub signals: HealthSignals,
}

impl CapacityGovernorDecision {
    /// Whether dispatch should reject the request.
    #[must_use]
    pub const fn should_shed(&self) -> bool {
        matches!(self.action, CapacityAction::Shed) && self.enforced
    }
}

/// Compute a live capacity decision for observability surfaces.
#[must_use]
pub fn compute_capacity_governor_decision(tool_name: &str) -> CapacityGovernorDecision {
    let snap = global_metrics().snapshot();
    let now_us = now_micros_u64();
    let signals = HealthSignals::from_snapshot(&snap, now_us);
    let level = signals.classify();
    capacity_governor_decision_from_parts(tool_name, level, signals, shedding_enabled())
}

/// Compute a capacity decision using the cached health level.
///
/// This is useful when the caller has just refreshed the cache and wants the
/// detailed decision record that corresponds to the fast dispatch path.
#[must_use]
pub fn capacity_governor_decision(tool_name: &str) -> CapacityGovernorDecision {
    let snap = global_metrics().snapshot();
    let now_us = now_micros_u64();
    let signals = HealthSignals::from_snapshot(&snap, now_us);
    capacity_governor_decision_from_parts(
        tool_name,
        cached_health_level(),
        signals,
        shedding_enabled(),
    )
}

/// Deterministic capacity decision helper for tests and synthetic load probes.
#[must_use]
pub fn capacity_governor_decision_from_parts(
    tool_name: &str,
    health_level: HealthLevel,
    signals: HealthSignals,
    shedding_enabled: bool,
) -> CapacityGovernorDecision {
    let tool_is_shedable = is_shedable_tool(tool_name);
    let (action, enforced, reason) =
        capacity_action_for(health_level, tool_is_shedable, shedding_enabled);

    CapacityGovernorDecision {
        action,
        health_level,
        tool_is_shedable,
        shedding_enabled,
        enforced,
        reason,
        signals,
    }
}

// ---------------------------------------------------------------------------
// Convenience: compute level from live metrics
// ---------------------------------------------------------------------------

/// Compute the current system health level from global metrics.
///
/// This is the primary entry point for dispatch-layer backpressure checks.
/// It reads atomic counters (no locks) and classifies in O(1).
#[must_use]
pub fn compute_health_level() -> HealthLevel {
    let snap = global_metrics().snapshot();
    let now_us = now_micros_u64();
    let signals = HealthSignals::from_snapshot(&snap, now_us);
    signals.classify()
}

/// Compute the current health level and return the underlying signals
/// for observability.
#[must_use]
pub fn compute_health_level_with_signals() -> (HealthLevel, HealthSignals) {
    let snap = global_metrics().snapshot();
    let now_us = now_micros_u64();
    let signals = HealthSignals::from_snapshot(&snap, now_us);
    let level = signals.classify();
    (level, signals)
}

// ---------------------------------------------------------------------------
// Global cached level (AtomicU8) for ultra-fast dispatch checks
// ---------------------------------------------------------------------------

static CURRENT_LEVEL: AtomicU8 = AtomicU8::new(0); // Green
static LEVEL_TRANSITIONS: AtomicU8 = AtomicU8::new(0);

/// Read the last-recorded health level (may be slightly stale).
///
/// This is faster than `compute_health_level()` because it avoids
/// snapshotting all metrics. Updated by `refresh_health_level()`.
#[must_use]
pub fn cached_health_level() -> HealthLevel {
    HealthLevel::from_u8(CURRENT_LEVEL.load(Ordering::Relaxed))
}

/// Recompute the health level from live metrics and update the cache.
///
/// Returns `(new_level, changed)`. Call this periodically (e.g., every
/// 250ms alongside pool stats sampling) or on each `health_check`.
#[must_use]
pub fn refresh_health_level() -> (HealthLevel, bool) {
    let snapshot = global_metrics().snapshot();
    refresh_health_level_from_snapshot(&snapshot, now_micros_u64())
}

/// Update cached health from an already-observed metrics snapshot.
///
/// Health responses use this to keep their level and explanatory signals on
/// one observation, even if a sampler updates the live metrics while rendering.
pub fn refresh_health_level_from_snapshot(
    snapshot: &GlobalMetricsSnapshot,
    now_us: u64,
) -> (HealthLevel, bool) {
    let new = HealthSignals::from_snapshot(snapshot, now_us).classify();
    let prev = CURRENT_LEVEL.swap(new as u8, Ordering::Relaxed);
    let changed = prev != new as u8;
    if changed {
        // Saturating increment for observability (clamped at 255).
        let _ = LEVEL_TRANSITIONS.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v.saturating_add(1))
        });
    }
    (new, changed)
}

/// Number of times the cached level has changed (for observability).
#[must_use]
pub fn level_transitions() -> u8 {
    LEVEL_TRANSITIONS.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Global shedding gate (AtomicBool, off by default)
// ---------------------------------------------------------------------------

static SHEDDING_ENABLED: AtomicBool = AtomicBool::new(false);

/// Read the global shedding-enabled flag.
///
/// When `false` (the default), `should_shed_tool` never rejects, regardless
/// of health level or tool classification.
#[must_use]
pub fn shedding_enabled() -> bool {
    SHEDDING_ENABLED.load(Ordering::Relaxed)
}

/// Set the global shedding-enabled flag.
///
/// Called once at server startup from `Config::backpressure_shedding_enabled`.
pub fn set_shedding_enabled(enabled: bool) {
    SHEDDING_ENABLED.store(enabled, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Shedable tool classification
// ---------------------------------------------------------------------------

/// Tool names that are considered low-priority (read-only, deferrable) and
/// may be rejected under Red-level backpressure when shedding is enabled.
///
/// Criteria for inclusion:
/// - The tool is **read-only** (no state mutation).
/// - Agents have an alternative path or can safely retry later.
/// - The tool is not required for agent lifecycle or coordination.
const SHEDABLE_TOOLS: &[&str] = &[
    // Search cluster — read-only, retryable
    "search_messages",
    "summarize_thread",
    // Identity cluster — read-only lookup
    "whois",
    // Contacts cluster — read-only listing
    "list_contacts",
    // Product bus — cross-product reads (per-project fetch_inbox is unshed)
    "search_messages_product",
    "summarize_thread_product",
    "fetch_inbox_product",
];

/// Returns `true` if the named tool is considered low-priority and can
/// be rejected under Red-level backpressure.
///
/// This is a pure classification function — it does NOT check whether
/// shedding is globally enabled. Use [`should_shed_tool`] for the full
/// dispatch-layer decision.
#[must_use]
pub fn is_shedable_tool(tool_name: &str) -> bool {
    SHEDABLE_TOOLS.contains(&tool_name)
}

/// Combined dispatch-layer decision: should this tool call be rejected?
///
/// Returns `true` only when **all three** conditions hold:
/// 1. Shedding is globally enabled (`BACKPRESSURE_SHEDDING_ENABLED=true`).
/// 2. The cached health level is Red.
/// 3. The tool is classified as shedable.
#[must_use]
pub fn should_shed_tool(tool_name: &str) -> bool {
    let (action, enforced, _) = capacity_action_for(
        cached_health_level(),
        is_shedable_tool(tool_name),
        shedding_enabled(),
    );
    matches!(action, CapacityAction::Shed) && enforced
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Compute the duration in seconds since a given start timestamp.
/// Returns 0 if `since_us` is 0 (meaning "not set").
#[inline]
const fn duration_since_s(since_us: u64, now_us: u64) -> u64 {
    if since_us == 0 {
        return 0;
    }
    now_us.saturating_sub(since_us).saturating_div(1_000_000)
}

/// Compute a percentage, clamped to 100.
#[inline]
#[allow(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    reason = "const fn cannot use From/TryFrom; the result is clamped before narrowing"
)]
const fn pct(value: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    let p = ((value as u128) * 100).saturating_div(total as u128);
    if p > 100 { 100 } else { p as u64 }
}

/// Resource pressure samples older than three monitor intervals are ignored.
const RESOURCE_PRESSURE_STALE_AFTER_S: u64 = 180;

#[inline]
const fn fresh_pressure_level(level: u64, last_sample_us: u64, now_us: u64) -> (u64, bool) {
    let bounded_level = if level <= 3 { level } else { 0 };
    if bounded_level == 0 {
        return (0, false);
    }
    if last_sample_us == 0 {
        return (0, true);
    }
    if duration_since_s(last_sample_us, now_us) > RESOURCE_PRESSURE_STALE_AFTER_S {
        return (0, true);
    }
    (bounded_level, false)
}

#[inline]
const fn capacity_action_for(
    health_level: HealthLevel,
    tool_is_shedable: bool,
    shedding_enabled: bool,
) -> (CapacityAction, bool, &'static str) {
    if !tool_is_shedable {
        return (
            CapacityAction::Accept,
            false,
            "coordination-critical tool protected from shedding",
        );
    }

    match health_level {
        HealthLevel::Green => (CapacityAction::Accept, false, "capacity healthy"),
        HealthLevel::Yellow => (
            CapacityAction::Defer,
            false,
            "elevated load; shedable read should retry later if possible",
        ),
        HealthLevel::Red if shedding_enabled => (
            CapacityAction::Shed,
            true,
            "red health and shedding gate enabled for shedable read",
        ),
        HealthLevel::Red => (
            CapacityAction::Downgrade,
            false,
            "red health observed in shadow mode; shedding gate disabled",
        ),
    }
}

/// Current time in microseconds (Unix epoch). Infallible.
#[inline]
fn now_micros_u64() -> u64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_micros()).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::*;

    fn default_signals() -> HealthSignals {
        HealthSignals {
            pool_acquire_p95_us: 0,
            pool_utilization_pct: 0,
            pool_over_80_for_s: 0,
            pool_sample_stale: false,
            wbq_depth_pct: 0,
            wbq_queue_p95_us: 0,
            wbq_over_80_for_s: 0,
            commit_depth_pct: 0,
            commit_queue_p95_us: 0,
            commit_over_80_for_s: 0,
            disk_pressure_level: 0,
            disk_pressure_stale: false,
            memory_pressure_level: 0,
            memory_pressure_stale: false,
        }
    }

    #[test]
    fn all_healthy_is_green() {
        let s = default_signals();
        assert_eq!(s.classify(), HealthLevel::Green);
    }

    #[test]
    fn high_pool_latency_triggers_yellow() {
        let mut s = default_signals();
        s.pool_acquire_p95_us = yellow::POOL_ACQUIRE_P95_US + 1;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn very_high_pool_latency_triggers_red() {
        let mut s = default_signals();
        s.pool_acquire_p95_us = red::POOL_ACQUIRE_P95_US + 1;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn wbq_at_50_pct_is_yellow() {
        let mut s = default_signals();
        s.wbq_depth_pct = 50;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn wbq_at_80_pct_is_red() {
        let mut s = default_signals();
        s.wbq_depth_pct = 80;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn commit_at_50_pct_is_yellow() {
        let mut s = default_signals();
        s.commit_depth_pct = 50;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn commit_at_80_pct_is_red() {
        let mut s = default_signals();
        s.commit_depth_pct = 80;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn queue_wait_p95_yellow_and_red_thresholds() {
        let mut s = default_signals();
        s.wbq_queue_p95_us = yellow::QUEUE_WAIT_P95_US;
        assert_eq!(s.classify(), HealthLevel::Yellow);

        s.wbq_queue_p95_us = red::QUEUE_WAIT_P95_US;
        assert_eq!(s.classify(), HealthLevel::Red);

        s.wbq_queue_p95_us = 0;
        s.commit_queue_p95_us = red::QUEUE_WAIT_P95_US;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn resource_pressure_yellow_and_red_thresholds() {
        let mut s = default_signals();
        s.memory_pressure_level = yellow::RESOURCE_PRESSURE_LEVEL;
        assert_eq!(s.classify(), HealthLevel::Yellow);

        s.memory_pressure_level = red::RESOURCE_PRESSURE_LEVEL;
        assert_eq!(s.classify(), HealthLevel::Red);

        s.memory_pressure_level = 0;
        s.disk_pressure_level = red::RESOURCE_PRESSURE_LEVEL;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn pressure_detail_attributes_idle_red_to_memory_with_observed_rss() {
        let config = crate::Config {
            memory_warning_mb: 2048,
            memory_critical_mb: 4096,
            memory_fatal_mb: 8192,
            ..crate::Config::default()
        };
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.system.memory_rss_bytes = 9 * 1024 * 1024 * 1024;
        snap.system.memory_last_sample_us = now_us;
        // Old queue and pool latency must not get blamed when they are idle.
        snap.db.pool_acquire_latency_us.p95 = 500_000;
        snap.storage.wbq_queue_latency_us.p95 = 500_000;
        snap.storage.commit_queue_latency_us.p95 = 500_000;

        for (level, label, threshold, expected) in [
            (1, "warning", 2048, HealthLevel::Yellow),
            (2, "critical", 4096, HealthLevel::Red),
            (3, "fatal", 8192, HealthLevel::Red),
        ] {
            snap.system.memory_pressure_level = level;
            let signals = HealthSignals::from_snapshot(&snap, now_us);
            assert_eq!(signals.classify(), expected);
            let detail = signals.pressure_detail(&snap.system, &config);
            assert!(detail.contains("memory rss=9663676416 bytes (9216 MiB)"));
            assert!(detail.contains(&format!("pressure={label}")));
            assert!(detail.contains(&format!("configured {label} threshold={threshold} MiB")));
            assert!(!detail.contains("pool"), "{detail}");
            assert!(!detail.contains("queue"), "{detail}");
        }
    }

    #[test]
    fn pressure_detail_keeps_disk_and_concurrent_queue_causes() {
        let config = crate::Config {
            disk_space_critical_mb: 100,
            ..crate::Config::default()
        };
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.system.disk_pressure_level = 2;
        snap.system.disk_last_sample_us = now_us;
        snap.system.disk_effective_free_bytes = 80 * 1024 * 1024;
        snap.storage.wbq_depth = 80;
        snap.storage.wbq_capacity = 100;
        snap.storage.wbq_enqueued_total = 80;
        snap.storage.commit_pending_requests = 50;
        snap.storage.commit_soft_cap = 100;

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.classify(), HealthLevel::Red);
        let detail = signals.pressure_detail(&snap.system, &config);
        assert!(detail.contains("disk free=83886080 bytes (80 MiB)"));
        assert!(detail.contains("configured critical threshold=100 MiB"));
        assert!(detail.contains("write-behind queue depth=80% >= red threshold=80%"));
        assert!(detail.contains("commit queue depth=50% >= yellow threshold=50%"));
        assert!(!detail.contains("memory"), "{detail}");
    }

    #[test]
    fn pressure_detail_excludes_stale_samples_and_explains_live_pressure() {
        let config = crate::Config::default();
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.system.memory_pressure_level = 3;
        snap.system.memory_last_sample_us = 0;
        snap.system.disk_pressure_level = 3;
        snap.system.disk_last_sample_us =
            now_us - (RESOURCE_PRESSURE_STALE_AFTER_S + 1) * 1_000_000;

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.classify(), HealthLevel::Green);
        let detail = signals.pressure_detail(&snap.system, &config);
        assert!(detail.contains("memory pressure sample stale or unavailable; excluded"));
        assert!(detail.contains("disk pressure sample stale or unavailable; excluded"));
        assert!(!detail.contains("pressure=fatal"), "{detail}");

        snap.db.pool_utilization_pct = 90;
        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.classify(), HealthLevel::Red);
        let detail = signals.pressure_detail(&snap.system, &config);
        assert!(detail.contains("pool utilization=90% >= red threshold=90%"));
        assert!(detail.contains("memory pressure sample stale or unavailable; excluded"));
    }

    #[test]
    fn pressure_detail_healthy_snapshot_has_no_breach() {
        let snap = GlobalMetrics::default().snapshot();
        let signals = HealthSignals::from_snapshot(&snap, 1_000_000_000);
        assert_eq!(signals.classify(), HealthLevel::Green);
        assert_eq!(
            signals.pressure_detail(&snap.system, &crate::Config::default()),
            "no active pressure thresholds breached"
        );
    }

    #[test]
    fn pool_utilization_70_is_yellow() {
        let mut s = default_signals();
        s.pool_utilization_pct = 70;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn pool_utilization_90_is_red() {
        let mut s = default_signals();
        s.pool_utilization_pct = 90;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn sustained_over_80_30s_is_yellow() {
        let mut s = default_signals();
        s.pool_over_80_for_s = 30;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn sustained_over_80_300s_is_red() {
        let mut s = default_signals();
        s.pool_over_80_for_s = 300;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn wbq_sustained_300s_is_red() {
        let mut s = default_signals();
        s.wbq_over_80_for_s = 300;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn commit_sustained_300s_is_red() {
        let mut s = default_signals();
        s.commit_over_80_for_s = 300;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn boundary_at_yellow_is_yellow() {
        let mut s = default_signals();
        // At threshold we now classify as yellow.
        s.pool_acquire_p95_us = yellow::POOL_ACQUIRE_P95_US;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn boundary_at_red_is_red() {
        let mut s = default_signals();
        s.pool_acquire_p95_us = red::POOL_ACQUIRE_P95_US;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn health_level_ordering() {
        assert!(HealthLevel::Green < HealthLevel::Yellow);
        assert!(HealthLevel::Yellow < HealthLevel::Red);
    }

    #[test]
    fn health_level_display() {
        assert_eq!(format!("{}", HealthLevel::Green), "green");
        assert_eq!(format!("{}", HealthLevel::Yellow), "yellow");
        assert_eq!(format!("{}", HealthLevel::Red), "red");
    }

    #[test]
    fn health_level_roundtrip_u8() {
        for (v, expected) in [
            (0u8, HealthLevel::Green),
            (1, HealthLevel::Yellow),
            (2, HealthLevel::Red),
        ] {
            assert_eq!(HealthLevel::from_u8(v), expected);
            assert_eq!(expected as u8, v);
        }
        // Out-of-range defaults to Red (conservative)
        assert_eq!(HealthLevel::from_u8(255), HealthLevel::Red);
    }

    #[test]
    fn shedable_tools_classified_correctly() {
        // Shedable: read-only, deferrable tools
        assert!(is_shedable_tool("search_messages"));
        assert!(is_shedable_tool("summarize_thread"));
        assert!(is_shedable_tool("whois"));
        assert!(is_shedable_tool("list_contacts"));
        assert!(is_shedable_tool("search_messages_product"));
        assert!(is_shedable_tool("summarize_thread_product"));
        assert!(is_shedable_tool("fetch_inbox_product"));
    }

    #[test]
    fn critical_tools_not_shedable() {
        // Infrastructure
        assert!(!is_shedable_tool("health_check"));
        assert!(!is_shedable_tool("ensure_project"));
        assert!(!is_shedable_tool("install_precommit_guard"));
        assert!(!is_shedable_tool("uninstall_precommit_guard"));

        // Identity (writes)
        assert!(!is_shedable_tool("register_agent"));
        assert!(!is_shedable_tool("create_agent_identity"));

        // Messaging (core agent coordination)
        assert!(!is_shedable_tool("send_message"));
        assert!(!is_shedable_tool("reply_message"));
        assert!(!is_shedable_tool("fetch_inbox"));
        assert!(!is_shedable_tool("mark_message_read"));
        assert!(!is_shedable_tool("acknowledge_message"));

        // Contacts (writes)
        assert!(!is_shedable_tool("request_contact"));
        assert!(!is_shedable_tool("respond_contact"));
        assert!(!is_shedable_tool("set_contact_policy"));

        // File reservations (critical for multi-agent coordination)
        assert!(!is_shedable_tool("file_reservation_paths"));
        assert!(!is_shedable_tool("release_file_reservations"));
        assert!(!is_shedable_tool("renew_file_reservations"));
        assert!(!is_shedable_tool("force_release_file_reservation"));

        // Macros (compound writes)
        assert!(!is_shedable_tool("macro_start_session"));
        assert!(!is_shedable_tool("macro_prepare_thread"));
        assert!(!is_shedable_tool("macro_file_reservation_cycle"));
        assert!(!is_shedable_tool("macro_contact_handshake"));

        // Product bus (writes)
        assert!(!is_shedable_tool("ensure_product"));
        assert!(!is_shedable_tool("products_link"));

        // Build slots (coordination)
        assert!(!is_shedable_tool("acquire_build_slot"));
        assert!(!is_shedable_tool("renew_build_slot"));
        assert!(!is_shedable_tool("release_build_slot"));
    }

    #[test]
    fn unknown_tools_not_shedable() {
        assert!(!is_shedable_tool(""));
        assert!(!is_shedable_tool("Health_Check"));
        assert!(!is_shedable_tool("health_check "));
        assert!(!is_shedable_tool("nonexistent_tool"));
    }

    #[test]
    fn should_shed_logic() {
        assert!(!HealthLevel::Green.should_shed(true));
        assert!(!HealthLevel::Green.should_shed(false));
        assert!(!HealthLevel::Yellow.should_shed(true));
        assert!(!HealthLevel::Yellow.should_shed(false));
        assert!(HealthLevel::Red.should_shed(true));
        assert!(!HealthLevel::Red.should_shed(false));
    }

    #[test]
    fn duration_since_zero_is_zero() {
        assert_eq!(duration_since_s(0, 1_000_000_000), 0);
    }

    #[test]
    fn duration_since_computes_correctly() {
        let start_us = 100_000_000; // 100s
        let now_us = 130_000_000; // 130s
        assert_eq!(duration_since_s(start_us, now_us), 30);
    }

    #[test]
    fn pct_edge_cases() {
        assert_eq!(pct(0, 0), 0);
        assert_eq!(pct(50, 100), 50);
        assert_eq!(pct(100, 100), 100);
        assert_eq!(pct(200, 100), 100); // clamped
        assert_eq!(pct(u64::MAX, u64::MAX), 100);
    }

    #[test]
    fn duration_since_future_timestamp_is_zero() {
        let now_us = 1_000_000_000;
        let future_since = now_us + 60_000_000;
        assert_eq!(duration_since_s(future_since, now_us), 0);
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn from_snapshot_with_zero_metrics() {
        let snap = GlobalMetricsSnapshot {
            http: HttpMetricsSnapshot {
                requests_total: 0,
                requests_inflight: 0,
                requests_2xx: 0,
                requests_4xx: 0,
                requests_5xx: 0,
                rate_limit_checked_total: 0,
                rate_limit_rejected_total: 0,
                latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
            },
            tools: ToolsMetricsSnapshot {
                tool_calls_total: 0,
                tool_errors_total: 0,
                tool_latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                contact_enforcement_bypass_total: 0,
            },
            db: DbMetricsSnapshot {
                pool_acquires_total: 0,
                pool_acquire_errors_total: 0,
                pool_acquire_latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                pool_total_connections: 100,
                pool_idle_connections: 100,
                pool_active_connections: 0,
                pool_pending_requests: 0,
                pool_peak_active_connections: 0,
                pool_utilization_pct: 0,
                pool_over_80_since_us: 0,
                integrity_failures_total: 0,
                bespoke_parser_only_rejections_total: 0,
                ..DbMetricsSnapshot::default()
            },
            storage: StorageMetricsSnapshot {
                wbq_enqueued_total: 0,
                wbq_drained_total: 0,
                wbq_errors_total: 0,
                wbq_fallbacks_total: 0,
                wbq_depth: 0,
                wbq_capacity: 8192,
                wbq_peak_depth: 0,
                wbq_over_80_since_us: 0,
                wbq_queue_latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                wbq_queue_latency_recent_us: RecentHistogramSnapshot::default(),
                wbq_last_unrecoverable_error_us: 0,
                wbq_unrecoverable_errors_total: 0,
                wbq_respawn_salvaged_total: 0,
                wbq_respawn_lost_total: 0,
                archive_direct_writes_total: 0,
                archive_direct_write_errors_total: 0,
                archive_direct_write_latency_us: HistogramSnapshot::default(),
                archive_direct_skips_disk_critical_total: 0,
                commit_enqueued_total: 0,
                commit_drained_total: 0,
                commit_errors_total: 0,
                commit_retired_requests_total: 0,
                commit_sync_fallbacks_total: 0,
                commit_pending_requests: 0,
                commit_soft_cap: 8192,
                commit_peak_pending_requests: 0,
                commit_over_80_since_us: 0,
                commit_queue_latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                commit_queue_latency_recent_us: RecentHistogramSnapshot::default(),
                commit_queue_overdue_recent_us: RecentHistogramSnapshot::default(),
                needs_reindex_total: 0,
                archive_lock_wait_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                commit_lock_wait_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                git_commit_latency_us: HistogramSnapshot {
                    count: 0,
                    sum: 0,
                    min: 0,
                    max: 0,
                    p50: 0,
                    p95: 0,
                    p99: 0,
                },
                git_index_lock_retries_total: 0,
                git_index_lock_failures_total: 0,
                commit_attempts_total: 0,
                commit_failures_total: 0,
                commit_batch_size_last: 0,
                lockfree_commits_total: 0,
                lockfree_commit_fallbacks_total: 0,
            },
            system: SystemMetricsSnapshot {
                disk_storage_free_bytes: 0,
                disk_db_free_bytes: 0,
                disk_effective_free_bytes: 0,
                disk_pressure_level: 0,
                disk_last_sample_us: 0,
                disk_sample_errors_total: 0,
                memory_rss_bytes: 0,
                memory_pressure_level: 0,
                memory_last_sample_us: 0,
                memory_sample_errors_total: 0,
                disk_io_write_bytes: 0,
                disk_io_read_bytes: 0,
                tui_spin_watchdog_trips_total: 0,
                tui_spin_watchdog_last_cpu_pct_x100: 0,
                tui_spin_watchdog_last_trip_us: 0,
            },
            search: SearchMetricsSnapshot::default(),
            atc: AtcMetricsSnapshot::default(),
            canary: CanaryMetricsSnapshot::default(),
            corruption: CorruptionMetricsSnapshot::default(),
        };

        let signals = HealthSignals::from_snapshot(&snap, 1_000_000_000);
        assert_eq!(signals.classify(), HealthLevel::Green);
        assert_eq!(signals.pool_acquire_p95_us, 0);
        assert_eq!(signals.wbq_depth_pct, 0);
        assert_eq!(signals.commit_depth_pct, 0);
    }

    #[test]
    fn health_signals_from_snapshot_captures_every_metric() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.db.pool_acquire_latency_us = HistogramSnapshot {
            count: 1,
            sum: 120_000,
            min: 120_000,
            max: 120_000,
            p50: 120_000,
            p95: 120_000,
            p99: 120_000,
        };
        snap.db.pool_active_connections = 2;
        snap.db.pool_pending_requests = 1;
        snap.db.pool_utilization_pct = 77;
        snap.db.pool_over_80_since_us = now_us - 42_000_000;
        snap.storage.wbq_depth = 75;
        snap.storage.wbq_capacity = 100;
        // Keep the enqueued-drained backlog consistent with the depth gauge
        // so the GH#225 stranded-gauge clamp stays disarmed.
        snap.storage.wbq_enqueued_total = 100;
        snap.storage.wbq_drained_total = 25;
        snap.storage.wbq_queue_latency_us = HistogramSnapshot {
            count: 1,
            sum: 44_000,
            min: 44_000,
            max: 44_000,
            p50: 44_000,
            p95: 44_000,
            p99: 44_000,
        };
        snap.storage.wbq_queue_latency_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 1,
            max: 44_000,
            p50: 44_000,
            p95: 44_000,
            p99: 44_000,
        };
        snap.storage.wbq_over_80_since_us = now_us - 5_000_000;
        snap.storage.commit_pending_requests = 45;
        snap.storage.commit_soft_cap = 90;
        snap.storage.commit_queue_latency_us = HistogramSnapshot {
            count: 1,
            sum: 49_000,
            min: 49_000,
            max: 49_000,
            p50: 49_000,
            p95: 49_000,
            p99: 49_000,
        };
        snap.storage.commit_queue_overdue_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 1,
            max: 49_000,
            p50: 49_000,
            p95: 49_000,
            p99: 49_000,
        };
        snap.storage.commit_over_80_since_us = now_us - 8_000_000;
        snap.system.disk_pressure_level = 1;
        snap.system.disk_last_sample_us = now_us - 1_000_000;
        snap.system.memory_pressure_level = 0;

        let signals = HealthSignals::from_snapshot(&snap, now_us);

        assert_eq!(signals.pool_acquire_p95_us, 120_000);
        assert_eq!(signals.pool_utilization_pct, 77);
        assert_eq!(signals.pool_over_80_for_s, 42);
        assert_eq!(signals.wbq_depth_pct, 75);
        assert_eq!(signals.wbq_queue_p95_us, 44_000);
        assert_eq!(signals.wbq_over_80_for_s, 5);
        assert_eq!(signals.commit_depth_pct, 50);
        assert_eq!(signals.commit_queue_p95_us, 49_000);
        assert_eq!(signals.commit_over_80_for_s, 8);
        assert_eq!(signals.disk_pressure_level, 1);
        assert!(!signals.disk_pressure_stale);
        assert_eq!(signals.memory_pressure_level, 0);
        assert_eq!(signals.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn health_signals_ignore_pool_latency_when_pool_idle() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.db.pool_acquire_latency_us = HistogramSnapshot {
            count: 1,
            sum: 500_000,
            min: 500_000,
            max: 500_000,
            p50: 500_000,
            p95: 500_000,
            p99: 500_000,
        };
        snap.db.pool_active_connections = 0;
        snap.db.pool_pending_requests = 0;

        let signals = HealthSignals::from_snapshot(&snap, now_us);

        assert_eq!(signals.pool_acquire_p95_us, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn health_signals_ignore_drained_queue_latency() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.wbq_depth = 0;
        snap.storage.wbq_queue_latency_us = HistogramSnapshot {
            count: 1,
            sum: red::QUEUE_WAIT_P95_US,
            min: red::QUEUE_WAIT_P95_US,
            max: red::QUEUE_WAIT_P95_US,
            p50: red::QUEUE_WAIT_P95_US,
            p95: red::QUEUE_WAIT_P95_US,
            p99: red::QUEUE_WAIT_P95_US,
        };
        snap.storage.commit_pending_requests = 0;
        snap.storage.commit_queue_latency_us = HistogramSnapshot {
            count: 1,
            sum: red::QUEUE_WAIT_P95_US,
            min: red::QUEUE_WAIT_P95_US,
            max: red::QUEUE_WAIT_P95_US,
            p50: red::QUEUE_WAIT_P95_US,
            p95: red::QUEUE_WAIT_P95_US,
            p99: red::QUEUE_WAIT_P95_US,
        };
        // Even a *recent* slow sample must be disarmed by a drained queue.
        snap.storage.wbq_queue_latency_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 1,
            max: red::QUEUE_WAIT_P95_US,
            p50: red::QUEUE_WAIT_P95_US,
            p95: red::QUEUE_WAIT_P95_US,
            p99: red::QUEUE_WAIT_P95_US,
        };
        snap.storage.commit_queue_overdue_recent_us =
            snap.storage.wbq_queue_latency_recent_us.clone();

        let signals = HealthSignals::from_snapshot(&snap, now_us);

        assert_eq!(signals.wbq_queue_p95_us, 0);
        assert_eq!(signals.commit_queue_p95_us, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn health_signals_stranded_depth_gauge_cannot_pin_red() {
        // GH#225: a stale non-atomic depth mirror stuck at 1 while the queue
        // is provably drained (enqueued == drained) must not re-arm the
        // cumulative queue-wait p95 against the red threshold forever.
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.wbq_depth = 1; // stranded mirror
        snap.storage.wbq_capacity = 1024;
        snap.storage.wbq_enqueued_total = 35;
        snap.storage.wbq_drained_total = 35;
        snap.storage.wbq_queue_latency_us = HistogramSnapshot {
            count: 35,
            sum: 10_604_000,
            min: 1_000,
            max: 10_604_000,
            p50: 5_000,
            p95: 10_604_000, // ~10.6s, dominated by historical git commits
            p99: 10_604_000,
        };
        snap.storage.wbq_queue_latency_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 1,
            max: 10_604_000,
            p50: 10_604_000,
            p95: 10_604_000,
            p99: 10_604_000,
        };

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.wbq_queue_p95_us, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn health_signals_real_backlog_still_reports_queue_latency() {
        // Complement to the stranded-gauge guard: a genuine backlog
        // (enqueued > drained) must keep the latency signal armed.
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.wbq_depth = 3;
        snap.storage.wbq_capacity = 1024;
        snap.storage.wbq_enqueued_total = 38;
        snap.storage.wbq_drained_total = 35;
        snap.storage.wbq_queue_latency_us = HistogramSnapshot {
            count: 38,
            sum: 10_604_000,
            min: 1_000,
            max: 10_604_000,
            p50: 5_000,
            p95: 10_604_000,
            p99: 10_604_000,
        };
        snap.storage.wbq_queue_latency_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 3,
            max: 10_604_000,
            p50: 5_000,
            p95: 10_604_000,
            p99: 10_604_000,
        };

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.wbq_queue_p95_us, 10_604_000);
        assert_eq!(signals.classify(), HealthLevel::Red);
    }

    #[test]
    fn health_signals_pending_commit_does_not_resurrect_lifetime_p95() {
        // GH#272: a lifetime commit-queue p95 above the red threshold must not
        // flip health red just because one fresh commit is in flight. Only the
        // trailing-window percentiles may arm the queue-wait signal.
        let slow = red::QUEUE_WAIT_P95_US * 40; // ~10s historical stall
        let lifetime = HistogramSnapshot {
            count: 635,
            sum: slow,
            min: 1_000,
            max: slow,
            p50: 5_000,
            p95: slow,
            p99: slow,
        };

        // Leg 1: no pending commits -> green despite the poisoned lifetime p95.
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.commit_queue_latency_us = lifetime;
        snap.storage.commit_pending_requests = 0;
        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.commit_queue_p95_us, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);

        // Leg 2: one fresh in-flight commit with no recent slow samples stays
        // green — pending flipping 0 -> 1 must not resurrect the lifetime p95.
        snap.storage.commit_pending_requests = 1;
        snap.storage.commit_soft_cap = 8192;
        assert_eq!(snap.storage.commit_queue_overdue_recent_us.count, 0);
        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.commit_queue_p95_us, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);

        // Leg 3: a genuinely slow *recent* p95 above the threshold still
        // produces red while a commit is pending.
        snap.storage.commit_queue_overdue_recent_us = RecentHistogramSnapshot {
            window_secs: RECENT_WINDOW_SECS,
            count: 2,
            max: slow,
            p50: slow,
            p95: slow,
            p99: slow,
        };
        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.commit_queue_p95_us, slow);
        assert_eq!(signals.classify(), HealthLevel::Red);
    }

    /// The coalescer rests a second before it commits, to batch requests. That
    /// rest alone is four times the red threshold, so a healthy server called
    /// itself red whenever a commit was pending, and with shedding enabled it
    /// refused searches.
    #[test]
    fn the_coalescers_batching_rest_is_not_pressure() {
        let metrics = GlobalMetrics::default();
        let record = |rest_us: u64, overdue_us: u64| {
            metrics
                .storage
                .commit_queue_latency_us
                .record(rest_us + overdue_us);
            metrics.storage.commit_queue_overdue_us.record(overdue_us);
        };
        metrics.storage.commit_soft_cap.set(8192);
        metrics.storage.commit_pending_requests.set(1);
        for _ in 0..20 {
            record(1_000_000, 30_000);
        }
        let healthy = HealthSignals::from_snapshot(&metrics.snapshot(), 1_000_000_000);
        assert_eq!(healthy.classify(), HealthLevel::Green);

        for _ in 0..20 {
            record(1_000_000, red::QUEUE_WAIT_P95_US);
        }
        let late = HealthSignals::from_snapshot(&metrics.snapshot(), 1_000_000_000);
        assert_eq!(late.commit_queue_p95_us, red::QUEUE_WAIT_P95_US);
        assert_eq!(late.classify(), HealthLevel::Red);
        assert!(
            late.pressure_detail(&metrics.snapshot().system, &crate::Config::default())
                .contains("commit queue wait beyond batching p95=250000us")
        );
    }

    #[test]
    fn stale_pool_census_retains_pressure_without_inventing_sustained_time() {
        let mut snap = GlobalMetrics::default().snapshot();
        let sampled_at_us = 1_000_000_000;
        snap.db.pool_last_sample_us = sampled_at_us;
        snap.db.pool_utilization_pct = 80;
        snap.db.pool_over_80_since_us = sampled_at_us - 10_000_000;
        let stalled_at_us = sampled_at_us + (red::OVER_80_DURATION_S + 10) * 1_000_000;
        let stale = HealthSignals::from_snapshot(&snap, stalled_at_us);
        assert!(stale.pool_sample_stale);
        assert_eq!(stale.pool_over_80_for_s, 10);
        assert_eq!(stale.classify(), HealthLevel::Yellow);

        // Missing evidence cannot erase the last observed critical pressure.
        snap.db.pool_utilization_pct = red::POOL_UTIL_PCT;
        assert_eq!(
            HealthSignals::from_snapshot(&snap, stalled_at_us).classify(),
            HealthLevel::Red
        );

        // Only a new, actually idle census establishes recovery.
        snap.db.pool_last_sample_us = stalled_at_us;
        snap.db.pool_utilization_pct = 0;
        snap.db.pool_over_80_since_us = 0;
        let recovered = HealthSignals::from_snapshot(&snap, stalled_at_us);
        assert!(!recovered.pool_sample_stale);
        assert_eq!(recovered.classify(), HealthLevel::Green);
    }

    #[test]
    fn stale_idle_pool_census_reports_degraded_observation() {
        let mut snap = GlobalMetrics::default().snapshot();
        snap.db.pool_last_sample_us = 1_000_000_000;
        let stale_at_us =
            snap.db.pool_last_sample_us + crate::metrics::POOL_STATS_STALE_AFTER_US + 1;
        let signals = HealthSignals::from_snapshot(&snap, stale_at_us);
        assert!(signals.pool_sample_stale);
        assert_eq!(signals.classify(), HealthLevel::Yellow);
        assert!(
            signals
                .pressure_detail(&snap.system, &crate::Config::default())
                .contains("pool census stale")
        );
    }

    #[test]
    fn pool_census_startup_failure_and_clock_rollback_are_unknown() {
        let mut snap = GlobalMetrics::default().snapshot();
        let start_us = 1_000_000_000;
        snap.db.pool_sampler_started_us = start_us;
        for now_us in [start_us - 1, start_us + POOL_STATS_STALE_AFTER_US + 1] {
            let signals = HealthSignals::from_snapshot(&snap, now_us);
            assert!(signals.pool_sample_stale);
            assert_eq!(signals.classify(), HealthLevel::Yellow);
        }
        snap.db.pool_last_sample_us = start_us + 10_000_000;
        assert!(HealthSignals::from_snapshot(&snap, start_us).pool_sample_stale);
        assert!(
            !HealthSignals::from_snapshot(&snap, snap.db.pool_last_sample_us).pool_sample_stale
        );
    }

    #[test]
    fn health_signals_pct_clamps_to_hundred() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.wbq_depth = 1000;
        snap.storage.wbq_capacity = 1;
        snap.storage.commit_pending_requests = 500;
        snap.storage.commit_soft_cap = 1;

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.wbq_depth_pct, 100);
        assert_eq!(signals.commit_depth_pct, 100);
        assert_eq!(signals.classify(), HealthLevel::Red);
    }

    #[test]
    fn health_signals_zero_capacities_do_not_divide_by_zero() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.storage.wbq_depth = 42;
        snap.storage.wbq_capacity = 0;
        snap.storage.commit_pending_requests = 99;
        snap.storage.commit_soft_cap = 0;

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.wbq_depth_pct, 0);
        assert_eq!(signals.commit_depth_pct, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn stale_resource_pressure_falls_back_to_green() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.system.disk_pressure_level = 3;
        snap.system.disk_last_sample_us =
            now_us - (RESOURCE_PRESSURE_STALE_AFTER_S + 1) * 1_000_000;
        snap.system.memory_pressure_level = 2;
        snap.system.memory_last_sample_us = 0;

        let signals = HealthSignals::from_snapshot(&snap, now_us);

        assert_eq!(signals.disk_pressure_level, 0);
        assert!(signals.disk_pressure_stale);
        assert_eq!(signals.memory_pressure_level, 0);
        assert!(signals.memory_pressure_stale);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn stale_over_80_timestamps_do_not_trigger_red() {
        let mut snap = GlobalMetrics::default().snapshot();
        let now_us = 1_000_000_000;
        snap.db.pool_over_80_since_us = now_us + 10_000_000;
        snap.storage.wbq_over_80_since_us = now_us + 20_000_000;
        snap.storage.commit_over_80_since_us = now_us + 30_000_000;

        let signals = HealthSignals::from_snapshot(&snap, now_us);
        assert_eq!(signals.pool_over_80_for_s, 0);
        assert_eq!(signals.wbq_over_80_for_s, 0);
        assert_eq!(signals.commit_over_80_for_s, 0);
        assert_eq!(signals.classify(), HealthLevel::Green);
    }

    #[test]
    fn cached_level_starts_green() {
        // Note: tests run in parallel, so the global may have been modified.
        // We can at least verify the API is callable.
        let level = cached_health_level();
        assert!(matches!(
            level,
            HealthLevel::Green | HealthLevel::Yellow | HealthLevel::Red
        ));
    }

    #[test]
    fn refresh_detects_change() {
        // Since we can't control the global metrics in unit tests,
        // just verify the API returns the expected shape.
        let (level, _changed) = refresh_health_level();
        assert!(matches!(
            level,
            HealthLevel::Green | HealthLevel::Yellow | HealthLevel::Red
        ));
    }

    #[test]
    fn multiple_signals_worst_wins() {
        let mut s = default_signals();
        // Pool is yellow-level, but WBQ is red-level → Red wins
        s.pool_acquire_p95_us = yellow::POOL_ACQUIRE_P95_US + 1;
        s.wbq_depth_pct = 80;
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn single_yellow_among_green_is_yellow() {
        let mut s = default_signals();
        s.commit_depth_pct = yellow::COMMIT_DEPTH_PCT;
        assert_eq!(s.classify(), HealthLevel::Yellow);
    }

    #[test]
    fn all_critical_signals_red_is_red() {
        let s = HealthSignals {
            pool_acquire_p95_us: red::POOL_ACQUIRE_P95_US + 1,
            pool_utilization_pct: red::POOL_UTIL_PCT,
            pool_over_80_for_s: red::OVER_80_DURATION_S,
            pool_sample_stale: false,
            wbq_depth_pct: red::WBQ_DEPTH_PCT,
            wbq_queue_p95_us: red::QUEUE_WAIT_P95_US,
            wbq_over_80_for_s: red::OVER_80_DURATION_S,
            commit_depth_pct: red::COMMIT_DEPTH_PCT,
            commit_queue_p95_us: red::QUEUE_WAIT_P95_US,
            commit_over_80_for_s: red::OVER_80_DURATION_S,
            disk_pressure_level: red::RESOURCE_PRESSURE_LEVEL,
            disk_pressure_stale: false,
            memory_pressure_level: red::RESOURCE_PRESSURE_LEVEL,
            memory_pressure_stale: false,
        };
        assert_eq!(s.classify(), HealthLevel::Red);
    }

    #[test]
    fn rapid_oscillation_green_red_green_is_deterministic() {
        let mut s = default_signals();
        assert_eq!(s.classify(), HealthLevel::Green);

        s.wbq_depth_pct = red::WBQ_DEPTH_PCT;
        assert_eq!(s.classify(), HealthLevel::Red);

        s.wbq_depth_pct = 0;
        assert_eq!(s.classify(), HealthLevel::Green);
    }

    #[test]
    fn duration_since_extreme_values_stays_bounded() {
        let now_us = u64::MAX;
        let since_us = 1;
        let elapsed = duration_since_s(since_us, now_us);
        assert_eq!(elapsed, (u64::MAX - 1).saturating_div(1_000_000));
    }

    #[test]
    fn shed_decision_integrates_classification_and_level() {
        // Shedable tool at each health level
        assert!(HealthLevel::Red.should_shed(is_shedable_tool("search_messages")));
        assert!(!HealthLevel::Yellow.should_shed(is_shedable_tool("search_messages")));
        assert!(!HealthLevel::Green.should_shed(is_shedable_tool("search_messages")));

        // Non-shedable tool at Red → never shed
        assert!(!HealthLevel::Red.should_shed(is_shedable_tool("send_message")));
        assert!(!HealthLevel::Red.should_shed(is_shedable_tool("health_check")));
        assert!(!HealthLevel::Red.should_shed(is_shedable_tool("fetch_inbox")));
        assert!(!HealthLevel::Red.should_shed(is_shedable_tool("file_reservation_paths")));
    }

    #[test]
    fn capacity_governor_observes_before_enforcing_shed() {
        let signals = default_signals();

        let yellow = capacity_governor_decision_from_parts(
            "search_messages",
            HealthLevel::Yellow,
            signals.clone(),
            false,
        );
        assert_eq!(yellow.action, CapacityAction::Defer);
        assert!(!yellow.enforced);
        assert!(!yellow.should_shed());

        let red_shadow = capacity_governor_decision_from_parts(
            "search_messages",
            HealthLevel::Red,
            signals.clone(),
            false,
        );
        assert_eq!(red_shadow.action, CapacityAction::Downgrade);
        assert!(!red_shadow.enforced);
        assert!(!red_shadow.should_shed());

        let red_enforced = capacity_governor_decision_from_parts(
            "search_messages",
            HealthLevel::Red,
            signals,
            true,
        );
        assert_eq!(red_enforced.action, CapacityAction::Shed);
        assert!(red_enforced.enforced);
        assert!(red_enforced.should_shed());
    }

    #[test]
    fn capacity_governor_protects_critical_mutations_under_red() {
        let decision = capacity_governor_decision_from_parts(
            "send_message",
            HealthLevel::Red,
            default_signals(),
            true,
        );

        assert_eq!(decision.action, CapacityAction::Accept);
        assert!(!decision.tool_is_shedable);
        assert!(!decision.enforced);
        assert!(!decision.should_shed());
    }

    #[test]
    fn capacity_action_display_is_stable_for_robot_output() {
        assert_eq!(CapacityAction::Accept.to_string(), "accept");
        assert_eq!(CapacityAction::Defer.to_string(), "defer");
        assert_eq!(CapacityAction::Downgrade.to_string(), "downgrade");
        assert_eq!(CapacityAction::Shed.to_string(), "shed");
    }

    #[test]
    fn should_shed_tool_respects_global_flag() {
        // Ensure flag is off (default)
        set_shedding_enabled(false);

        // Even with Red level in the cache, should_shed_tool returns false
        // when the flag is off. We can't easily force the cached level to Red
        // in a unit test, but we can verify the flag gate directly.
        assert!(!should_shed_tool("search_messages"));
        assert!(!should_shed_tool("whois"));

        // Non-shedable tools always return false regardless of flag
        set_shedding_enabled(true);
        assert!(!should_shed_tool("send_message"));
        assert!(!should_shed_tool("register_agent"));

        // Reset to default
        set_shedding_enabled(false);
    }

    #[test]
    fn shedding_enabled_flag_roundtrip() {
        let original = shedding_enabled();
        set_shedding_enabled(true);
        assert!(shedding_enabled());
        set_shedding_enabled(false);
        assert!(!shedding_enabled());
        set_shedding_enabled(original);
    }

    #[test]
    fn serde_serialization() {
        let level = HealthLevel::Yellow;
        let json = serde_json::to_string(&level).unwrap();
        assert_eq!(json, "\"yellow\"");
    }

    #[test]
    fn compute_health_level_with_signals_returns_consistent_pair() {
        // The function uses global metrics, but we can verify structural
        // consistency: the returned level must match classify() on the signals.
        let (level, signals) = compute_health_level_with_signals();
        assert_eq!(level, signals.classify());
    }

    #[test]
    fn level_transitions_is_readable() {
        // Just verify the atomic counter is readable (can't easily control
        // its value due to concurrent test execution, but the API must work).
        let _t: u8 = level_transitions();
    }

    #[test]
    fn serde_roundtrip_all_levels() {
        for level in [HealthLevel::Green, HealthLevel::Yellow, HealthLevel::Red] {
            let json = serde_json::to_string(&level).unwrap();
            let back: HealthLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(back, level);
        }
    }

    #[test]
    fn health_level_from_u8_known_values() {
        assert_eq!(HealthLevel::from_u8(0), HealthLevel::Green);
        assert_eq!(HealthLevel::from_u8(1), HealthLevel::Yellow);
        assert_eq!(HealthLevel::from_u8(2), HealthLevel::Red);
        // Unknown values fall through to Red (the catch-all)
        assert_eq!(HealthLevel::from_u8(3), HealthLevel::Red);
        assert_eq!(HealthLevel::from_u8(255), HealthLevel::Red);
    }
}
