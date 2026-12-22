//! Air Traffic Controller (ATC) — Proactive Multi-Agent Coordination Engine.
//!
//! The ATC is a built-in agent that monitors mail traffic, file reservations,
//! and agent activity, then proactively intervenes to prevent coordination
//! failures.  It uses expected-loss decision theory (not hardcoded rules) for
//! every action, with a full evidence ledger for auditability.
//!
//! ## Architecture
//!
//! ```text
//! DecisionCore<S,A>   — generic expected-loss minimization engine
//! EvidenceLedger      — bounded ring buffer of auditable decision records
//! ```
//!
//! All downstream subsystems (liveness, conflict, routing, calibration)
//! are built on top of these two primitives.

use mcp_agent_mail_db::models::{
    ATC_POPULATION_MAX_NAME_BYTES, ATC_POPULATION_MAX_PROGRAM_BYTES,
    ATC_POPULATION_MAX_PROJECT_BYTES,
};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, Hash};
use std::time::Instant;

#[path = "atc_outcomes.rs"]
mod outcomes;
use outcomes::{BoundedOutcomes, OutcomeEvidence, latest_outcome};

fn u64_to_f64(value: u64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    {
        value as f64
    }
}

fn usize_to_f64(value: usize) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    {
        value as f64
    }
}

fn nonnegative_i64_to_f64(value: i64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    {
        value.max(0) as f64
    }
}

fn micros_f64_to_i64(value: f64) -> i64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    // Direct cast — value is already in microseconds. The previous
    // roundtrip through Duration::from_secs_f64 could panic on large
    // values (>~2^63 nanoseconds). Clamp to i64::MAX instead.
    if value > i64::MAX as f64 {
        return i64::MAX;
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        value as i64
    }
}

fn elapsed_micros(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_micros().min(u128::from(u64::MAX))).unwrap_or(u64::MAX)
}

fn floor_f64_to_u64(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        value.floor() as u64
    }
}

fn stable_fnv1a64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = FNV_OFFSET;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

// ──────────────────────────────────────────────────────────────────────
// Decision Core (Track 1)
// ──────────────────────────────────────────────────────────────────────

/// Trait bound for discrete states the ATC reasons about.
pub trait AtcState: Copy + Eq + Hash + fmt::Debug + 'static {}

/// Trait bound for actions the ATC can take.
pub trait AtcAction: Copy + Eq + Hash + fmt::Debug + 'static {}

/// Generic expected-loss decision engine.
///
/// The core of every ATC decision.  Given a posterior belief distribution
/// over discrete states and a loss matrix `L[action][state]`, it selects
/// the action minimizing expected loss:
///
/// ```text
/// a* = argmin_a  Σ_s  L(a, s) × P(s | evidence)
/// ```
///
/// The posterior is updated incrementally via likelihood-weighted EWMA,
/// not full Bayesian conjugate updates — keeping computation O(|states|)
/// per update with no matrix inversions.
#[derive(Debug, Clone)]
pub struct DecisionCore<S: AtcState, A: AtcAction> {
    /// Dense row-major loss matrix aligned to `actions x posterior`.
    loss_matrix: Vec<f64>,
    /// Current posterior belief over states.  Values sum to 1.0.
    posterior: Vec<(S, f64)>,
    /// How fast the posterior moves toward new evidence (0.0–1.0).
    /// Default 0.3 = moderately responsive.
    alpha: f64,
    /// All known actions (for argmin enumeration).  Always non-empty.
    actions: Vec<A>,
    /// Dense lookup for actions.
    action_index: HashMap<A, usize>,
    /// Dense lookup for states.
    state_index: HashMap<S, usize>,
}

impl<S: AtcState, A: AtcAction> DecisionCore<S, A> {
    /// Create a new decision core with the given loss matrix and initial prior.
    ///
    /// `prior` must be a valid probability distribution (non-negative, sums to ~1).
    /// `loss_entries` are `(action, state, cost)` triples.
    ///
    /// # Panics
    /// Panics on an empty action/state domain, duplicate prior states, or loss
    /// entries outside the prior's state domain. These are caller invariants
    /// for the typed decision policy, not values decoded from an MCP request.
    pub fn new(prior: &[(S, f64)], loss_entries: &[(A, S, f64)], alpha: f64) -> Self {
        let mut actions = Vec::new();
        let mut action_index = HashMap::new();
        for &(action, _, _) in loss_entries {
            if let std::collections::hash_map::Entry::Vacant(slot) = action_index.entry(action) {
                slot.insert(actions.len());
                actions.push(action);
            }
        }
        assert!(
            !actions.is_empty(),
            "DecisionCore requires at least one action in loss_entries"
        );
        assert!(
            !prior.is_empty(),
            "DecisionCore requires at least one state in prior"
        );
        let mut state_index = HashMap::with_capacity(prior.len());
        for (idx, &(state, _)) in prior.iter().enumerate() {
            let previous = state_index.insert(state, idx);
            assert!(
                previous.is_none(),
                "DecisionCore prior contains duplicate state entries"
            );
        }
        let state_count = prior.len();
        let mut loss_matrix = vec![0.0; actions.len() * state_count];
        for &(action, state, cost) in loss_entries {
            let action_idx = action_index
                .get(&action)
                .copied()
                .expect("DecisionCore action index must exist");
            let state_idx = state_index.get(&state).copied().unwrap_or_else(|| {
                // ubs:ignore rust.ownership.panic-macro -- intentional constructor invariant; loss states must belong to the supplied prior.
                panic!("DecisionCore loss entry references unknown state: {state:?}")
            });
            loss_matrix[action_idx * state_count + state_idx] = cost;
        }
        Self {
            loss_matrix,
            posterior: prior.to_vec(),
            alpha: alpha.clamp(0.01, 1.0),
            actions,
            action_index,
            state_index,
        }
    }

    #[inline]
    const fn state_count(&self) -> usize {
        self.posterior.len()
    }

    #[inline]
    fn loss_offset(&self, action_idx: usize, state_idx: usize) -> usize {
        action_idx * self.state_count() + state_idx
    }

    fn expected_loss_for_index(&self, action_idx: usize) -> f64 {
        let state_count = self.state_count();
        let start = action_idx * state_count;
        self.posterior
            .iter()
            .zip(&self.loss_matrix[start..start + state_count])
            .map(|((_, prob), cost)| *prob * *cost)
            .sum()
    }

    /// Choose the action that minimizes expected loss under the current posterior.
    ///
    /// Returns `(best_action, expected_loss, runner_up_loss)`.
    /// `runner_up_loss` is the expected loss of the next-best action — useful
    /// for the evidence ledger ("how close was this decision?").
    #[must_use]
    pub fn choose_action(&self) -> (A, f64, f64) {
        let mut best_action = self.actions[0];
        let mut best_loss = f64::INFINITY;
        let mut runner_up_loss = f64::INFINITY;

        for (action_idx, &action) in self.actions.iter().enumerate() {
            let expected_loss = self.expected_loss_for_index(action_idx);
            if expected_loss < best_loss {
                runner_up_loss = best_loss;
                best_loss = expected_loss;
                best_action = action;
            } else if expected_loss < runner_up_loss {
                runner_up_loss = expected_loss;
            }
        }

        (best_action, best_loss, runner_up_loss)
    }

    /// Compute expected loss for a specific action under current posterior.
    pub fn expected_loss_for(&self, action: A) -> f64 {
        self.action_index
            .get(&action)
            .copied()
            .map_or(0.0, |action_idx| self.expected_loss_for_index(action_idx))
    }

    /// Update the posterior given observed evidence.
    ///
    /// `likelihoods` maps each state to `P(evidence | state)`.  States not
    /// present in the map are assumed to have likelihood 1.0 (uninformative).
    ///
    /// Uses likelihood-weighted EWMA:
    /// ```text
    /// P(s) ← normalize( P(s) × likelihood(s)^α )
    /// ```
    pub fn update_posterior(&mut self, likelihoods: &[(S, f64)]) {
        /// Minimum probability floor to prevent float underflow from
        /// collapsing the posterior to all-zeros after many updates with
        /// small likelihoods.  1e-10 is small enough to not bias decisions
        /// but large enough to keep the posterior recoverable.
        const PROB_FLOOR: f64 = 1e-10;

        for entry in &mut self.posterior {
            let lk = likelihoods
                .iter()
                .find_map(|&(candidate, likelihood)| (candidate == entry.0).then_some(likelihood))
                .unwrap_or(1.0)
                .max(0.0); // clamp negative likelihoods — they're nonsensical
            // Raise likelihood to alpha power for EWMA-style blending
            entry.1 = (entry.1 * lk.powf(self.alpha)).max(PROB_FLOOR);
        }

        // Normalize to sum to 1.0
        let total: f64 = self.posterior.iter().map(|(_, p)| *p).sum();
        if total > 0.0 {
            for entry in &mut self.posterior {
                entry.1 /= total;
            }
        }
    }

    /// Get the current posterior as a slice.
    #[must_use]
    pub fn posterior(&self) -> &[(S, f64)] {
        &self.posterior
    }

    /// Return the maximum possible loss value in the loss matrix.
    #[must_use]
    pub fn max_possible_loss(&self) -> f64 {
        self.loss_matrix
            .iter()
            .copied()
            .fold(0.0, |a: f64, b: f64| a.max(b))
    }

    /// Get the current posterior formatted for the evidence ledger.
    #[must_use]
    pub fn posterior_summary(&self) -> Vec<(String, f64)> {
        self.posterior
            .iter()
            .map(|(s, p)| (format!("{s:?}"), *p))
            .collect()
    }

    /// Get the posterior mass for a single state.
    #[must_use]
    pub fn posterior_probability(&self, state: S) -> f64 {
        self.state_index
            .get(&state)
            .copied()
            .map_or(0.0, |state_idx| self.posterior[state_idx].1)
    }

    /// Look up a single loss matrix entry.
    #[must_use]
    pub fn loss_entry(&self, action: A, state: S) -> f64 {
        let Some(action_idx) = self.action_index.get(&action).copied() else {
            return 0.0;
        };
        let Some(state_idx) = self.state_index.get(&state).copied() else {
            return 0.0;
        };
        self.loss_matrix[self.loss_offset(action_idx, state_idx)]
    }

    /// Get the best action for a known true state (for regret computation).
    #[must_use]
    pub fn best_action_for_state(&self, state: S) -> A {
        let Some(state_idx) = self.state_index.get(&state).copied() else {
            return self.actions[0];
        };
        self.actions
            .iter()
            .enumerate()
            .min_by(|(left_idx, _), (right_idx, _)| {
                let la = self.loss_matrix[self.loss_offset(*left_idx, state_idx)];
                let lb = self.loss_matrix[self.loss_offset(*right_idx, state_idx)];
                la.total_cmp(&lb)
            })
            .map_or(self.actions[0], |(_, &action)| action)
    }

    /// Update a single loss entry while keeping the dense matrix coherent.
    ///
    /// # Panics
    /// Panics if the action or state is outside this policy's fixed domain.
    /// Callers update entries enumerated from that domain.
    pub fn set_loss_entry(&mut self, action: A, state: S, cost: f64) {
        let action_idx = self.action_index.get(&action).copied().unwrap_or_else(|| {
            // ubs:ignore rust.ownership.panic-macro -- intentional fixed-domain API invariant, not a request-selected action.
            panic!("DecisionCore unknown action in set_loss_entry: {action:?}")
        });
        let state_idx = self.state_index.get(&state).copied().unwrap_or_else(|| {
            // ubs:ignore rust.ownership.panic-macro -- intentional fixed-domain API invariant, not a request-selected state.
            panic!("DecisionCore unknown state in set_loss_entry: {state:?}")
        });
        let offset = self.loss_offset(action_idx, state_idx);
        self.loss_matrix[offset] = cost;
    }

    /// Refresh the decision policy from another core while preserving the
    /// receiver's posterior state.
    pub fn sync_policy_from(&mut self, other: &Self) {
        self.actions.clone_from(&other.actions);
        self.action_index.clear();
        for (idx, action) in self.actions.iter().copied().enumerate() {
            self.action_index.insert(action, idx);
        }
        self.loss_matrix.clear();
        self.loss_matrix
            .resize(self.actions.len() * self.state_count(), 0.0);
        for (action_idx, action) in self.actions.iter().copied().enumerate() {
            for (state_idx, (state, _)) in self.posterior.iter().copied().enumerate() {
                let offset = self.loss_offset(action_idx, state_idx);
                self.loss_matrix[offset] = other.loss_entry(action, state);
            }
        }
        self.alpha = other.alpha;
    }
}

// ──────────────────────────────────────────────────────────────────────
// Concrete state/action enums
// ──────────────────────────────────────────────────────────────────────

/// Agent liveness states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LivenessState {
    Alive,
    Flaky,
    Dead,
}
impl AtcState for LivenessState {}

/// Liveness actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LivenessAction {
    DeclareAlive,
    Suspect,
    ReleaseReservations,
}
impl AtcAction for LivenessAction {}

/// Conflict states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictState {
    NoConflict,
    MildOverlap,
    SevereCollision,
}
impl AtcState for ConflictState {}

/// Conflict actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictAction {
    Ignore,
    AdvisoryMessage,
    ForceReservation,
}
impl AtcAction for ConflictAction {}

/// Load states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadState {
    Underloaded,
    Balanced,
    Overloaded,
}
impl AtcState for LoadState {}

/// Load routing actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadAction {
    RouteHere,
    SuggestAlternative,
    Defer,
}
impl AtcAction for LoadAction {}

// ──────────────────────────────────────────────────────────────────────
// Default loss matrices (from Track 1 bead)
// ──────────────────────────────────────────────────────────────────────

/// Build the default liveness decision core.
#[must_use]
pub fn default_liveness_core() -> DecisionCore<LivenessState, LivenessAction> {
    DecisionCore::new(
        &[
            (LivenessState::Alive, 0.95),
            (LivenessState::Flaky, 0.04),
            (LivenessState::Dead, 0.01),
        ],
        &[
            (LivenessAction::DeclareAlive, LivenessState::Alive, 0.0),
            (LivenessAction::DeclareAlive, LivenessState::Flaky, 3.0),
            (LivenessAction::DeclareAlive, LivenessState::Dead, 50.0),
            (LivenessAction::Suspect, LivenessState::Alive, 8.0),
            (LivenessAction::Suspect, LivenessState::Flaky, 2.0),
            (LivenessAction::Suspect, LivenessState::Dead, 6.0),
            (
                LivenessAction::ReleaseReservations,
                LivenessState::Alive,
                100.0,
            ),
            (
                LivenessAction::ReleaseReservations,
                LivenessState::Flaky,
                20.0,
            ),
            (
                LivenessAction::ReleaseReservations,
                LivenessState::Dead,
                1.0,
            ),
        ],
        0.3,
    )
}

/// Build the default conflict decision core.
#[must_use]
pub fn default_conflict_core() -> DecisionCore<ConflictState, ConflictAction> {
    DecisionCore::new(
        &[
            (ConflictState::NoConflict, 0.90),
            (ConflictState::MildOverlap, 0.08),
            (ConflictState::SevereCollision, 0.02),
        ],
        &[
            (ConflictAction::Ignore, ConflictState::NoConflict, 0.0),
            (ConflictAction::Ignore, ConflictState::MildOverlap, 15.0),
            (
                ConflictAction::Ignore,
                ConflictState::SevereCollision,
                100.0,
            ),
            (
                ConflictAction::AdvisoryMessage,
                ConflictState::NoConflict,
                3.0,
            ),
            (
                ConflictAction::AdvisoryMessage,
                ConflictState::MildOverlap,
                1.0,
            ),
            (
                ConflictAction::AdvisoryMessage,
                ConflictState::SevereCollision,
                8.0,
            ),
            (
                ConflictAction::ForceReservation,
                ConflictState::NoConflict,
                12.0,
            ),
            (
                ConflictAction::ForceReservation,
                ConflictState::MildOverlap,
                4.0,
            ),
            (
                ConflictAction::ForceReservation,
                ConflictState::SevereCollision,
                2.0,
            ),
        ],
        0.3,
    )
}

/// Build the default load routing decision core.
#[must_use]
pub fn default_load_core() -> DecisionCore<LoadState, LoadAction> {
    DecisionCore::new(
        &[
            (LoadState::Balanced, 0.60),
            (LoadState::Underloaded, 0.30),
            (LoadState::Overloaded, 0.10),
        ],
        &[
            (LoadAction::RouteHere, LoadState::Underloaded, 1.0),
            (LoadAction::RouteHere, LoadState::Balanced, 3.0),
            (LoadAction::RouteHere, LoadState::Overloaded, 25.0),
            (LoadAction::SuggestAlternative, LoadState::Underloaded, 8.0),
            (LoadAction::SuggestAlternative, LoadState::Balanced, 2.0),
            (LoadAction::SuggestAlternative, LoadState::Overloaded, 3.0),
            (LoadAction::Defer, LoadState::Underloaded, 15.0),
            (LoadAction::Defer, LoadState::Balanced, 8.0),
            (LoadAction::Defer, LoadState::Overloaded, 1.0),
        ],
        0.3,
    )
}

// ──────────────────────────────────────────────────────────────────────
// Evidence Ledger (Track 4)
// ──────────────────────────────────────────────────────────────────────

/// Which ATC subsystem produced a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AtcSubsystem {
    Liveness,
    Conflict,
    LoadRouting,
    Synthesis,
    Calibration,
}

impl fmt::Display for AtcSubsystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Liveness => write!(f, "liveness"),
            Self::Conflict => write!(f, "conflict"),
            Self::LoadRouting => write!(f, "load_routing"),
            Self::Synthesis => write!(f, "synthesis"),
            Self::Calibration => write!(f, "calibration"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AtcLossTableEntry {
    pub action: String,
    pub expected_loss: f64,
}

/// A single auditable decision record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AtcDecisionRecord {
    /// Unique decision ID (monotonically increasing).
    pub id: u64,
    /// Stable artifact-graph claim identifier.
    pub claim_id: String,
    /// Stable artifact-graph evidence identifier.
    pub evidence_id: String,
    /// Stable artifact-graph trace identifier.
    pub trace_id: String,
    /// Timestamp of the decision (microseconds since epoch).
    pub timestamp_micros: i64,
    /// Which subsystem made the decision.
    pub subsystem: AtcSubsystem,
    /// Fine-grained decision class within the subsystem.
    pub decision_class: String,
    /// The entity the decision concerns (agent name or thread ID).
    pub subject: String,
    /// Policy artifact that was active when the decision was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    /// Posterior belief at decision time.
    pub posterior: Vec<(String, f64)>,
    /// Action chosen.
    pub action: String,
    /// Expected loss of chosen action.
    pub expected_loss: f64,
    /// Expected loss of the next-best alternative.
    pub runner_up_loss: f64,
    /// Expected-loss table for the visible candidate actions.
    pub loss_table: Vec<AtcLossTableEntry>,
    /// Key evidence that drove this decision.
    pub evidence_summary: String,
    /// Whether the calibration guard was healthy at decision time.
    pub calibration_healthy: bool,
    /// Whether safe mode was active.
    pub safe_mode_active: bool,
    /// Explicit fallback reason when deterministic conservative mode was active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

impl AtcDecisionRecord {
    /// Format a human-readable message for the #atc-decisions thread.
    #[must_use]
    pub fn format_message(&self) -> String {
        let posterior_str: Vec<String> = self
            .posterior
            .iter()
            .map(|(s, p)| format!("P({s})={p:.2}"))
            .collect();

        format!(
            "[ATC Decision #{id}] {action} on {subject}.\n\
             Evidence: {evidence}.\n\
             Posterior: {posterior}.\n\
             Expected loss: {el:.1} (runner-up: {ru:.1}).{safe}",
            id = self.id,
            action = self.action,
            subject = self.subject,
            evidence = self.evidence_summary,
            posterior = posterior_str.join(", "),
            el = self.expected_loss,
            ru = self.runner_up_loss,
            safe = if self.safe_mode_active {
                "\n[SAFE MODE ACTIVE]"
            } else {
                ""
            },
        )
    }
}

/// Bounded ring buffer of auditable ATC decision records.
#[derive(Debug)]
pub struct EvidenceLedger {
    /// Decision records (bounded, oldest evicted first).
    records: VecDeque<AtcDecisionRecord>,
    /// Maximum capacity.
    capacity: usize,
    /// Next decision ID.
    next_id: u64,
}

/// Builder for recording a decision to the evidence ledger.
///
/// Avoids the 11-argument `record()` method that clippy rightly rejects.
pub struct DecisionBuilder<'a, S: AtcState, A: AtcAction> {
    pub subsystem: AtcSubsystem,
    pub decision_class: &'a str,
    pub subject: &'a str,
    pub core: &'a DecisionCore<S, A>,
    pub action: A,
    pub expected_loss: f64,
    pub runner_up_loss: f64,
    pub evidence_summary: &'a str,
    pub calibration_healthy: bool,
    pub safe_mode_active: bool,
    pub policy_id: Option<&'a str>,
    pub fallback_reason: Option<&'a str>,
    pub timestamp_micros: i64,
}

pub struct EventDecisionBuilder<'a> {
    pub subsystem: AtcSubsystem,
    pub decision_class: &'a str,
    pub subject: &'a str,
    pub policy_id: Option<&'a str>,
    pub posterior: Vec<(String, f64)>,
    pub action: &'a str,
    pub expected_loss: f64,
    pub runner_up_loss: f64,
    pub loss_table: Vec<AtcLossTableEntry>,
    pub evidence_summary: &'a str,
    pub calibration_healthy: bool,
    pub safe_mode_active: bool,
    pub fallback_reason: Option<&'a str>,
    pub timestamp_micros: i64,
}

impl EvidenceLedger {
    fn make_trace_id(
        id: u64,
        timestamp_micros: i64,
        subsystem: AtcSubsystem,
        decision_class: &str,
        subject: &str,
        action: &str,
        policy_id: Option<&str>,
    ) -> String {
        // Numeric IDs are local to one ledger lifetime. Bind durable identity to
        // the recorded decision time while keeping replay of that event stable.
        let mut seed =
            format!("{id}:{timestamp_micros}:{subsystem}:{decision_class}:{subject}:{action}");
        if let Some(policy_id) = policy_id {
            seed.push(':');
            seed.push_str(policy_id);
        }
        format!("atc-trace-{:016x}", stable_fnv1a64(seed.as_bytes()))
    }

    fn loss_table_for_core<S: AtcState, A: AtcAction>(
        core: &DecisionCore<S, A>,
    ) -> Vec<AtcLossTableEntry> {
        let mut losses: Vec<AtcLossTableEntry> = core
            .actions
            .iter()
            .copied()
            .map(|action| AtcLossTableEntry {
                action: format!("{action:?}"),
                expected_loss: core.expected_loss_for(action),
            })
            .collect();
        losses.sort_by(|left, right| {
            left.expected_loss
                .total_cmp(&right.expected_loss)
                .then_with(|| left.action.cmp(&right.action))
        });
        losses
    }

    /// Create a new ledger with the given capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            records: VecDeque::with_capacity(capacity.min(1024)),
            capacity: capacity.max(1),
            next_id: 1,
        }
    }

    /// Record a decision.  Returns the assigned decision ID.
    pub fn record<S: AtcState, A: AtcAction>(
        &mut self,
        builder: &DecisionBuilder<'_, S, A>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let action = format!("{:?}", builder.action);
        let policy_id = builder.policy_id.map(ToOwned::to_owned);
        let trace_id = Self::make_trace_id(
            id,
            builder.timestamp_micros,
            builder.subsystem,
            builder.decision_class,
            builder.subject,
            &action,
            builder.policy_id,
        );

        let record = AtcDecisionRecord {
            id,
            claim_id: format!("atc-claim-{id}"),
            evidence_id: format!("atc-evidence-{id}"),
            trace_id,
            timestamp_micros: builder.timestamp_micros,
            subsystem: builder.subsystem,
            decision_class: builder.decision_class.to_string(),
            subject: builder.subject.to_string(),
            policy_id,
            posterior: builder.core.posterior_summary(),
            action,
            expected_loss: builder.expected_loss,
            runner_up_loss: builder.runner_up_loss,
            loss_table: Self::loss_table_for_core(builder.core),
            evidence_summary: builder.evidence_summary.to_string(),
            calibration_healthy: builder.calibration_healthy,
            safe_mode_active: builder.safe_mode_active,
            fallback_reason: builder.fallback_reason.map(ToOwned::to_owned),
        };

        if self.records.len() >= self.capacity {
            self.records.pop_front();
        }
        self.records.push_back(record);

        id
    }

    /// Record a deterministic event-style decision that is not backed by a single `DecisionCore`.
    pub fn record_event(&mut self, builder: &EventDecisionBuilder<'_>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let trace_id = Self::make_trace_id(
            id,
            builder.timestamp_micros,
            builder.subsystem,
            builder.decision_class,
            builder.subject,
            builder.action,
            builder.policy_id,
        );

        let record = AtcDecisionRecord {
            id,
            claim_id: format!("atc-claim-{id}"),
            evidence_id: format!("atc-evidence-{id}"),
            trace_id,
            timestamp_micros: builder.timestamp_micros,
            subsystem: builder.subsystem,
            decision_class: builder.decision_class.to_string(),
            subject: builder.subject.to_string(),
            policy_id: builder.policy_id.map(ToOwned::to_owned),
            posterior: builder.posterior.clone(),
            action: builder.action.to_string(),
            expected_loss: builder.expected_loss,
            runner_up_loss: builder.runner_up_loss,
            loss_table: builder.loss_table.clone(),
            evidence_summary: builder.evidence_summary.to_string(),
            calibration_healthy: builder.calibration_healthy,
            safe_mode_active: builder.safe_mode_active,
            fallback_reason: builder.fallback_reason.map(ToOwned::to_owned),
        };

        if self.records.len() >= self.capacity {
            self.records.pop_front();
        }
        self.records.push_back(record);

        id
    }

    /// Get the most recent N decision records.
    pub fn recent(&self, n: usize) -> impl Iterator<Item = &AtcDecisionRecord> {
        self.records.iter().rev().take(n)
    }

    /// Get all records (oldest first).
    pub fn all(&self) -> impl Iterator<Item = &AtcDecisionRecord> {
        self.records.iter()
    }

    /// Insert a pre-existing record directly into the ledger (used for replay).
    pub fn insert_raw(&mut self, record: AtcDecisionRecord) {
        self.next_id = self.next_id.max(record.id + 1);
        if self.records.len() >= self.capacity {
            self.records.pop_front();
        }
        self.records.push_back(record);
    }

    /// Number of records in the ledger.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the ledger is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Get a record by decision ID.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&AtcDecisionRecord> {
        self.records.iter().find(|r| r.id == id)
    }

    /// Get the most recent decision ID.
    #[must_use]
    pub const fn latest_id(&self) -> u64 {
        self.next_id.saturating_sub(1)
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── Decision Core tests ──────────────────────────────────────────

    #[test]
    fn argmin_selects_lowest_expected_loss() {
        let core = default_liveness_core();
        // With strong alive prior (0.95), DeclareAlive should have lowest loss
        let (action, loss, _runner_up) = core.choose_action();
        assert_eq!(action, LivenessAction::DeclareAlive);
        assert!(loss < 5.0, "expected low loss with alive prior, got {loss}");
    }

    #[test]
    fn argmin_shifts_with_posterior_update() {
        let mut core = default_liveness_core();

        // Push strong evidence toward Dead
        for _ in 0..20 {
            core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.1),
                (LivenessState::Dead, 0.95),
            ]);
        }

        let (action, _loss, _runner_up) = core.choose_action();
        assert_eq!(
            action,
            LivenessAction::ReleaseReservations,
            "strong dead evidence should trigger release"
        );
    }

    #[test]
    fn posterior_update_converges_to_true_state() {
        let mut core = default_liveness_core();

        // Repeatedly observe evidence consistent with Flaky
        for _ in 0..50 {
            core.update_posterior(&[
                (LivenessState::Alive, 0.2),
                (LivenessState::Flaky, 0.9),
                (LivenessState::Dead, 0.1),
            ]);
        }

        let flaky_prob = core
            .posterior()
            .iter()
            .find(|(s, _)| *s == LivenessState::Flaky)
            .map_or(0.0, |(_, p)| *p);

        assert!(
            flaky_prob > 0.5,
            "posterior should converge toward Flaky, got P(flaky)={flaky_prob:.3}"
        );
    }

    #[test]
    fn posterior_stays_normalized() {
        let mut core = default_liveness_core();

        core.update_posterior(&[(LivenessState::Alive, 0.5), (LivenessState::Dead, 0.8)]);

        let total: f64 = core.posterior().iter().map(|(_, p)| *p).sum();
        assert!(
            (total - 1.0).abs() < 1e-10,
            "posterior should sum to 1.0, got {total}"
        );
    }

    #[test]
    fn initial_prior_does_not_trigger_aggressive_actions() {
        // With default priors, no core should pick the most aggressive action
        let (liveness_action, _, _) = default_liveness_core().choose_action();
        assert_ne!(
            liveness_action,
            LivenessAction::ReleaseReservations,
            "initial prior must not trigger reservation release"
        );

        let (conflict_action, _, _) = default_conflict_core().choose_action();
        assert_ne!(
            conflict_action,
            ConflictAction::ForceReservation,
            "initial prior must not force reservations"
        );
    }

    #[test]
    fn loss_matrix_asymmetry_produces_correct_ordering() {
        // Releasing alive agent (100) >> failing to release dead (50)
        // So the core should be VERY reluctant to release
        let core = default_liveness_core();
        let release_loss = core.expected_loss_for(LivenessAction::ReleaseReservations);
        let alive_loss = core.expected_loss_for(LivenessAction::DeclareAlive);
        assert!(
            release_loss > alive_loss * 5.0,
            "release should be much more costly than declare_alive under alive prior"
        );
    }

    #[test]
    fn best_action_for_known_state() {
        let core = default_liveness_core();
        assert_eq!(
            core.best_action_for_state(LivenessState::Alive),
            LivenessAction::DeclareAlive
        );
        assert_eq!(
            core.best_action_for_state(LivenessState::Dead),
            LivenessAction::ReleaseReservations
        );
    }

    #[test]
    fn runner_up_loss_is_second_best() {
        let core = default_liveness_core();
        let (_best, best_loss, runner_up) = core.choose_action();
        assert!(
            runner_up >= best_loss,
            "runner-up loss must be >= best loss"
        );
        // Runner-up should be different from best (non-trivial matrix)
        assert!(
            runner_up > best_loss,
            "runner-up should be strictly greater for a non-degenerate matrix"
        );
    }

    #[test]
    fn conflict_core_prefers_advisory_for_mild_overlap() {
        let mut core = default_conflict_core();

        // Push evidence toward mild overlap
        for _ in 0..15 {
            core.update_posterior(&[
                (ConflictState::NoConflict, 0.1),
                (ConflictState::MildOverlap, 0.9),
                (ConflictState::SevereCollision, 0.1),
            ]);
        }

        let (action, _, _) = core.choose_action();
        assert_eq!(
            action,
            ConflictAction::AdvisoryMessage,
            "mild overlap should trigger advisory, not force or ignore"
        );
    }

    // ── Evidence Ledger tests ────────────────────────────────────────

    fn test_decision<'a>(
        core: &'a DecisionCore<LivenessState, LivenessAction>,
        subject: &'a str,
        ts: i64,
    ) -> DecisionBuilder<'a, LivenessState, LivenessAction> {
        DecisionBuilder {
            subsystem: AtcSubsystem::Liveness,
            decision_class: "test",
            subject,
            core,
            action: LivenessAction::DeclareAlive,
            expected_loss: 1.0,
            runner_up_loss: 2.0,
            evidence_summary: "test",
            calibration_healthy: true,
            safe_mode_active: false,
            policy_id: None,
            fallback_reason: None,
            timestamp_micros: ts,
        }
    }

    #[test]
    fn restarted_ledgers_distinguish_new_decisions_and_preserve_replay_identity() {
        let core = default_liveness_core();
        for event_style in [false, true] {
            let record_at = |timestamp_micros| {
                let mut ledger = EvidenceLedger::new(1);
                let id = if event_style {
                    ledger.record_event(&EventDecisionBuilder {
                        subsystem: AtcSubsystem::Liveness,
                        decision_class: "test",
                        subject: "RestartAgent",
                        policy_id: None,
                        posterior: core.posterior_summary(),
                        action: "DeclareAlive",
                        expected_loss: 1.0,
                        runner_up_loss: 2.0,
                        loss_table: Vec::new(),
                        evidence_summary: "test",
                        calibration_healthy: true,
                        safe_mode_active: false,
                        fallback_reason: None,
                        timestamp_micros,
                    })
                } else {
                    ledger.record(&test_decision(&core, "RestartAgent", timestamp_micros))
                };
                ledger.get(id).expect("recorded decision").clone()
            };

            let first = record_at(1_000_000);
            let restarted = record_at(2_000_000);
            let replayed = record_at(1_000_000);
            assert_eq!(
                first.id, restarted.id,
                "numeric IDs restart with the ledger"
            );
            assert_ne!(first.trace_id, restarted.trace_id);
            assert_eq!(first.trace_id, replayed.trace_id);
        }
    }

    #[test]
    fn ledger_records_and_retrieves() {
        let mut ledger = EvidenceLedger::new(100);
        let core = default_liveness_core();
        let id = ledger.record(&DecisionBuilder {
            subsystem: AtcSubsystem::Liveness,
            decision_class: "test",
            subject: "TestAgent",
            core: &core,
            action: LivenessAction::DeclareAlive,
            expected_loss: 1.5,
            runner_up_loss: 8.0,
            evidence_summary: "agent sent message 3s ago",
            calibration_healthy: true,
            safe_mode_active: false,
            policy_id: Some("policy-test"),
            fallback_reason: None,
            timestamp_micros: 1_000_000,
        });
        assert_eq!(id, 1);
        assert_eq!(ledger.len(), 1);

        let record = ledger.get(1).expect("should find record by ID");
        assert_eq!(record.subject, "TestAgent");
        assert_eq!(record.subsystem, AtcSubsystem::Liveness);
        assert!(!record.safe_mode_active);
    }

    #[test]
    fn ledger_evicts_oldest_when_full() {
        let mut ledger = EvidenceLedger::new(3);
        let core = default_liveness_core();

        for i in 0..5 {
            let subject = format!("Agent{i}");
            ledger.record(&test_decision(&core, &subject, i64::from(i) * 1_000_000));
        }

        assert_eq!(ledger.len(), 3, "should cap at capacity");
        assert!(ledger.get(1).is_none(), "oldest records should be evicted");
        assert!(ledger.get(2).is_none(), "second oldest should be evicted");
        assert!(ledger.get(3).is_some(), "third should survive");
        assert!(ledger.get(5).is_some(), "newest should survive");
    }

    #[test]
    fn ledger_recent_returns_newest_first() {
        let mut ledger = EvidenceLedger::new(100);
        let core = default_liveness_core();

        for i in 0..5 {
            let subject = format!("Agent{i}");
            ledger.record(&test_decision(&core, &subject, i64::from(i) * 1_000_000));
        }

        let recent: Vec<u64> = ledger.recent(3).map(|r| r.id).collect();
        assert_eq!(recent, vec![5, 4, 3], "recent should return newest first");
    }

    #[test]
    fn decision_record_formats_readable_message() {
        let record = AtcDecisionRecord {
            id: 42,
            claim_id: "atc-claim-42".to_string(),
            evidence_id: "atc-evidence-42".to_string(),
            trace_id: "atc-trace-42".to_string(),
            timestamp_micros: 1_000_000,
            subsystem: AtcSubsystem::Liveness,
            decision_class: "liveness_transition".to_string(),
            subject: "BlueFox".to_string(),
            policy_id: Some("policy-test".to_string()),
            posterior: vec![
                ("Alive".to_string(), 0.12),
                ("Flaky".to_string(), 0.41),
                ("Dead".to_string(), 0.47),
            ],
            action: "Suspect".to_string(),
            expected_loss: 3.2,
            runner_up_loss: 18.1,
            loss_table: vec![AtcLossTableEntry {
                action: "Suspect".to_string(),
                expected_loss: 3.2,
            }],
            evidence_summary: "no activity for 847s".to_string(),
            calibration_healthy: true,
            safe_mode_active: false,
            fallback_reason: None,
        };

        let msg = record.format_message();
        assert!(msg.contains("Decision #42"), "should include decision ID");
        assert!(msg.contains("BlueFox"), "should include subject");
        assert!(msg.contains("P(Alive)=0.12"), "should include posterior");
        assert!(msg.contains("847s"), "should include evidence");
        assert!(
            !msg.contains("SAFE MODE"),
            "should not mention safe mode when inactive"
        );
    }

    #[test]
    fn decision_record_shows_safe_mode() {
        let record = AtcDecisionRecord {
            id: 1,
            claim_id: "atc-claim-1".to_string(),
            evidence_id: "atc-evidence-1".to_string(),
            trace_id: "atc-trace-1".to_string(),
            timestamp_micros: 0,
            subsystem: AtcSubsystem::Calibration,
            decision_class: "safe_mode".to_string(),
            subject: "system".to_string(),
            policy_id: None,
            posterior: vec![],
            action: "SafeMode".to_string(),
            expected_loss: 0.0,
            runner_up_loss: 0.0,
            loss_table: Vec::new(),
            evidence_summary: "coverage dropped".to_string(),
            calibration_healthy: false,
            safe_mode_active: true,
            fallback_reason: Some("calibration_safe_mode".to_string()),
        };

        let msg = record.format_message();
        assert!(msg.contains("SAFE MODE"), "should show safe mode warning");
    }

    // ── Property tests ───────────────────────────────────────────────

    #[test]
    fn argmin_is_truly_minimal_across_all_actions() {
        // Verify for all three default cores that the chosen action has
        // the lowest expected loss among all alternatives.
        check_argmin_core(&default_liveness_core());
        check_argmin_core(&default_conflict_core());
        check_argmin_core(&default_load_core());
    }

    fn check_argmin_core<S: AtcState, A: AtcAction>(core: &DecisionCore<S, A>) {
        let (best, best_loss, _) = core.choose_action();
        for &action in &core.actions {
            let loss = core.expected_loss_for(action);
            assert!(
                best_loss <= loss + f64::EPSILON,
                "action {best:?} (loss={best_loss}) should be <= {action:?} (loss={loss})"
            );
        }
    }

    #[test]
    fn posterior_recovers_from_near_zero_likelihoods() {
        let mut core = default_liveness_core();

        // Slam the posterior toward Dead with near-zero alive likelihood
        for _ in 0..100 {
            core.update_posterior(&[
                (LivenessState::Alive, 1e-15),
                (LivenessState::Flaky, 1e-15),
                (LivenessState::Dead, 1.0),
            ]);
        }
        // Posterior should still be valid (sum to 1.0, no NaN)
        let total: f64 = core.posterior().iter().map(|(_, p)| *p).sum();
        assert!(
            (total - 1.0).abs() < 1e-6,
            "posterior should stay normalized after extreme updates, got {total}"
        );
        assert!(
            core.posterior().iter().all(|(_, p)| p.is_finite()),
            "no NaN or Inf in posterior"
        );

        // Now push back toward Alive — should recover, not stay stuck
        for _ in 0..100 {
            core.update_posterior(&[
                (LivenessState::Alive, 1.0),
                (LivenessState::Flaky, 0.01),
                (LivenessState::Dead, 1e-15),
            ]);
        }
        let alive_prob = core
            .posterior()
            .iter()
            .find(|(s, _)| *s == LivenessState::Alive)
            .map_or(0.0, |(_, p)| *p);
        assert!(
            alive_prob > 0.5,
            "posterior should recover toward Alive after evidence shift, got {alive_prob:.6}"
        );
    }

    // ── DecisionCore edge case tests (br-1u8gy) ────────────────────────

    #[test]
    fn partial_likelihoods_leave_unspecified_states_uninformative() {
        let mut core = default_liveness_core();
        // Initial posterior: Alive ~0.95, Flaky ~0.04, Dead ~0.01
        let initial_posterior: Vec<(LivenessState, f64)> = core.posterior().to_vec();

        // Update with likelihoods for only Alive and Dead — Flaky is absent
        // and should get likelihood 1.0 (uninformative).
        core.update_posterior(&[
            (LivenessState::Alive, 0.1), // strong evidence against Alive
            (LivenessState::Dead, 5.0),  // strong evidence for Dead
        ]);

        let posterior: Vec<(LivenessState, f64)> = core.posterior().to_vec();

        // Alive probability should have decreased
        let alive_before = initial_posterior
            .iter()
            .find(|(s, _)| *s == LivenessState::Alive)
            .unwrap()
            .1;
        let alive_after = posterior
            .iter()
            .find(|(s, _)| *s == LivenessState::Alive)
            .unwrap()
            .1;
        assert!(
            alive_after < alive_before,
            "Alive should decrease with low likelihood, posterior: {posterior:?}"
        );

        // Dead probability should have increased
        let dead_before = initial_posterior
            .iter()
            .find(|(s, _)| *s == LivenessState::Dead)
            .unwrap()
            .1;
        let dead_after = posterior
            .iter()
            .find(|(s, _)| *s == LivenessState::Dead)
            .unwrap()
            .1;
        assert!(
            dead_after > dead_before,
            "Dead should increase with high likelihood, posterior: {posterior:?}"
        );

        // Posterior should still be normalized
        let total: f64 = posterior.iter().map(|(_, p)| *p).sum();
        assert!(
            (total - 1.0).abs() < 1e-10,
            "posterior should be normalized, got total={total}, posterior: {posterior:?}"
        );
    }

    #[test]
    fn two_action_core_runner_up_is_other_action() {
        // A core with exactly 2 actions — runner_up should be the loss
        // of the other action, not INFINITY.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        enum TwoState {
            Good,
            Bad,
        }
        impl AtcState for TwoState {}
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        enum TwoAction {
            Act,
            Wait,
        }
        impl AtcAction for TwoAction {}

        let core = DecisionCore::new(
            &[(TwoState::Good, 0.7), (TwoState::Bad, 0.3)],
            &[
                (TwoAction::Act, TwoState::Good, 0.0),
                (TwoAction::Act, TwoState::Bad, 10.0),
                (TwoAction::Wait, TwoState::Good, 3.0),
                (TwoAction::Wait, TwoState::Bad, 1.0),
            ],
            0.3,
        );

        let (best, best_loss, runner_up_loss) = core.choose_action();
        let posterior = core.posterior();

        // runner_up should be finite (the loss of the other action)
        assert!(
            runner_up_loss.is_finite(),
            "runner_up should be finite with 2 actions, got {runner_up_loss}, posterior: {posterior:?}"
        );
        assert!(
            runner_up_loss >= best_loss,
            "runner_up ({runner_up_loss}) should be >= best ({best_loss}), posterior: {posterior:?}"
        );
        // Verify it's the loss of the other action
        let other_loss = if best == TwoAction::Act {
            core.expected_loss_for(TwoAction::Wait)
        } else {
            core.expected_loss_for(TwoAction::Act)
        };
        assert!(
            (runner_up_loss - other_loss).abs() < f64::EPSILON,
            "runner_up ({runner_up_loss}) should equal other action loss ({other_loss}), posterior: {posterior:?}"
        );
    }

    #[test]
    fn uniform_posterior_picks_lowest_loss_action() {
        // With P(s) = 1/3 for all states, choose_action should pick
        // the action with lowest average loss across all states.
        let core = DecisionCore::new(
            &[
                (LivenessState::Alive, 1.0 / 3.0),
                (LivenessState::Flaky, 1.0 / 3.0),
                (LivenessState::Dead, 1.0 / 3.0),
            ],
            &[
                (LivenessAction::DeclareAlive, LivenessState::Alive, 0.0),
                (LivenessAction::DeclareAlive, LivenessState::Flaky, 15.0),
                (LivenessAction::DeclareAlive, LivenessState::Dead, 50.0),
                (LivenessAction::Suspect, LivenessState::Alive, 5.0),
                (LivenessAction::Suspect, LivenessState::Flaky, 2.0),
                (LivenessAction::Suspect, LivenessState::Dead, 10.0),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Alive,
                    100.0,
                ),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Flaky,
                    20.0,
                ),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Dead,
                    1.0,
                ),
            ],
            0.3,
        );

        let (best, best_loss, _) = core.choose_action();
        let posterior = core.posterior();

        // Under uniform prior, Suspect has average loss (5+2+10)/3 ≈ 5.67
        // which should be lowest. DeclareAlive = (0+15+50)/3 ≈ 21.67,
        // ReleaseReservations = (100+20+1)/3 ≈ 40.33.
        assert_eq!(
            best,
            LivenessAction::Suspect,
            "uniform prior should pick Suspect (lowest avg loss), got {best:?}, loss={best_loss}, posterior: {posterior:?}"
        );
    }

    #[test]
    fn negative_alpha_clamped_to_minimum() {
        // Alpha = -1.0 should be clamped to 0.01
        let core = DecisionCore::new(
            &[
                (LivenessState::Alive, 0.95),
                (LivenessState::Flaky, 0.04),
                (LivenessState::Dead, 0.01),
            ],
            &[
                (LivenessAction::DeclareAlive, LivenessState::Alive, 0.0),
                (LivenessAction::DeclareAlive, LivenessState::Dead, 50.0),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Alive,
                    100.0,
                ),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Dead,
                    1.0,
                ),
            ],
            -1.0,
        );

        // Verify alpha was clamped by checking posterior behavior:
        // with alpha=0.01, updates should be very slow (nearly no change).
        let mut slow_core = core;
        let before: Vec<f64> = slow_core.posterior().iter().map(|(_, p)| *p).collect();

        slow_core.update_posterior(&[(LivenessState::Alive, 0.01), (LivenessState::Dead, 10.0)]);

        let after: Vec<f64> = slow_core.posterior().iter().map(|(_, p)| *p).collect();
        let posterior = slow_core.posterior();

        // With alpha clamped to 0.01, the change should be tiny (< 0.05)
        let delta: f64 = before
            .iter()
            .zip(after.iter())
            .map(|(b, a)| (b - a).abs())
            .sum();
        assert!(
            delta < 0.05,
            "alpha=-1.0 should clamp to 0.01, making updates very slow; \
             delta={delta:.6}, posterior: {posterior:?}"
        );
    }

    #[test]
    fn empty_likelihoods_leave_posterior_unchanged() {
        let mut core = default_liveness_core();
        let before: Vec<(LivenessState, f64)> = core.posterior().to_vec();

        // Empty likelihoods: all states get default likelihood 1.0.
        // P(s) × 1.0^alpha = P(s), so posterior should not change.
        core.update_posterior(&[]);

        let after = core.posterior();
        for ((s_b, p_b), (s_a, p_a)) in before.iter().zip(after.iter()) {
            assert_eq!(s_b, s_a);
            assert!(
                (p_b - p_a).abs() < 1e-12,
                "empty likelihoods should leave posterior unchanged; \
                 state {s_b:?}: {p_b} → {p_a}, posterior: {after:?}"
            );
        }
    }

    // ── EvidenceLedger + AtcDecisionRecord edge cases (br-w5phh) ───────

    #[test]
    fn ledger_all_returns_oldest_first() {
        let mut ledger = EvidenceLedger::new(100);
        let core = default_liveness_core();

        for i in 0..5 {
            let subject = format!("Agent{i}");
            ledger.record(&test_decision(&core, &subject, i64::from(i) * 1_000_000));
        }

        let ids: Vec<u64> = ledger.all().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5], "all() should return oldest first");
    }

    #[test]
    fn ledger_latest_id_when_empty() {
        let ledger = EvidenceLedger::new(100);
        // next_id starts at 1, saturating_sub(1) = 0
        assert_eq!(
            ledger.latest_id(),
            0,
            "latest_id on empty ledger should return 0 (sentinel)"
        );
    }

    #[test]
    fn format_message_with_empty_posterior() {
        let record = AtcDecisionRecord {
            id: 1,
            claim_id: "atc-claim-1".to_string(),
            evidence_id: "atc-evidence-1".to_string(),
            trace_id: "atc-trace-1".to_string(),
            timestamp_micros: 1_000_000,
            subsystem: AtcSubsystem::Liveness,
            decision_class: "test".to_string(),
            subject: "EmptyAgent".to_string(),
            policy_id: None,
            posterior: vec![], // empty posterior
            action: "DeclareAlive".to_string(),
            expected_loss: 0.5,
            runner_up_loss: 3.0,
            loss_table: Vec::new(),
            evidence_summary: "no evidence".to_string(),
            calibration_healthy: true,
            safe_mode_active: false,
            fallback_reason: None,
        };

        let msg = record.format_message();
        // Should not panic, should produce readable output
        assert!(
            msg.contains("DeclareAlive"),
            "message should contain action"
        );
        assert!(msg.contains("EmptyAgent"), "message should contain subject");
        assert!(
            msg.contains("Posterior: "),
            "message should contain Posterior label"
        );
        // With empty posterior, the posterior section should be empty but not crash
        assert!(!msg.contains("NaN"), "message should not contain NaN");
    }

    #[test]
    fn format_message_with_many_posterior_entries() {
        let posterior: Vec<(String, f64)> = (0..10).map(|i| (format!("State{i}"), 0.1)).collect();

        let record = AtcDecisionRecord {
            id: 99,
            claim_id: "atc-claim-99".to_string(),
            evidence_id: "atc-evidence-99".to_string(),
            trace_id: "atc-trace-99".to_string(),
            timestamp_micros: 5_000_000,
            subsystem: AtcSubsystem::Conflict,
            decision_class: "test".to_string(),
            subject: "BigAgent".to_string(),
            policy_id: None,
            posterior,
            action: "Ignore".to_string(),
            expected_loss: 2.5,
            runner_up_loss: 4.0,
            loss_table: Vec::new(),
            evidence_summary: "lots of states".to_string(),
            calibration_healthy: true,
            safe_mode_active: false,
            fallback_reason: None,
        };

        let msg = record.format_message();
        // All 10 states should appear
        for i in 0..10 {
            assert!(
                msg.contains(&format!("P(State{i})")),
                "message should contain P(State{i}), got: {msg}"
            );
        }
        // Probability formatting
        assert!(
            msg.contains("0.10"),
            "probabilities should be formatted to 2 decimal places"
        );
    }

    #[test]
    fn ledger_capacity_one_keeps_only_last() {
        let mut ledger = EvidenceLedger::new(1);
        let core = default_liveness_core();

        for i in 0..3 {
            let subject = format!("Agent{i}");
            ledger.record(&test_decision(&core, &subject, i64::from(i) * 1_000_000));
        }

        assert_eq!(
            ledger.len(),
            1,
            "capacity-1 ledger should hold exactly 1 record"
        );
        assert!(ledger.get(1).is_none(), "first record should be evicted");
        assert!(ledger.get(2).is_none(), "second record should be evicted");
        let last = ledger.get(3).expect("third (last) record should survive");
        assert_eq!(last.subject, "Agent2", "last record should be Agent2");
        assert_eq!(
            ledger.latest_id(),
            3,
            "latest_id should be 3 after 3 insertions"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Liveness Detector (Track 2)
// ──────────────────────────────────────────────────────────────────────

/// Per-agent rhythm tracker for adaptive liveness detection.
#[derive(Debug, Clone)]
pub struct AgentRhythm {
    /// EWMA of inter-activity intervals (microseconds).
    pub avg_interval: f64,
    /// EWMA of squared deviations (variance estimate).
    pub var_interval: f64,
    /// Ring buffer of recent intervals for Hill Estimator (tail risk).
    pub recent_intervals: std::collections::VecDeque<f64>,
    /// Number of observations.
    pub observation_count: u64,
    /// EWMA decay factor (default 0.1 = ~10 sample half-life).
    pub alpha: f64,
    /// Program-type prior interval (microseconds).
    pub prior_interval: f64,
    /// Timestamp of last observed activity (microseconds).
    pub last_activity_ts: i64,
}

impl AgentRhythm {
    /// Create a new rhythm tracker with a program-type prior.
    ///
    /// `prior_interval_secs` is the expected inter-activity interval based on
    /// program type (e.g., 60s for claude-code, 120s for codex-cli).
    #[must_use]
    pub fn new(prior_interval_secs: f64) -> Self {
        let prior_micros = prior_interval_secs * 1_000_000.0;
        Self {
            avg_interval: prior_micros,
            var_interval: (prior_micros * 0.5).powi(2), // initial variance = (half the mean)²
            recent_intervals: std::collections::VecDeque::with_capacity(50),
            observation_count: 0,
            alpha: 0.1,
            prior_interval: prior_micros,
            last_activity_ts: 0,
        }
    }

    /// Record a new activity observation.
    pub fn observe(&mut self, timestamp_micros: i64) {
        if self.last_activity_ts > 0 && timestamp_micros > self.last_activity_ts {
            let delta_micros = timestamp_micros - self.last_activity_ts;
            let delta = nonnegative_i64_to_f64(delta_micros);
            let old_avg = self.effective_avg();
            self.avg_interval = self
                .alpha
                .mul_add(delta, (1.0 - self.alpha) * self.avg_interval);
            self.var_interval = self.alpha.mul_add(
                (delta - old_avg).powi(2),
                (1.0 - self.alpha) * self.var_interval,
            );
            if self.recent_intervals.len() >= 50 {
                self.recent_intervals.pop_front();
            }
            self.recent_intervals.push_back(delta);
            self.observation_count = self.observation_count.saturating_add(1);
        }
        self.last_activity_ts = self.last_activity_ts.max(timestamp_micros);
    }

    /// Effective average interval, blending observed data with the prior.
    ///
    /// For the first ~10 observations, the prior dominates.  After that,
    /// the observed average takes over.
    #[must_use]
    pub fn effective_avg(&self) -> f64 {
        let n = u64_to_f64(self.observation_count);
        let prior_weight = 3.0; // pseudo-count for the prior
        n.mul_add(self.avg_interval, prior_weight * self.prior_interval) / (n + prior_weight)
    }

    /// Standard deviation of inter-activity interval.
    #[must_use]
    pub fn std_dev(&self) -> f64 {
        self.var_interval.max(0.0).sqrt()
    }

    /// Suspicion threshold using Tail-Risk DRO (Conditional Value at Risk)
    /// via a Hill Estimator for the Pareto tail index.
    #[must_use]
    pub fn suspicion_threshold(&self, k: f64) -> f64 {
        if self.recent_intervals.len() < 10 {
            return self.effective_avg() + k * self.std_dev();
        }

        let mut sorted: Vec<f64> = self.recent_intervals.iter().copied().collect();
        sorted.sort_by(|a, b| b.total_cmp(a)); // Descending

        // Top 20% for tail estimation, clamped to valid index range
        let tail_count = (sorted.len() / 5).max(3).min(sorted.len() - 1);
        let threshold_val = sorted[tail_count].max(1.0);

        let mut sum_log_ratio = 0.0;
        for i in 0..tail_count {
            sum_log_ratio += (sorted[i] / threshold_val).ln();
        }

        let normal_threshold = self.effective_avg() + k * self.std_dev();

        let tail_index = if sum_log_ratio > f64::EPSILON {
            (tail_count as f64) / sum_log_ratio
        } else {
            return normal_threshold;
        };

        // Ensure alpha > 1.0 for valid CVaR
        let alpha = tail_index.max(1.05);

        // Map k to a quantile q (e.g. k=3 -> 0.99)
        let q = 1.0 - (0.03 / k.max(1.0));

        let tail_prob = (tail_count as f64) / (sorted.len() as f64);

        let cvar = if q >= 1.0 - tail_prob {
            let tail_q = 1.0 - (1.0 - q) / tail_prob;
            let var = threshold_val * (1.0 - tail_q).powf(-1.0 / alpha);
            var * alpha / (alpha - 1.0)
        } else {
            normal_threshold
        };

        cvar.max(normal_threshold)
    }

    /// How long since the last activity (microseconds).
    #[must_use]
    pub fn silence_duration(&self, now_micros: i64) -> i64 {
        if self.last_activity_ts > 0 {
            now_micros.saturating_sub(self.last_activity_ts).max(0)
        } else {
            0
        }
    }

    /// Whether the agent has exceeded the suspicion threshold.
    #[must_use]
    pub fn is_suspicious(&self, now_micros: i64, k: f64) -> bool {
        let silence = nonnegative_i64_to_f64(self.silence_duration(now_micros));
        self.last_activity_ts > 0 && silence > self.suspicion_threshold(k)
    }
}

/// Per-agent liveness state tracked by the ATC.
#[derive(Debug, Clone)]
pub struct AgentLivenessEntry {
    /// Agent name.
    pub name: String,
    /// Project key used to route advisories/effects back into Agent Mail.
    pub project_key: Option<String>,
    /// Agent program (used for hierarchical priors and cohort updates).
    pub program: String,
    /// Current state.
    pub state: LivenessState,
    /// Rhythm tracker.
    pub rhythm: AgentRhythm,
    /// When the agent entered Suspect state (0 if not suspect).
    pub suspect_since: i64,
    /// When a health probe was last sent (0 if none outstanding).
    pub probe_sent_at: i64,
    /// SPRT log-likelihood ratio for Suspect → Dead transition.
    pub sprt_log_lr: f64,
    /// Per-agent decision core (shares loss matrix structure but
    /// maintains its own posterior).
    pub core: DecisionCore<LivenessState, LivenessAction>,
    /// Monotonic schedule version for stale-heap suppression.
    pub schedule_version: u64,
    /// When this agent should next be reevaluated.
    pub next_review_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ScheduledAgentReview {
    review_at_micros: i64,
    schedule_version: u64,
    agent: String,
}

#[derive(Debug, Clone)]
struct PendingLivenessFeedback {
    /// Routing identity observed when the decision was made.
    project_key: Option<String>,
    action: LivenessAction,
    expected_loss: f64,
    issued_at_micros: i64,
    /// Score independent Alive observations using the policy that issued the
    /// decision, even if tuning or reload changes the policy before feedback.
    alive_loss_at_issue: f64,
    correct_if_alive_at_issue: bool,
}

/// Infer a reasonable inter-activity prior from program name.
#[must_use]
pub fn program_prior_interval_secs(program: &str) -> f64 {
    match program.to_ascii_lowercase().as_str() {
        "claude-code" | "claude_code" => 60.0,
        "codex-cli" | "codex_cli" | "codex" | "gemini-cli" | "gemini_cli" | "gemini"
        | "copilot-cli" | "copilot_cli" | "copilot" => 120.0,
        _ => 300.0, // conservative default for unknown programs
    }
}

/// The ATC agent name (for self-exclusion filtering).
pub const ATC_AGENT_NAME: &str = "AirTrafficControl";

// ──────────────────────────────────────────────────────────────────────
// Conflict Detector (Track 3)
// ──────────────────────────────────────────────────────────────────────

// The population limit also bounds total retained conflict edges, and therefore
// nonempty projects. Bound detail within an edge as well: a single long-lived
// holder/blocker pair must not retain every path it has ever contested.
const MAX_CONFLICT_PATTERNS_PER_EDGE: usize = 32;
const MAX_CONFLICT_PATTERN_BYTES_PER_EDGE: usize = 4_096;
const MAX_CONFLICT_PROJECT_BYTES: usize = 4_096;
// Match the agent identity byte limit in mcp_agent_mail_core::models.
const MAX_CONFLICT_AGENT_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictAdmission {
    Unchanged,
    Updated,
    Added,
    Refused,
}

/// A hard conflict edge: agent `holder` has an exclusive reservation
/// overlapping with agent `blocked`.
#[derive(Debug, Clone)]
pub struct HardEdge {
    /// Agent holding the contested reservation.
    pub holder: String,
    /// Agent blocked by the holder's reservation.
    pub blocked: String,
    /// Overlapping file patterns.
    pub contested_patterns: Vec<String>,
    /// When this edge was first detected (microseconds).
    pub since: i64,
}

/// Per-project conflict graph.
#[derive(Debug, Clone, Default)]
pub struct ProjectConflictGraph {
    /// Hard edges: overlapping exclusive reservations.
    /// Keyed by holder agent name → list of edges.
    pub hard_edges: HashMap<String, Vec<HardEdge>>,
    /// Generation counter for incremental computation.
    pub generation: u64,
}

impl ProjectConflictGraph {
    fn edge_count(&self) -> usize {
        self.hard_edges.values().map(Vec::len).sum()
    }

    fn patterns_overlap(left: &str, right: &str) -> bool {
        let left = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(left);
        let right = mcp_agent_mail_core::pattern_overlap::CompiledPattern::cached(right);
        // Cleanup needs an applicable grant/release scope. A conservative
        // possible conflict cannot justify discarding retained evidence.
        left.overlaps_for_selection(&right)
    }

    fn is_wildcard_path_marker(path: &str) -> bool {
        matches!(path, "<all-active>" | "<unknown>")
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    fn record_blocking_conflict(
        &mut self,
        holder: &str,
        blocked: &str,
        requested_path: &str,
        holder_path_pattern: &str,
        since: i64,
        can_add_edge: bool,
    ) -> ConflictAdmission {
        if holder.is_empty() || blocked.is_empty() || holder == blocked {
            return ConflictAdmission::Unchanged;
        }
        if holder.len() > MAX_CONFLICT_AGENT_BYTES || blocked.len() > MAX_CONFLICT_AGENT_BYTES {
            return ConflictAdmission::Refused;
        }

        let patterns = [requested_path, holder_path_pattern];
        if let Some(edge) = self
            .hard_edges
            .get_mut(holder)
            .and_then(|edges| edges.iter_mut().find(|edge| edge.blocked == blocked))
        {
            let missing: Vec<&str> = patterns
                .into_iter()
                .enumerate()
                .filter_map(|(index, pattern)| {
                    (!pattern.is_empty()
                        && (index == 0 || pattern != requested_path)
                        && !edge
                            .contested_patterns
                            .iter()
                            .any(|existing| existing == pattern))
                    .then_some(pattern)
                })
                .collect();
            let retained_bytes: usize = edge.contested_patterns.iter().map(String::len).sum();
            let added_bytes = missing.iter().fold(0_usize, |bytes, pattern| {
                bytes.saturating_add(pattern.len())
            });
            if edge.contested_patterns.len() + missing.len() > MAX_CONFLICT_PATTERNS_PER_EDGE
                || retained_bytes.saturating_add(added_bytes) > MAX_CONFLICT_PATTERN_BYTES_PER_EDGE
            {
                // Refuse the whole observation; never partially overwrite or
                // evict retained evidence to make new detail appear complete.
                return ConflictAdmission::Refused;
            }
            let mut changed = !missing.is_empty();
            edge.contested_patterns
                .extend(missing.into_iter().map(str::to_string));
            if since > 0 && (edge.since == 0 || since < edge.since) {
                edge.since = since;
                changed = true;
            }
            if changed {
                edge.contested_patterns.sort();
                edge.contested_patterns.dedup();
                self.bump_generation();
            }
            return if changed {
                ConflictAdmission::Updated
            } else {
                ConflictAdmission::Unchanged
            };
        }

        if !can_add_edge {
            return ConflictAdmission::Refused;
        }

        let pattern_bytes =
            requested_path
                .len()
                .saturating_add(if holder_path_pattern == requested_path {
                    0
                } else {
                    holder_path_pattern.len()
                });
        if pattern_bytes > MAX_CONFLICT_PATTERN_BYTES_PER_EDGE {
            return ConflictAdmission::Refused;
        }
        let mut contested_patterns = Vec::new();
        for pattern in patterns {
            if !pattern.is_empty() {
                contested_patterns.push(pattern.to_string());
            }
        }
        contested_patterns.sort();
        contested_patterns.dedup();
        self.hard_edges
            .entry(holder.to_string())
            .or_default()
            .push(HardEdge {
                holder: holder.to_string(),
                blocked: blocked.to_string(),
                contested_patterns,
                since,
            });
        self.bump_generation();
        ConflictAdmission::Added
    }

    fn clear_blocked_conflicts_for_grant(
        &mut self,
        blocked: &str,
        granted_paths: &[String],
    ) -> usize {
        if blocked.is_empty() {
            return 0;
        }
        let clear_all = granted_paths
            .iter()
            .any(|path| Self::is_wildcard_path_marker(path));
        let mut removed = 0_usize;
        self.hard_edges.retain(|_, edges| {
            edges.retain_mut(|edge| {
                if edge.blocked != blocked {
                    return true;
                }
                if clear_all {
                    removed = removed.saturating_add(edge.contested_patterns.len().max(1));
                    return false;
                }
                let before = edge.contested_patterns.len();
                edge.contested_patterns.retain(|pattern| {
                    !granted_paths
                        .iter()
                        .any(|granted| Self::patterns_overlap(pattern, granted))
                });
                removed =
                    removed.saturating_add(before.saturating_sub(edge.contested_patterns.len()));
                !edge.contested_patterns.is_empty()
            });
            !edges.is_empty()
        });
        if removed > 0 {
            self.bump_generation();
        }
        removed
    }

    fn clear_holder_conflicts_for_release(
        &mut self,
        holder: &str,
        released_paths: &[String],
    ) -> usize {
        let Some(edges) = self.hard_edges.get_mut(holder) else {
            return 0;
        };
        let clear_all = released_paths
            .iter()
            .any(|path| Self::is_wildcard_path_marker(path));
        let mut removed = 0_usize;
        edges.retain_mut(|edge| {
            if clear_all {
                removed = removed.saturating_add(edge.contested_patterns.len().max(1));
                return false;
            }
            let before = edge.contested_patterns.len();
            edge.contested_patterns.retain(|pattern| {
                !released_paths
                    .iter()
                    .any(|released| Self::patterns_overlap(pattern, released))
            });
            removed = removed.saturating_add(before.saturating_sub(edge.contested_patterns.len()));
            !edge.contested_patterns.is_empty()
        });
        let remove_holder = edges.is_empty();
        if remove_holder {
            let _ = edges;
            self.hard_edges.remove(holder);
        }
        if removed > 0 {
            self.bump_generation();
        }
        removed
    }

    fn prune_stale_edges(&mut self, cutoff_micros: i64) -> usize {
        let mut removed = 0_usize;
        self.hard_edges.retain(|_, edges| {
            let before = edges.len();
            edges.retain(|edge| edge.since == 0 || edge.since >= cutoff_micros);
            removed = removed.saturating_add(before.saturating_sub(edges.len()));
            !edges.is_empty()
        });
        if removed > 0 {
            self.bump_generation();
        }
        removed
    }

    fn remove_agent(&mut self, agent: &str) -> usize {
        let mut removed = 0_usize;
        // Remove edges where agent is the holder
        if let Some(edges) = self.hard_edges.remove(agent) {
            removed = removed.saturating_add(edges.len());
        }
        // Remove edges where agent is blocked
        self.hard_edges.retain(|_, edges| {
            let before = edges.len();
            edges.retain(|edge| edge.blocked != agent);
            removed = removed.saturating_add(before.saturating_sub(edges.len()));
            !edges.is_empty()
        });
        if removed > 0 {
            self.bump_generation();
        }
        removed
    }
}

struct TarjanScc<'a> {
    adj: &'a [Vec<usize>],
    agents: &'a [&'a str],
    index_counter: usize,
    stack: Vec<usize>,
    on_stack: Vec<bool>,
    indices: Vec<usize>,
    lowlinks: Vec<usize>,
    sccs: Vec<Vec<String>>,
}

impl<'a> TarjanScc<'a> {
    fn new(adj: &'a [Vec<usize>], agents: &'a [&'a str]) -> Self {
        let node_count = agents.len();
        Self {
            adj,
            agents,
            index_counter: 0,
            stack: Vec::new(),
            on_stack: vec![false; node_count],
            indices: vec![usize::MAX; node_count],
            lowlinks: vec![0; node_count],
            sccs: Vec::new(),
        }
    }

    fn strongconnect(&mut self, node: usize) {
        self.indices[node] = self.index_counter;
        self.lowlinks[node] = self.index_counter;
        self.index_counter += 1;
        self.stack.push(node);
        self.on_stack[node] = true;

        for &neighbor in &self.adj[node] {
            if self.indices[neighbor] == usize::MAX {
                self.strongconnect(neighbor);
                self.lowlinks[node] = self.lowlinks[node].min(self.lowlinks[neighbor]);
            } else if self.on_stack[neighbor] {
                self.lowlinks[node] = self.lowlinks[node].min(self.indices[neighbor]);
            }
        }

        if self.lowlinks[node] == self.indices[node] {
            let mut scc = Vec::new();
            while let Some(member) = self.stack.pop() {
                self.on_stack[member] = false;
                scc.push(self.agents[member].to_string());
                if member == node {
                    break;
                }
            }

            if scc.len() > 1 {
                self.sccs.push(scc);
            }
        }
    }
}

/// Find all deadlock cycles in the hard conflict graph using Tarjan's SCC.
///
/// Returns only SCCs with |V| > 1 (true cycles).  O(V+E).
#[must_use]
pub fn find_deadlock_cycles(graph: &ProjectConflictGraph) -> Vec<Vec<String>> {
    // Collect all agents that appear in the graph.
    let mut agents: Vec<&str> = Vec::new();
    let mut index_of: HashMap<&str, usize> = HashMap::new();

    for (holder, edges) in &graph.hard_edges {
        if !index_of.contains_key(holder.as_str()) {
            index_of.insert(holder.as_str(), agents.len());
            agents.push(holder.as_str());
        }
        for edge in edges {
            if !index_of.contains_key(edge.blocked.as_str()) {
                index_of.insert(edge.blocked.as_str(), agents.len());
                agents.push(edge.blocked.as_str());
            }
        }
    }

    if agents.len() < 2 {
        return Vec::new();
    }

    let n = agents.len();

    // Build adjacency list.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (holder, edges) in &graph.hard_edges {
        if let Some(&from) = index_of.get(holder.as_str()) {
            for edge in edges {
                let Some(&to) = index_of.get(edge.blocked.as_str()) else {
                    continue;
                };
                if !adj[from].contains(&to) {
                    adj[from].push(to);
                }
            }
        }
    }

    let mut tarjan = TarjanScc::new(&adj, &agents);
    for node in 0..n {
        if tarjan.indices[node] == usize::MAX {
            tarjan.strongconnect(node);
        }
    }

    tarjan.sccs
}

// ──────────────────────────────────────────────────────────────────────
// Track 2 & 3 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod liveness_tests {
    use super::*;

    #[test]
    fn new_rhythm_uses_prior() {
        let rhythm = AgentRhythm::new(60.0);
        assert!(
            (rhythm.effective_avg() - 60_000_000.0).abs() < 1.0,
            "new rhythm should use the prior interval"
        );
    }

    #[test]
    fn observe_updates_average() {
        let mut rhythm = AgentRhythm::new(60.0);
        // First observation sets the anchor
        rhythm.observe(1_000_000);
        assert_eq!(
            rhythm.observation_count, 0,
            "first observe just sets anchor"
        );

        // Second observation at +30s → delta = 30s
        rhythm.observe(31_000_000);
        assert_eq!(rhythm.observation_count, 1);
        // Average should move toward 30s from the 60s prior
        assert!(
            rhythm.effective_avg() < 60_000_000.0,
            "average should decrease toward observed 30s interval"
        );
    }

    #[test]
    fn suspicion_threshold_increases_with_variance() {
        let mut r1 = AgentRhythm::new(60.0);
        let mut r2 = AgentRhythm::new(60.0);

        // r1: consistent 60s intervals
        for i in 0..20 {
            r1.observe(i * 60_000_000);
        }
        // r2: wildly varying intervals (30s, 90s, 30s, 90s, ...)
        for i in 0..20 {
            let interval = if i % 2 == 0 { 30_000_000 } else { 90_000_000 };
            r2.observe(i * 60_000_000 + interval);
        }

        let t1 = r1.suspicion_threshold(3.0);
        let t2 = r2.suspicion_threshold(3.0);
        assert!(
            t2 > t1,
            "higher variance should produce higher suspicion threshold"
        );
    }

    #[test]
    fn is_suspicious_with_long_silence() {
        let mut rhythm = AgentRhythm::new(60.0);
        // Establish a 60s rhythm
        for i in 0..10 {
            rhythm.observe(i * 60_000_000);
        }

        let last_ts = 9 * 60_000_000;
        // 5 minutes of silence (5× the 60s avg) should be suspicious with k=3
        let now = last_ts + 300_000_000;
        assert!(
            rhythm.is_suspicious(now, 3.0),
            "5× average silence should be suspicious"
        );

        // 65 seconds of silence should NOT be suspicious
        let now = last_ts + 65_000_000;
        assert!(
            !rhythm.is_suspicious(now, 3.0),
            "slightly above average silence should not be suspicious"
        );
    }

    #[test]
    fn program_prior_selects_correct_interval() {
        assert!((program_prior_interval_secs("claude-code") - 60.0).abs() < f64::EPSILON);
        assert!((program_prior_interval_secs("codex-cli") - 120.0).abs() < f64::EPSILON);
        assert!((program_prior_interval_secs("unknown-tool") - 300.0).abs() < f64::EPSILON);
    }

    #[test]
    fn silence_duration_zero_before_first_observation() {
        let rhythm = AgentRhythm::new(60.0);
        assert_eq!(rhythm.silence_duration(1_000_000), 0);
    }

    #[test]
    fn atc_agent_name_is_consistent() {
        assert_eq!(ATC_AGENT_NAME, "AirTrafficControl");
    }

    // ── AgentRhythm boundary condition tests (br-oco5x) ───────────────

    #[test]
    fn observe_with_out_of_order_timestamps() {
        let mut rhythm = AgentRhythm::new(60.0);
        rhythm.observe(100_000_000); // anchor at 100s
        rhythm.observe(50_000_000); // earlier timestamp (clock skew)

        // Out of order should be ignored, so avg remains the prior
        assert!(
            rhythm.avg_interval >= 0.0,
            "avg_interval should not go negative after out-of-order timestamps, got {}",
            rhythm.avg_interval
        );
        assert_eq!(rhythm.last_activity_ts, 100_000_000);
    }

    #[test]
    fn observe_with_same_timestamp_twice() {
        let mut rhythm = AgentRhythm::new(60.0);
        rhythm.observe(100_000_000);
        rhythm.observe(100_000_000); // delta = 0

        // No division by zero or NaN, should just be ignored to prevent variance collapse
        assert!(
            rhythm.avg_interval.is_finite(),
            "avg should be finite with zero delta"
        );
        assert!(
            rhythm.var_interval.is_finite(),
            "var should be finite with zero delta"
        );
        assert!(rhythm.std_dev().is_finite(), "std_dev should be finite");
        assert_eq!(
            rhythm.observation_count, 0,
            "should ignore identical timestamps to prevent variance collapse"
        );
    }

    #[test]
    fn is_suspicious_before_any_observation() {
        let rhythm = AgentRhythm::new(60.0);
        // last_activity_ts = 0 (sentinel), so is_suspicious should return false
        assert!(
            !rhythm.is_suspicious(1_000_000_000, 3.0),
            "should not be suspicious before any observation (last_activity_ts = 0)"
        );
    }

    #[test]
    fn suspicion_threshold_with_zero_variance() {
        let mut rhythm = AgentRhythm::new(60.0);
        // Many observations at exactly the same interval → variance → 0
        for i in 0..100 {
            rhythm.observe(i * 60_000_000); // exactly 60s apart
        }

        let std = rhythm.std_dev();
        // After many identical intervals, variance should be very small
        // (not exactly zero due to EWMA blending with initial variance).
        let threshold = rhythm.suspicion_threshold(3.0);
        let avg = rhythm.effective_avg();

        // With a degenerate all-equal sample there is no observed heavy tail
        // to estimate. The detector should fall back to the normal rhythm
        // threshold instead of fabricating a Pareto tail that would mask a
        // genuinely silent agent.
        assert!(
            threshold.is_finite(),
            "threshold must stay finite with degenerate variance (std={std})"
        );
        assert!(
            threshold > avg,
            "zero-variance threshold ({threshold}) must still exceed avg ({avg})"
        );
        assert!(
            threshold >= avg + 3.0 * std,
            "threshold must remain at least as conservative as avg + k*std (threshold={threshold}, avg={avg}, std={std})"
        );

        // Silence just above the threshold should trigger suspicion — the
        // core contract this test protects.
        let last_ts = rhythm.last_activity_ts;
        let barely_above = last_ts
            .saturating_add(micros_f64_to_i64(threshold))
            .saturating_add(1);
        assert!(
            rhythm.is_suspicious(barely_above, 3.0),
            "silence just above threshold should be suspicious"
        );
    }
}

#[cfg(test)]
mod conflict_tests {
    use super::*;

    #[test]
    fn grant_and_release_preserve_unrelated_cross_segment_glob_conflicts() {
        let pattern = "src/{api/v1,api/v2}/handler.rs";
        for grant in [true, false] {
            let mut graph = ProjectConflictGraph::default();
            assert_eq!(
                graph.record_blocking_conflict("Holder", "Waiter", pattern, pattern, 1, true),
                ConflictAdmission::Added
            );
            let generation = graph.generation;
            let unrelated = ["src/private".to_string()];
            let removed = if grant {
                graph.clear_blocked_conflicts_for_grant("Waiter", &unrelated)
            } else {
                graph.clear_holder_conflicts_for_release("Holder", &unrelated)
            };
            assert_eq!(removed, 0);
            assert_eq!(graph.edge_count(), 1);
            assert_eq!(graph.generation, generation);

            let matched = ["src/api/v1/handler.rs".to_string()];
            let removed = if grant {
                graph.clear_blocked_conflicts_for_grant("Waiter", &matched)
            } else {
                graph.clear_holder_conflicts_for_release("Holder", &matched)
            };
            assert_eq!(removed, 1);
            assert_eq!(graph.edge_count(), 0);
            assert_eq!(graph.generation, generation + 1);
        }
    }

    #[test]
    fn empty_graph_no_cycles() {
        let graph = ProjectConflictGraph::default();
        let cycles = find_deadlock_cycles(&graph);
        assert_eq!(cycles, [] as [Vec<String>; 0]);
    }

    #[test]
    fn single_edge_no_cycle() {
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "AgentA".to_string(),
            vec![HardEdge {
                holder: "AgentA".to_string(),
                blocked: "AgentB".to_string(),
                contested_patterns: vec!["src/lib.rs".to_string()],
                since: 1,
            }],
        );
        let cycles = find_deadlock_cycles(&graph);
        assert!(cycles.is_empty(), "single directed edge is not a cycle");
    }

    #[test]
    fn two_agent_cycle_detected() {
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "AgentA".to_string(),
            vec![HardEdge {
                holder: "AgentA".to_string(),
                blocked: "AgentB".to_string(),
                contested_patterns: vec!["src/lib.rs".to_string()],
                since: 1,
            }],
        );
        graph.hard_edges.insert(
            "AgentB".to_string(),
            vec![HardEdge {
                holder: "AgentB".to_string(),
                blocked: "AgentA".to_string(),
                contested_patterns: vec!["src/main.rs".to_string()],
                since: 2,
            }],
        );

        let cycles = find_deadlock_cycles(&graph);
        assert_eq!(cycles.len(), 1, "should detect exactly one cycle");
        let cycle = &cycles[0];
        assert_eq!(cycle.len(), 2, "cycle should have 2 agents");
        assert!(cycle.contains(&"AgentA".to_string()));
        assert!(cycle.contains(&"AgentB".to_string()));
    }

    #[test]
    fn three_agent_cycle_detected() {
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "A".to_string(),
            vec![HardEdge {
                holder: "A".to_string(),
                blocked: "B".to_string(),
                contested_patterns: vec!["f1".to_string()],
                since: 1,
            }],
        );
        graph.hard_edges.insert(
            "B".to_string(),
            vec![HardEdge {
                holder: "B".to_string(),
                blocked: "C".to_string(),
                contested_patterns: vec!["f2".to_string()],
                since: 2,
            }],
        );
        graph.hard_edges.insert(
            "C".to_string(),
            vec![HardEdge {
                holder: "C".to_string(),
                blocked: "A".to_string(),
                contested_patterns: vec!["f3".to_string()],
                since: 3,
            }],
        );

        let cycles = find_deadlock_cycles(&graph);
        assert_eq!(cycles.len(), 1, "should detect one 3-agent cycle");
        assert_eq!(cycles[0].len(), 3);
    }

    #[test]
    fn no_cycle_in_dag() {
        // A → B → C (no back edge)
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "A".to_string(),
            vec![HardEdge {
                holder: "A".to_string(),
                blocked: "B".to_string(),
                contested_patterns: vec!["f1".to_string()],
                since: 1,
            }],
        );
        graph.hard_edges.insert(
            "B".to_string(),
            vec![HardEdge {
                holder: "B".to_string(),
                blocked: "C".to_string(),
                contested_patterns: vec!["f2".to_string()],
                since: 2,
            }],
        );

        let cycles = find_deadlock_cycles(&graph);
        assert!(cycles.is_empty(), "DAG should have no cycles");
    }

    #[test]
    fn multiple_independent_cycles() {
        // Cycle 1: A ↔ B
        // Cycle 2: C ↔ D
        let mut graph = ProjectConflictGraph::default();
        for (h, b) in [("A", "B"), ("B", "A"), ("C", "D"), ("D", "C")] {
            graph
                .hard_edges
                .entry(h.to_string())
                .or_default()
                .push(HardEdge {
                    holder: h.to_string(),
                    blocked: b.to_string(),
                    contested_patterns: vec!["f".to_string()],
                    since: 1,
                });
        }

        let cycles = find_deadlock_cycles(&graph);
        assert_eq!(cycles.len(), 2, "should detect two independent cycles");
    }

    #[test]
    fn self_loop_not_a_deadlock() {
        // Agent with edge to itself — not a multi-agent deadlock
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "A".to_string(),
            vec![HardEdge {
                holder: "A".to_string(),
                blocked: "A".to_string(),
                contested_patterns: vec!["f".to_string()],
                since: 1,
            }],
        );

        let cycles = find_deadlock_cycles(&graph);
        // A self-loop creates an SCC of size 1, which we filter out
        assert!(
            cycles.is_empty(),
            "self-loop should not be reported as deadlock"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Conformal Martingale Regret Engine (Track 11)
// ──────────────────────────────────────────────────────────────────────

/// Independent ONS (Online Newton Step) state for one e-process instance.
#[derive(Debug, Clone)]
struct OnsState {
    /// Running e-process value.
    e_value: f64,
    /// ONS sufficient statistics.
    sum_centered: f64,
    sum_sq: f64,
}

impl OnsState {
    const fn new() -> Self {
        Self {
            e_value: 1.0,
            sum_centered: 0.0,
            sum_sq: 0.0,
        }
    }

    /// Update this e-process with a new observation.
    fn update(&mut self, centered: f64, alpha: f64) {
        // A test-martingale bet must be predictable: choose it using only
        // earlier observations. Including this outcome before placing its bet
        // makes both possible first outcomes increase the evidence, even under
        // the calibrated null (85% accuracy gives E[E_1] = 1.0816, not 1).
        let lambda = self.adaptive_bet_size(alpha);
        let factor = lambda.mul_add(centered, 1.0);
        // The bet bounds keep factor at or above 1/2 (see adaptive_bet_size),
        // so no single outcome can reach the absorbing zero.
        // Upper truncation preserves the supermartingale inequality while
        // preventing overflow. A positive lower floor would create evidence
        // after ruin; zero must remain absorbing. Clamp rounding at zero only.
        self.e_value = (self.e_value * factor).clamp(0.0, 1e100);

        self.sum_centered += centered;
        self.sum_sq += centered * centered;
    }

    /// One-sided ONS bet sizing.
    ///
    /// The null is `P(error | history) <= alpha`: ATC is at least as accurate
    /// as its target coverage. Under that composite null only a bet on errors
    /// (`λ >= 0`) is fair, since `E[1 + λ(z - α)] = 1 + λ(p - α) <= 1` for every
    /// `p <= α`. A negative bet would grow evidence whenever ATC does *better*
    /// than its target, and a run of correct decisions would read as
    /// miscalibration and push the calibration guard into safe mode, which
    /// exists for degraded predictions (br-ntkgx).
    ///
    /// A correct outcome (`z = 0`) multiplies the e-value by `1 - λα`, which is
    /// zero, the absorbing state, at `λ = 1/α`. The bet stops at half that, so
    /// one outcome can at most halve the e-value and never ends the process.
    fn adaptive_bet_size(&self, alpha: f64) -> f64 {
        let lambda_raw = self.sum_centered / (self.sum_sq + 1.0);
        let lambda_max = if alpha > 0.0 { 0.5 / alpha } else { 100.0 };
        lambda_raw.clamp(0.0, lambda_max)
    }
}

/// E-process martingale monitor for anytime-valid miscalibration detection.
///
/// Maintains a non-negative supermartingale `E_t` starting at `1.0` under `H0`
/// ("predictions are at least as accurate as the target coverage", i.e. the
/// error rate given the history is at most `1 - target_coverage`). If
/// `E_t >= threshold` at any time, we have statistically valid evidence that
/// ATC is erring more often than its target — no multiple-testing correction
/// needed. Doing better than the target never counts as evidence.
///
/// Also maintains per-subsystem and per-agent e-processes to PINPOINT
/// which component is drifting.
#[derive(Debug, Clone)]
pub struct EProcessMonitor {
    /// Global e-process (with its own ONS state).
    global: OnsState,
    /// Target coverage rate (e.g., 0.85 = 85% accuracy).
    target_coverage: f64,
    /// Alert threshold (default 20.0 ≈ 5% significance).
    alert_threshold: f64,
    /// Per-subsystem e-processes (each with independent ONS state).
    per_subsystem: HashMap<AtcSubsystem, OnsState>,
    /// Per-agent e-processes (each with independent ONS state).
    per_agent: HashMap<String, OnsState>,
    /// How many times the global process has been restarted after an alarm.
    global_restarts: u64,
}

impl EProcessMonitor {
    /// Create a new monitor with the given coverage target and alert threshold.
    #[must_use]
    pub fn new(target_coverage: f64, alert_threshold: f64) -> Self {
        Self {
            global: OnsState::new(),
            target_coverage,
            alert_threshold,
            per_subsystem: HashMap::new(),
            per_agent: HashMap::new(),
            global_restarts: 0,
        }
    }

    /// Start the global test over once its alarm has been acted on.
    ///
    /// An e-value is evidence accumulated since the test began. When accuracy
    /// recovers it shrinks only while the bet is still positive and then stops
    /// moving, so after a real alarm it would stay above the alert line for good
    /// and the calibration guard, which leaves safe mode only once the e-process
    /// "has recovered", could never let ATC out. The engine therefore restarts
    /// the global process when it alarms while safe mode is already active: a
    /// fresh test then has to reject again to keep ATC in safe mode.
    /// The per-subsystem and per-agent processes keep their evidence, since they
    /// only attribute drift and gate nothing.
    pub fn restart_global(&mut self) {
        self.global = OnsState::new();
        self.global_restarts = self.global_restarts.saturating_add(1);
    }

    /// How many times [`Self::restart_global`] has started the global test over.
    #[must_use]
    pub const fn global_restarts(&self) -> u64 {
        self.global_restarts
    }

    /// Update after observing a prediction outcome.
    ///
    /// Each e-process (global, per-subsystem, per-agent) maintains its own
    /// independent ONS state and bet sizing.  This prevents a drifting
    /// subsystem from contaminating the bet size for well-calibrated ones.
    pub fn update(&mut self, correct: bool, subsystem: AtcSubsystem, agent: Option<&str>) {
        let z = if correct { 0.0 } else { 1.0 };
        let alpha = 1.0 - self.target_coverage;
        let centered = z - alpha;

        // Global e-process (independent ONS)
        self.global.update(centered, alpha);

        // Per-subsystem e-process (independent ONS)
        self.per_subsystem
            .entry(subsystem)
            .or_insert_with(OnsState::new)
            .update(centered, alpha);

        // Per-agent e-process (independent ONS)
        if let Some(agent_name) = agent {
            self.per_agent
                .entry(agent_name.to_string())
                .or_insert_with(OnsState::new)
                .update(centered, alpha);
        }
    }

    /// Whether the global e-process indicates miscalibration.
    #[must_use]
    pub fn miscalibrated(&self) -> bool {
        self.global.e_value >= self.alert_threshold
    }

    /// Current global e-value.
    #[must_use]
    pub const fn e_value(&self) -> f64 {
        self.global.e_value
    }

    /// Identify which subsystems or agents are drifting.
    ///
    /// Returns `(entity, e_value)` pairs sorted by evidence strength,
    /// filtered to those above 50% of the alert threshold (early warning).
    #[must_use]
    pub fn drift_sources(&self) -> Vec<(String, f64)> {
        let early_warning = self.alert_threshold * 0.5;
        let mut sources = Vec::new();
        for (sub, ons) in &self.per_subsystem {
            if ons.e_value >= early_warning {
                sources.push((format!("subsystem:{sub}"), ons.e_value));
            }
        }
        for (agent, ons) in &self.per_agent {
            if ons.e_value >= early_warning {
                sources.push((format!("agent:{agent}"), ons.e_value));
            }
        }
        sources.sort_by(|a, b| b.1.total_cmp(&a.1));
        sources
    }
}

/// CUSUM (Cumulative Sum) change-point detector for regime shifts.
///
/// Detects when the ATC's error rate has changed meaningfully —
/// either degradation (more errors) or improvement (fewer errors).
/// This is complementary to the e-process: the e-process detects
/// *overall* miscalibration; CUSUM detects *when* behavior changed.
#[derive(Debug, Clone)]
pub struct CusumDetector {
    /// Running CUSUM statistic for upward shift (more errors).
    s_pos: f64,
    /// Running CUSUM statistic for downward shift (fewer errors).
    s_neg: f64,
    /// Expected error rate under null hypothesis.
    expected_rate: f64,
    /// Detection threshold.
    threshold: f64,
    /// Minimum shift magnitude to detect.
    delta: f64,
    /// When the current regime started (microseconds).
    regime_start: i64,
    /// History of detected regime changes.
    regime_changes: VecDeque<RegimeChange>,
    /// Maximum regime change history to retain.
    max_history: usize,
}

/// A detected regime change.
#[derive(Debug, Clone)]
pub struct RegimeChange {
    /// When the change was detected.
    pub timestamp: i64,
    /// Direction of the change.
    pub direction: ChangeDirection,
    /// CUSUM statistic at detection.
    pub cusum_value: f64,
}

/// Direction of a regime change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeDirection {
    /// Error rate increased (more errors than expected).
    Degradation,
    /// Error rate decreased (fewer errors than expected).
    Improvement,
}

impl CusumDetector {
    /// Create a new detector.
    ///
    /// - `expected_rate`: baseline error rate (e.g., 0.15 for 85% accuracy)
    /// - `threshold`: detection sensitivity (higher = fewer false alarms)
    /// - `delta`: minimum shift to detect (e.g., 0.1 = 10% shift)
    #[must_use]
    pub const fn new(expected_rate: f64, threshold: f64, delta: f64) -> Self {
        Self {
            s_pos: 0.0,
            s_neg: 0.0,
            expected_rate,
            threshold,
            delta,
            regime_start: 0,
            regime_changes: VecDeque::new(),
            max_history: 50,
        }
    }

    /// Update with a new observation.  Returns `Some(direction)` if a
    /// regime change was detected on this update.
    pub fn update(&mut self, error_occurred: bool, timestamp: i64) -> Option<ChangeDirection> {
        let x = if error_occurred { 1.0 } else { 0.0 };

        // Page's CUSUM: accumulate deviations from expected, reset at zero
        self.s_pos = (self.s_pos + x - self.expected_rate - self.delta / 2.0).max(0.0);
        self.s_neg = (self.s_neg - x + self.expected_rate - self.delta / 2.0).max(0.0);

        if self.s_pos > self.threshold {
            self.declare_regime_change(ChangeDirection::Degradation, timestamp);
            return Some(ChangeDirection::Degradation);
        }
        if self.s_neg > self.threshold {
            self.declare_regime_change(ChangeDirection::Improvement, timestamp);
            return Some(ChangeDirection::Improvement);
        }
        None
    }

    fn declare_regime_change(&mut self, direction: ChangeDirection, timestamp: i64) {
        let cusum_value = match direction {
            ChangeDirection::Degradation => self.s_pos,
            ChangeDirection::Improvement => self.s_neg,
        };
        if self.regime_changes.len() >= self.max_history {
            self.regime_changes.pop_front();
        }
        self.regime_changes.push_back(RegimeChange {
            timestamp,
            direction,
            cusum_value,
        });
        // Reset after detection
        self.s_pos = 0.0;
        self.s_neg = 0.0;
        self.regime_start = timestamp;
    }

    /// Whether a degradation has been detected since the last reset.
    #[must_use]
    pub fn degradation_detected(&self) -> bool {
        self.regime_changes
            .back()
            .is_some_and(|r| r.direction == ChangeDirection::Degradation)
    }

    /// Most recent regime changes.
    pub fn recent_changes(&self, n: usize) -> impl Iterator<Item = &RegimeChange> {
        self.regime_changes.iter().rev().take(n)
    }

    /// When the current regime started (microseconds since epoch).
    #[must_use]
    pub const fn regime_start(&self) -> i64 {
        self.regime_start
    }

    /// Total number of regime changes in the history buffer.
    #[must_use]
    pub fn regime_change_count(&self) -> usize {
        self.regime_changes.len()
    }
}

/// Counterfactual regret tracker.
///
/// For every ATC decision, computes what WOULD have happened if the ATC
/// had chosen differently.  Tracks cumulative regret per action type and
/// recent regret trend for loss matrix tuning.
#[derive(Debug, Clone)]
pub struct RegretTracker {
    /// Cumulative regret per action (`action_name` → total regret).
    cumulative_regret: HashMap<String, f64>,
    /// Recent regret entries for trend analysis.
    recent: VecDeque<RegretEntry>,
    /// Maximum recent history.
    max_recent: usize,
    /// Total regret across all actions.
    total_regret: f64,
    /// Number of outcomes recorded.
    outcome_count: u64,
}

/// A single regret observation.
#[derive(Debug, Clone)]
pub struct RegretEntry {
    /// Decision ID from the evidence ledger.
    pub decision_id: u64,
    /// Action that was chosen.
    pub chosen_action: String,
    /// Loss actually incurred (given the true state).
    pub actual_loss: f64,
    /// Best action in hindsight.
    pub best_action: String,
    /// Loss the best action would have incurred.
    pub best_loss: f64,
    /// `regret = actual_loss - best_loss` (always `>= 0`).
    pub regret: f64,
    /// Timestamp.
    pub timestamp: i64,
}

impl RegretTracker {
    /// Create a new regret tracker.
    #[must_use]
    pub fn new(max_recent: usize) -> Self {
        Self {
            cumulative_regret: HashMap::new(),
            recent: VecDeque::with_capacity(max_recent.min(256)),
            max_recent,
            total_regret: 0.0,
            outcome_count: 0,
        }
    }

    /// Record the outcome of a past decision.
    ///
    /// `chosen_action`: what the ATC did (e.g., "Suspect")
    /// `actual_loss`: loss incurred given the true state
    /// `best_action`: what the ATC should have done in hindsight
    /// `best_loss`: loss the best action would have incurred
    pub fn record_outcome(
        &mut self,
        decision_id: u64,
        chosen_action: &str,
        actual_loss: f64,
        best_action: &str,
        best_loss: f64,
        timestamp: i64,
    ) {
        let regret = (actual_loss - best_loss).max(0.0);
        self.total_regret += regret;
        self.outcome_count += 1;

        *self
            .cumulative_regret
            .entry(chosen_action.to_string())
            .or_insert(0.0) += regret;

        if self.recent.len() >= self.max_recent {
            self.recent.pop_front();
        }
        self.recent.push_back(RegretEntry {
            decision_id,
            chosen_action: chosen_action.to_string(),
            actual_loss,
            best_action: best_action.to_string(),
            best_loss,
            regret,
            timestamp,
        });
    }

    /// Average regret per decision.
    #[must_use]
    pub fn average_regret(&self) -> f64 {
        if self.outcome_count == 0 {
            0.0
        } else {
            self.total_regret / u64_to_f64(self.outcome_count)
        }
    }

    /// Average regret over the recent window only.
    #[must_use]
    pub fn recent_average_regret(&self) -> f64 {
        if self.recent.is_empty() {
            return 0.0;
        }
        let sum: f64 = self.recent.iter().map(|r| r.regret).sum();
        sum / usize_to_f64(self.recent.len())
    }

    /// Which actions have the highest cumulative regret (candidates for
    /// loss matrix adjustment).
    #[must_use]
    pub fn worst_actions(&self, n: usize) -> Vec<(String, f64)> {
        let mut sorted: Vec<(String, f64)> = self
            .cumulative_regret
            .iter()
            .map(|(a, r)| (a.clone(), *r))
            .collect();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
        sorted.truncate(n);
        sorted
    }

    /// Total number of outcomes recorded.
    #[must_use]
    pub const fn outcome_count(&self) -> u64 {
        self.outcome_count
    }
}

// ──────────────────────────────────────────────────────────────────────
// Track 11 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod martingale_tests {
    use super::*;

    // ── E-Process tests ──────────────────────────────────────────────

    #[test]
    fn eprocess_starts_at_one() {
        let monitor = EProcessMonitor::new(0.85, 20.0);
        assert!((monitor.e_value() - 1.0).abs() < f64::EPSILON);
        assert!(!monitor.miscalibrated());
    }

    #[test]
    fn eprocess_first_outcome_cannot_choose_its_own_bet() {
        for correct in [false, true] {
            let mut monitor = EProcessMonitor::new(0.85, 20.0);
            monitor.update(correct, AtcSubsystem::Liveness, Some("BlueLake"));

            // All three independent processes have no prior observations.
            // Neither first outcome can finance a bet on itself.
            for state in [
                &monitor.global,
                &monitor.per_subsystem[&AtcSubsystem::Liveness],
                &monitor.per_agent["BlueLake"],
            ] {
                assert!((state.e_value - 1.0).abs() < f64::EPSILON);
                assert!(state.sum_sq > 0.0, "learn the outcome for the next bet");
            }
        }
    }

    #[test]
    fn ons_conditional_null_expectation_never_increases_evidence() {
        // Enumerate both possible next observations after every short history,
        // not just one conveniently ordered stream at the nominal accuracy.
        // Under the null P(error | history) = alpha, each conditional expected
        // next value must be no greater than the current value.
        for alpha in [0.0, 0.01, 0.15, 0.5, 0.99, 1.0] {
            let mut histories = vec![OnsState::new()];
            for _ in 0..10 {
                let mut next = Vec::with_capacity(histories.len() * 2);
                for state in histories {
                    let mut correct = state.clone();
                    correct.update(-alpha, alpha);
                    let mut incorrect = state.clone();
                    incorrect.update(1.0 - alpha, alpha);

                    let expectation =
                        (1.0 - alpha).mul_add(correct.e_value, alpha * incorrect.e_value);
                    let tolerance = 1e-12 * state.e_value.max(1.0);
                    assert!(
                        expectation <= state.e_value + tolerance,
                        "alpha={alpha}, history={state:?}, conditional mean={expectation}"
                    );
                    assert!(correct.e_value.is_finite() && correct.e_value >= 0.0);
                    assert!(incorrect.e_value.is_finite() && incorrect.e_value >= 0.0);
                    next.extend([correct, incorrect]);
                }
                histories = next;
            }
        }
    }

    #[test]
    fn ons_does_not_create_evidence_with_a_positive_floor() {
        for initial in [0.0, 1e-40] {
            for centered in [-0.15, 0.85] {
                let mut state = OnsState {
                    e_value: initial,
                    ..OnsState::new()
                };
                state.update(centered, 0.15);
                assert_eq!(state.e_value.to_bits(), initial.to_bits());
            }
        }

        let mut exhausted = OnsState {
            e_value: 0.0,
            sum_centered: 10.0,
            sum_sq: 1.0,
        };
        exhausted.update(0.85, 0.15);
        assert_eq!(exhausted.e_value.to_bits(), 0.0_f64.to_bits());
    }

    #[test]
    fn eprocess_stays_below_threshold_under_good_calibration() {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        // Simulate 85% accuracy (well-calibrated)
        for i in 0..200 {
            let correct = i % 7 != 0; // ~85.7% correct
            monitor.update(correct, AtcSubsystem::Liveness, Some("AgentA"));
        }
        assert!(
            !monitor.miscalibrated(),
            "well-calibrated predictions should not trigger alert, e={:.2}",
            monitor.e_value()
        );
    }

    #[test]
    fn eprocess_detects_sustained_miscalibration() {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        // Simulate 50% accuracy (badly miscalibrated)
        for i in 0..200 {
            let correct = i % 2 == 0; // 50% correct
            monitor.update(correct, AtcSubsystem::Liveness, Some("AgentA"));
        }
        assert!(
            monitor.miscalibrated(),
            "50% accuracy should trigger alert, e={:.2}",
            monitor.e_value()
        );
    }

    #[test]
    fn eprocess_per_subsystem_identifies_drifting_component() {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        // Liveness predictions: mostly wrong
        for _ in 0..100 {
            monitor.update(false, AtcSubsystem::Liveness, None);
        }
        // Conflict predictions: mostly right
        for i in 0..100 {
            monitor.update(i % 10 != 0, AtcSubsystem::Conflict, None);
        }

        let sources = monitor.drift_sources();
        assert!(!sources.is_empty(), "should identify drift source");
        // Liveness should have higher e-value than conflict
        let liveness_e = monitor
            .per_subsystem
            .get(&AtcSubsystem::Liveness)
            .map_or(0.0, |o| o.e_value);
        let conflict_e = monitor
            .per_subsystem
            .get(&AtcSubsystem::Conflict)
            .map_or(0.0, |o| o.e_value);
        assert!(
            liveness_e > conflict_e,
            "liveness (all wrong) should have higher e-value than conflict (mostly right)"
        );
    }

    #[test]
    fn eprocess_per_agent_identifies_problematic_agent() {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        // AgentA: all wrong, AgentB: all right
        for _ in 0..50 {
            monitor.update(false, AtcSubsystem::Liveness, Some("AgentA"));
            monitor.update(true, AtcSubsystem::Liveness, Some("AgentB"));
        }

        let wrong_prediction_e_value = monitor.per_agent.get("AgentA").map_or(0.0, |o| o.e_value);
        let correct_prediction_e_value = monitor.per_agent.get("AgentB").map_or(0.0, |o| o.e_value);
        assert!(
            wrong_prediction_e_value > correct_prediction_e_value,
            "AgentA (all wrong) should have higher e-value than AgentB (all right)"
        );
    }

    #[test]
    fn eprocess_survives_an_error_after_a_run_of_correct_outcomes() {
        // br-ntkgx: ten correct outcomes used to drive the bet onto its exact
        // lower bound, so the next error zeroed the e-value for good and
        // sustained miscalibration could never be detected afterwards.
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        for _ in 0..10 {
            monitor.update(true, AtcSubsystem::Liveness, Some("AgentA"));
        }
        monitor.update(false, AtcSubsystem::Liveness, Some("AgentA"));
        assert!(
            monitor.e_value() > 0.0,
            "one error must not end the e-process"
        );
        for _ in 0..200 {
            monitor.update(false, AtcSubsystem::Liveness, Some("AgentA"));
        }
        assert!(
            monitor.miscalibrated(),
            "sustained errors must still raise the alarm, e={}",
            monitor.e_value()
        );
        assert!(
            monitor
                .drift_sources()
                .iter()
                .any(|(entity, _)| entity == "agent:AgentA"),
            "the per-agent process must survive too"
        );
    }

    #[test]
    fn eprocess_never_alarms_on_better_than_target_accuracy() {
        // br-ntkgx: betting on fewer errors than the target made a run of
        // correct decisions look like miscalibration (each one multiplied the
        // e-value by up to 1.18) and sent a well-behaved ATC into safe mode.
        for error_every in [None, Some(50), Some(20), Some(8)] {
            let mut monitor = EProcessMonitor::new(0.85, 20.0);
            for i in 0..2_000_usize {
                let correct = error_every.is_none_or(|n| i % n != 0);
                monitor.update(correct, AtcSubsystem::Liveness, Some("Steady"));
                assert!(
                    !monitor.miscalibrated(),
                    "error_every={error_every:?}: alarm at outcome {i}, e={}",
                    monitor.e_value()
                );
            }
            assert!(
                monitor.drift_sources().is_empty(),
                "error_every={error_every:?}: no drift to report"
            );
        }
    }

    #[test]
    fn eprocess_outcome_can_at_most_halve_the_evidence() {
        // The bet stays inside half the ruin bound for every target and every
        // error rate, so a single outcome never reaches the absorbing zero.
        for alpha in [0.0, 0.01, 0.15, 0.5, 0.9, 0.99, 1.0] {
            for errors_per_100 in [0_u64, 5, 15, 40, 75, 100] {
                let mut state = OnsState::new();
                let mut seed: u64 = 0x9e37_79b9_7f4a_7c15 ^ errors_per_100;
                for step in 0..5_000 {
                    seed = seed
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let error = (seed >> 33) % 100 < errors_per_100;
                    let before = state.e_value;
                    state.update(if error { 1.0 - alpha } else { -alpha }, alpha);
                    assert!(
                        state.e_value > 0.0 && state.e_value.is_finite(),
                        "alpha={alpha}, errors={errors_per_100}%, step {step}: e={}",
                        state.e_value
                    );
                    assert!(
                        state.e_value >= 0.5 * before * (1.0 - 1e-12),
                        "alpha={alpha}, errors={errors_per_100}%, step {step}: {before} -> {}",
                        state.e_value
                    );
                }
            }
        }
    }

    #[test]
    fn eprocess_values_stay_finite() {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        for i in 0..10000 {
            monitor.update(i % 3 == 0, AtcSubsystem::Liveness, None);
        }
        assert!(monitor.e_value().is_finite(), "e-value must stay finite");
        assert!(monitor.e_value() > 0.0, "e-value must stay positive");
    }

    // ── CUSUM tests ──────────────────────────────────────────────────

    #[test]
    fn cusum_no_alarm_under_stationary_errors() {
        let mut cusum = CusumDetector::new(0.15, 5.0, 0.1);
        // Simulate stationary 15% error rate
        for i in 0..500 {
            let error = i % 7 == 0; // ~14.3% error rate
            let result = cusum.update(error, i * 1_000_000);
            if i < 100 {
                assert!(
                    result.is_none(),
                    "early stationary phase should not alarm at i={i}"
                );
            }
        }
    }

    #[test]
    fn cusum_detects_degradation() {
        let mut cusum = CusumDetector::new(0.15, 5.0, 0.1);
        // Start with normal 15% error rate
        for i in 0..50 {
            cusum.update(i % 7 == 0, i * 1_000_000);
        }
        // Shift to 50% error rate
        let mut detected = false;
        for i in 50..200 {
            let result = cusum.update(i % 2 == 0, i * 1_000_000);
            if result == Some(ChangeDirection::Degradation) {
                detected = true;
                break;
            }
        }
        assert!(detected, "should detect degradation after error rate shift");
    }

    #[test]
    fn cusum_detects_improvement() {
        let mut cusum = CusumDetector::new(0.50, 5.0, 0.1);
        // Start with 50% error rate
        for i in 0..50 {
            cusum.update(i % 2 == 0, i * 1_000_000);
        }
        // Shift to 5% error rate
        let mut detected = false;
        for i in 50..200 {
            let result = cusum.update(i % 20 == 0, i * 1_000_000);
            if result == Some(ChangeDirection::Improvement) {
                detected = true;
                break;
            }
        }
        assert!(detected, "should detect improvement after error rate drop");
    }

    #[test]
    fn cusum_resets_after_detection() {
        let mut cusum = CusumDetector::new(0.15, 5.0, 0.1);
        // Feed errors until first detection fires, then stop
        let mut detected = false;
        for i in 0..100 {
            if cusum.update(true, i * 1_000_000) == Some(ChangeDirection::Degradation) {
                detected = true;
                break;
            }
        }
        assert!(detected, "should detect degradation");
        assert!(!cusum.regime_changes.is_empty());

        // Immediately after detection, CUSUM statistics are reset
        assert!(
            cusum.s_pos.abs() < f64::EPSILON,
            "CUSUM should reset s_pos after detection, got {}",
            cusum.s_pos
        );
    }

    // ── Regret Tracker tests ─────────────────────────────────────────

    #[test]
    fn regret_tracker_zero_when_optimal() {
        let mut tracker = RegretTracker::new(100);
        // Every decision was optimal (actual = best)
        for i in 0_i64..10 {
            tracker.record_outcome(
                u64::try_from(i).unwrap_or(0),
                "DeclareAlive",
                0.0,
                "DeclareAlive",
                0.0,
                i,
            );
        }
        assert!(
            tracker.average_regret().abs() < f64::EPSILON,
            "regret should be zero when all decisions were optimal"
        );
    }

    #[test]
    fn regret_tracker_positive_when_suboptimal() {
        let mut tracker = RegretTracker::new(100);
        // Chose Suspect (loss=8) but should have chosen DeclareAlive (loss=0)
        tracker.record_outcome(1, "Suspect", 8.0, "DeclareAlive", 0.0, 1);
        assert!(
            (tracker.average_regret() - 8.0).abs() < f64::EPSILON,
            "regret should be 8.0"
        );
    }

    #[test]
    fn regret_tracker_worst_actions() {
        let mut tracker = RegretTracker::new(100);
        tracker.record_outcome(1, "Suspect", 8.0, "DeclareAlive", 0.0, 1);
        tracker.record_outcome(2, "Suspect", 8.0, "DeclareAlive", 0.0, 2);
        tracker.record_outcome(3, "Release", 100.0, "DeclareAlive", 0.0, 3);

        let worst = tracker.worst_actions(2);
        assert_eq!(worst[0].0, "Release", "Release should be worst action");
        assert_eq!(worst[1].0, "Suspect", "Suspect should be second worst");
    }

    #[test]
    fn regret_tracker_recent_window() {
        let mut tracker = RegretTracker::new(3);
        for i in 0_u32..5 {
            tracker.record_outcome(
                u64::from(i),
                "A",
                f64::from(i) * 2.0,
                "B",
                0.0,
                i64::from(i),
            );
        }
        assert_eq!(tracker.recent.len(), 3, "should cap at max_recent");
        // Recent window should contain the last 3 entries (ids 2,3,4)
        let recent_ids: Vec<u64> = tracker.recent.iter().map(|r| r.decision_id).collect();
        assert_eq!(recent_ids, vec![2, 3, 4]);
    }

    #[test]
    fn regret_never_negative() {
        let mut tracker = RegretTracker::new(100);
        // actual_loss < best_loss (impossible in theory, but test the clamp)
        tracker.record_outcome(1, "A", 1.0, "B", 5.0, 1);
        assert!(
            tracker.average_regret() >= 0.0,
            "regret should be clamped to non-negative"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Calibration Guard (Track 5)
// ──────────────────────────────────────────────────────────────────────

/// Safe mode policy that consumes signals from the martingale engine
/// (Track 11) and decides when to enter/exit conservative mode.
///
/// Track 5 owns the POLICY (when to switch modes).
/// Track 11 owns the EVIDENCE (e-process, CUSUM, regret).
#[derive(Debug, Clone)]
pub struct CalibrationGuard {
    /// Whether safe mode is currently active.
    safe_mode: bool,
    /// When safe mode was last activated (0 if never).
    safe_mode_since: i64,
    /// Consecutive correct predictions since last incorrect (for recovery).
    consecutive_correct: u64,
    /// Required consecutive correct predictions to exit safe mode.
    recovery_count: u64,
}

impl CalibrationGuard {
    /// Create a new calibration guard.
    #[must_use]
    pub const fn new(recovery_count: u64) -> Self {
        Self {
            safe_mode: false,
            safe_mode_since: 0,
            consecutive_correct: 0,
            recovery_count,
        }
    }

    /// Update the guard based on the latest martingale engine signals.
    ///
    /// Returns `true` if the safe mode state changed (entered or exited).
    pub fn update(
        &mut self,
        eprocess: &EProcessMonitor,
        cusum: &CusumDetector,
        prediction_correct: bool,
        timestamp_micros: i64,
    ) -> bool {
        let was_safe = self.safe_mode;

        // Track consecutive correct predictions for recovery
        if prediction_correct {
            self.consecutive_correct = self.consecutive_correct.saturating_add(1);
        } else {
            self.consecutive_correct = 0;
        }

        // Enter safe mode if ANY of these signals fire:
        // 1. E-process exceeds threshold (sustained miscalibration)
        // 2. CUSUM detected a degradation regime change
        if !self.safe_mode && (eprocess.miscalibrated() || cusum.degradation_detected()) {
            self.safe_mode = true;
            self.safe_mode_since = timestamp_micros;
            self.consecutive_correct = 0;
        }

        // Exit safe mode only when ALL of:
        // 1. Enough consecutive correct predictions (hysteresis)
        // 2. E-process has recovered (below threshold)
        // 3. CUSUM not showing active degradation
        if self.safe_mode
            && self.consecutive_correct >= self.recovery_count
            && !eprocess.miscalibrated()
            && !cusum.degradation_detected()
        {
            self.safe_mode = false;
            self.safe_mode_since = 0;
        }

        self.safe_mode != was_safe
    }

    /// Whether safe mode is currently active.
    #[must_use]
    pub const fn is_safe_mode(&self) -> bool {
        self.safe_mode
    }

    /// When safe mode was last activated (0 if never or not active).
    #[must_use]
    pub const fn safe_mode_since(&self) -> i64 {
        self.safe_mode_since
    }

    /// How many consecutive correct predictions since the last incorrect.
    #[must_use]
    pub const fn consecutive_correct(&self) -> u64 {
        self.consecutive_correct
    }

    /// Required consecutive correct predictions to exit safe mode.
    #[must_use]
    pub const fn recovery_count(&self) -> u64 {
        self.recovery_count
    }

    /// Force safe mode on/off (operator override).
    pub const fn set_safe_mode(&mut self, active: bool, timestamp_micros: i64) {
        self.safe_mode = active;
        self.safe_mode_since = if active { timestamp_micros } else { 0 };
        if active {
            self.consecutive_correct = 0;
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Engine Integration (Track 8) — AtcEngine
// ──────────────────────────────────────────────────────────────────────

/// Configuration for the ATC engine.
#[derive(Debug, Clone)]
pub struct AtcConfig {
    /// Master switch.
    pub enabled: bool,
    /// Optional JSON policy bundle path for policy-as-data execution.
    pub policy_bundle_path: Option<String>,
    /// Health probe interval (microseconds).
    pub probe_interval_micros: i64,
    /// Minimum interval between advisories to the same agent (microseconds).
    pub advisory_cooldown_micros: i64,
    /// Session summary posting interval (microseconds).
    pub summary_interval_micros: i64,
    /// Calibration guard recovery count.
    pub safe_mode_recovery_count: u64,
    /// E-process alert threshold.
    pub eprocess_alert_threshold: f64,
    /// CUSUM detection threshold.
    pub cusum_threshold: f64,
    /// CUSUM minimum shift to detect.
    pub cusum_delta: f64,
    /// Evidence ledger ring buffer capacity.
    pub ledger_capacity: usize,
    /// Maximum retained liveness identities and total conflict edges (which
    /// also bounds nonempty conflict projects). Existing evidence is never
    /// evicted for new arrivals. Refusals leave the corresponding coverage
    /// incomplete until the engine is reset.
    pub max_tracked_agents: usize,
    /// Tick budget (microseconds) — warn if exceeded.
    pub tick_budget_micros: u64,
    /// Suspicion k-factor for rhythm-based detection.
    pub suspicion_k: f64,
}

impl Default for AtcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            policy_bundle_path: None,
            probe_interval_micros: 120 * 1_000_000,
            advisory_cooldown_micros: 300 * 1_000_000,
            summary_interval_micros: 300 * 1_000_000,
            safe_mode_recovery_count: 20,
            eprocess_alert_threshold: 20.0,
            cusum_threshold: 5.0,
            cusum_delta: 0.1,
            ledger_capacity: 1000,
            max_tracked_agents: mcp_agent_mail_core::config::ATC_POPULATION_LIMIT_DEFAULT,
            tick_budget_micros: 5_000,
            suspicion_k: 3.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub enum AtcBudgetMode {
    #[default]
    Nominal,
    Pressure,
    Conservative,
}

impl AtcBudgetMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::Pressure => "pressure",
            Self::Conservative => "conservative",
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AtcStageTimings {
    pub liveness_micros: u64,
    pub deadlock_micros: u64,
    pub probe_micros: u64,
    pub gating_micros: u64,
    pub slow_control_micros: u64,
    pub summary_micros: u64,
    pub total_micros: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AtcKernelTelemetry {
    pub due_agents: usize,
    pub scheduled_agents: usize,
    pub tracked_agents: usize,
    pub max_tracked_agents: usize,
    /// Refused identity-count or metadata-byte admissions, not distinct agents.
    pub agent_capacity_refusals: u64,
    /// Latches after the first refusal; resetting the engine clears it.
    pub agent_coverage_incomplete: bool,
    pub conflict_projects: usize,
    pub conflict_edges: usize,
    pub max_conflict_edges: usize,
    pub max_conflict_patterns_per_edge: usize,
    pub max_conflict_pattern_bytes_per_edge: usize,
    /// Refused conflict observations, not a count of distinct identities.
    pub conflict_capacity_refusals: u64,
    /// Latches on any refused conflict identity, edge, or pattern detail.
    /// Expiring retained edges cannot prove that omitted evidence expired.
    pub conflict_coverage_incomplete: bool,
    pub next_due_micros: Option<i64>,
    pub dirty_agents: usize,
    pub dirty_projects: usize,
    pub pending_effects: usize,
    pub lock_wait_micros: u64,
    pub deadlock_cache_hits: u64,
    pub deadlock_cache_misses: u64,
    pub deadlock_cache_hit_rate: f64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AtcBudgetTelemetry {
    pub mode: String,
    pub tick_budget_micros: u64,
    pub probe_budget_micros: u64,
    pub estimated_probe_cost_micros: u64,
    pub max_probes_this_tick: usize,
    pub budget_debt_micros: u64,
    pub utilization_ratio: f64,
    pub slow_window_utilization: f64,
    pub kernel_total_micros: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AtcPolicyTelemetry {
    pub bundle_id: String,
    pub bundle_hash: String,
    pub incumbent_policy_id: String,
    pub incumbent_artifact_hash: String,
    pub candidate_policy_id: Option<String>,
    pub candidate_artifact_hash: Option<String>,
    pub shadow_enabled: bool,
    pub shadow_disagreements: u64,
    pub shadow_regret_avg: f64,
    pub decision_mode: String,
    pub fallback_active: bool,
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct AtcLivenessPolicyArtifact {
    schema_version: u32,
    policy_id: String,
    artifact_hash: String,
    suspicion_k: f64,
    max_probes_per_tick: usize,
    probe_recency_decay_secs: f64,
    probe_gain_floor: f64,
    probe_budget_fraction: f64,
    conservative_probe_budget_fraction: f64,
    release_guard_enabled: bool,
    losses: [[f64; 3]; 3],
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct AtcLivenessPolicyBundle {
    schema_version: u32,
    bundle_id: String,
    bundle_hash: String,
    incumbent: AtcLivenessPolicyArtifact,
    candidate: Option<AtcLivenessPolicyArtifact>,
}

impl AtcLivenessPolicyArtifact {
    fn compute_artifact_hash(&self) -> String {
        // IMPORTANT: format every f64 with a fixed number of decimals instead
        // of using Debug/Display. The candidate bundle derives some losses
        // via binary-inexact multiplications (e.g. `6.0 * 0.9`), and both
        // `{:?}` and `{}` render those values at their shortest-round-trip
        // form — which can flip by 1 ULP across a JSON serialize/deserialize
        // pair. That would turn a perfectly round-trippable bundle into a
        // `invalid_candidate_policy_hash` on load. A fixed-precision
        // formatter (6 decimals is what all the other hashed scalar fields
        // already use) keeps the hash input stable across the pipeline.
        use std::fmt::Write as _;
        let mut losses_str = String::with_capacity(64);
        losses_str.push('[');
        for (i, row) in self.losses.iter().enumerate() {
            if i > 0 {
                losses_str.push(';');
            }
            losses_str.push('[');
            for (j, v) in row.iter().enumerate() {
                if j > 0 {
                    losses_str.push(',');
                }
                let _ = write!(losses_str, "{v:.6}");
            }
            losses_str.push(']');
        }
        losses_str.push(']');
        let serialized = format!(
            "{}|{}|{:.6}|{}|{:.6}|{:.6}|{:.6}|{:.6}|{}|{}",
            self.schema_version,
            self.policy_id,
            self.suspicion_k,
            self.max_probes_per_tick,
            self.probe_recency_decay_secs,
            self.probe_gain_floor,
            self.probe_budget_fraction,
            self.conservative_probe_budget_fraction,
            self.release_guard_enabled,
            losses_str,
        );
        format!("{:016x}", stable_fnv1a64(serialized.as_bytes()))
    }

    fn finalize(mut self) -> Self {
        self.artifact_hash = self.compute_artifact_hash();
        self
    }

    fn apply_to_core(&self, core: &mut DecisionCore<LivenessState, LivenessAction>) {
        for (action_idx, action) in [
            LivenessAction::DeclareAlive,
            LivenessAction::Suspect,
            LivenessAction::ReleaseReservations,
        ]
        .into_iter()
        .enumerate()
        {
            for (state_idx, state) in [
                LivenessState::Alive,
                LivenessState::Flaky,
                LivenessState::Dead,
            ]
            .into_iter()
            .enumerate()
            {
                core.set_loss_entry(action, state, self.losses[action_idx][state_idx]);
            }
        }
    }

    #[must_use]
    fn from_core(
        policy_id: String,
        core: &DecisionCore<LivenessState, LivenessAction>,
        base_k: f64,
    ) -> Self {
        let mut losses = [[0.0; 3]; 3];
        for (action_idx, action) in [
            LivenessAction::DeclareAlive,
            LivenessAction::Suspect,
            LivenessAction::ReleaseReservations,
        ]
        .into_iter()
        .enumerate()
        {
            for (state_idx, state) in [
                LivenessState::Alive,
                LivenessState::Flaky,
                LivenessState::Dead,
            ]
            .into_iter()
            .enumerate()
            {
                losses[action_idx][state_idx] = core.loss_entry(action, state);
            }
        }
        Self {
            schema_version: 1,
            policy_id,
            artifact_hash: String::new(),
            suspicion_k: base_k,
            max_probes_per_tick: 3,
            probe_recency_decay_secs: 60.0,
            probe_gain_floor: 0.01,
            probe_budget_fraction: 0.55,
            conservative_probe_budget_fraction: 0.25,
            release_guard_enabled: true,
            losses,
        }
        .finalize()
    }

    #[must_use]
    fn candidate_from_incumbent(incumbent: &Self) -> Self {
        let mut candidate = incumbent.clone();
        candidate.policy_id = "liveness-shadow-cautious-v1".to_string();
        candidate.suspicion_k += 0.35;
        candidate.max_probes_per_tick = candidate.max_probes_per_tick.saturating_sub(1).max(1);
        candidate.probe_recency_decay_secs = 45.0;
        candidate.probe_gain_floor = 0.02;
        candidate.probe_budget_fraction = 0.35;
        candidate.conservative_probe_budget_fraction = 0.18;
        candidate.losses[2][0] *= 1.15;
        candidate.losses[2][1] *= 1.35;
        candidate.losses[1][2] *= 0.9;
        candidate.finalize()
    }

    #[must_use]
    fn max_probes(&self, mode: AtcBudgetMode) -> usize {
        match mode {
            AtcBudgetMode::Nominal => self.max_probes_per_tick,
            AtcBudgetMode::Pressure => self.max_probes_per_tick.min(2),
            AtcBudgetMode::Conservative => self.max_probes_per_tick.min(1),
        }
    }

    #[must_use]
    fn probe_budget_fraction(&self, mode: AtcBudgetMode) -> f64 {
        match mode {
            AtcBudgetMode::Nominal => self.probe_budget_fraction,
            AtcBudgetMode::Pressure => (self.probe_budget_fraction * 0.75).clamp(0.05, 1.0),
            AtcBudgetMode::Conservative => self.conservative_probe_budget_fraction,
        }
    }

    #[must_use]
    fn expected_loss(&self, action: LivenessAction, posterior: &[(LivenessState, f64)]) -> f64 {
        let action_idx = match action {
            LivenessAction::DeclareAlive => 0,
            LivenessAction::Suspect => 1,
            LivenessAction::ReleaseReservations => 2,
        };
        posterior.iter().fold(0.0, |acc, (state, probability)| {
            let state_idx = match state {
                LivenessState::Alive => 0,
                LivenessState::Flaky => 1,
                LivenessState::Dead => 2,
            };
            acc + (*probability * self.losses[action_idx][state_idx])
        })
    }

    #[must_use]
    fn choose_action(
        &self,
        posterior: &[(LivenessState, f64)],
        release_guard_active: bool,
        mandatory_release_guard: bool,
    ) -> (LivenessAction, f64, f64) {
        let mut best_action = LivenessAction::DeclareAlive;
        let mut best_loss = f64::INFINITY;
        let mut runner_up = f64::INFINITY;
        for action in [
            LivenessAction::DeclareAlive,
            LivenessAction::Suspect,
            LivenessAction::ReleaseReservations,
        ] {
            if (mandatory_release_guard || (release_guard_active && self.release_guard_enabled))
                && action == LivenessAction::ReleaseReservations
            {
                continue;
            }
            let expected_loss = self.expected_loss(action, posterior);
            if expected_loss < best_loss {
                runner_up = best_loss;
                best_loss = expected_loss;
                best_action = action;
            } else if expected_loss < runner_up {
                runner_up = expected_loss;
            }
        }
        (best_action, best_loss, runner_up)
    }
}

impl AtcLivenessPolicyBundle {
    fn load_from_path(path: &std::path::Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("read bundle '{}': {error}", path.display()))?;
        let bundle: Self = serde_json::from_str(&raw)
            .map_err(|error| format!("parse bundle '{}': {error}", path.display()))?;
        bundle
            .validate()
            .map_err(|error| format!("validate bundle '{}': {error}", path.display()))?;
        Ok(bundle)
    }

    fn compute_bundle_hash(&self) -> String {
        let serialized = format!(
            "{}|{}|{}|{}|{}",
            self.schema_version,
            self.bundle_id,
            self.incumbent.artifact_hash,
            self.candidate
                .as_ref()
                .map_or("-", |candidate| candidate.artifact_hash.as_str()),
            self.incumbent.policy_id,
        );
        format!("{:016x}", stable_fnv1a64(serialized.as_bytes()))
    }

    fn finalize(mut self) -> Self {
        self.bundle_hash = self.compute_bundle_hash();
        self
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version == 0 || self.bundle_id.is_empty() {
            return Err("invalid_policy_bundle_metadata");
        }
        if self.incumbent.compute_artifact_hash() != self.incumbent.artifact_hash {
            return Err("invalid_incumbent_policy_hash");
        }
        if let Some(candidate) = self.candidate.as_ref()
            && candidate.compute_artifact_hash() != candidate.artifact_hash
        {
            return Err("invalid_candidate_policy_hash");
        }
        if self.compute_bundle_hash() != self.bundle_hash {
            return Err("invalid_policy_bundle_hash");
        }
        Ok(())
    }

    fn from_live_policies(
        incumbent: &AtcLivenessPolicyArtifact,
        candidate: Option<&AtcLivenessPolicyArtifact>,
        revision: u64,
    ) -> Self {
        Self {
            schema_version: 1,
            bundle_id: format!("atc-liveness-bundle-r{revision}"),
            bundle_hash: String::new(),
            incumbent: incumbent.clone(),
            candidate: candidate.cloned(),
        }
        .finalize()
    }
}

#[derive(Debug, Clone, Default)]
struct DeadlockCacheEntry {
    generation: u64,
    cycles: Vec<Vec<String>>,
}

#[derive(Debug, Clone)]
struct AtcCostModel {
    liveness_avg_micros: f64,
    deadlock_avg_micros: f64,
    gating_avg_micros: f64,
    summary_avg_micros: f64,
    per_probe_avg_micros: f64,
    alpha: f64,
}

impl Default for AtcCostModel {
    fn default() -> Self {
        Self {
            liveness_avg_micros: 300.0,
            deadlock_avg_micros: 200.0,
            gating_avg_micros: 80.0,
            summary_avg_micros: 120.0,
            per_probe_avg_micros: 120.0,
            alpha: 0.2,
        }
    }
}

impl AtcCostModel {
    fn update(&mut self, timings: &AtcStageTimings, probes_selected: usize) {
        self.liveness_avg_micros = self.alpha.mul_add(
            u64_to_f64(timings.liveness_micros),
            (1.0 - self.alpha) * self.liveness_avg_micros,
        );
        self.deadlock_avg_micros = self.alpha.mul_add(
            u64_to_f64(timings.deadlock_micros),
            (1.0 - self.alpha) * self.deadlock_avg_micros,
        );
        self.gating_avg_micros = self.alpha.mul_add(
            u64_to_f64(timings.gating_micros),
            (1.0 - self.alpha) * self.gating_avg_micros,
        );
        self.summary_avg_micros = self.alpha.mul_add(
            u64_to_f64(timings.summary_micros),
            (1.0 - self.alpha) * self.summary_avg_micros,
        );
        if probes_selected > 0 {
            let per_probe = u64_to_f64(timings.probe_micros) / usize_to_f64(probes_selected);
            self.per_probe_avg_micros = self.alpha.mul_add(
                per_probe.max(1.0),
                (1.0 - self.alpha) * self.per_probe_avg_micros,
            );
        }
    }

    #[must_use]
    fn estimated_non_probe_micros(&self) -> u64 {
        micros_f64_to_i64(
            self.liveness_avg_micros
                + self.deadlock_avg_micros
                + self.gating_avg_micros
                + self.summary_avg_micros,
        )
        .max(0)
        .try_into()
        .unwrap_or(u64::MAX)
    }

    #[must_use]
    fn estimated_probe_cost_micros(&self) -> u64 {
        micros_f64_to_i64(self.per_probe_avg_micros.max(1.0))
            .max(1)
            .try_into()
            .unwrap_or(1)
    }
}

#[derive(Debug, Clone)]
struct AtcSlowControllerState {
    pub probe_budget_fraction: f64,
    pub probe_limit: usize,
    budget_debt_micros: f64,
    integral_error: f64,
    prev_error: f64,
    kp: f64,
    ki: f64,
    last_utilization_ratio: f64,
}

impl Default for AtcSlowControllerState {
    fn default() -> Self {
        Self {
            probe_budget_fraction: 0.5,
            probe_limit: 3,
            budget_debt_micros: 0.0,
            integral_error: 0.0,
            prev_error: 0.0,
            kp: 0.1,
            ki: 0.05,
            last_utilization_ratio: 0.0,
        }
    }
}

impl AtcSlowControllerState {
    fn note_tick(
        &mut self,
        total_micros: u64,
        tick_budget_micros: u64,
        utilization_ratio: f64,
        budget_exceeded: bool,
        baseline_probe_limit: usize,
    ) {
        self.last_utilization_ratio = utilization_ratio;
        let debt_delta = i64::try_from(total_micros).unwrap_or(i64::MAX)
            - i64::try_from(tick_budget_micros).unwrap_or(i64::MAX);
        let next_debt = self.budget_debt_micros + nonnegative_i64_to_f64(debt_delta);
        self.budget_debt_micros = if debt_delta < 0 {
            (self.budget_debt_micros - nonnegative_i64_to_f64(-debt_delta)).max(0.0)
        } else {
            next_debt
        };

        // PI Controller logic
        // Target: utilization < 0.75 and minimal debt
        let target_utilization = 0.75;
        let debt_ratio = self.budget_debt_micros / u64_to_f64(tick_budget_micros.max(1));

        // Error is positive when we have slack (under-utilized, no debt)
        // Error is negative when overloaded (over-utilized, high debt)
        let mut error = target_utilization - utilization_ratio - (0.5 * debt_ratio);
        if budget_exceeded {
            error -= 0.5; // Strong penalty for exceeding hard budget
        }

        self.integral_error = (self.integral_error + error).clamp(-10.0, 10.0);

        let p_term = self.kp * error;
        let i_term = self.ki * self.integral_error;
        let nominal_bias = 0.5;

        // Update fraction with PI output (position form)
        self.probe_budget_fraction = (nominal_bias + p_term + i_term).clamp(0.05, 1.0);
        // Map fraction to discrete probe limit
        let float_limit = (self.probe_budget_fraction * usize_to_f64(baseline_probe_limit)).round();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.probe_limit = (float_limit as usize).clamp(1, baseline_probe_limit.max(1));
        }

        self.prev_error = error;
    }

    #[must_use]
    fn budget_debt_micros(&self) -> u64 {
        floor_f64_to_u64(self.budget_debt_micros)
    }
}

#[derive(Debug, Clone)]
struct AtcShadowPolicyState {
    candidate: Option<AtcLivenessPolicyArtifact>,
    disagreements: u64,
    regret_samples: u64,
    total_estimated_regret: f64,
    recent_estimated_regret: VecDeque<f64>,
}

impl Default for AtcShadowPolicyState {
    fn default() -> Self {
        Self {
            candidate: None,
            disagreements: 0,
            regret_samples: 0,
            total_estimated_regret: 0.0,
            recent_estimated_regret: VecDeque::with_capacity(64),
        }
    }
}

impl AtcShadowPolicyState {
    fn record_decision_pair(
        &mut self,
        incumbent_action: LivenessAction,
        candidate_action: LivenessAction,
        incumbent_loss: f64,
        candidate_loss: f64,
    ) {
        self.regret_samples = self.regret_samples.saturating_add(1);
        if incumbent_action != candidate_action {
            self.disagreements = self.disagreements.saturating_add(1);
        }
        let estimated_regret = (incumbent_loss - candidate_loss).max(0.0);
        self.total_estimated_regret += estimated_regret;
        if self.recent_estimated_regret.len() >= 64 {
            self.recent_estimated_regret.pop_front();
        }
        self.recent_estimated_regret.push_back(estimated_regret);
    }

    fn record_probe_disagreement(
        &mut self,
        incumbent_agents: &[String],
        candidate_agents: &[String],
    ) {
        if incumbent_agents != candidate_agents {
            self.disagreements = self.disagreements.saturating_add(1);
        }
    }

    #[must_use]
    fn average_regret(&self) -> f64 {
        if self.regret_samples == 0 {
            0.0
        } else {
            self.total_estimated_regret / u64_to_f64(self.regret_samples)
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AtcEffectSemantics {
    pub family: String,
    pub risk_level: String,
    pub utility_model: String,
    pub operator_action: String,
    pub remediation: String,
    pub escalation_policy: String,
    pub evidence_summary: String,
    pub cooldown_key: String,
    pub cooldown_micros: i64,
    pub requires_project: bool,
    pub ack_required: bool,
    pub high_risk_intervention: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AtcEffectPlan {
    /// Process-local authority is never restored from a saved/replayed report.
    #[serde(skip)]
    pub(crate) release_authority: Option<AtcReleaseAuthority>,
    pub decision_id: u64,
    pub effect_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experience_id: Option<u64>,
    pub claim_id: String,
    pub evidence_id: String,
    pub trace_id: String,
    pub timestamp_micros: i64,
    pub kind: String,
    pub category: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
    pub policy_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_loss: Option<f64>,
    pub semantics: AtcEffectSemantics,
}

#[derive(Debug, Clone)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct AtcReleaseAuthority {
    epoch: Arc<()>,
    project_key: Option<String>,
    last_activity_micros: i64,
}

#[derive(Debug, Clone)]
pub struct AtcTickReport {
    pub actions: Vec<AtcTickAction>,
    pub effects: Vec<AtcEffectPlan>,
    pub summary: AtcSummarySnapshot,
}

/// Top-level ATC engine that orchestrates all subsystems.
#[derive(Debug)]
pub struct AtcEngine {
    /// Retained by planned releases so even identical replay records cannot
    /// acquire authority from a replacement engine.
    release_epoch: Arc<()>,
    /// Configuration.
    config: AtcConfig,
    /// Whether the ATC has registered itself as an agent.
    registered: bool,
    /// Liveness decision core.
    #[allow(dead_code)]
    liveness_core: DecisionCore<LivenessState, LivenessAction>,
    /// Conflict decision core.
    #[allow(dead_code)]
    conflict_core: DecisionCore<ConflictState, ConflictAction>,
    /// Per-agent liveness tracking.
    agents: HashMap<String, AgentLivenessEntry>,
    /// Saturating count of identity or metadata admissions refused at capacity.
    /// A nonzero count permanently marks liveness coverage as incomplete;
    /// forgetting the refused identities must not restore release authority.
    agent_capacity_refusals: u64,
    /// Prior routes' latest event for each rebound name. This rejects late observations
    /// without treating another project's activity as evidence about the current route.
    previous_route_activity: HashMap<String, i64>,
    /// Cached deterministic agent ordering for summary rendering.
    sorted_agent_names: Vec<String>,
    /// Whether the cached agent ordering must be rebuilt.
    agent_order_dirty: bool,
    /// Incremental liveness review schedule.
    liveness_schedule: BinaryHeap<Reverse<ScheduledAgentReview>>,
    /// Agents that must be reevaluated immediately due to policy changes.
    dirty_agents: BTreeSet<String>,
    /// Alternate eligible schedule and policy work, including across ticks
    /// whose review budget is one. Each queue retains its own ordering.
    dirty_review_next: bool,
    /// Per-project conflict graphs.
    conflict_graphs: HashMap<String, ProjectConflictGraph>,
    /// Total edges across all projects, bounded by `max_tracked_agents`.
    conflict_edge_count: usize,
    /// Saturating refusal count; latches incomplete coverage until reset.
    conflict_capacity_refusals: u64,
    /// Projects whose conflict state has changed since the last cached render.
    dirty_projects: HashSet<String>,
    /// Lifetime communication totals with bounded recent entity detail.
    session_summary: SessionSummary,
    /// Cross-thread participation graph for communication-aware coordination.
    thread_participation: ThreadParticipationGraph,
    /// Cached deadlock SCCs by project.
    deadlock_cache: HashMap<String, DeadlockCacheEntry>,
    /// Total number of currently cached deadlock cycles across all projects.
    deadlock_cycle_total: usize,
    /// Cumulative cache hits for deadlock reuse.
    deadlock_cache_hits: u64,
    /// Cumulative cache misses for deadlock reuse.
    deadlock_cache_misses: u64,
    /// Calibration guard (safe mode policy).
    calibration: CalibrationGuard,
    /// E-process martingale monitor.
    eprocess: EProcessMonitor,
    /// CUSUM regime change detector.
    cusum: CusumDetector,
    /// Counterfactual regret tracker.
    regret: RegretTracker,
    /// Evidence ledger.
    ledger: EvidenceLedger,
    /// Incremental stage cost model for budget-aware probe selection.
    cost_model: AtcCostModel,
    /// Slow controller that adapts probe pressure on a coarser timescale.
    slow_controller: AtcSlowControllerState,
    /// Policy-as-data artifact for live liveness decisions.
    incumbent_policy: AtcLivenessPolicyArtifact,
    /// Shadow-mode candidate policy.
    shadow_policy: AtcShadowPolicyState,
    /// Deterministic policy bundle used for replay and validation.
    policy_bundle: AtcLivenessPolicyBundle,
    /// Monotonic policy revision for operator visibility.
    policy_revision: u64,
    /// Most recent stage timings emitted by the kernel.
    last_stage_timings: AtcStageTimings,
    /// Most recent kernel telemetry snapshot.
    last_kernel_telemetry: AtcKernelTelemetry,
    /// Most recent budget telemetry snapshot.
    last_budget_telemetry: AtcBudgetTelemetry,
    /// Most recent policy telemetry snapshot.
    last_policy_telemetry: AtcPolicyTelemetry,
    /// Last processed event sequence number (incremental computation).
    #[allow(dead_code)]
    last_event_seq: u64,
    /// Outstanding liveness decisions awaiting eventual ground-truth feedback.
    pending_liveness_feedback: HashMap<String, PendingLivenessFeedback>,
    /// Engine tick count.
    tick_count: u64,
    /// Monotonic snapshot sequence counter.
    snapshot_seq: u64,
    /// Number of feedback resolutions received (resolved experiences).
    resolved_experience_count: u64,
    /// Feedback windows closed without an independent outcome observation.
    /// Expiration and supersession are censored, never successful predictions.
    censored_experience_count: u64,
    /// Per-agent intervention counts for concentration detection.
    agent_intervention_counts: HashMap<String, u64>,
    /// Cached state from the previous snapshot for delta computation.
    prev_snapshot_state: PrevSnapshotState,
    /// Recent reservation lifecycle outcomes for expiry sweep correlation
    /// (br-bn0vb.10). Paths are not retained: outcome correlation only needs the
    /// scoped identity, event kind, and timestamp.
    /// Ring buffer bounded to MAX_RESERVATION_EVENT_LOG entries.
    reservation_event_log: VecDeque<ReservationEvent>,
    /// Bounded per-project, per-agent outcomes that survive event-ring eviction.
    /// Under index pressure, its timestamp floor also invalidates older ring
    /// evidence so forgetting a newer outcome cannot invent a successful one.
    reservation_last_outcome: BoundedOutcomes<(String, String), ReservationEventKind>,
}

const MAX_RESERVATION_EVENT_LOG: usize = 512;
const MAX_RESERVATION_OUTCOME_IDENTITIES: usize = 4_096;

#[derive(Debug, Clone)]
// `atc.rs` re-exports this module with `pub use engine::*` from a `pub mod atc`,
// so `pub(crate)` here is NOT redundant: widening it to `pub` would add these
// crate-internal types to the crate's public API.
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct ReservationEvent {
    pub kind: ReservationEventKind,
    pub agent: String,
    pub project: String,
    pub timestamp_micros: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) enum ReservationEventKind {
    Granted,
    Released,
    Renewed,
    ForceReleased,
    Conflicted,
}

/// Minimal cached state from the prior summary snapshot for delta computation.
#[derive(Debug, Clone, Default)]
struct PrevSnapshotState {
    posture: Option<ExecutionPosture>,
    regime: Option<SummaryRegimeState>,
    policy_revision: u64,
    agent_count: usize,
    safe_mode: bool,
}

#[derive(Debug, Default)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct LivenessEvaluation {
    due_agents: usize,
    actions: Vec<(String, LivenessAction)>,
    decision_metadata: HashMap<String, LivenessDecisionMetadata>,
}

#[derive(Debug, Clone)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct LivenessDecisionMetadata {
    decision_id: u64,
}

impl AtcEngine {
    fn seeded_rhythm(program: &str) -> AgentRhythm {
        ATC_POPULATION
            .get()
            .and_then(|lock| lock.lock().ok())
            .map_or_else(
                || AgentRhythm::new(program_prior_interval_secs(program)),
                |pop| pop.create_rhythm(program),
            )
    }

    /// Create a new ATC engine with the given configuration.
    #[must_use]
    pub fn new(mut config: AtcConfig) -> Self {
        config.max_tracked_agents = config
            .max_tracked_agents
            .clamp(1, mcp_agent_mail_core::config::ATC_POPULATION_LIMIT_MAX);
        let calibration = CalibrationGuard::new(config.safe_mode_recovery_count);
        let eprocess = EProcessMonitor::new(0.85, config.eprocess_alert_threshold);
        let cusum = CusumDetector::new(0.15, config.cusum_threshold, config.cusum_delta);
        let regret = RegretTracker::new(100);
        let ledger = EvidenceLedger::new(config.ledger_capacity);
        let mut liveness_core = default_liveness_core();
        let mut incumbent_policy = AtcLivenessPolicyArtifact::from_core(
            "liveness-incumbent-r1".to_string(),
            &liveness_core,
            config.suspicion_k,
        );
        let mut shadow_policy = AtcShadowPolicyState {
            candidate: Some(AtcLivenessPolicyArtifact::candidate_from_incumbent(
                &incumbent_policy,
            )),
            ..AtcShadowPolicyState::default()
        };
        let mut policy_bundle = AtcLivenessPolicyBundle::from_live_policies(
            &incumbent_policy,
            shadow_policy.candidate.as_ref(),
            1,
        );
        let policy_revision = 1;
        if let Some(path) = config.policy_bundle_path.as_deref() {
            match AtcLivenessPolicyBundle::load_from_path(std::path::Path::new(path)) {
                Ok(bundle) => {
                    bundle.incumbent.apply_to_core(&mut liveness_core);
                    incumbent_policy = bundle.incumbent.clone();
                    shadow_policy = AtcShadowPolicyState {
                        candidate: bundle.candidate.clone(),
                        ..AtcShadowPolicyState::default()
                    };
                    policy_bundle = bundle;
                    tracing::info!(path, bundle = %policy_bundle.bundle_id, "loaded ATC policy bundle from disk");
                }
                Err(error) => {
                    tracing::warn!(path, %error, "failed to load ATC policy bundle; using in-process defaults");
                }
            }
        }
        debug_assert!(policy_bundle.validate().is_ok());

        Self {
            release_epoch: Arc::new(()),
            config,
            registered: false,
            liveness_core,
            conflict_core: default_conflict_core(),
            agents: HashMap::new(),
            previous_route_activity: HashMap::new(),
            agent_capacity_refusals: 0,
            sorted_agent_names: Vec::new(),
            agent_order_dirty: false,
            liveness_schedule: BinaryHeap::new(),
            dirty_agents: BTreeSet::new(),
            dirty_review_next: false,
            conflict_graphs: HashMap::new(),
            conflict_edge_count: 0,
            conflict_capacity_refusals: 0,
            dirty_projects: HashSet::new(),
            session_summary: SessionSummary::default(),
            thread_participation: ThreadParticipationGraph::default(),
            deadlock_cache: HashMap::new(),
            deadlock_cycle_total: 0,
            deadlock_cache_hits: 0,
            deadlock_cache_misses: 0,
            calibration,
            eprocess,
            cusum,
            regret,
            ledger,
            cost_model: AtcCostModel::default(),
            slow_controller: AtcSlowControllerState {
                probe_limit: incumbent_policy.max_probes_per_tick,
                ..AtcSlowControllerState::default()
            },
            incumbent_policy,
            shadow_policy,
            policy_bundle,
            policy_revision,
            last_stage_timings: AtcStageTimings::default(),
            last_kernel_telemetry: AtcKernelTelemetry::default(),
            last_budget_telemetry: AtcBudgetTelemetry::default(),
            last_policy_telemetry: AtcPolicyTelemetry::default(),
            last_event_seq: 0,
            pending_liveness_feedback: HashMap::new(),
            tick_count: 0,
            snapshot_seq: 0,
            resolved_experience_count: 0,
            censored_experience_count: 0,
            agent_intervention_counts: HashMap::new(),
            prev_snapshot_state: PrevSnapshotState::default(),
            reservation_event_log: VecDeque::new(),
            reservation_last_outcome: BoundedOutcomes::new(MAX_RESERVATION_OUTCOME_IDENTITIES),
        }
    }

    /// Create an engine for testing (disabled by default, in-memory).
    #[cfg(test)]
    #[must_use]
    pub fn new_for_testing() -> Self {
        Self::new(AtcConfig {
            enabled: true,
            ..AtcConfig::default()
        })
    }

    /// Whether the ATC is enabled.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.config.enabled
    }

    /// Whether the ATC has registered itself.
    #[must_use]
    pub const fn registered(&self) -> bool {
        self.registered
    }

    /// Whether safe mode is active.
    #[must_use]
    pub const fn is_safe_mode(&self) -> bool {
        self.calibration.is_safe_mode()
    }

    /// Access the evidence ledger.
    #[must_use]
    pub const fn ledger(&self) -> &EvidenceLedger {
        &self.ledger
    }

    /// Access the e-process monitor.
    #[must_use]
    pub const fn eprocess(&self) -> &EProcessMonitor {
        &self.eprocess
    }

    /// Access the CUSUM detector.
    #[must_use]
    pub const fn cusum(&self) -> &CusumDetector {
        &self.cusum
    }

    /// Access the regret tracker.
    #[must_use]
    pub const fn regret(&self) -> &RegretTracker {
        &self.regret
    }

    /// Current tick count.
    #[must_use]
    pub const fn tick_count(&self) -> u64 {
        self.tick_count
    }

    /// Get liveness state for an agent.
    #[must_use]
    pub fn agent_liveness(&self, name: &str) -> Option<LivenessState> {
        self.agents.get(name).map(|e| e.state)
    }

    /// Get all tracked agent names.
    #[must_use]
    pub fn tracked_agents(&self) -> Vec<&str> {
        self.agents.keys().map(String::as_str).collect()
    }

    fn agent_project_key(&self, agent: &str) -> Option<String> {
        self.agents
            .get(agent)
            .and_then(|entry| entry.project_key.clone())
    }

    /// Get the alive-state posterior probability for an agent.
    #[must_use]
    pub fn agent_alive_posterior(&self, name: &str) -> Option<f64> {
        self.agents.get(name).map(|entry| {
            entry
                .core
                .posterior()
                .iter()
                .find(|(s, _)| *s == LivenessState::Alive)
                .map_or(0.0, |(_, p)| *p)
        })
    }

    /// Mutable access to the e-process monitor (for replay harness).
    pub(crate) fn eprocess_mut(&mut self) -> &mut EProcessMonitor {
        &mut self.eprocess
    }

    /// Mutable access to the CUSUM detector (for replay harness).
    pub(crate) fn cusum_mut(&mut self) -> &mut CusumDetector {
        &mut self.cusum
    }

    fn conflict_edge_ttl_micros(&self) -> i64 {
        self.config
            .advisory_cooldown_micros
            .max(self.config.probe_interval_micros.saturating_mul(4))
            .max(60_000_000)
    }

    fn note_message_sent(
        &mut self,
        from: &str,
        to: &[String],
        thread_id: Option<&str>,
        timestamp_micros: i64,
    ) {
        self.session_summary.absorb(&SynthesisEvent::MessageSent {
            from: from.to_string(),
            to: to.to_vec(),
            thread_id: thread_id.map(str::to_string),
            timestamp_micros,
        });
        if let Some(thread_id) =
            thread_id.filter(|thread_id| !thread_id.is_empty() && *thread_id != "unthreaded")
        {
            self.thread_participation
                .record_participation(from, thread_id);
            for recipient in to {
                self.thread_participation
                    .record_participation(recipient, thread_id);
            }
        }
    }

    fn note_message_received(
        &mut self,
        agent: &str,
        thread_id: Option<&str>,
        timestamp_micros: i64,
    ) {
        self.session_summary
            .absorb(&SynthesisEvent::MessageReceived {
                agent: agent.to_string(),
                timestamp_micros,
            });
        if let Some(thread_id) =
            thread_id.filter(|thread_id| !thread_id.is_empty() && *thread_id != "unthreaded")
        {
            self.thread_participation
                .record_participation(agent, thread_id);
        }
    }

    pub(crate) fn note_build_slot_acquired(&mut self, agent: &str, timestamp_micros: i64) {
        self.session_summary
            .absorb(&SynthesisEvent::BuildSlotAcquired {
                agent: agent.to_string(),
                timestamp_micros,
            });
    }

    pub(crate) fn note_build_slot_renewed(&mut self, agent: &str, timestamp_micros: i64) {
        self.session_summary
            .absorb(&SynthesisEvent::BuildSlotRenewed {
                agent: agent.to_string(),
                timestamp_micros,
            });
    }

    pub(crate) fn note_build_slot_released(&mut self, agent: &str, timestamp_micros: i64) {
        self.session_summary
            .absorb(&SynthesisEvent::BuildSlotReleased {
                agent: agent.to_string(),
                timestamp_micros,
            });
    }

    pub(crate) fn note_reservation_granted(
        &mut self,
        agent: &str,
        paths: &[String],
        exclusive: bool,
        project: &str,
        timestamp_micros: i64,
    ) {
        self.session_summary
            .absorb(&SynthesisEvent::ReservationGranted {
                agent: agent.to_string(),
                timestamp_micros,
            });
        self.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::Granted,
            agent: agent.to_string(),
            project: project.to_string(),
            timestamp_micros,
        });
        if !exclusive || paths.is_empty() {
            return;
        }
        let Some(graph) = self.conflict_graphs.get_mut(project) else {
            return;
        };
        let before = graph.edge_count();
        let cleared = graph.clear_blocked_conflicts_for_grant(agent, paths);
        let removed_edges = before.saturating_sub(graph.edge_count());
        self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed_edges);
        self.finish_conflict_resolution(project, cleared, timestamp_micros);
    }

    pub(crate) fn note_reservation_released(
        &mut self,
        agent: &str,
        paths: &[String],
        project: &str,
        timestamp_micros: i64,
    ) {
        self.session_summary
            .absorb(&SynthesisEvent::ReservationReleased {
                agent: agent.to_string(),
                timestamp_micros,
            });
        self.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::Released,
            agent: agent.to_string(),
            project: project.to_string(),
            timestamp_micros,
        });
        let Some(graph) = self.conflict_graphs.get_mut(project) else {
            return;
        };
        let before = graph.edge_count();
        let cleared = graph.clear_holder_conflicts_for_release(agent, paths);
        let removed_edges = before.saturating_sub(graph.edge_count());
        self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed_edges);
        self.finish_conflict_resolution(project, cleared, timestamp_micros);
    }

    pub(crate) fn note_reservation_renewed(
        &mut self,
        agent: &str,
        paths: &[String],
        project: &str,
        timestamp_micros: i64,
    ) {
        self.session_summary
            .absorb(&SynthesisEvent::ReservationRenewed {
                agent: agent.to_string(),
                timestamp_micros,
            });
        self.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::Renewed,
            agent: agent.to_string(),
            project: project.to_string(),
            timestamp_micros,
        });
        if !paths.is_empty() {
            let Some(graph) = self.conflict_graphs.get_mut(project) else {
                return;
            };
            let before = graph.edge_count();
            let cleared = graph.clear_blocked_conflicts_for_grant(agent, paths);
            let removed_edges = before.saturating_sub(graph.edge_count());
            self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed_edges);
            self.finish_conflict_resolution(project, cleared, timestamp_micros);
        }
    }

    pub(crate) fn note_reservation_force_released(
        &mut self,
        agent: &str,
        paths: &[String],
        project: &str,
        timestamp_micros: i64,
    ) {
        self.session_summary
            .absorb(&SynthesisEvent::ReservationForceReleased {
                agent: agent.to_string(),
                timestamp_micros,
            });
        self.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::ForceReleased,
            agent: agent.to_string(),
            project: project.to_string(),
            timestamp_micros,
        });
        let Some(graph) = self.conflict_graphs.get_mut(project) else {
            return;
        };
        let before = graph.edge_count();
        let cleared = graph.clear_holder_conflicts_for_release(agent, paths);
        let removed_edges = before.saturating_sub(graph.edge_count());
        self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed_edges);
        self.finish_conflict_resolution(project, cleared, timestamp_micros);
    }

    pub(crate) fn note_reservation_conflicts<T: AsRef<str>>(
        &mut self,
        requester: &str,
        project: &str,
        conflicts: &[(T, T, T)],
        timestamp_micros: i64,
    ) {
        if requester.is_empty() || conflicts.is_empty() {
            return;
        }
        if requester.len() > MAX_CONFLICT_AGENT_BYTES || project.len() > MAX_CONFLICT_PROJECT_BYTES
        {
            self.note_conflict_capacity_refusals(conflicts.len());
            // Do not clone an oversized identity into the outcome ring/index.
            // Its missing newer conflict must not expose older successful
            // evidence from either view as the apparent latest observation.
            self.reservation_last_outcome
                .forget_through(timestamp_micros);
            return;
        }
        self.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::Conflicted,
            agent: requester.to_string(),
            project: project.to_string(),
            timestamp_micros,
        });
        let mut changed = false;
        let mut refused = 0_usize;
        for (holder, requested_path, holder_path_pattern) in conflicts {
            let holder = holder.as_ref();
            if holder.is_empty() || holder == requester {
                continue;
            }
            let can_add_edge = self.conflict_edge_count < self.config.max_tracked_agents;
            let admission = if let Some(graph) = self.conflict_graphs.get_mut(project) {
                graph.record_blocking_conflict(
                    holder,
                    requester,
                    requested_path.as_ref(),
                    holder_path_pattern.as_ref(),
                    timestamp_micros,
                    can_add_edge,
                )
            } else if can_add_edge {
                let mut graph = ProjectConflictGraph::default();
                let admission = graph.record_blocking_conflict(
                    holder,
                    requester,
                    requested_path.as_ref(),
                    holder_path_pattern.as_ref(),
                    timestamp_micros,
                    true,
                );
                // Never allocate empty project/cache identities for invalid or
                // refused observations. Nonempty projects cannot exceed edges.
                if admission == ConflictAdmission::Added {
                    self.conflict_graphs.insert(project.to_string(), graph);
                }
                admission
            } else {
                ConflictAdmission::Refused
            };
            match admission {
                ConflictAdmission::Added => {
                    self.conflict_edge_count += 1;
                    changed = true;
                }
                ConflictAdmission::Updated => changed = true,
                ConflictAdmission::Refused => refused = refused.saturating_add(1),
                ConflictAdmission::Unchanged => {}
            }
        }
        self.note_conflict_capacity_refusals(refused);
        if changed {
            self.dirty_projects.insert(project.to_string());
            self.session_summary
                .absorb(&SynthesisEvent::ConflictDetected { timestamp_micros });
        }
    }

    fn note_conflict_capacity_refusals(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        if self.conflict_capacity_refusals == 0 {
            self.mark_agents_dirty();
        }
        self.conflict_capacity_refusals = self
            .conflict_capacity_refusals
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }

    fn finish_conflict_resolution(&mut self, project: &str, cleared: usize, timestamp_micros: i64) {
        if self
            .conflict_graphs
            .get(project)
            .is_some_and(|graph| graph.hard_edges.is_empty())
        {
            // Project identities must live only as long as their conflicts.
            // Keeping empty graphs also grows the deadlock cache and makes
            // every future tick revisit all historical reservation projects.
            self.conflict_graphs.remove(project);
            self.dirty_projects.remove(project);
            if let Some(cached) = self.deadlock_cache.remove(project) {
                self.deadlock_cycle_total = self
                    .deadlock_cycle_total
                    .saturating_sub(cached.cycles.len());
            }
        } else if cleared > 0 {
            self.dirty_projects.insert(project.to_string());
        }
        if cleared > 0 {
            self.session_summary
                .absorb(&SynthesisEvent::ConflictResolved { timestamp_micros });
        }
    }

    fn push_reservation_event(&mut self, event: ReservationEvent) {
        if event.kind != ReservationEventKind::Granted
            && !event.project.trim().is_empty()
            && !event.agent.trim().is_empty()
        {
            self.reservation_last_outcome.observe(
                (
                    event.project.trim().to_string(),
                    event.agent.to_ascii_lowercase(),
                ),
                event.kind,
                event.timestamp_micros,
            );
        }
        if self.reservation_event_log.len() >= MAX_RESERVATION_EVENT_LOG {
            self.reservation_event_log.pop_front();
        }
        self.reservation_event_log.push_back(event);
    }

    pub(crate) fn reservation_outcome_for_agent(
        &self,
        agent: &str,
        project: &str,
        since_micros: i64,
    ) -> Option<ReservationEventKind> {
        let project = project.trim();
        if project.is_empty() || agent.trim().is_empty() {
            return None;
        }
        // Agent names are only unique within a project. Both the ring and its
        // eviction fallback must carry that scope; an unrelated project's
        // release is not evidence that this intervention succeeded. The index's
        // forgetting floor applies to both lanes: an older ring entry must not
        // become ground truth after a newer indexed outcome was discarded.
        let recent = self.reservation_event_log.iter().filter_map(|event| {
            (event.timestamp_micros >= since_micros
                && self
                    .reservation_last_outcome
                    .retains_timestamp(event.timestamp_micros)
                && event.kind != ReservationEventKind::Granted
                && event.agent.eq_ignore_ascii_case(agent)
                && crate::atc_project_keys_match(&event.project, project))
            .then_some(OutcomeEvidence::observed(
                event.timestamp_micros,
                event.kind,
            ))
        });
        let retained = self.reservation_last_outcome.iter().filter_map(
            |((cached_project, cached_agent), evidence)| {
                (evidence.timestamp_micros >= since_micros
                    && cached_agent.eq_ignore_ascii_case(agent)
                    && crate::atc_project_keys_match(cached_project, project))
                .then_some(evidence)
            },
        );
        latest_outcome(recent.chain(retained))
    }

    fn note_atc_intervention(&mut self, timestamp_micros: i64) {
        self.session_summary
            .absorb(&SynthesisEvent::AtcIntervention { timestamp_micros });
    }

    fn record_pending_liveness_feedback(
        &mut self,
        agent: &str,
        action: LivenessAction,
        expected_loss: f64,
        issued_at_micros: i64,
    ) {
        if action == LivenessAction::DeclareAlive {
            return;
        }
        if self
            .pending_liveness_feedback
            .insert(
                agent.to_string(),
                PendingLivenessFeedback {
                    project_key: self
                        .agents
                        .get(agent)
                        .and_then(|entry| entry.project_key.clone()),
                    action,
                    expected_loss,
                    issued_at_micros,
                    alive_loss_at_issue: self
                        .liveness_core
                        .loss_entry(action, LivenessState::Alive),
                    correct_if_alive_at_issue: action
                        == self
                            .liveness_core
                            .best_action_for_state(LivenessState::Alive),
                },
            )
            .is_some()
        {
            // The bounded per-agent frontier retains the newest decision. A
            // superseded decision has no attributable outcome; replacing it
            // must not silently turn it into resolved learning evidence.
            self.censored_experience_count = self.censored_experience_count.saturating_add(1);
        }
    }

    /// Starts the global e-process over when it alarms while safe mode is
    /// already active (br-vhu2j). The alarm has nothing left to trigger then,
    /// and its evidence never drains on its own (see
    /// [`EProcessMonitor::restart_global`]), so leaving safe mode must wait on a
    /// fresh test rather than on one that can no longer recover. Every path that
    /// feeds the calibration guard calls this right after the guard's update.
    fn restart_eprocess_alarm_in_safe_mode(&mut self) {
        if self.calibration.is_safe_mode() && self.eprocess.miscalibrated() {
            self.eprocess.restart_global();
        }
    }

    fn apply_liveness_feedback(
        &mut self,
        agent: &str,
        action: LivenessAction,
        true_state: LivenessState,
        predicted_loss: f64,
        actual_loss: f64,
        correct: bool,
        timestamp_micros: i64,
    ) {
        self.resolved_experience_count = self.resolved_experience_count.saturating_add(1);
        *self
            .agent_intervention_counts
            .entry(agent.to_string())
            .or_insert(0) += 1;
        self.eprocess
            .update(correct, AtcSubsystem::Liveness, Some(agent));
        self.cusum.update(!correct, timestamp_micros);

        let ep_snapshot = self.eprocess.clone();
        let cusum_snapshot = self.cusum.clone();
        if self
            .calibration
            .update(&ep_snapshot, &cusum_snapshot, correct, timestamp_micros)
        {
            self.mark_agents_dirty();
        }
        self.restart_eprocess_alarm_in_safe_mode();

        if let Some(conformal_lock) = ATC_CONFORMAL.get()
            && let Ok(mut conformal) = conformal_lock.lock()
        {
            conformal.observe(AtcSubsystem::Liveness, predicted_loss, actual_loss);
        }

        if let Some(thresholds_lock) = ATC_THRESHOLDS.get()
            && let Ok(mut thresholds) = thresholds_lock.lock()
            && let Some(adaptive) = thresholds.get_mut(agent)
        {
            adaptive.record_outcome(correct);
        }

        if let Some(tuner_lock) = ATC_LIVENESS_TUNER.get()
            && let Ok(mut tuner) = tuner_lock.lock()
        {
            let regret = (predicted_loss - actual_loss).abs();
            tuner.record_outcome(action, true_state, regret);
            if tuner.maybe_update(&mut self.liveness_core) {
                self.propagate_liveness_policy();
            }
        }

        let silence = self
            .agents
            .get(agent)
            .map_or(0, |entry| entry.rhythm.silence_duration(timestamp_micros));
        if let Some(survival_lock) = ATC_SURVIVAL.get()
            && let Ok(mut survival) = survival_lock.lock()
        {
            let estimator = survival
                .entry("all".to_string())
                .or_insert_with(|| KaplanMeierEstimator::new(1000));
            estimator.observe(silence, true_state != LivenessState::Alive);
        }
    }

    fn resolve_pending_feedback_on_activity(
        &mut self,
        agent: &str,
        project_key: Option<&str>,
        timestamp_micros: i64,
    ) {
        let Some(pending) = self.pending_liveness_feedback.get(agent) else {
            return;
        };
        if timestamp_micros <= pending.issued_at_micros {
            return;
        }
        let expired = timestamp_micros.saturating_sub(pending.issued_at_micros)
            >= self.liveness_feedback_window_micros();
        if !expired
            && project_key.is_none()
            && pending.project_key.is_some()
            && self
                .agents
                .get(agent)
                .and_then(|entry| entry.project_key.as_deref())
                == pending.project_key.as_deref()
        {
            // An unscoped signal from a still-tracked name leaves the decision
            // open for a later, attributable observation within its window.
            return;
        }
        let Some(pending) = self.pending_liveness_feedback.remove(agent) else {
            return;
        };
        if expired || pending.project_key.as_deref() != project_key {
            self.censored_experience_count = self.censored_experience_count.saturating_add(1);
            return;
        }
        // Independent activity establishes Alive. Score the issued action
        // against that state using the issued policy's costs: suspecting a live
        // agent is not a correct Flaky prediction merely because it replied.
        self.apply_liveness_feedback(
            agent,
            pending.action,
            LivenessState::Alive,
            pending.expected_loss,
            pending.alive_loss_at_issue,
            pending.correct_if_alive_at_issue,
            timestamp_micros,
        );
    }

    fn liveness_feedback_window_micros(&self) -> i64 {
        self.config.probe_interval_micros.max(60_000_000)
    }

    fn expire_stale_liveness_feedback(&mut self, now_micros: i64) {
        let feedback_window_micros = self.liveness_feedback_window_micros();
        let before = self.pending_liveness_feedback.len();
        self.pending_liveness_feedback.retain(|_, pending| {
            now_micros.saturating_sub(pending.issued_at_micros) < feedback_window_micros
        });
        // An agent's inferred Dead/Flaky state is the prediction under review,
        // not ground truth. Silence alone cannot validate that prediction or
        // train calibration, adaptive thresholds, survival, or the loss tuner.
        // The bounded frontier can expire while the outcome remains unknown.
        let expired = before.saturating_sub(self.pending_liveness_feedback.len());
        self.censored_experience_count = self
            .censored_experience_count
            .saturating_add(u64::try_from(expired).unwrap_or(u64::MAX));
    }

    fn prune_stale_conflicts(&mut self, now_micros: i64) {
        let cutoff = now_micros.saturating_sub(self.conflict_edge_ttl_micros());
        let dirty_projects: Vec<String> = self.conflict_graphs.keys().cloned().collect();
        for project in dirty_projects {
            let removed = self
                .conflict_graphs
                .get_mut(&project)
                .map_or(0, |graph| graph.prune_stale_edges(cutoff));
            self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed);
            self.finish_conflict_resolution(&project, removed, now_micros);
        }
    }

    fn prune_agent_from_conflict_graphs(&mut self, agent_name: &str) {
        let Some(project_key) = self.agent_project_key(agent_name) else {
            // A bare name is not evidence about any project's reservations.
            return;
        };
        // Names are only unique within a project. A liveness transition must
        // not erase wait edges belonging to an unrelated namesake. Tool hints
        // can use a slug while reservation observations retain the full path.
        let dirty_projects: Vec<String> = self
            .conflict_graphs
            .keys()
            .filter(|project| crate::atc_project_keys_match(project, &project_key))
            .cloned()
            .collect();
        // A slug can match distinct absolute paths. It cannot select which
        // namesake died, so retain every edge if the candidates disagree on
        // their full project identity. Legitimate path/slug aliases still work.
        let mut full_projects = dirty_projects
            .iter()
            .filter(|project| !crate::looks_like_project_slug(project));
        if let Some(anchor) = full_projects.next()
            && full_projects.any(|project| !crate::atc_project_keys_match(anchor, project))
        {
            return;
        }
        let timestamp_micros = mcp_agent_mail_core::timestamps::now_micros();
        for project in dirty_projects {
            let removed = self
                .conflict_graphs
                .get_mut(&project)
                .map_or(0, |graph| graph.remove_agent(agent_name));
            self.conflict_edge_count = self.conflict_edge_count.saturating_sub(removed);
            self.finish_conflict_resolution(&project, removed, timestamp_micros);
        }
    }

    fn capacity_guard_reason(&self) -> Option<&'static str> {
        if self.agent_capacity_refusals > 0 {
            Some("agent_capacity")
        } else if self.conflict_capacity_refusals > 0 {
            Some("conflict_capacity")
        } else {
            None
        }
    }

    fn current_release_guard_reason(&self) -> Option<String> {
        self.capacity_guard_reason().map_or_else(
            || {
                if self.policy_bundle.validate().is_err() {
                    Some("policy_bundle_invalid".to_string())
                } else if self.calibration.is_safe_mode() {
                    Some("calibration_safe_mode".to_string())
                } else if self.slow_controller.probe_budget_fraction < 0.2 {
                    Some("budget_pressure".to_string())
                } else {
                    None
                }
            },
            |reason| Some(reason.to_string()),
        )
    }

    /// Validate a queued release against the same engine that holds the current
    /// activity and policy.
    ///
    /// The retained epoch binds a proposal to this engine even when replay
    /// reproduces the same numeric decision ID and trace.
    fn release_effect_admission(&self, effect: &AtcEffectPlan) -> Result<i64, &'static str> {
        let authority = effect
            .release_authority
            .as_ref()
            .filter(|authority| Arc::ptr_eq(&authority.epoch, &self.release_epoch))
            .ok_or("release_decision_stale")?;
        let record = self
            .ledger
            .get(effect.decision_id)
            .ok_or("release_decision_stale")?;
        if effect.kind != "release_reservations_requested"
            || effect.semantics.family != "reservation_release"
            || record.subsystem != AtcSubsystem::Liveness
            || record.action != "ReleaseReservations"
            || record.subject != effect.agent
            || record.timestamp_micros != effect.timestamp_micros
            || record.trace_id != effect.trace_id
            || record.claim_id != effect.claim_id
            || record.evidence_id != effect.evidence_id
            || record.policy_id != effect.policy_id
            || effect.policy_revision != self.policy_revision
            || effect.policy_id.as_deref() != Some(self.incumbent_policy.policy_id.as_str())
        {
            return Err("release_decision_stale");
        }
        let entry = self
            .agents
            .get(&effect.agent)
            .ok_or("release_liveness_changed")?;
        if effect.project_key.is_none()
            || authority.project_key != effect.project_key
            || entry.project_key.as_deref() != effect.project_key.as_deref()
        {
            return Err("release_project_changed");
        }
        if entry.state != LivenessState::Dead
            || entry.rhythm.last_activity_ts <= 0
            || entry.rhythm.last_activity_ts != authority.last_activity_micros
            || entry.rhythm.last_activity_ts > effect.timestamp_micros
        {
            return Err("release_liveness_changed");
        }
        let (action, _, _) = self.incumbent_policy.choose_action(
            entry.core.posterior(),
            self.current_release_guard_reason().is_some(),
            self.capacity_guard_reason().is_some(),
        );
        if action != LivenessAction::ReleaseReservations {
            return Err("release_policy_changed");
        }
        Ok(authority.last_activity_micros)
    }

    fn mark_agents_dirty(&mut self) {
        self.dirty_agents.extend(self.agents.keys().cloned());
    }

    fn mark_agent_order_dirty(&mut self) {
        self.agent_order_dirty = true;
    }

    fn sorted_agent_names(&mut self) -> &[String] {
        if self.agent_order_dirty {
            self.sorted_agent_names = self.agents.keys().cloned().collect();
            self.sorted_agent_names.sort();
            self.agent_order_dirty = false;
        }
        &self.sorted_agent_names
    }

    fn refresh_incumbent_policy_from_core(&mut self) {
        self.policy_revision = self.policy_revision.saturating_add(1);
        self.incumbent_policy = AtcLivenessPolicyArtifact::from_core(
            format!("liveness-incumbent-r{}", self.policy_revision),
            &self.liveness_core,
            self.config.suspicion_k,
        );
        self.shadow_policy.candidate = Some(AtcLivenessPolicyArtifact::candidate_from_incumbent(
            &self.incumbent_policy,
        ));
        self.slow_controller.probe_limit = self
            .slow_controller
            .probe_limit
            .min(self.incumbent_policy.max_probes_per_tick.max(1));
        self.policy_bundle = AtcLivenessPolicyBundle::from_live_policies(
            &self.incumbent_policy,
            self.shadow_policy.candidate.as_ref(),
            self.policy_revision,
        );
        self.mark_agents_dirty();
    }

    fn schedule_entry_for_push(&mut self, agent: &str, review_at_micros: i64) {
        let scheduled = {
            let Some(entry) = self.agents.get_mut(agent) else {
                return;
            };
            entry.schedule_version = entry.schedule_version.saturating_add(1);
            entry.next_review_micros = review_at_micros;
            let schedule_version = entry.schedule_version;
            (review_at_micros < i64::MAX).then(|| {
                Reverse(ScheduledAgentReview {
                    review_at_micros,
                    schedule_version,
                    agent: agent.to_string(),
                })
            })
        };
        if let Some(item) = scheduled {
            self.liveness_schedule.push(item);
            self.compact_liveness_schedule_if_needed();
        }
    }

    fn scheduled_agent_count(&self) -> usize {
        self.agents
            .values()
            .filter(|entry| entry.next_review_micros < i64::MAX)
            .count()
    }

    fn compact_liveness_schedule_if_needed(&mut self) {
        // This check runs for every activity and hydration reschedule while the
        // engine mutex is held. Use tracked population as an O(1) upper bound
        // instead of scanning the whole roster just to decide whether to rebuild.
        let max_heap_entries = self.agents.len().saturating_mul(4).max(64);
        if self.liveness_schedule.len() <= max_heap_entries {
            return;
        }

        let mut rebuilt = Vec::with_capacity(self.agents.len());
        for entry in self.agents.values() {
            if entry.next_review_micros == i64::MAX {
                continue;
            }
            rebuilt.push(Reverse(ScheduledAgentReview {
                review_at_micros: entry.next_review_micros,
                schedule_version: entry.schedule_version,
                agent: entry.name.clone(),
            }));
        }
        // Heapify once instead of performing one logarithmic push per live entry.
        self.liveness_schedule = BinaryHeap::from(rebuilt);
    }

    fn effective_threshold(base_k: f64, adaptive_k: Option<f64>, fallback_active: bool) -> f64 {
        let adaptive_k = adaptive_k.unwrap_or(base_k);
        if fallback_active {
            adaptive_k.max(base_k + 0.5)
        } else {
            adaptive_k
        }
    }

    fn next_review_time_for_policy(
        &self,
        entry: &AgentLivenessEntry,
        threshold_k: f64,
        now_micros: i64,
    ) -> i64 {
        if entry.state == LivenessState::Dead || entry.rhythm.last_activity_ts <= 0 {
            return i64::MAX;
        }
        let threshold =
            micros_f64_to_i64(entry.rhythm.suspicion_threshold(threshold_k).max(1.0)).max(1);
        let mut next_review = entry.rhythm.last_activity_ts.saturating_add(threshold);
        if entry.state == LivenessState::Flaky {
            next_review = next_review.min(
                now_micros.saturating_add((self.config.probe_interval_micros / 2).max(250_000)),
            );
        }
        if entry.probe_sent_at > 0 {
            next_review = next_review.min(
                entry
                    .probe_sent_at
                    .saturating_add((self.config.probe_interval_micros / 2).max(250_000)),
            );
        }
        if next_review <= now_micros {
            let recheck_delay = if entry.state == LivenessState::Alive
                && entry.rhythm.is_suspicious(now_micros, threshold_k)
            {
                self.config.probe_interval_micros / 4
            } else {
                self.config.probe_interval_micros / 2
            };
            now_micros.saturating_add(recheck_delay.max(250_000))
        } else {
            next_review
        }
    }

    fn reschedule_agent(&mut self, agent: &str, now_micros: i64, incumbent_k: f64) {
        let Some(entry) = self.agents.get(agent) else {
            return;
        };
        let incumbent_review = self.next_review_time_for_policy(entry, incumbent_k, now_micros);
        let candidate_review = self
            .shadow_policy
            .candidate
            .as_ref()
            .map_or(i64::MAX, |candidate| {
                self.next_review_time_for_policy(entry, candidate.suspicion_k, now_micros)
            });
        self.schedule_entry_for_push(agent, incumbent_review.min(candidate_review));
    }

    fn pop_due_agents(&mut self, now_micros: i64, max_reviews: usize) -> Vec<String> {
        let mut due = Vec::with_capacity(max_reviews);
        let mut seen = HashSet::with_capacity(max_reviews);
        let mut schedule_pops = 0;
        while due.len() < max_reviews {
            let scheduled_due = schedule_pops < MAX_LIVENESS_SCHEDULE_POPS_PER_TICK
                && self
                    .liveness_schedule
                    .peek()
                    .is_some_and(|Reverse(next)| next.review_at_micros <= now_micros);
            if !scheduled_due && self.dirty_agents.is_empty() {
                break;
            }

            // A continuously overdue population must not starve agents that
            // need policy reevaluation but have no ordinary deadline. Likewise,
            // policy changes must not consume every slot ahead of timed work.
            if !self.dirty_agents.is_empty() && (self.dirty_review_next || !scheduled_due) {
                if let Some(agent) = self.dirty_agents.pop_first()
                    && seen.insert(agent.clone())
                {
                    due.push(agent);
                    self.dirty_review_next = false;
                }
                continue;
            }

            let Some(Reverse(next)) = self.liveness_schedule.pop() else {
                break;
            };
            // Stale and duplicate entries consume work even though they do
            // not consume review slots. Leave excess cleanup for later ticks
            // instead of scanning the whole heap under the engine mutex.
            schedule_pops += 1;
            let Some(entry) = self.agents.get(&next.agent) else {
                continue;
            };
            let stale_version = entry.schedule_version != next.schedule_version;
            let stale_review_time = entry.next_review_micros != next.review_at_micros;
            if stale_version || stale_review_time {
                continue;
            }
            if seen.insert(next.agent.clone()) {
                // A policy refresh can mark the same agent dirty while it is
                // already due in the scheduler. Consume both representations
                // together so the next batch cannot evaluate it twice.
                self.dirty_agents.remove(&next.agent);
                due.push(next.agent);
                self.dirty_review_next = true;
            }
        }
        due
    }

    fn next_scheduled_review_micros(&self) -> Option<i64> {
        // This is a conservative wake deadline, not proof that the head still
        // represents a live review. Cleanup belongs to pop_due_agents's bounded
        // work budget. An overdue stale head keeps the operator at its resume
        // floor until cleanup catches up; removing it here would silently do
        // an unbounded second heap walk while publishing the health snapshot.
        self.liveness_schedule
            .peek()
            .map(|Reverse(next)| next.review_at_micros)
    }

    fn normalize_deadlock_cycles(mut cycles: Vec<Vec<String>>) -> Vec<Vec<String>> {
        for cycle in &mut cycles {
            cycle.sort();
        }
        cycles.sort();
        cycles
    }

    fn update_deadlock_cache_for_project(&mut self, project: &str) {
        let Some(graph) = self.conflict_graphs.get(project) else {
            self.deadlock_cache.remove(project);
            return;
        };
        let should_recompute = self
            .deadlock_cache
            .get(project)
            .is_none_or(|cached| cached.generation != graph.generation);
        if should_recompute {
            self.deadlock_cache_misses = self.deadlock_cache_misses.saturating_add(1);
            let cycles = Self::normalize_deadlock_cycles(find_deadlock_cycles(graph));
            self.deadlock_cache.insert(
                project.to_string(),
                DeadlockCacheEntry {
                    generation: graph.generation,
                    cycles,
                },
            );
        } else {
            self.deadlock_cache_hits = self.deadlock_cache_hits.saturating_add(1);
        }
    }

    fn recompute_deadlock_totals(&mut self) {
        self.deadlock_cycle_total = self
            .deadlock_cache
            .values()
            .map(|entry| entry.cycles.len())
            .sum();
    }

    fn budget_mode(&self) -> AtcBudgetMode {
        if self.calibration.is_safe_mode() {
            AtcBudgetMode::Conservative
        } else if self.slow_controller.probe_budget_fraction > 0.6 {
            AtcBudgetMode::Nominal
        } else if self.slow_controller.probe_budget_fraction > 0.2 {
            AtcBudgetMode::Pressure
        } else {
            AtcBudgetMode::Conservative
        }
    }

    /// Force safe mode on/off (operator override).
    pub fn set_safe_mode(&mut self, active: bool, timestamp_micros: i64) {
        self.calibration.set_safe_mode(active, timestamp_micros);
        self.mark_agents_dirty();
    }

    /// Check whether an event is from/to the ATC itself (self-exclusion).
    #[allow(dead_code)]
    fn is_self_event(from: &str, to: &[String]) -> bool {
        from == ATC_AGENT_NAME || to.iter().any(|t| t == ATC_AGENT_NAME)
    }

    /// Keep routing changes from turning another project's silence or accumulated
    /// posterior into a release. The first explicit scope can enrich program
    /// metadata but cannot certify earlier unscoped liveness. A changed key
    /// also needs fresh evidence when a slug may denote more than one path.
    fn rebind_liveness_project(
        &mut self,
        name: &str,
        project_key: Option<&str>,
        program: Option<&str>,
    ) -> bool {
        let Some(incoming) = project_key else {
            return false;
        };
        let Some(entry) = self.agents.get_mut(name) else {
            return false;
        };
        if entry.project_key.as_deref() == Some(incoming) {
            return false;
        }
        let floor = self
            .previous_route_activity
            .entry(name.to_owned())
            .or_default();
        *floor = (*floor).max(entry.rhythm.last_activity_ts);
        let program = program.or_else(|| entry.project_key.is_some().then_some("unknown-tool"));
        if let Some(program) = program {
            entry.program.clear();
            entry.program.push_str(program);
        }
        entry.project_key = Some(incoming.to_owned());
        entry.state = LivenessState::Alive;
        entry.rhythm = Self::seeded_rhythm(&entry.program);
        entry.suspect_since = 0;
        entry.probe_sent_at = 0;
        entry.sprt_log_lr = 0.0;
        entry.core = self.liveness_core.clone();
        // Both callers reschedule. Keeping schedule_version monotonic retires
        // all old heap entries, including a return to a previously seen key.
        self.dirty_agents.remove(name);
        if self.pending_liveness_feedback.remove(name).is_some() {
            self.censored_experience_count = self.censored_experience_count.saturating_add(1);
        }
        if let Some(lock) = ATC_THRESHOLDS.get()
            && let Ok(mut thresholds) = lock.lock()
            && let Some(threshold) = thresholds.get_mut(name)
        {
            *threshold = AdaptiveThreshold::new(self.config.suspicion_k);
        }
        true
    }

    fn latest_route_activity(&self, name: &str, entry: &AgentLivenessEntry) -> i64 {
        entry.rhythm.last_activity_ts.max(
            self.previous_route_activity
                .get(name)
                .copied()
                .unwrap_or_default(),
        )
    }

    /// Register or update an agent for liveness tracking.
    ///
    /// Returns whether the identity is tracked. At capacity, existing agents
    /// retain their state and feedback; new identities are refused without
    /// allocating a liveness entry or scheduling work. Refusals latch incomplete
    /// coverage until an engine reset, normally with a larger population limit.
    /// Metadata byte limits also apply to existing-agent updates: retain the
    /// last valid state and fail closed instead of truncating routing identity.
    pub fn register_agent(&mut self, name: &str, program: &str, project_key: Option<&str>) -> bool {
        if name.len() > ATC_POPULATION_MAX_NAME_BYTES
            || program.len() > ATC_POPULATION_MAX_PROGRAM_BYTES
            || project_key.is_some_and(|key| key.len() > ATC_POPULATION_MAX_PROJECT_BYTES)
        {
            self.agent_capacity_refusals = self.agent_capacity_refusals.saturating_add(1);
            return false;
        }
        if name.trim().is_empty() || name == ATC_AGENT_NAME {
            return false;
        }
        let project_key = project_key.map(str::trim).filter(|value| !value.is_empty());
        let rebound = self.rebind_liveness_project(name, project_key, Some(program));
        if let Some(entry) = self.agents.get_mut(name) {
            let program_changed = entry.program != program;
            if !rebound && !program_changed {
                // Periodic durable population refreshes commonly replay an
                // identical snapshot. Treat that as a true no-op: allocating
                // replacement Strings and pushing another scheduler heap item
                // every minute created needless long-running daemon churn.
                return true;
            }
            if program_changed {
                entry.program.clear();
                entry.program.push_str(program);
                let seeded = Self::seeded_rhythm(program);
                if entry.rhythm.observation_count == 0 && entry.rhythm.last_activity_ts == 0 {
                    entry.rhythm = seeded;
                } else {
                    entry.rhythm.prior_interval = seeded.prior_interval;
                }
            }
            entry.core.sync_policy_from(&self.liveness_core);
        } else {
            if self.agents.len() >= self.config.max_tracked_agents {
                self.agent_capacity_refusals = self.agent_capacity_refusals.saturating_add(1);
                return false;
            }
            self.agents.insert(
                name.to_string(),
                AgentLivenessEntry {
                    name: name.to_string(),
                    project_key: project_key.map(ToOwned::to_owned),
                    program: program.to_string(),
                    state: LivenessState::Alive,
                    rhythm: Self::seeded_rhythm(program),
                    suspect_since: 0,
                    probe_sent_at: 0,
                    sprt_log_lr: 0.0,
                    core: self.liveness_core.clone(),
                    schedule_version: 0,
                    next_review_micros: i64::MAX,
                },
            );
            self.mark_agent_order_dirty();
        }
        let fallback_active = self.current_release_guard_reason().is_some();
        let incumbent_k = Self::effective_threshold(
            self.incumbent_policy.suspicion_k,
            current_adaptive_threshold_k(name),
            fallback_active,
        );
        self.reschedule_agent(
            name,
            mcp_agent_mail_core::timestamps::now_micros(),
            incumbent_k,
        );
        true
    }

    /// Called while the global engine lock is held, after admission succeeds.
    /// Keep ENGINE -> THRESHOLDS ordering so a reset cannot interleave admission
    /// and adaptive-state creation, and refused identities allocate no state.
    fn ensure_adaptive_threshold(&self, name: &str) {
        if let Some(thresholds) = ATC_THRESHOLDS.get()
            && let Ok(mut thresholds) = thresholds.lock()
            && !thresholds.contains_key(name)
        {
            thresholds.insert(
                name.to_string(),
                AdaptiveThreshold::new(self.config.suspicion_k),
            );
        }
    }

    /// Process an agent activity signal (message, reservation, commit).
    pub fn observe_activity(
        &mut self,
        agent: &str,
        project_key: Option<&str>,
        timestamp_micros: i64,
    ) {
        if agent == ATC_AGENT_NAME || timestamp_micros <= 0 {
            return;
        }
        let Some(entry) = self.agents.get(agent) else {
            return;
        };
        // AgentRhythm keeps its timestamp monotonic, but stale observations
        // previously still consumed feedback, changed project attribution,
        // resurrected dead agents, and churned the scheduler.
        if timestamp_micros <= self.latest_route_activity(agent, entry) {
            return;
        }
        if project_key.is_some_and(|key| key.len() > ATC_POPULATION_MAX_PROJECT_BYTES) {
            // A newer signal with unretainable routing metadata is incomplete
            // evidence. Do not replace the project, consume pending feedback,
            // or resurrect the agent from a partially accepted observation.
            self.agent_capacity_refusals = self.agent_capacity_refusals.saturating_add(1);
            return;
        }
        let project_key = project_key.map(str::trim).filter(|value| !value.is_empty());
        self.rebind_liveness_project(agent, project_key, None);
        self.resolve_pending_feedback_on_activity(agent, project_key, timestamp_micros);
        let mut resurrected = false;
        if let Some(entry) = self.agents.get_mut(agent) {
            entry.rhythm.observe(timestamp_micros);
            // Any activity resets to Alive (resurrection)
            if entry.state != LivenessState::Alive {
                entry.state = LivenessState::Alive;
                entry.suspect_since = 0;
                entry.probe_sent_at = 0;
                entry.sprt_log_lr = 0.0;
                resurrected = true;
            }
        }
        let fallback_active = self.current_release_guard_reason().is_some();
        let incumbent_k = Self::effective_threshold(
            self.incumbent_policy.suspicion_k,
            current_adaptive_threshold_k(agent),
            fallback_active,
        );
        self.reschedule_agent(agent, timestamp_micros, incumbent_k);
        if resurrected {
            self.dirty_agents.insert(agent.to_string());
        }
    }

    /// Evaluate liveness for all tracked agents.
    ///
    /// Returns the number of due agents that were inspected together with any
    /// `(agent_name, recommended_action)` pairs that require intervention.
    #[must_use]
    pub(crate) fn evaluate_liveness(&mut self, now_micros: i64) -> LivenessEvaluation {
        let fallback_reason = self.current_release_guard_reason();
        let fallback_active = fallback_reason.is_some();
        // Incomplete population or conflict coverage is an authority boundary,
        // independent of whether a policy opts into the ordinary fallback guard.
        let mandatory_release_guard = self.capacity_guard_reason().is_some();
        let incumbent_policy = self.incumbent_policy.clone();
        let candidate_policy = self.shadow_policy.candidate.clone();
        let due_agents = self.pop_due_agents(now_micros, MAX_LIVENESS_REVIEWS_PER_TICK);
        let mut evaluation = LivenessEvaluation {
            due_agents: due_agents.len(),
            ..LivenessEvaluation::default()
        };

        for agent_name in due_agents {
            let incumbent_k = Self::effective_threshold(
                incumbent_policy.suspicion_k,
                current_adaptive_threshold_k(&agent_name),
                fallback_active,
            );
            let candidate_k = candidate_policy
                .as_ref()
                .map_or(incumbent_policy.suspicion_k, |candidate| {
                    candidate.suspicion_k
                });

            let mut shadow_pair: Option<(LivenessAction, LivenessAction, f64, f64)> = None;
            let mut decision_log: Option<(String, LivenessAction, f64, f64, String)> = None;
            let mut action_to_emit: Option<(String, LivenessAction)> = None;
            let mut newly_dead = false;

            if let Some(entry) = self.agents.get_mut(&agent_name) {
                if entry.state == LivenessState::Dead {
                    entry.next_review_micros = i64::MAX;
                    continue;
                }

                let incumbent_suspicious = entry.rhythm.is_suspicious(now_micros, incumbent_k);
                let candidate_suspicious = entry.rhythm.is_suspicious(now_micros, candidate_k);
                if incumbent_suspicious || candidate_suspicious {
                    let silence_ratio =
                        nonnegative_i64_to_f64(entry.rhythm.silence_duration(now_micros))
                            / entry.rhythm.effective_avg().max(1.0);
                    let alive_lk = (-silence_ratio * 0.5).exp().max(0.01);
                    let flaky_lk = (-silence_ratio * 0.1).exp().max(0.05);
                    let dead_lk = 1.0 - alive_lk;

                    entry.core.update_posterior(&[
                        (LivenessState::Alive, alive_lk),
                        (LivenessState::Flaky, flaky_lk),
                        (LivenessState::Dead, dead_lk),
                    ]);

                    let (incumbent_action, incumbent_loss, runner_up_loss) = if incumbent_suspicious
                    {
                        incumbent_policy.choose_action(
                            entry.core.posterior(),
                            fallback_active,
                            mandatory_release_guard,
                        )
                    } else {
                        (
                            LivenessAction::DeclareAlive,
                            incumbent_policy.expected_loss(
                                LivenessAction::DeclareAlive,
                                entry.core.posterior(),
                            ),
                            incumbent_policy
                                .expected_loss(LivenessAction::Suspect, entry.core.posterior()),
                        )
                    };
                    let (candidate_action, candidate_loss) = candidate_policy.as_ref().map_or(
                        (LivenessAction::DeclareAlive, incumbent_loss),
                        |candidate| {
                            if candidate_suspicious {
                                let (action, loss, _) = candidate.choose_action(
                                    entry.core.posterior(),
                                    fallback_active,
                                    mandatory_release_guard,
                                );
                                (action, loss)
                            } else {
                                (
                                    LivenessAction::DeclareAlive,
                                    candidate.expected_loss(
                                        LivenessAction::DeclareAlive,
                                        entry.core.posterior(),
                                    ),
                                )
                            }
                        },
                    );
                    shadow_pair = Some((
                        incumbent_action,
                        candidate_action,
                        incumbent_loss,
                        candidate_loss,
                    ));

                    if incumbent_suspicious && incumbent_action != LivenessAction::DeclareAlive {
                        let evidence_summary = format!(
                            "silence {}s (avg {}s, {:.1}σ)",
                            entry.rhythm.silence_duration(now_micros) / 1_000_000,
                            micros_f64_to_i64(entry.rhythm.effective_avg()) / 1_000_000,
                            silence_ratio,
                        );
                        match incumbent_action {
                            LivenessAction::Suspect => {
                                if entry.state != LivenessState::Flaky {
                                    entry.state = LivenessState::Flaky;
                                    entry.suspect_since = now_micros;
                                }
                            }
                            LivenessAction::ReleaseReservations => {
                                entry.state = LivenessState::Dead;
                                newly_dead = true;
                            }
                            LivenessAction::DeclareAlive => {}
                        }
                        decision_log = Some((
                            entry.name.clone(),
                            incumbent_action,
                            incumbent_loss,
                            runner_up_loss,
                            evidence_summary,
                        ));
                        action_to_emit = Some((entry.name.clone(), incumbent_action));
                    }
                }
            }

            if let Some((incumbent_action, candidate_action, incumbent_loss, candidate_loss)) =
                shadow_pair
            {
                self.shadow_policy.record_decision_pair(
                    incumbent_action,
                    candidate_action,
                    incumbent_loss,
                    candidate_loss,
                );
                self.regret.record_outcome(
                    self.ledger.latest_id(),
                    &format!("{incumbent_action:?}"),
                    incumbent_loss,
                    &format!("{candidate_action:?}"),
                    candidate_loss.min(incumbent_loss),
                    now_micros,
                );
            }

            if let Some((subject, action, incumbent_loss, runner_up_loss, evidence_summary)) =
                decision_log
            {
                let Some(entry) = self.agents.get(&agent_name) else {
                    continue;
                };
                let decision_id = self.ledger.record(&DecisionBuilder {
                    subsystem: AtcSubsystem::Liveness,
                    decision_class: "liveness_transition",
                    subject: &subject,
                    core: &entry.core,
                    action,
                    expected_loss: incumbent_loss,
                    runner_up_loss,
                    evidence_summary: &evidence_summary,
                    calibration_healthy: !fallback_active,
                    safe_mode_active: fallback_active,
                    policy_id: Some(&incumbent_policy.policy_id),
                    fallback_reason: fallback_reason.as_deref(),
                    timestamp_micros: now_micros,
                });
                evaluation
                    .decision_metadata
                    .insert(subject.clone(), LivenessDecisionMetadata { decision_id });
                self.record_pending_liveness_feedback(&subject, action, incumbent_loss, now_micros);
            }

            if let Some(action) = action_to_emit {
                evaluation.actions.push(action);
            }

            if newly_dead {
                self.prune_agent_from_conflict_graphs(&agent_name);
            }

            self.reschedule_agent(&agent_name, now_micros, incumbent_k);
        }

        evaluation
    }

    /// Check for observed deadlock cycles in retained project conflict graphs.
    /// After a capacity refusal this is partial evidence: an empty result is not
    /// proof that no cycle exists. Summary completeness and the mandatory release
    /// guard remain conservative until the engine is reset.
    #[must_use]
    pub fn detect_deadlocks(&mut self) -> Vec<(String, Vec<Vec<String>>)> {
        if self.deadlock_cache.is_empty() {
            self.dirty_projects
                .extend(self.conflict_graphs.keys().cloned());
        }
        let dirty_projects: Vec<String> = self.dirty_projects.drain().collect();
        // Count cache hits for non-dirty projects still served from cache.
        let reused = self
            .conflict_graphs
            .len()
            .saturating_sub(dirty_projects.len());
        self.deadlock_cache_hits = self.deadlock_cache_hits.saturating_add(reused as u64);
        for project in dirty_projects {
            self.update_deadlock_cache_for_project(&project);
        }
        self.recompute_deadlock_totals();

        let mut results = Vec::new();
        for (project, cached) in &self.deadlock_cache {
            if !cached.cycles.is_empty() {
                results.push((project.clone(), cached.cycles.clone()));
            }
        }
        results.sort_by(|left, right| left.0.cmp(&right.0));
        results
    }

    fn propagate_liveness_policy(&mut self) {
        for entry in self.agents.values_mut() {
            entry.core.sync_policy_from(&self.liveness_core);
        }
        self.refresh_incumbent_policy_from_core();
    }

    fn refresh_population_snapshot(&mut self, population: &mut HierarchicalAgentModel) {
        // Rhythms already summarize each agent's observations. Reabsorbing
        // their full counts into the previous population would count quiet
        // agents again every 50 ticks, teaching stronger priors without any
        // new activity. Rebuild the bounded current population instead: one
        // contribution per agent, including program changes and rhythm resets.
        // Reuse the cached stable order so floating-point pooling is also
        // independent of HashMap iteration and registration order.
        self.sorted_agent_names();
        let mut refreshed = HierarchicalAgentModel::new();
        for name in &self.sorted_agent_names {
            if let Some(entry) = self.agents.get(name) {
                refreshed.absorb_agent(&entry.program, &entry.rhythm);
            }
        }
        *population = refreshed;
    }

    fn build_summary_snapshot_with(
        &mut self,
        now_micros: i64,
        stage_timings: &AtcStageTimings,
        kernel: &AtcKernelTelemetry,
        budget: &AtcBudgetTelemetry,
        policy: &AtcPolicyTelemetry,
    ) -> AtcSummarySnapshot {
        self.snapshot_seq = self.snapshot_seq.saturating_add(1);

        // Admission can change between ticks. Publish live coverage even when
        // the remaining telemetry came from the previous tick (or startup).
        let coverage_reason = self.capacity_guard_reason();
        let coverage_incomplete = coverage_reason.is_some();
        let mut kernel = kernel.clone();
        kernel.tracked_agents = self.agents.len();
        kernel.max_tracked_agents = self.config.max_tracked_agents;
        kernel.agent_capacity_refusals = self.agent_capacity_refusals;
        kernel.agent_coverage_incomplete = self.agent_capacity_refusals > 0;
        kernel.conflict_projects = self.conflict_graphs.len();
        kernel.conflict_edges = self.conflict_edge_count;
        kernel.max_conflict_edges = self.config.max_tracked_agents;
        kernel.max_conflict_patterns_per_edge = MAX_CONFLICT_PATTERNS_PER_EDGE;
        kernel.max_conflict_pattern_bytes_per_edge = MAX_CONFLICT_PATTERN_BYTES_PER_EDGE;
        kernel.conflict_capacity_refusals = self.conflict_capacity_refusals;
        kernel.conflict_coverage_incomplete = self.conflict_capacity_refusals > 0;
        let mut policy = policy.clone();
        if let Some(reason) = coverage_reason {
            policy.fallback_active = true;
            policy.fallback_reason = Some(reason.to_string());
        }

        // ── agent snapshots (deterministic order) ────────────────────
        let mut agent_states = Vec::with_capacity(self.agents.len());
        let agent_names: Vec<String> = self.sorted_agent_names().to_vec();
        for name in &agent_names {
            let Some(entry) = self.agents.get(name) else {
                continue;
            };
            agent_states.push(AgentStateSnapshot {
                name: name.clone(),
                state: entry.state,
                silence_secs: entry.rhythm.silence_duration(now_micros) / 1_000_000,
                posterior_alive: entry.core.posterior_probability(LivenessState::Alive),
                intervention_count: self
                    .agent_intervention_counts
                    .get(name)
                    .copied()
                    .unwrap_or(0),
            });
        }

        // ── execution posture ────────────────────────────────────────
        let safe_mode = self.is_safe_mode();
        let execution_posture = if safe_mode {
            ExecutionPosture::SafeMode
        } else if coverage_incomplete
            || self.eprocess.miscalibrated()
            || self.slow_controller.probe_budget_fraction < 0.5
        {
            ExecutionPosture::Cautious
        } else {
            ExecutionPosture::Normal
        };

        // ── regret trend ─────────────────────────────────────────────
        let regret_avg = self.regret.average_regret();
        let regret_recent_avg = self.regret.recent_average_regret();
        let regret_trend = if self.regret.outcome_count() < 10 {
            TrendDirection::Flat
        } else {
            let ratio = if regret_avg.abs() < 1e-12 {
                0.0
            } else {
                regret_recent_avg / regret_avg
            };
            if ratio > 1.15 {
                TrendDirection::Worsening
            } else if ratio < 0.85 {
                TrendDirection::Improving
            } else {
                TrendDirection::Flat
            }
        };

        // ── regime state ─────────────────────────────────────────────
        let (regime_state, regime_dwell_micros) =
            if let Some(last_change) = self.cusum.recent_changes(1).next() {
                let state = match last_change.direction {
                    ChangeDirection::Degradation => SummaryRegimeState::Degraded,
                    ChangeDirection::Improvement => SummaryRegimeState::Improved,
                };
                (state, now_micros.saturating_sub(last_change.timestamp))
            } else {
                (
                    SummaryRegimeState::Stable,
                    now_micros.saturating_sub(self.cusum.regime_start()),
                )
            };
        let regime_change_count = self.cusum.regime_change_count();

        // ── most-impacted agent ──────────────────────────────────────
        let most_impacted_agent = self
            .agent_intervention_counts
            .iter()
            .max_by_key(|(_, count)| *count)
            .and_then(|(name, count)| (*count > 0).then(|| name.clone()));

        // ── delta computation ────────────────────────────────────────
        let prev = &self.prev_snapshot_state;
        let delta = SummaryDelta {
            posture_changed: prev.posture.is_some_and(|p| p != execution_posture),
            regime_changed: prev.regime.is_some_and(|r| r != regime_state),
            policy_revision_changed: prev.policy_revision != self.policy_revision,
            agents_added: agent_states.len().saturating_sub(prev.agent_count),
            agents_removed: prev.agent_count.saturating_sub(agent_states.len()),
            safe_mode_transition: prev.safe_mode != safe_mode && self.snapshot_seq > 1,
        };

        // ── cache state for next delta ───────────────────────────────
        self.prev_snapshot_state = PrevSnapshotState {
            posture: Some(execution_posture),
            regime: Some(regime_state),
            policy_revision: self.policy_revision,
            agent_count: agent_states.len(),
            safe_mode,
        };

        AtcSummarySnapshot {
            snapshot_seq: self.snapshot_seq,
            generated_at_micros: now_micros,
            completeness: if coverage_incomplete {
                SnapshotCompleteness::Partial
            } else {
                SnapshotCompleteness::Full
            },
            enabled: self.enabled(),
            safe_mode,
            execution_posture,
            tick_count: self.tick_count(),
            tracked_agents: agent_states,
            deadlock_cycles: self.deadlock_cycle_total,
            eprocess_value: self.eprocess.e_value(),
            eprocess_alert: self.eprocess.miscalibrated(),
            regret_avg,
            regret_recent_avg,
            regret_trend,
            decisions_total: self.ledger.latest_id(),
            experiences_open: self.pending_liveness_feedback.len(),
            experiences_resolved: self.resolved_experience_count,
            experiences_censored: self.censored_experience_count,
            calibration_consecutive_correct: self.calibration.consecutive_correct(),
            calibration_recovery_target: self.calibration.recovery_count(),
            regime_state,
            regime_dwell_micros,
            regime_change_count,
            policy_revision: self.policy_revision,
            most_impacted_agent,
            delta,
            recent_decisions: self.ledger.recent(16).cloned().collect(),
            stage_timings: stage_timings.clone(),
            kernel,
            budget: budget.clone(),
            policy,
        }
    }

    fn effect_plan_from_record(
        &self,
        record: &AtcDecisionRecord,
        timestamp_micros: i64,
        kind: &str,
        category: &str,
        family: &str,
        agent: String,
        project_key: Option<String>,
        message: Option<String>,
    ) -> AtcEffectPlan {
        let semantics =
            self.effect_semantics_for(record, family, kind, &agent, project_key.as_deref());
        let mut effect_seed = format!("{}:{kind}:{category}:{family}:{agent}", record.trace_id);
        if let Some(project_key) = project_key.as_deref() {
            effect_seed.push(':');
            effect_seed.push_str(project_key);
        }
        if let Some(policy_id) = record.policy_id.as_deref() {
            effect_seed.push(':');
            effect_seed.push_str(policy_id);
        }
        if let Some(message) = message.as_deref() {
            effect_seed.push(':');
            effect_seed.push_str(message);
        }
        AtcEffectPlan {
            release_authority: (kind == "release_reservations_requested")
                .then(|| {
                    self.agents.get(&agent).map(|entry| AtcReleaseAuthority {
                        epoch: Arc::clone(&self.release_epoch),
                        project_key: entry.project_key.clone(),
                        last_activity_micros: entry.rhythm.last_activity_ts,
                    })
                })
                .flatten(),
            decision_id: record.id,
            effect_id: format!("atc-effect-{:016x}", stable_fnv1a64(effect_seed.as_bytes())),
            experience_id: None,
            claim_id: record.claim_id.clone(),
            evidence_id: record.evidence_id.clone(),
            trace_id: record.trace_id.clone(),
            timestamp_micros,
            kind: kind.to_string(),
            category: category.to_string(),
            agent,
            project_key,
            policy_id: record.policy_id.clone(),
            policy_revision: self.policy_revision,
            message,
            expected_loss: record
                .loss_table
                .iter()
                .find_map(|entry| (entry.action == record.action).then_some(entry.expected_loss)),
            semantics,
        }
    }

    fn effect_semantics_for(
        &self,
        record: &AtcDecisionRecord,
        family: &str,
        kind: &str,
        agent: &str,
        project_key: Option<&str>,
    ) -> AtcEffectSemantics {
        let project_scope = project_key.unwrap_or("-");
        let cooldown_key = format!("{family}:{project_scope}:{agent}");
        let advisory_cooldown = self.config.advisory_cooldown_micros.max(0);
        let probe_cooldown = self.config.probe_interval_micros.max(0);
        let summary_cooldown = self.config.summary_interval_micros.max(0);
        let (
            risk_level,
            utility_model,
            operator_action,
            remediation,
            escalation_policy,
            cooldown_micros,
            requires_project,
            ack_required,
            high_risk_intervention,
            preconditions,
        ) = match family {
            "liveness_monitoring" => (
                "low",
                "nudge on suspicious inactivity while evidence is still below the release bar",
                "Reply or acknowledge if the session is still active; otherwise ATC will keep monitoring.",
                "A quick acknowledgment clears the low-confidence inactivity suspicion before probe or release escalation.",
                "escalate_to_probe_or_release_on_stronger_liveness_evidence",
                advisory_cooldown,
                true,
                false,
                false,
                vec![
                    "project context is available for direct ATC mail".to_string(),
                    "liveness evidence indicates suspicious inactivity but not a confirmed dead-agent release".to_string(),
                ],
            ),
            "deadlock_remediation" => (
                "medium",
                "surface deterministic deadlock cycles only when they point to a concrete reservation cleanup path",
                "Inspect the contested reservation cycle and release only the stale holder if the work is no longer active.",
                "Use the cycle evidence to clear the blocking reservation rather than sending repeated generic nudges.",
                "escalate_to_manual_conflict_resolution_if_cycle_persists",
                advisory_cooldown.max(summary_cooldown),
                true,
                false,
                false,
                vec![
                    "project context is available for direct ATC mail".to_string(),
                    "a deterministic deadlock cycle is still present at execution time".to_string(),
                ],
            ),
            "liveness_probe" => (
                "medium",
                "request a fast acknowledgment that separates stale sessions from active work before stronger intervention",
                "Reply or acknowledge promptly; lack of response becomes stronger release evidence.",
                "A probe is lower risk than release, but it should not repeat faster than the probe cadence.",
                "escalate_to_release_only_after_independent_dead_verdict",
                probe_cooldown,
                true,
                true,
                false,
                vec![
                    "project context is available for direct ATC mail".to_string(),
                    "the agent is not already marked for release in the same tick".to_string(),
                ],
            ),
            "reservation_release" => (
                "high",
                "clear stale reservations only after the dead-agent release policy has crossed its intervention threshold",
                "Verify the agent is actually inactive and re-reserve files immediately if the session revives.",
                "Automated release is intentionally narrow because it can disrupt active work.",
                "escalate_to_operator_review_if_agent_reappears",
                advisory_cooldown.max(summary_cooldown),
                true,
                false,
                true,
                vec![
                    "project context is available for reservation release".to_string(),
                    "the liveness decision still supports release at execution time".to_string(),
                    "calibration or safety gates have not withheld release".to_string(),
                ],
            ),
            "release_notice" => (
                "medium",
                "make high-risk automated release legible to the affected agent so recovery is explicit instead of silent",
                "Inspect the worktree now if the agent is still active and re-reserve any files that should remain held.",
                "This notice accompanies a release request and should not repeat like a generic inactivity advisory.",
                "no_further_automatic_escalation",
                advisory_cooldown.max(summary_cooldown),
                true,
                false,
                false,
                vec![
                    "project context is available for direct ATC mail".to_string(),
                    "a paired reservation-release effect was emitted in the same decision flow".to_string(),
                ],
            ),
            "withheld_release_notice" => (
                "low",
                "replace risky automated release with a softer, evidence-backed nudge when calibration is uncertain",
                "Inspect the session manually or ask the agent to acknowledge before any manual cleanup.",
                "When release is withheld, the operator should get evidence and a safer next step instead of a false intervention notice.",
                "retry_probe_before_any_release",
                advisory_cooldown.max(probe_cooldown),
                true,
                false,
                false,
                vec![
                    "project context is available for direct ATC mail".to_string(),
                    "release was withheld by an active calibration or safety gate".to_string(),
                ],
            ),
            _ => (
                "medium",
                "carry a concrete ATC effect through execution without silent reinterpretation",
                "Review the effect details and act according to the attached evidence.",
                "Unknown effect families should stay explicit rather than inheriting generic copy.",
                "manual_review_required",
                advisory_cooldown,
                true,
                kind == "probe_agent",
                kind == "release_reservations_requested",
                vec![format!("ATC effect family '{family}' must remain explicitly handled")],
            ),
        };

        AtcEffectSemantics {
            family: family.to_string(),
            risk_level: risk_level.to_string(),
            utility_model: utility_model.to_string(),
            operator_action: operator_action.to_string(),
            remediation: remediation.to_string(),
            escalation_policy: escalation_policy.to_string(),
            evidence_summary: record.evidence_summary.clone(),
            cooldown_key,
            cooldown_micros,
            requires_project,
            ack_required,
            high_risk_intervention,
            preconditions,
        }
    }

    fn effect_plan_for_decision_id(
        &self,
        decision_id: u64,
        timestamp_micros: i64,
        kind: &str,
        category: &str,
        family: &str,
        agent: String,
        project_key: Option<String>,
        message: Option<String>,
    ) -> Option<AtcEffectPlan> {
        self.ledger.get(decision_id).map(|record| {
            self.effect_plan_from_record(
                record,
                timestamp_micros,
                kind,
                category,
                family,
                agent,
                project_key,
                message,
            )
        })
    }

    #[allow(clippy::too_many_lines)]
    fn run_tick(&mut self, now_micros: i64) -> AtcTickReport {
        let total_started = Instant::now();
        self.tick_count = self.tick_count.saturating_add(1);
        self.expire_stale_liveness_feedback(now_micros);
        self.prune_stale_conflicts(now_micros);

        let decision_fallback_reason = self.current_release_guard_reason();
        let decision_fallback_active = decision_fallback_reason.is_some();
        let decision_mode = self.budget_mode();
        let candidate_policy = self.shadow_policy.candidate.clone();

        let mut actions = Vec::new();
        let mut effects = Vec::new();
        let mut timings = AtcStageTimings::default();

        let liveness_started = Instant::now();
        let liveness = self.evaluate_liveness(now_micros);
        timings.liveness_micros = elapsed_micros(liveness_started);
        for (agent_name, action) in &liveness.actions {
            let decision_id = liveness
                .decision_metadata
                .get(agent_name)
                .map(|metadata| metadata.decision_id);
            match *action {
                LivenessAction::Suspect => {
                    let message = format!(
                        "[ATC] {agent_name} has been inactive beyond its normal rhythm. Reply or acknowledge if the session is still active; no release has been requested."
                    );
                    actions.push(AtcTickAction::SendAdvisory {
                        agent: agent_name.clone(),
                        message: message.clone(),
                    });
                    if let Some(decision_id) = decision_id
                        && let Some(effect) = self.effect_plan_for_decision_id(
                            decision_id,
                            now_micros,
                            "send_advisory",
                            "liveness",
                            "liveness_monitoring",
                            agent_name.clone(),
                            self.agent_project_key(agent_name),
                            Some(message),
                        )
                    {
                        effects.push(effect);
                    }
                }
                LivenessAction::ReleaseReservations => {
                    actions.push(AtcTickAction::ReleaseReservations {
                        agent: agent_name.clone(),
                    });
                    if let Some(decision_id) = decision_id
                        && let Some(effect) = self.effect_plan_for_decision_id(
                            decision_id,
                            now_micros,
                            "release_reservations_requested",
                            "liveness",
                            "reservation_release",
                            agent_name.clone(),
                            self.agent_project_key(agent_name),
                            None,
                        )
                    {
                        effects.push(effect);
                    }
                }
                LivenessAction::DeclareAlive => {}
            }
        }

        let deadlock_started = Instant::now();
        let deadlocks = self.detect_deadlocks();
        timings.deadlock_micros = elapsed_micros(deadlock_started);
        for (project, cycles) in &deadlocks {
            for cycle in cycles {
                let subject = cycle.join(" → ");
                let evidence_summary =
                    format!("deterministic deadlock cycle in {project}: {subject}");

                // Causal Bottleneck Analysis
                let mut best_target = cycle[0].clone();
                let mut max_score = -1.0;
                let graph = self.conflict_graphs.get(project);

                for agent in cycle {
                    let survival_rate = self
                        .agents
                        .get(agent)
                        .map(|e| e.core.posterior_probability(LivenessState::Alive))
                        .unwrap_or(1.0);

                    let vcg_priority = graph
                        .and_then(|g| g.hard_edges.get(agent))
                        .map(|edges| edges.len() as f64)
                        .unwrap_or(1.0);

                    // Score = Expected wait reduction weighted by probability they are already stuck/dead
                    let score = vcg_priority * (1.0 - survival_rate + 0.01);
                    if score > max_score {
                        max_score = score;
                        best_target = agent.clone();
                    }
                }

                let decision_id = self.ledger.record_event(&EventDecisionBuilder {
                    subsystem: AtcSubsystem::Conflict,
                    decision_class: "deadlock_cycle",
                    subject: &subject,
                    policy_id: None,
                    posterior: Vec::new(),
                    action: "AdvisoryMessage",
                    expected_loss: 0.0,
                    runner_up_loss: 0.0,
                    loss_table: Vec::new(),
                    evidence_summary: &evidence_summary,
                    calibration_healthy: !decision_fallback_active,
                    safe_mode_active: decision_fallback_active,
                    fallback_reason: decision_fallback_reason.as_deref(),
                    timestamp_micros: now_micros,
                });

                // Deadlock cycles remain advisory-only unless independent liveness evidence
                // supports a reservation release. The semantics and operator guidance for
                // deadlock remediation are explicitly manual/stale-holder review, so do not
                // auto-release a live agent merely because they participate in a cycle.
                let fallback_suffix = decision_fallback_reason
                    .as_deref()
                    .map_or_else(String::new, |reason| {
                        format!(" Automated release remains disabled while {reason}.")
                    });
                let message = format!(
                    "[ATC] Deadlock in {project}: {subject}. {} is the likeliest stale-holder bottleneck; inspect the cycle and release only inactive work if safe.{}",
                    best_target, fallback_suffix
                );

                // Notify all agents in the cycle so they are aware of the bottleneck.
                for agent in cycle {
                    actions.push(AtcTickAction::SendAdvisory {
                        agent: agent.clone(),
                        message: message.clone(),
                    });
                    if let Some(effect) = self.effect_plan_for_decision_id(
                        decision_id,
                        now_micros,
                        "send_advisory",
                        "conflict",
                        "deadlock_remediation",
                        agent.clone(),
                        Some(project.clone()),
                        Some(message.clone()),
                    ) {
                        effects.push(effect);
                    }
                }
            }
        }

        let excluded_agents: HashSet<String> = liveness
            .actions
            .iter()
            .filter_map(|(agent, action)| {
                (*action == LivenessAction::ReleaseReservations).then_some(agent.clone())
            })
            .collect();
        let estimated_probe_cost_micros = self.cost_model.estimated_probe_cost_micros().max(1);
        let projected_non_probe_micros = self
            .cost_model
            .estimated_non_probe_micros()
            .saturating_add(estimated_probe_cost_micros);
        let available_budget_micros = self
            .config
            .tick_budget_micros
            .saturating_sub(projected_non_probe_micros);
        let probe_budget_micros = floor_f64_to_u64(
            u64_to_f64(available_budget_micros)
                * self.incumbent_policy.probe_budget_fraction(decision_mode),
        )
        .min(self.config.tick_budget_micros);
        let debt_based_probe_limit =
            if self.slow_controller.budget_debt_micros() > self.config.tick_budget_micros {
                1
            } else {
                usize::MAX
            };
        let effective_probe_limit = self
            .slow_controller
            .probe_limit
            .min(self.incumbent_policy.max_probes(decision_mode))
            .min(debt_based_probe_limit);

        let probe_started = Instant::now();
        let incumbent_probe_candidates = budgeted_probe_schedule(
            &self.agents,
            &excluded_agents,
            &self.incumbent_policy,
            decision_mode,
            effective_probe_limit,
            probe_budget_micros,
            estimated_probe_cost_micros,
            now_micros,
        );
        let incumbent_probe_agents: Vec<String> = incumbent_probe_candidates
            .iter()
            .map(|candidate| candidate.agent.clone())
            .collect();
        if let Some(candidate) = candidate_policy.as_ref() {
            let candidate_probe_budget_micros = floor_f64_to_u64(
                u64_to_f64(available_budget_micros)
                    * candidate.probe_budget_fraction(decision_mode),
            )
            .min(self.config.tick_budget_micros);
            let candidate_probe_agents: Vec<String> = budgeted_probe_schedule(
                &self.agents,
                &excluded_agents,
                candidate,
                decision_mode,
                effective_probe_limit,
                candidate_probe_budget_micros,
                estimated_probe_cost_micros,
                now_micros,
            )
            .into_iter()
            .map(|candidate| candidate.agent)
            .collect();
            self.shadow_policy
                .record_probe_disagreement(&incumbent_probe_agents, &candidate_probe_agents);
        }
        timings.probe_micros = elapsed_micros(probe_started);

        for candidate in incumbent_probe_candidates {
            if let Some(entry) = self.agents.get_mut(&candidate.agent) {
                entry.probe_sent_at = now_micros;
            }
            let incumbent_k = Self::effective_threshold(
                self.incumbent_policy.suspicion_k,
                current_adaptive_threshold_k(&candidate.agent),
                decision_fallback_active,
            );
            self.reschedule_agent(&candidate.agent, now_micros, incumbent_k);
            let posterior = self
                .agents
                .get(&candidate.agent)
                .map_or_else(Vec::new, |entry| entry.core.posterior_summary());
            let evidence_summary = format!(
                "selected for probing with gain_per_micro {:.4} in {} mode",
                candidate.gain_per_micro,
                decision_mode.as_str()
            );
            let probe_loss = 1.0 / candidate.gain_per_micro.max(1e-6);
            let decision_id = self.ledger.record_event(&EventDecisionBuilder {
                subsystem: AtcSubsystem::Synthesis,
                decision_class: "probe_schedule",
                subject: &candidate.agent,
                policy_id: Some(&self.incumbent_policy.policy_id),
                posterior,
                action: "ProbeAgent",
                expected_loss: probe_loss,
                runner_up_loss: probe_loss + 1.0,
                loss_table: vec![
                    AtcLossTableEntry {
                        action: "ProbeAgent".to_string(),
                        expected_loss: probe_loss,
                    },
                    AtcLossTableEntry {
                        action: "DeferProbe".to_string(),
                        expected_loss: probe_loss + 1.0,
                    },
                ],
                evidence_summary: &evidence_summary,
                calibration_healthy: !decision_fallback_active,
                safe_mode_active: decision_fallback_active,
                fallback_reason: decision_fallback_reason.as_deref(),
                timestamp_micros: now_micros,
            });
            actions.push(AtcTickAction::ProbeAgent {
                agent: candidate.agent.clone(),
            });
            let probe_project_key = self.agent_project_key(&candidate.agent);
            if let Some(effect) = self.effect_plan_for_decision_id(
                decision_id,
                now_micros,
                "probe_agent",
                "probe",
                "liveness_probe",
                candidate.agent,
                probe_project_key,
                None,
            ) {
                effects.push(effect);
            }
        }

        let gating_started = Instant::now();
        let mut withheld_releases = Vec::new();
        if let Some(conformal_lock) = ATC_CONFORMAL.get()
            && let Ok(conformal) = conformal_lock.lock()
            && conformal.is_uncertain(
                AtcSubsystem::Liveness,
                self.liveness_core.max_possible_loss(),
            )
        {
            actions.retain(|action| match action {
                AtcTickAction::ReleaseReservations { agent } => {
                    withheld_releases.push(agent.clone());
                    false
                }
                _ => true,
            });
            effects.retain(|effect| {
                if effect.kind == "release_reservations_requested" {
                    withheld_releases.push(effect.agent.clone());
                    false
                } else {
                    true
                }
            });
            withheld_releases.sort();
            withheld_releases.dedup();
        }

        for agent_name in withheld_releases {
            if let Some(entry) = self.agents.get_mut(&agent_name)
                && entry.state == LivenessState::Dead
            {
                entry.state = LivenessState::Flaky;
                if entry.suspect_since == 0 {
                    entry.suspect_since = now_micros;
                }
            }
            let incumbent_k = Self::effective_threshold(
                self.incumbent_policy.suspicion_k,
                current_adaptive_threshold_k(&agent_name),
                true,
            );
            self.reschedule_agent(&agent_name, now_micros, incumbent_k);
            let posterior = self
                .agents
                .get(&agent_name)
                .map_or_else(Vec::new, |entry| entry.core.posterior_summary());
            let evidence_summary =
                "conformal uncertainty forced deterministic withholding of release".to_string();
            let decision_id = self.ledger.record_event(&EventDecisionBuilder {
                subsystem: AtcSubsystem::Calibration,
                decision_class: "withheld_release",
                subject: &agent_name,
                policy_id: Some(&self.incumbent_policy.policy_id),
                posterior,
                action: "WithholdRelease",
                expected_loss: 0.0,
                runner_up_loss: self
                    .incumbent_policy
                    .expected_loss(LivenessAction::ReleaseReservations, &[]),
                loss_table: vec![
                    AtcLossTableEntry {
                        action: "WithholdRelease".to_string(),
                        expected_loss: 0.0,
                    },
                    AtcLossTableEntry {
                        action: "ReleaseReservations".to_string(),
                        expected_loss: 1.0,
                    },
                ],
                evidence_summary: &evidence_summary,
                calibration_healthy: false,
                safe_mode_active: true,
                fallback_reason: Some("conformal_uncertainty"),
                timestamp_micros: now_micros,
            });
            let message = format!(
                "[ATC] {agent_name} looks inactive, but ATC withheld automated release because the liveness evidence is still uncertain. Inspect the session or request an acknowledgment before cleanup."
            );
            actions.push(AtcTickAction::SendAdvisory {
                agent: agent_name.clone(),
                message: message.clone(),
            });
            if let Some(effect) = self.effect_plan_for_decision_id(
                decision_id,
                now_micros,
                "send_advisory",
                "calibration",
                "withheld_release_notice",
                agent_name.clone(),
                self.agent_project_key(&agent_name),
                Some(message),
            ) {
                effects.push(effect);
            }
        }

        let release_targets: Vec<String> = actions
            .iter()
            .filter_map(|action| match action {
                AtcTickAction::ReleaseReservations { agent } => Some(agent.clone()),
                _ => None,
            })
            .collect();
        for agent_name in release_targets {
            let message = format!(
                "[ATC] {agent_name} crossed the dead-agent release threshold. ATC requested reservation release; inspect the worktree if the agent is still active."
            );
            let project_key = self.agent_project_key(&agent_name);
            actions.push(AtcTickAction::SendAdvisory {
                agent: agent_name.clone(),
                message: message.clone(),
            });
            if let Some(metadata) = liveness.decision_metadata.get(&agent_name)
                && let Some(effect) = self.effect_plan_for_decision_id(
                    metadata.decision_id,
                    now_micros,
                    "send_advisory",
                    "liveness",
                    "release_notice",
                    agent_name,
                    project_key,
                    Some(message),
                )
            {
                effects.push(effect);
            }
        }
        timings.gating_micros = elapsed_micros(gating_started);

        let slow_started = Instant::now();
        if self.tick_count % 50 == 0
            && let Some(pop_lock) = ATC_POPULATION.get()
            && let Ok(mut pop) = pop_lock.lock()
        {
            self.refresh_population_snapshot(&mut pop);
        }
        let pre_summary_total_micros = elapsed_micros(total_started);
        let budget_exceeded = pre_summary_total_micros > self.config.tick_budget_micros;
        let utilization_ratio = u64_to_f64(pre_summary_total_micros)
            / u64_to_f64(self.config.tick_budget_micros.max(1));
        self.slow_controller.note_tick(
            pre_summary_total_micros,
            self.config.tick_budget_micros,
            utilization_ratio,
            budget_exceeded,
            self.incumbent_policy.max_probes_per_tick,
        );
        timings.slow_control_micros = elapsed_micros(slow_started);

        let reported_mode = self.budget_mode();
        let reported_fallback_reason = self.current_release_guard_reason();
        // Policy refreshes enqueue agents in `dirty_agents` independently of
        // their ordinary liveness deadlines. If a bounded tick leaves dirty
        // work behind, publish an already-due deadline so the operator loop
        // resumes at its 250ms floor instead of sleeping until the earliest
        // (possibly hours-away) scheduled review. An overdue stale heap head
        // also retains a due wake time until bounded cleanup reaches it.
        let next_due_micros = if self.dirty_agents.is_empty() {
            self.next_scheduled_review_micros()
        } else {
            Some(now_micros)
        };

        let kernel = AtcKernelTelemetry {
            due_agents: liveness.due_agents,
            scheduled_agents: self.scheduled_agent_count(),
            tracked_agents: self.agents.len(),
            max_tracked_agents: self.config.max_tracked_agents,
            agent_capacity_refusals: self.agent_capacity_refusals,
            agent_coverage_incomplete: self.agent_capacity_refusals > 0,
            conflict_projects: self.conflict_graphs.len(),
            conflict_edges: self.conflict_edge_count,
            max_conflict_edges: self.config.max_tracked_agents,
            max_conflict_patterns_per_edge: MAX_CONFLICT_PATTERNS_PER_EDGE,
            max_conflict_pattern_bytes_per_edge: MAX_CONFLICT_PATTERN_BYTES_PER_EDGE,
            conflict_capacity_refusals: self.conflict_capacity_refusals,
            conflict_coverage_incomplete: self.conflict_capacity_refusals > 0,
            next_due_micros,
            dirty_agents: self.dirty_agents.len(),
            dirty_projects: self.dirty_projects.len(),
            pending_effects: effects.len(),
            lock_wait_micros: 0,
            deadlock_cache_hits: self.deadlock_cache_hits,
            deadlock_cache_misses: self.deadlock_cache_misses,
            deadlock_cache_hit_rate: if self.deadlock_cache_hits + self.deadlock_cache_misses == 0 {
                1.0
            } else {
                u64_to_f64(self.deadlock_cache_hits)
                    / u64_to_f64(self.deadlock_cache_hits + self.deadlock_cache_misses)
            },
        };
        let budget = AtcBudgetTelemetry {
            mode: reported_mode.as_str().to_string(),
            tick_budget_micros: self.config.tick_budget_micros,
            probe_budget_micros,
            estimated_probe_cost_micros,
            max_probes_this_tick: self
                .slow_controller
                .probe_limit
                .min(self.incumbent_policy.max_probes(reported_mode)),
            budget_debt_micros: self.slow_controller.budget_debt_micros(),
            utilization_ratio,
            slow_window_utilization: self.slow_controller.last_utilization_ratio,
            kernel_total_micros: pre_summary_total_micros,
        };
        let policy = AtcPolicyTelemetry {
            bundle_id: self.policy_bundle.bundle_id.clone(),
            bundle_hash: self.policy_bundle.bundle_hash.clone(),
            incumbent_policy_id: self.incumbent_policy.policy_id.clone(),
            incumbent_artifact_hash: self.incumbent_policy.artifact_hash.clone(),
            candidate_policy_id: candidate_policy
                .as_ref()
                .map(|candidate| candidate.policy_id.clone()),
            candidate_artifact_hash: candidate_policy
                .as_ref()
                .map(|candidate| candidate.artifact_hash.clone()),
            shadow_enabled: candidate_policy.is_some(),
            shadow_disagreements: self.shadow_policy.disagreements,
            shadow_regret_avg: self.shadow_policy.average_regret(),
            decision_mode: decision_mode.as_str().to_string(),
            fallback_active: reported_fallback_reason.is_some(),
            fallback_reason: reported_fallback_reason,
        };

        let summary_started = Instant::now();
        timings.total_micros = elapsed_micros(total_started);
        let mut summary =
            self.build_summary_snapshot_with(now_micros, &timings, &kernel, &budget, &policy);
        timings.summary_micros = elapsed_micros(summary_started);
        timings.total_micros = elapsed_micros(total_started);
        summary.stage_timings = timings.clone();

        self.last_stage_timings = timings;
        self.last_kernel_telemetry = kernel;
        self.last_budget_telemetry = budget;
        self.last_policy_telemetry = policy;

        self.cost_model
            .update(&self.last_stage_timings, incumbent_probe_agents.len());

        AtcTickReport {
            actions,
            effects,
            summary,
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Track 5 + Track 8 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod calibration_tests {
    use super::*;

    fn make_miscalibrated_eprocess() -> EProcessMonitor {
        let mut monitor = EProcessMonitor::new(0.85, 20.0);
        for _ in 0..200 {
            monitor.update(false, AtcSubsystem::Liveness, None);
        }
        assert!(monitor.miscalibrated());
        monitor
    }

    fn make_healthy_eprocess() -> EProcessMonitor {
        EProcessMonitor::new(0.85, 20.0)
    }

    fn make_degraded_cusum() -> CusumDetector {
        let mut cusum = CusumDetector::new(0.15, 5.0, 0.1);
        for i in 0..100 {
            cusum.update(true, i * 1_000_000);
        }
        assert!(cusum.degradation_detected());
        cusum
    }

    fn make_clean_cusum() -> CusumDetector {
        CusumDetector::new(0.15, 5.0, 0.1)
    }

    #[test]
    fn starts_not_in_safe_mode() {
        let guard = CalibrationGuard::new(20);
        assert!(!guard.is_safe_mode());
    }

    #[test]
    fn enters_safe_mode_on_eprocess_alert() {
        let mut guard = CalibrationGuard::new(20);
        let eprocess = make_miscalibrated_eprocess();
        let cusum = make_clean_cusum();
        let changed = guard.update(&eprocess, &cusum, false, 1_000_000);
        assert!(changed, "should return true when state changes");
        assert!(guard.is_safe_mode());
    }

    #[test]
    fn enters_safe_mode_on_cusum_degradation() {
        let mut guard = CalibrationGuard::new(20);
        let eprocess = make_healthy_eprocess();
        let cusum = make_degraded_cusum();
        guard.update(&eprocess, &cusum, true, 1_000_000);
        assert!(guard.is_safe_mode());
    }

    #[test]
    fn exits_safe_mode_after_recovery() {
        let mut guard = CalibrationGuard::new(20);
        let eprocess = make_miscalibrated_eprocess();
        let cusum = make_clean_cusum();
        guard.update(&eprocess, &cusum, false, 1_000_000);
        assert!(guard.is_safe_mode());

        let healthy_ep = make_healthy_eprocess();
        for i in 0..20 {
            guard.update(&healthy_ep, &cusum, true, (i + 2) * 1_000_000);
        }
        assert!(!guard.is_safe_mode());
    }

    #[test]
    fn does_not_exit_if_eprocess_still_miscalibrated() {
        let mut guard = CalibrationGuard::new(20);
        let eprocess = make_miscalibrated_eprocess();
        let cusum = make_clean_cusum();
        guard.update(&eprocess, &cusum, false, 1_000_000);
        assert!(guard.is_safe_mode());

        for i in 0..20 {
            guard.update(&eprocess, &cusum, true, (i + 2) * 1_000_000);
        }
        assert!(
            guard.is_safe_mode(),
            "should NOT exit while eprocess is miscalibrated"
        );
    }

    #[test]
    fn operator_override_forces_safe_mode() {
        let mut guard = CalibrationGuard::new(20);
        guard.set_safe_mode(true, 1_000_000);
        assert!(guard.is_safe_mode());
        guard.set_safe_mode(false, 2_000_000);
        assert!(!guard.is_safe_mode());
    }
}

#[cfg(test)]
mod engine_tests {
    use super::*;

    #[test]
    fn engine_creates_with_defaults() {
        let engine = AtcEngine::new_for_testing();
        assert!(engine.enabled());
        assert!(!engine.registered());
        assert!(!engine.is_safe_mode());
        assert_eq!(engine.tick_count(), 0);
    }

    #[test]
    fn engine_registers_agent() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);
        assert!(engine.agent_liveness("BlueFox").is_some());
        assert_eq!(engine.agent_liveness("BlueFox"), Some(LivenessState::Alive));
    }

    #[test]
    fn liveness_capacity_clamps_explicit_configuration() {
        assert_eq!(
            AtcConfig::default().max_tracked_agents,
            mcp_agent_mail_core::config::ATC_POPULATION_LIMIT_DEFAULT
        );
        for (requested, expected) in [
            (0, 1),
            (3, 3),
            (
                usize::MAX,
                mcp_agent_mail_core::config::ATC_POPULATION_LIMIT_MAX,
            ),
        ] {
            let engine = AtcEngine::new(AtcConfig {
                max_tracked_agents: requested,
                ..AtcConfig::default()
            });
            assert_eq!(engine.config.max_tracked_agents, expected);
            assert_eq!(engine.agent_capacity_refusals, 0);
            assert!(engine.agents.is_empty());
        }
    }

    #[test]
    fn liveness_capacity_preserves_tracked_agents_and_unresolved_feedback() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 2,
            ..AtcConfig::default()
        });
        assert!(engine.register_agent("BlueFox", "claude-code", Some("/old")));
        assert!(engine.register_agent("RedHawk", "codex-cli", None));
        engine.observe_activity("BlueFox", None, 5_000_000);
        engine.record_pending_liveness_feedback(
            "BlueFox",
            LivenessAction::Suspect,
            2.0,
            10_000_000,
        );
        let scheduled = engine.liveness_schedule.len();
        let dirty = engine.dirty_agents.len();
        let ledger_id = engine.ledger.latest_id();
        let cached_names = engine.sorted_agent_names().to_vec();

        for index in 0..1_000 {
            assert!(!engine.register_agent(&format!("Overflow{index}"), "unknown-tool", None));
        }
        assert_eq!(engine.agents.len(), 2);
        assert_eq!(engine.agent_capacity_refusals, 1_000);
        assert_eq!(engine.liveness_schedule.len(), scheduled);
        assert_eq!(engine.dirty_agents.len(), dirty);
        assert_eq!(engine.sorted_agent_names(), cached_names);
        assert_eq!(engine.pending_liveness_feedback.len(), 1);
        assert_eq!(engine.ledger.latest_id(), ledger_id);
        assert_eq!(engine.resolved_experience_count, 0);
        assert_eq!(engine.agent_liveness("BlueFox"), Some(LivenessState::Alive));
        assert_eq!(engine.agent_liveness("RedHawk"), Some(LivenessState::Alive));

        assert!(engine.register_agent("BlueFox", "codex-cli", Some("/new")));
        engine.observe_activity("BlueFox", Some("/new"), 6_000_000);
        let entry = engine
            .agents
            .get("BlueFox")
            .expect("active identity retained");
        assert_eq!(entry.program, "codex-cli");
        assert_eq!(entry.project_key.as_deref(), Some("/new"));
        assert_eq!(entry.rhythm.last_activity_ts, 6_000_000);
        assert!(engine.pending_liveness_feedback.is_empty());
        assert_eq!(engine.censored_experience_count, 1);
        assert_eq!(engine.agent_capacity_refusals, 1_000);
        assert_eq!(
            engine.current_release_guard_reason().as_deref(),
            Some("agent_capacity")
        );
    }

    #[test]
    fn liveness_capacity_refusals_saturate_and_exclude_invalid_identities() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 1,
            ..AtcConfig::default()
        });
        for name in ["", " \t ", ATC_AGENT_NAME] {
            assert!(!engine.register_agent(name, "unknown-tool", None));
        }
        assert_eq!(engine.agent_capacity_refusals, 0);
        assert!(engine.agents.is_empty());
        assert!(engine.register_agent("Retained", "claude-code", None));
        for name in ["", " \t ", ATC_AGENT_NAME] {
            assert!(!engine.register_agent(name, "unknown-tool", None));
        }
        assert_eq!(engine.agent_capacity_refusals, 0);

        engine.agent_capacity_refusals = u64::MAX - 1;
        assert!(!engine.register_agent("Refused", "unknown-tool", None));
        assert!(!engine.register_agent("AlsoRefused", "unknown-tool", None));
        assert_eq!(engine.agent_capacity_refusals, u64::MAX);
        assert!(engine.register_agent("Retained", "codex-cli", None));
        assert_eq!(engine.agents.len(), 1);
    }

    #[test]
    fn liveness_metadata_bounds_preserve_existing_state_and_feedback() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        let mut engine = AtcEngine::new_for_testing();
        let name = "N".repeat(ATC_POPULATION_MAX_NAME_BYTES);
        let program = "é".repeat(ATC_POPULATION_MAX_PROGRAM_BYTES / 2);
        let project = "é".repeat(ATC_POPULATION_MAX_PROJECT_BYTES / 2);
        assert!(engine.register_agent(&name, &program, Some(&project)));
        engine.observe_activity(&name, Some(&project), 5_000_000);
        engine.record_pending_liveness_feedback(&name, LivenessAction::Suspect, 2.0, 10_000_000);
        let schedule_version = engine.agents[&name].schedule_version;
        let schedule_len = engine.liveness_schedule.len();
        let posterior = engine.agents[&name].core.posterior().to_vec();

        assert!(!engine.register_agent(&format!("{name}x"), "codex-cli", None));
        assert!(!engine.register_agent(&name, &format!("{program}x"), Some("/changed")));
        assert!(!engine.register_agent(&name, "codex-cli", Some(&format!("{project}x"))));
        engine.observe_activity(&name, Some(&format!("x\0{project}")), 11_000_000);
        let oversized_program = format!("x\0{program}");
        for index in 0..1_000 {
            assert!(!engine.register_agent(
                &format!("Overflow{index}"),
                &oversized_program,
                Some("/new"),
            ));
        }
        assert_eq!(engine.agents.len(), 1);
        assert_eq!(engine.agent_capacity_refusals, 1_004);
        assert_eq!(engine.liveness_schedule.len(), schedule_len);
        assert_eq!(engine.pending_liveness_feedback.len(), 1);
        assert_eq!(engine.resolved_experience_count, 0);
        let retained = &engine.agents[&name];
        assert_eq!(retained.name, name);
        assert_eq!(retained.program, program);
        assert_eq!(retained.project_key.as_deref(), Some(project.as_str()));
        assert_eq!(retained.rhythm.last_activity_ts, 5_000_000);
        assert_eq!(retained.schedule_version, schedule_version);
        assert_eq!(retained.core.posterior(), posterior);
        assert_eq!(
            engine.current_release_guard_reason().as_deref(),
            Some("agent_capacity")
        );

        assert!(engine.register_agent(&name, "codex-cli", Some("/valid-update")));
        engine.observe_activity(&name, None, 12_000_000);
        assert_eq!(engine.agents[&name].program, "codex-cli");
        assert_eq!(
            engine.agents[&name].project_key.as_deref(),
            Some("/valid-update")
        );
        assert_eq!(engine.agents[&name].rhythm.last_activity_ts, 12_000_000);
        assert!(engine.pending_liveness_feedback.is_empty());
        assert_eq!(
            engine.agent_capacity_refusals, 1_004,
            "a subsequent valid update cannot certify refused evidence"
        );
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn incomplete_coverage_blocks_release_even_if_policy_disables_guard() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
        for (conflict_limited, metadata_limited) in [(false, false), (false, true), (true, false)] {
            let mut engine = AtcEngine::new(AtcConfig {
                max_tracked_agents: 1,
                ..AtcConfig::default()
            });
            assert!(engine.register_agent("StillTracked", "claude-code", None));
            for index in 1..=9 {
                engine.observe_activity("StillTracked", None, index * 60_000_000);
            }
            engine.incumbent_policy.release_guard_enabled = false;
            engine.incumbent_policy.artifact_hash = engine.incumbent_policy.compute_artifact_hash();
            if let Some(candidate) = engine.shadow_policy.candidate.as_mut() {
                candidate.release_guard_enabled = false;
                candidate.artifact_hash = candidate.compute_artifact_hash();
            }
            engine.policy_bundle = AtcLivenessPolicyBundle::from_live_policies(
                &engine.incumbent_policy,
                engine.shadow_policy.candidate.as_ref(),
                engine.policy_revision,
            );
            assert!(engine.policy_bundle.validate().is_ok());
            let entry = engine.agents.get_mut("StillTracked").expect("agent");
            for _ in 0..30 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.01),
                    (LivenessState::Flaky, 0.05),
                    (LivenessState::Dead, 0.95),
                ]);
            }
            assert_eq!(
                engine
                    .incumbent_policy
                    .choose_action(entry.core.posterior(), true, false)
                    .0,
                LivenessAction::ReleaseReservations,
                "control: the valid policy ignores its optional release guard"
            );
            let expected_reason = if conflict_limited {
                engine.note_reservation_conflicts(
                    "Waiter",
                    "retained",
                    &[("Holder", "src/a.rs", "src/a.rs")],
                    1,
                );
                engine.note_reservation_conflicts(
                    "Waiter",
                    "refused",
                    &[("Holder", "src/b.rs", "src/b.rs")],
                    1,
                );
                "conflict_capacity"
            } else if metadata_limited {
                assert!(!engine.register_agent(
                    "StillTracked",
                    &"p".repeat(ATC_POPULATION_MAX_PROGRAM_BYTES + 1),
                    None,
                ));
                "agent_capacity"
            } else {
                assert!(!engine.register_agent("Untracked", "codex-cli", None));
                "agent_capacity"
            };
            assert_eq!(engine.resolved_experience_count, 0);
            assert!(engine.pending_liveness_feedback.is_empty());

            let report = engine.run_tick(9 * 60_000_000 + 600_000_000);
            assert!(report.summary.kernel.due_agents > 0);
            assert!(
                !report
                    .actions
                    .iter()
                    .any(|action| { matches!(action, AtcTickAction::ReleaseReservations { .. }) })
            );
            assert!(
                !report
                    .effects
                    .iter()
                    .any(|effect| { effect.kind == "release_reservations_requested" })
            );
            assert_ne!(
                engine.agent_liveness("StillTracked"),
                Some(LivenessState::Dead)
            );
            assert!(
                engine
                    .pending_liveness_feedback
                    .values()
                    .all(|pending| { pending.action != LivenessAction::ReleaseReservations })
            );
            assert_eq!(engine.resolved_experience_count, 0);
            assert_eq!(report.summary.completeness, SnapshotCompleteness::Partial);
            assert_eq!(report.summary.execution_posture, ExecutionPosture::Cautious);
            assert_eq!(report.summary.kernel.tracked_agents, 1);
            assert_eq!(report.summary.kernel.max_tracked_agents, 1);
            assert_eq!(
                report.summary.kernel.agent_coverage_incomplete,
                !conflict_limited
            );
            assert_eq!(
                report.summary.kernel.conflict_coverage_incomplete,
                conflict_limited
            );
            if conflict_limited {
                // Expiry erases every retained edge, but cannot certify that the
                // refused edge expired or authorize release from an empty graph.
                assert_eq!(report.summary.kernel.conflict_edges, 0);
                assert_eq!(report.summary.deadlock_cycles, 0);
                assert_eq!(report.summary.kernel.conflict_capacity_refusals, 1);
            } else {
                assert_eq!(report.summary.kernel.agent_capacity_refusals, 1);
            }
            assert!(report.summary.policy.fallback_active);
            assert_eq!(
                report.summary.policy.fallback_reason.as_deref(),
                Some(expected_reason)
            );
            assert!(
                report
                    .summary
                    .recent_decisions
                    .iter()
                    .any(|record| { record.fallback_reason.as_deref() == Some(expected_reason) })
            );
        }
    }

    #[test]
    fn release_capacity_admission_rechecks_previously_planned_effects() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
        for (conflict_limited, metadata_limited) in [(false, false), (false, true), (true, false)] {
            let mut engine = AtcEngine::new(AtcConfig {
                max_tracked_agents: 1,
                ..AtcConfig::default()
            });
            assert!(engine.register_agent("ReleaseTarget", "claude-code", Some("/project")));
            for index in 1..=9 {
                engine.observe_activity("ReleaseTarget", None, index * 60_000_000);
            }
            let entry = engine.agents.get_mut("ReleaseTarget").expect("agent");
            for _ in 0..30 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.01),
                    (LivenessState::Flaky, 0.05),
                    (LivenessState::Dead, 0.95),
                ]);
            }
            let prior_report = engine.run_tick(9 * 60_000_000 + 600_000_000);
            assert!(prior_report.effects.iter().any(|effect| {
                effect.kind == "release_reservations_requested" && effect.agent == "ReleaseTarget"
            }));
            assert_eq!(prior_report.summary.kernel.agent_capacity_refusals, 0);

            let engine_lock = Mutex::new(engine);
            assert_eq!(
                release_capacity_admission_from_engine(Some(&engine_lock)),
                Ok(())
            );
            assert!(engine_lock.try_lock().is_ok(), "admission releases ENGINE");
            let expected_reason = if conflict_limited {
                let mut engine = engine_lock.lock().unwrap();
                engine.note_reservation_conflicts(
                    "Waiter",
                    "retained",
                    &[("Holder", "src/a.rs", "src/a.rs")],
                    1,
                );
                assert_eq!(engine.conflict_capacity_refusals, 0);
                drop(engine);
                assert_eq!(
                    release_capacity_admission_from_engine(Some(&engine_lock)),
                    Ok(())
                );
                engine_lock.lock().unwrap().note_reservation_conflicts(
                    "Waiter",
                    "refused",
                    &[("Holder", "src/b.rs", "src/b.rs")],
                    1,
                );
                "conflict_capacity"
            } else if metadata_limited {
                assert!(!engine_lock.lock().unwrap().register_agent(
                    "ReleaseTarget",
                    &"p".repeat(ATC_POPULATION_MAX_PROGRAM_BYTES + 1),
                    Some("/project"),
                ));
                "agent_capacity"
            } else {
                assert!(!engine_lock.lock().unwrap().register_agent(
                    "LaterArrival",
                    "codex-cli",
                    None
                ));
                "agent_capacity"
            };
            assert_eq!(
                release_capacity_admission_from_engine(Some(&engine_lock)),
                Err(expected_reason)
            );
            assert!(engine_lock.try_lock().is_ok(), "refusal releases ENGINE");
            assert!(prior_report.actions.iter().any(|action| {
            matches!(action, AtcTickAction::ReleaseReservations { agent } if agent == "ReleaseTarget")
        }), "the stale report is still a release intent, not the admission authority");
        }
    }

    #[test]
    fn release_capacity_admission_fails_closed_without_usable_engine_state() {
        assert_eq!(
            release_capacity_admission_from_engine(None),
            Err("agent_coverage_unavailable")
        );
        let disabled = Mutex::new(AtcEngine::new(AtcConfig {
            enabled: false,
            ..AtcConfig::default()
        }));
        assert_eq!(
            release_capacity_admission_from_engine(Some(&disabled)),
            Err("agent_coverage_unavailable")
        );
        assert!(disabled.try_lock().is_ok());

        let poisoned = Mutex::new(AtcEngine::new_for_testing());
        let result = std::panic::catch_unwind(|| {
            let _guard = poisoned.lock().unwrap();
            panic!("simulate interrupted engine mutation");
        });
        assert!(result.is_err());
        assert!(poisoned.is_poisoned());
        assert_eq!(
            release_capacity_admission_from_engine(Some(&poisoned)),
            Err("agent_coverage_unavailable")
        );
        assert!(
            poisoned.is_poisoned(),
            "admission cannot repair unknown state"
        );
    }

    #[test]
    fn release_capacity_admission_distinguishes_full_capacity_from_refusal() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 1,
            ..AtcConfig::default()
        });
        assert!(engine.register_agent("Tracked", "claude-code", None));
        assert_eq!(engine.agents.len(), engine.config.max_tracked_agents);
        assert_eq!(engine.agent_capacity_refusals, 0);
        engine.slow_controller.probe_budget_fraction = 0.1;
        assert_eq!(
            engine.current_release_guard_reason().as_deref(),
            Some("budget_pressure")
        );
        let engine_lock = Mutex::new(engine);
        assert_eq!(
            release_capacity_admission_from_engine(Some(&engine_lock)),
            Ok(())
        );
        assert!(engine_lock.try_lock().is_ok());
    }

    #[test]
    fn engine_excludes_atc_from_registration() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent(ATC_AGENT_NAME, "mcp-agent-mail", None);
        assert!(engine.agent_liveness(ATC_AGENT_NAME).is_none());
    }

    #[test]
    fn engine_excludes_atc_from_activity() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);
        engine.observe_activity(ATC_AGENT_NAME, None, 1_000_000);
        // ATC activity should be silently ignored
        assert!(engine.agent_liveness(ATC_AGENT_NAME).is_none());
    }

    #[test]
    fn activity_resets_to_alive() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);

        // Manually set to Flaky
        engine.agents.get_mut("BlueFox").unwrap().state = LivenessState::Flaky;
        assert_eq!(engine.agent_liveness("BlueFox"), Some(LivenessState::Flaky));

        // Activity resets to Alive
        engine.observe_activity("BlueFox", None, 1_000_000);
        assert_eq!(engine.agent_liveness("BlueFox"), Some(LivenessState::Alive));
    }

    #[test]
    fn evaluate_liveness_detects_silent_agent() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);

        // Establish a rhythm (60s intervals, 10 observations)
        for i in 0..10 {
            engine.observe_activity("BlueFox", None, i * 60_000_000);
        }

        // 5 minutes of silence (5× the 60s avg).  The posterior update is
        // incremental — each evaluate call pushes the posterior further from
        // the strong alive prior.  Simulate multiple tick evaluations.
        let base = 9 * 60_000_000;
        let mut any_action = false;
        let mut last_evaluation = LivenessEvaluation::default();
        for tick in 1..=10 {
            let now = base + tick * 30_000_000; // every 30s
            last_evaluation = engine.evaluate_liveness(now);
            if !last_evaluation.actions.is_empty() {
                any_action = true;
                break;
            }
        }
        assert!(
            any_action,
            "should detect silent agent within 10 evaluation ticks"
        );

        // Verify the action targets BlueFox
        let (agent, action) = &last_evaluation.actions[0];
        assert_eq!(agent, "BlueFox");
        assert!(
            *action == LivenessAction::Suspect || *action == LivenessAction::ReleaseReservations,
            "action should be Suspect or Release, got {action:?}"
        );
    }

    #[test]
    fn evaluate_liveness_ignores_active_agent() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);

        // Agent is active right now
        for i in 0..10 {
            engine.observe_activity("BlueFox", None, i * 60_000_000);
        }
        let now = 9 * 60_000_000 + 30_000_000; // only 30s since last activity
        let evaluation = engine.evaluate_liveness(now);
        assert!(
            evaluation.actions.is_empty(),
            "active agent should not trigger any action"
        );
    }

    #[test]
    fn safe_mode_blocks_release() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);
        engine.set_safe_mode(true, 0);

        // Establish rhythm then go very silent
        for i in 0..10 {
            engine.observe_activity("BlueFox", None, i * 60_000_000);
        }
        // Force posterior toward Dead
        let entry = engine.agents.get_mut("BlueFox").unwrap();
        for _ in 0..30 {
            entry.core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }

        let now = 9 * 60_000_000 + 600_000_000; // 10 min silence
        let evaluation = engine.evaluate_liveness(now);

        // In safe mode, even if the core recommends Release, the state
        // transition is downgraded to Flaky (Suspect), never Dead.
        let state = engine.agent_liveness("BlueFox").unwrap();
        assert_ne!(
            state,
            LivenessState::Dead,
            "safe mode should prevent Dead state, got {state:?}"
        );
        assert!(
            evaluation
                .actions
                .iter()
                .any(|(agent, action)| agent == "BlueFox" && *action == LivenessAction::Suspect),
            "safe mode should downgrade release actions to Suspect"
        );
        assert!(
            !evaluation
                .actions
                .iter()
                .any(|(agent, action)| agent == "BlueFox"
                    && *action == LivenessAction::ReleaseReservations),
            "safe mode should not emit release actions"
        );
    }

    #[test]
    fn detect_deadlocks_empty_graphs() {
        let mut engine = AtcEngine::new_for_testing();
        assert_eq!(
            engine.detect_deadlocks(),
            [] as [(String, Vec<Vec<String>>); 0]
        );
    }

    #[test]
    fn detect_deadlocks_finds_cycle() {
        let mut engine = AtcEngine::new_for_testing();
        let mut graph = ProjectConflictGraph::default();
        graph.hard_edges.insert(
            "AgentA".to_string(),
            vec![HardEdge {
                holder: "AgentA".to_string(),
                blocked: "AgentB".to_string(),
                contested_patterns: vec!["src/lib.rs".to_string()],
                since: 1,
            }],
        );
        graph.hard_edges.insert(
            "AgentB".to_string(),
            vec![HardEdge {
                holder: "AgentB".to_string(),
                blocked: "AgentA".to_string(),
                contested_patterns: vec!["src/main.rs".to_string()],
                since: 2,
            }],
        );
        engine
            .conflict_graphs
            .insert("test-project".to_string(), graph);

        let deadlocks = engine.detect_deadlocks();
        assert_eq!(deadlocks.len(), 1);
        assert_eq!(deadlocks[0].0, "test-project");
        assert_eq!(deadlocks[0].1.len(), 1);
        assert_eq!(deadlocks[0].1[0].len(), 2);
    }

    fn note_test_conflict_cycle(
        engine: &mut AtcEngine,
        project: &str,
        first: &str,
        second: &str,
        timestamp_micros: i64,
    ) {
        for (requester, holder) in [(first, second), (second, first)] {
            engine.note_reservation_conflicts(
                requester,
                project,
                &[(
                    holder.to_string(),
                    "src/lib.rs".to_string(),
                    "src/lib.rs".to_string(),
                )],
                timestamp_micros,
            );
        }
    }

    #[test]
    fn conflict_admission_bounds_projects_and_edges_without_evicting_cycles() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 3,
            ..AtcConfig::default()
        });
        note_test_conflict_cycle(&mut engine, "retained", "BlueFox", "RedOwl", 10);
        engine.note_reservation_conflicts(
            "OtherWaiter",
            "other",
            &[("OtherHolder", "src/a.rs", "src/a.rs")],
            10,
        );
        assert_eq!(engine.detect_deadlocks().len(), 1);
        assert_eq!(engine.conflict_edge_count, 3);

        for index in 0..128 {
            engine.note_reservation_conflicts(
                "NewWaiter",
                &format!("refused-{index}"),
                &[("NewHolder", "new.rs", "new.rs")],
                20,
            );
        }
        engine.note_reservation_conflicts(
            "NewWaiter",
            "retained",
            &[("NewHolder", "new.rs", "new.rs")],
            20,
        );
        // Full edge capacity still permits new detail on an existing edge.
        engine.note_reservation_conflicts(
            "BlueFox",
            "retained",
            &[("RedOwl", "src/extra.rs", "src/extra.rs")],
            20,
        );
        engine.note_reservation_conflicts(
            "BlueFox",
            "invalid",
            &[
                ("BlueFox", "ignored", "ignored"),
                ("", "ignored", "ignored"),
            ],
            20,
        );

        assert_eq!(engine.conflict_capacity_refusals, 129);
        assert_eq!(engine.conflict_edge_count, 3);
        assert_eq!(engine.conflict_graphs.len(), 2);
        assert_eq!(engine.deadlock_cache.len(), 2);
        assert!(
            !engine.conflict_graphs["retained"]
                .hard_edges
                .contains_key("NewHolder")
        );
        assert_eq!(
            engine.conflict_graphs["retained"].hard_edges["RedOwl"][0].contested_patterns,
            ["src/extra.rs", "src/lib.rs"],
        );
        let cycles = engine.detect_deadlocks();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].0, "retained");
        assert_eq!(cycles[0].1[0], ["BlueFox", "RedOwl"]);

        // Admission happens between ticks; stale kernel telemetry must not
        // publish complete coverage or hide the reason for restricted authority.
        let snapshot = engine.build_summary_snapshot_with(
            20,
            &AtcStageTimings::default(),
            &AtcKernelTelemetry::default(),
            &AtcBudgetTelemetry::default(),
            &AtcPolicyTelemetry::default(),
        );
        assert_eq!(snapshot.completeness, SnapshotCompleteness::Partial);
        assert_eq!(snapshot.execution_posture, ExecutionPosture::Cautious);
        assert_eq!(snapshot.kernel.conflict_projects, 2);
        assert_eq!(snapshot.kernel.conflict_edges, 3);
        assert_eq!(snapshot.kernel.max_conflict_edges, 3);
        assert_eq!(snapshot.kernel.conflict_capacity_refusals, 129);
        assert!(snapshot.kernel.conflict_coverage_incomplete);
        assert!(!snapshot.kernel.agent_coverage_incomplete);
        assert_eq!(
            snapshot.policy.fallback_reason.as_deref(),
            Some("conflict_capacity")
        );
        let report = engine.run_tick(20);
        assert_eq!(report.summary.deadlock_cycles, 1);
        assert_eq!(report.summary.completeness, SnapshotCompleteness::Partial);
        assert!(report.actions.iter().any(|action| matches!(
            action,
            AtcTickAction::SendAdvisory { message, .. }
                if message.contains("Deadlock in retained") && message.contains("conflict_capacity")
        )));
        assert!(
            !report
                .effects
                .iter()
                .any(|effect| effect.kind == "release_reservations_requested")
        );

        engine.conflict_capacity_refusals = u64::MAX - 1;
        for _ in 0..2 {
            engine.note_reservation_conflicts(
                "NewWaiter",
                "refused",
                &[("NewHolder", "new.rs", "new.rs")],
                30,
            );
        }
        assert_eq!(engine.conflict_capacity_refusals, u64::MAX);
        assert_eq!(engine.conflict_edge_count, 3);
    }

    #[test]
    fn conflict_detail_capacity_keeps_existing_patterns_and_reuses_released_space() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 1,
            ..AtcConfig::default()
        });
        for index in 0..MAX_CONFLICT_PATTERNS_PER_EDGE {
            let path = format!("src/file-{index}.rs");
            engine.note_reservation_conflicts(
                "Waiter",
                "project",
                &[("Holder", path.as_str(), path.as_str())],
                10,
            );
        }
        engine.note_reservation_conflicts(
            "Waiter",
            "project",
            &[("Holder", "extra.rs", "src/file-0.rs")],
            20,
        );
        // Already known detail and an earlier observation remain admissible at
        // both the edge and pattern limits; refusal cannot erase the old edge.
        engine.note_reservation_conflicts(
            "Waiter",
            "project",
            &[("Holder", "src/file-0.rs", "src/file-0.rs")],
            5,
        );
        let edge = &engine.conflict_graphs["project"].hard_edges["Holder"][0];
        assert_eq!(
            edge.contested_patterns.len(),
            MAX_CONFLICT_PATTERNS_PER_EDGE
        );
        assert_eq!(edge.since, 5);
        assert!(
            !edge
                .contested_patterns
                .iter()
                .any(|path| path == "extra.rs")
        );
        assert_eq!(engine.conflict_capacity_refusals, 1);
        assert_eq!(engine.conflict_edge_count, 1);

        engine.note_reservation_released("Holder", &["src/file-0.rs".to_string()], "project", 30);
        assert_eq!(engine.conflict_edge_count, 1);
        engine.note_reservation_conflicts(
            "Waiter",
            "project",
            &[("Holder", "extra.rs", "extra.rs")],
            40,
        );
        let edge = &engine.conflict_graphs["project"].hard_edges["Holder"][0];
        assert_eq!(
            edge.contested_patterns.len(),
            MAX_CONFLICT_PATTERNS_PER_EDGE
        );
        assert!(
            edge.contested_patterns
                .iter()
                .any(|path| path == "extra.rs")
        );
        assert_eq!(engine.conflict_capacity_refusals, 1);
        assert_eq!(engine.capacity_guard_reason(), Some("conflict_capacity"));
    }

    #[test]
    fn conflict_detail_bytes_are_bounded_without_truncation_or_partial_updates() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 2,
            ..AtcConfig::default()
        });
        let first = "a".repeat(MAX_CONFLICT_PATTERN_BYTES_PER_EDGE / 2);
        let second = "b".repeat(MAX_CONFLICT_PATTERN_BYTES_PER_EDGE / 2);
        engine.note_reservation_conflicts(
            "Waiter",
            "project",
            &[("Holder", first.as_str(), second.as_str())],
            10,
        );
        engine.note_reservation_conflicts("Waiter", "project", &[("Holder", "c", "d")], 20);
        engine.note_reservation_conflicts(
            "Waiter",
            "project",
            &[("Holder", first.as_str(), second.as_str())],
            5,
        );
        let oversized = "é".repeat(MAX_CONFLICT_PATTERN_BYTES_PER_EDGE / 2 + 1);
        engine.note_reservation_conflicts(
            "OtherWaiter",
            "oversized",
            &[("OtherHolder", oversized.as_str(), oversized.as_str())],
            20,
        );
        let edge = &engine.conflict_graphs["project"].hard_edges["Holder"][0];
        assert_eq!(edge.contested_patterns, [first, second]);
        assert_eq!(edge.since, 5);
        assert_eq!(engine.conflict_edge_count, 1);
        assert_eq!(engine.conflict_graphs.len(), 1);
        assert_eq!(engine.conflict_capacity_refusals, 2);
        // Rejected detail still contributes the real scoped conflict outcome.
        assert_eq!(
            engine.reservation_outcome_for_agent("OtherWaiter", "oversized", 0),
            Some(ReservationEventKind::Conflicted),
        );
    }

    #[test]
    fn conflict_identity_byte_limits_refuse_without_aliasing_or_restoring_stale_outcomes() {
        let mut engine = AtcEngine::new_for_testing();
        let project = "p".repeat(MAX_CONFLICT_PROJECT_BYTES);
        let requester = "w".repeat(MAX_CONFLICT_AGENT_BYTES);
        let holder = "h".repeat(MAX_CONFLICT_AGENT_BYTES);
        engine.note_reservation_conflicts(
            &requester,
            &project,
            &[(holder.as_str(), "src/a.rs", "src/a.rs")],
            1,
        );
        assert_eq!(engine.conflict_edge_count, 1);
        assert_eq!(engine.conflict_capacity_refusals, 0);
        engine.note_reservation_conflicts(
            &requester,
            &project,
            &[(format!("{holder}x").as_str(), "src/b.rs", "src/b.rs")],
            2,
        );
        assert_eq!(engine.conflict_edge_count, 1);
        assert_eq!(engine.conflict_graphs[&project].hard_edges.len(), 1);

        engine.note_reservation_released("KnownAgent", &["src/a.rs".to_string()], "known", 10);
        for (oversized_requester, oversized_project, timestamp) in [
            (format!("{requester}x"), project.clone(), 20),
            (requester.clone(), format!("{project}x"), 30),
        ] {
            engine.note_reservation_conflicts(
                &oversized_requester,
                &oversized_project,
                &[(holder.as_str(), "src/b.rs", "src/b.rs")],
                timestamp,
            );
            assert!(
                !engine
                    .reservation_event_log
                    .iter()
                    .any(|event| event.timestamp_micros == timestamp)
            );
        }
        assert_eq!(engine.conflict_capacity_refusals, 3);
        assert_eq!(engine.conflict_graphs.len(), 1);
        assert_eq!(engine.conflict_edge_count, 1);
        assert_eq!(
            engine.reservation_outcome_for_agent("KnownAgent", "known", 0),
            None
        );
        engine.note_reservation_released("KnownAgent", &["src/a.rs".to_string()], "known", 31);
        assert_eq!(
            engine.reservation_outcome_for_agent("KnownAgent", "known", 0),
            Some(ReservationEventKind::Released),
        );
        assert_eq!(engine.capacity_guard_reason(), Some("conflict_capacity"));
    }

    #[test]
    fn expired_conflicts_free_admission_without_restoring_complete_coverage() {
        let mut engine = AtcEngine::new(AtcConfig {
            max_tracked_agents: 2,
            ..AtcConfig::default()
        });
        note_test_conflict_cycle(&mut engine, "expired", "BlueFox", "RedOwl", 1);
        assert_eq!(engine.detect_deadlocks().len(), 1);
        engine.note_reservation_conflicts(
            "NewWaiter",
            "new",
            &[("NewHolder", "new.rs", "new.rs")],
            2,
        );
        assert_eq!(engine.conflict_capacity_refusals, 1);

        let now = engine.conflict_edge_ttl_micros() + 2;
        engine.prune_stale_conflicts(now);
        assert_eq!(engine.conflict_edge_count, 0);
        assert!(engine.conflict_graphs.is_empty());
        assert!(engine.deadlock_cache.is_empty());
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.detect_deadlocks(), []);
        assert_eq!(engine.capacity_guard_reason(), Some("conflict_capacity"));

        note_test_conflict_cycle(&mut engine, "new", "NewHolder", "NewWaiter", now);
        assert_eq!(engine.conflict_edge_count, 2);
        assert_eq!(engine.detect_deadlocks().len(), 1);
        assert_eq!(engine.conflict_capacity_refusals, 1);
        assert_eq!(
            release_capacity_admission_from_engine(Some(&Mutex::new(engine))),
            Err("conflict_capacity"),
        );
        let reset = Mutex::new(AtcEngine::new(AtcConfig {
            max_tracked_agents: 2,
            ..AtcConfig::default()
        }));
        assert_eq!(release_capacity_admission_from_engine(Some(&reset)), Ok(()));
    }

    #[test]
    fn conflict_project_churn_retains_only_active_projects() {
        let mut engine = AtcEngine::new_for_testing();
        note_test_conflict_cycle(&mut engine, "active-project", "BlueFox", "RedOwl", 1);
        assert_eq!(engine.detect_deadlocks().len(), 1);
        let paths = ["src/lib.rs".to_string()];

        for index in 0_i64..4_096 {
            let project = format!("completed-project-{index}");
            let timestamp = index + 2;
            match index % 5 {
                0 => engine.note_reservation_granted("BlueFox", &paths, true, &project, timestamp),
                1 => engine.note_reservation_released("BlueFox", &paths, &project, timestamp),
                2 => engine.note_reservation_renewed("BlueFox", &paths, &project, timestamp),
                3 => engine.note_reservation_force_released("BlueFox", &paths, &project, timestamp),
                _ => engine.note_reservation_conflicts(
                    "BlueFox",
                    &project,
                    &[("BlueFox".to_string(), paths[0].clone(), paths[0].clone())],
                    timestamp,
                ),
            }
        }

        assert_eq!(engine.conflict_graphs.len(), 1);
        assert!(engine.conflict_graphs.contains_key("active-project"));
        assert_eq!(engine.deadlock_cache.len(), 1);
        assert!(engine.dirty_projects.is_empty());
        let deadlocks = engine.detect_deadlocks();
        assert_eq!(deadlocks.len(), 1);
        assert_eq!(deadlocks[0].0, "active-project");
        assert_eq!(engine.deadlock_cycle_total, 1);
    }

    #[test]
    fn conflict_project_resolution_retires_all_reservation_paths() {
        for kind in [
            ReservationEventKind::Granted,
            ReservationEventKind::Renewed,
            ReservationEventKind::Released,
            ReservationEventKind::ForceReleased,
        ] {
            let mut engine = AtcEngine::new_for_testing();
            for project in ["resolved-project", "active-project"] {
                note_test_conflict_cycle(&mut engine, project, "BlueFox", "RedOwl", 1);
            }
            assert_eq!(engine.detect_deadlocks().len(), 2);
            assert_eq!(engine.deadlock_cycle_total, 2);
            assert_eq!(engine.conflict_edge_count, 4);
            let paths = ["src/lib.rs".to_string()];

            for agent in ["BlueFox", "RedOwl"] {
                match kind {
                    ReservationEventKind::Granted => {
                        engine.note_reservation_granted(agent, &paths, true, "resolved-project", 2);
                    }
                    ReservationEventKind::Renewed => {
                        engine.note_reservation_renewed(agent, &paths, "resolved-project", 2);
                    }
                    ReservationEventKind::Released => {
                        engine.note_reservation_released(agent, &paths, "resolved-project", 2);
                    }
                    ReservationEventKind::ForceReleased => {
                        engine.note_reservation_force_released(
                            agent,
                            &paths,
                            "resolved-project",
                            2,
                        );
                    }
                    ReservationEventKind::Conflicted => unreachable!("resolution paths only"),
                }
                if agent == "BlueFox" {
                    assert_eq!(
                        engine.conflict_graphs["resolved-project"].hard_edges.len(),
                        1
                    );
                    assert!(engine.dirty_projects.contains("resolved-project"));
                    assert_eq!(engine.conflict_edge_count, 3);
                }
            }

            assert!(!engine.conflict_graphs.contains_key("resolved-project"));
            assert!(!engine.deadlock_cache.contains_key("resolved-project"));
            assert!(engine.dirty_projects.is_empty());
            assert_eq!(engine.deadlock_cycle_total, 1);
            assert_eq!(engine.conflict_edge_count, 2);
            let remaining = engine.detect_deadlocks();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].0, "active-project");

            // A new graph restarts its generation. An old cache entry must not
            // hide a new cycle when the same project encounters contention again.
            note_test_conflict_cycle(&mut engine, "resolved-project", "BlueFox", "RedOwl", 3);
            assert_eq!(engine.detect_deadlocks().len(), 2);
            assert_eq!(engine.deadlock_cycle_total, 2);
            assert_eq!(engine.conflict_edge_count, 4);
        }
    }

    #[test]
    fn conflict_project_expiry_retires_cache_before_next_tick() {
        let mut engine = AtcEngine::new_for_testing();
        let now = engine.conflict_edge_ttl_micros() + 2;
        note_test_conflict_cycle(&mut engine, "expired-project", "BlueFox", "RedOwl", 1);
        note_test_conflict_cycle(&mut engine, "active-project", "BlueFox", "RedOwl", now);
        assert_eq!(engine.detect_deadlocks().len(), 2);
        assert_eq!(engine.conflict_edge_count, 4);

        engine.prune_stale_conflicts(now);
        assert!(!engine.conflict_graphs.contains_key("expired-project"));
        assert!(!engine.deadlock_cache.contains_key("expired-project"));
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.deadlock_cycle_total, 1);
        assert_eq!(engine.conflict_edge_count, 2);
        let report = engine.run_tick(now);
        assert_eq!(report.summary.deadlock_cycles, 1);
        assert!(report.actions.iter().any(|action| matches!(
            action,
            AtcTickAction::SendAdvisory { message, .. }
                if message.contains("Deadlock in active-project")
        )));
        assert!(!report.actions.iter().any(|action| matches!(
            action,
            AtcTickAction::SendAdvisory { message, .. }
                if message.contains("expired-project")
        )));

        let report = engine.run_tick(now + engine.conflict_edge_ttl_micros() + 1);
        assert_eq!(report.summary.deadlock_cycles, 0);
        assert!(engine.conflict_graphs.is_empty());
        assert!(engine.deadlock_cache.is_empty());
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.conflict_edge_count, 0);
    }

    #[test]
    fn conflict_project_dead_agent_cleanup_preserves_other_cycles() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("DeadConflictHolder", "claude-code", Some("expired-project"));
        // Keep this fixture independent of the process-global population prior.
        engine.agents.get_mut("DeadConflictHolder").unwrap().rhythm = AgentRhythm::new(60.0);
        for index in 0..10 {
            engine.observe_activity("DeadConflictHolder", None, index * 60_000_000);
        }
        let entry = engine.agents.get_mut("DeadConflictHolder").unwrap();
        for _ in 0..30 {
            entry.core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }
        let now = 9 * 60_000_000 + 600_000_000;
        note_test_conflict_cycle(
            &mut engine,
            "expired-project",
            "DeadConflictHolder",
            "BlockedAgent",
            now - 1,
        );
        note_test_conflict_cycle(&mut engine, "active-project", "BlueFox", "RedOwl", now - 1);
        assert_eq!(engine.detect_deadlocks().len(), 2);
        assert_eq!(engine.conflict_edge_count, 4);

        let evaluation = engine.evaluate_liveness(now);
        assert!(evaluation.actions.iter().any(|(agent, action)| {
            agent == "DeadConflictHolder" && *action == LivenessAction::ReleaseReservations
        }));
        assert!(!engine.conflict_graphs.contains_key("expired-project"));
        assert!(!engine.deadlock_cache.contains_key("expired-project"));
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.deadlock_cycle_total, 1);
        assert_eq!(engine.conflict_edge_count, 2);
        let remaining = engine.detect_deadlocks();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, "active-project");
    }

    #[test]
    fn conflict_project_dead_agent_cleanup_preserves_namesake_cycles() {
        let project_key = "/tmp/agent-mail-dead-conflicts";
        let project_slug = mcp_agent_mail_core::compute_project_slug(project_key);
        // Exercise both exact project routing and the supported slug alias.
        for own_graph_key in [project_key, project_slug.as_str()] {
            let mut engine = AtcEngine::new_for_testing();
            engine.register_agent("ScopedConflictHolder", "claude-code", Some(project_key));
            engine
                .agents
                .get_mut("ScopedConflictHolder")
                .unwrap()
                .rhythm = AgentRhythm::new(60.0);
            for index in 0..10 {
                engine.observe_activity(
                    "ScopedConflictHolder",
                    Some(project_key),
                    index * 60_000_000,
                );
            }
            let entry = engine.agents.get_mut("ScopedConflictHolder").unwrap();
            for _ in 0..30 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.01),
                    (LivenessState::Flaky, 0.05),
                    (LivenessState::Dead, 0.95),
                ]);
            }
            let now = 9 * 60_000_000 + 600_000_000;
            // These absolute paths collide under slugification but represent
            // distinct projects. Neither namesake supplies the other's state.
            let other_project = "/tmp/Agent-Mail-Dead-Conflicts";
            assert_eq!(
                project_slug,
                mcp_agent_mail_core::compute_project_slug(other_project)
            );
            for project in [own_graph_key, other_project] {
                note_test_conflict_cycle(
                    &mut engine,
                    project,
                    "ScopedConflictHolder",
                    "BlockedNamesake",
                    now - 1,
                );
            }
            assert_eq!(engine.detect_deadlocks().len(), 2);
            assert_eq!(engine.deadlock_cycle_total, 2);
            assert_eq!(engine.conflict_edge_count, 4);
            let other_generation = engine.conflict_graphs[other_project].generation;

            let evaluation = engine.evaluate_liveness(now);
            assert!(evaluation.actions.iter().any(|(agent, action)| {
                agent == "ScopedConflictHolder" && *action == LivenessAction::ReleaseReservations
            }));
            assert!(!engine.conflict_graphs.contains_key(own_graph_key));
            assert!(!engine.deadlock_cache.contains_key(own_graph_key));
            assert_eq!(
                engine.conflict_graphs[other_project].generation,
                other_generation
            );
            assert!(engine.deadlock_cache.contains_key(other_project));
            assert!(engine.dirty_projects.is_empty());
            assert_eq!(engine.deadlock_cycle_total, 1);
            assert_eq!(engine.conflict_edge_count, 2);
            let remaining = engine.detect_deadlocks();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].0, other_project);
            assert!(
                remaining[0].1[0]
                    .iter()
                    .any(|name| name == "ScopedConflictHolder")
            );
        }
    }

    #[test]
    fn conflict_project_dead_agent_cleanup_requires_project_scope() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("UnscopedConflictHolder", "claude-code", None);
        engine
            .agents
            .get_mut("UnscopedConflictHolder")
            .unwrap()
            .rhythm = AgentRhythm::new(60.0);
        for index in 0..10 {
            engine.observe_activity("UnscopedConflictHolder", None, index * 60_000_000);
        }
        let entry = engine.agents.get_mut("UnscopedConflictHolder").unwrap();
        for _ in 0..30 {
            entry.core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }
        let now = 9 * 60_000_000 + 600_000_000;
        for project in ["first-project", "second-project"] {
            note_test_conflict_cycle(
                &mut engine,
                project,
                "UnscopedConflictHolder",
                "BlockedNamesake",
                now - 1,
            );
        }
        let before = engine.detect_deadlocks();
        assert_eq!(before.len(), 2);
        assert_eq!(engine.conflict_edge_count, 4);

        let evaluation = engine.evaluate_liveness(now);
        assert!(evaluation.actions.iter().any(|(agent, action)| {
            agent == "UnscopedConflictHolder" && *action == LivenessAction::ReleaseReservations
        }));
        assert_eq!(
            engine.agent_liveness("UnscopedConflictHolder"),
            Some(LivenessState::Dead)
        );
        assert_eq!(engine.conflict_graphs.len(), 2);
        assert_eq!(engine.deadlock_cache.len(), 2);
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.deadlock_cycle_total, 2);
        assert_eq!(engine.conflict_edge_count, 4);
        assert_eq!(engine.detect_deadlocks(), before);
    }

    #[test]
    fn conflict_project_dead_agent_cleanup_preserves_ambiguous_slug_cycles() {
        let projects = [
            "/tmp/agent-mail-ambiguous-conflicts",
            "/tmp/Agent-Mail-Ambiguous-Conflicts",
        ];
        let project_slug = mcp_agent_mail_core::compute_project_slug(projects[0]);
        assert_eq!(
            project_slug,
            mcp_agent_mail_core::compute_project_slug(projects[1])
        );
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent(
            "AmbiguousConflictHolder",
            "claude-code",
            Some(&project_slug),
        );
        engine
            .agents
            .get_mut("AmbiguousConflictHolder")
            .unwrap()
            .rhythm = AgentRhythm::new(60.0);
        for index in 0..10 {
            engine.observe_activity(
                "AmbiguousConflictHolder",
                Some(&project_slug),
                index * 60_000_000,
            );
        }
        let entry = engine.agents.get_mut("AmbiguousConflictHolder").unwrap();
        for _ in 0..30 {
            entry.core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }
        let now = 9 * 60_000_000 + 600_000_000;
        for project in projects {
            note_test_conflict_cycle(
                &mut engine,
                project,
                "AmbiguousConflictHolder",
                "BlockedNamesake",
                now - 1,
            );
        }
        let before = engine.detect_deadlocks();
        assert_eq!(before.len(), 2);
        assert_eq!(engine.conflict_edge_count, 4);
        let generations = projects.map(|project| engine.conflict_graphs[project].generation);

        let evaluation = engine.evaluate_liveness(now);
        assert!(evaluation.actions.iter().any(|(agent, action)| {
            agent == "AmbiguousConflictHolder" && *action == LivenessAction::ReleaseReservations
        }));
        assert_eq!(
            engine.agent_liveness("AmbiguousConflictHolder"),
            Some(LivenessState::Dead)
        );
        assert_eq!(engine.conflict_graphs.len(), 2);
        assert_eq!(
            projects.map(|project| engine.conflict_graphs[project].generation),
            generations
        );
        assert_eq!(engine.deadlock_cache.len(), 2);
        assert!(engine.dirty_projects.is_empty());
        assert_eq!(engine.deadlock_cycle_total, 2);
        assert_eq!(engine.conflict_edge_count, 4);
        assert_eq!(engine.detect_deadlocks(), before);
    }

    #[test]
    fn is_self_event_filters_correctly() {
        assert!(AtcEngine::is_self_event(ATC_AGENT_NAME, &[]));
        assert!(AtcEngine::is_self_event(
            "other",
            &[ATC_AGENT_NAME.to_string()]
        ));
        assert!(!AtcEngine::is_self_event("other", &["another".to_string()]));
    }

    #[test]
    fn ledger_records_liveness_decisions() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("BlueFox", "claude-code", None);

        // Establish rhythm then go silent
        for i in 0..10 {
            engine.observe_activity("BlueFox", None, i * 60_000_000);
        }
        let now = 9 * 60_000_000 + 300_000_000;
        let _actions = engine.evaluate_liveness(now);

        // Check that decisions were logged
        if !engine.ledger().is_empty() {
            let record = engine.ledger().recent(1).next().unwrap();
            assert_eq!(record.subsystem, AtcSubsystem::Liveness);
            assert_eq!(record.subject, "BlueFox");
        }
    }

    // ── Engine boundary condition tests (br-oco5x) ────────────────────

    #[test]
    fn dead_agent_resurrection_via_observe_activity() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Phoenix", "claude-code", None);

        // Manually set to Dead
        if let Some(entry) = engine.agents.get_mut("Phoenix") {
            entry.state = LivenessState::Dead;
            entry.suspect_since = 1_000_000;
            entry.sprt_log_lr = 5.0;
        }
        assert_eq!(
            engine.agent_liveness("Phoenix"),
            Some(LivenessState::Dead),
            "agent should be Dead before resurrection"
        );

        // observe_activity should resurrect from Dead → Alive
        engine.observe_activity("Phoenix", None, 2_000_000);

        assert_eq!(
            engine.agent_liveness("Phoenix"),
            Some(LivenessState::Alive),
            "agent should be Alive after observe_activity resurrection"
        );
        // SPRT and suspect fields should be cleared
        let entry = engine.agents.get("Phoenix").unwrap();
        assert_eq!(entry.suspect_since, 0, "suspect_since should be cleared");
        assert!(
            entry.sprt_log_lr.abs() < f64::EPSILON,
            "sprt_log_lr should be cleared, got {}",
            entry.sprt_log_lr
        );
    }

    #[test]
    fn stale_activity_is_a_complete_noop_for_liveness_state() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Phoenix", "claude-code", Some("/current"));
        engine.observe_activity("Phoenix", Some("/current"), 5_000_000);
        {
            let entry = engine.agents.get_mut("Phoenix").unwrap();
            entry.state = LivenessState::Dead;
            entry.suspect_since = 6_000_000;
            entry.probe_sent_at = 7_000_000;
            entry.sprt_log_lr = 5.0;
        }
        engine.schedule_entry_for_push("Phoenix", i64::MAX);
        engine.record_pending_liveness_feedback("Phoenix", LivenessAction::Suspect, 2.0, 8_000_000);
        let before = engine.agents["Phoenix"].clone();
        let heap = engine.liveness_schedule.clone().into_sorted_vec();

        for timestamp in [i64::MIN, -1, 0, 4_000_000, 5_000_000] {
            engine.observe_activity("Phoenix", Some("/stale"), timestamp);
        }

        let after = &engine.agents["Phoenix"];
        assert_eq!(after.state, before.state);
        assert_eq!(after.project_key, before.project_key);
        assert_eq!(
            after.rhythm.last_activity_ts,
            before.rhythm.last_activity_ts
        );
        assert_eq!(after.schedule_version, before.schedule_version);
        assert_eq!(engine.liveness_schedule.clone().into_sorted_vec(), heap);
        assert!(engine.pending_liveness_feedback.contains_key("Phoenix"));
        assert_eq!(engine.resolved_experience_count, 0);
    }

    #[test]
    fn activity_only_scores_feedback_from_the_issued_project() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        for (observed, expected_resolved) in [("/alpha", 1), ("/beta", 0)] {
            let mut engine = AtcEngine::new_for_testing();
            engine.register_agent("BlueFox", "codex-cli", Some("/alpha"));
            engine.observe_activity("BlueFox", Some("/alpha"), 1_000_000);
            engine.record_pending_liveness_feedback(
                "BlueFox",
                LivenessAction::Suspect,
                2.0,
                3_000_000,
            );
            engine.observe_activity("BlueFox", None, 4_000_000);
            assert!(engine.pending_liveness_feedback.contains_key("BlueFox"));
            engine.observe_activity("BlueFox", Some(observed), 5_000_000);
            assert_eq!(engine.resolved_experience_count, expected_resolved);
            assert_eq!(engine.censored_experience_count, 1 - expected_resolved);
            assert!(engine.pending_liveness_feedback.is_empty());
        }
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn changing_project_requires_new_liveness_evidence_before_a_release() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        let name = "BlueFox";
        for previous in [Some("/alpha"), None] {
            for via_registration in [true, false] {
                let mut engine = AtcEngine::new_for_testing();
                engine.register_agent(name, "codex-cli", previous);
                engine.observe_activity(name, previous, 1_000_000);
                engine.observe_activity(name, previous, 2_000_000);
                engine.record_pending_liveness_feedback(
                    name,
                    LivenessAction::Suspect,
                    2.0,
                    2_000_000,
                );
                let entry = engine.agents.get_mut(name).unwrap();
                entry.state = LivenessState::Flaky;
                entry.probe_sent_at = 2_000_000;
                entry.suspect_since = 2_000_000;
                entry.sprt_log_lr = 10.0;
                for _ in 0..30 {
                    entry.core.update_posterior(&[
                        (LivenessState::Alive, 0.01),
                        (LivenessState::Flaky, 0.05),
                        (LivenessState::Dead, 0.95),
                    ]);
                }
                assert_eq!(
                    engine
                        .incumbent_policy
                        .choose_action(entry.core.posterior(), false, false)
                        .0,
                    LivenessAction::ReleaseReservations
                );
                let old_schedule = entry.schedule_version;
                engine.mark_agents_dirty();

                if via_registration {
                    engine.register_agent(name, "claude-code", Some("/beta"));
                    engine.mark_agents_dirty();
                    assert_eq!(
                        engine.evaluate_liveness(1_000_000_000).actions,
                        Vec::<(String, LivenessAction)>::new()
                    );
                } else {
                    engine.observe_activity(name, Some("/beta"), 3_000_000);
                }
                let entry = &engine.agents[name];
                assert_eq!(entry.project_key.as_deref(), Some("/beta"));
                assert_eq!(entry.state, LivenessState::Alive);
                assert_eq!(entry.core.posterior(), engine.liveness_core.posterior());
                assert_eq!(entry.probe_sent_at, 0);
                assert_eq!(entry.suspect_since, 0);
                assert!(entry.sprt_log_lr.abs() < f64::EPSILON);
                assert_eq!(entry.rhythm.observation_count, 0);
                assert!(entry.rhythm.recent_intervals.is_empty());
                assert_eq!(
                    entry.rhythm.last_activity_ts,
                    if via_registration { 0 } else { 3_000_000 }
                );
                assert!(entry.schedule_version > old_schedule);
                assert!(engine.pending_liveness_feedback.is_empty());
                assert_eq!(engine.censored_experience_count, 1);
                let expected_program = if via_registration {
                    "claude-code"
                } else if previous.is_some() {
                    "unknown-tool"
                } else {
                    "codex-cli"
                };
                assert_eq!(entry.program, expected_program);

                // Delayed events cannot reattach the old project or re-create
                // its issued activity coordinate after a round trip.
                engine.observe_activity(name, previous, 2_000_000);
                assert_eq!(engine.agents[name].project_key.as_deref(), Some("/beta"));
                engine.register_agent(name, "codex-cli", Some("/alpha"));
                engine.observe_activity(name, Some("/alpha"), 2_000_000);
                assert_eq!(engine.agents[name].rhythm.last_activity_ts, 0);
                engine.observe_activity(name, Some("/alpha"), 4_000_000);
                assert_eq!(engine.agents[name].rhythm.last_activity_ts, 4_000_000);
            }
        }
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn pre_intervention_activity_does_not_consume_future_feedback() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("FeedbackAgent", "codex-cli", None);
        engine.observe_activity("FeedbackAgent", None, 1_000_000);
        engine.record_pending_liveness_feedback(
            "FeedbackAgent",
            LivenessAction::Suspect,
            2.0,
            4_000_000,
        );

        engine.observe_activity("FeedbackAgent", None, 3_000_000);
        engine.observe_activity("FeedbackAgent", None, 4_000_000);
        assert!(
            engine
                .pending_liveness_feedback
                .contains_key("FeedbackAgent")
        );
        assert_eq!(engine.resolved_experience_count, 0);

        engine.observe_activity("FeedbackAgent", None, 4_000_001);
        assert!(
            !engine
                .pending_liveness_feedback
                .contains_key("FeedbackAgent")
        );
        assert_eq!(engine.resolved_experience_count, 1);
    }

    fn isolated_liveness_feedback_test() -> bool {
        // Calibration also updates process-global conformal, threshold, and
        // loss-tuner state. Other local engine tests can feed those globals,
        // so verify their invariance in a real, otherwise empty test process.
        const CHILD: &str = "AM_TEST_LIVENESS_FEEDBACK_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("named libtest thread");
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = tempfile::NamedTempFile::new().unwrap();
        let log = output.reopen().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name} exceeded its watchdog");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let log = std::fs::read_to_string(output.path()).unwrap();
        assert!(
            status.success() && log.contains("1 passed; 0 failed"),
            "{name}: {log}"
        );
        true
    }

    #[test]
    fn liveness_feedback_expiration_is_censored_not_ground_truth() {
        if isolated_liveness_feedback_test() {
            return;
        }
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
        let mut engine = AtcEngine::new(AtcConfig {
            enabled: true,
            safe_mode_recovery_count: 1,
            ..AtcConfig::default()
        });
        let issued_at = 10_000_000;
        let expires_at = issued_at + engine.liveness_feedback_window_micros();
        for (name, state, action) in [
            (
                "PredictedDead",
                LivenessState::Dead,
                LivenessAction::ReleaseReservations,
            ),
            (
                "PredictedFlaky",
                LivenessState::Flaky,
                LivenessAction::Suspect,
            ),
            (
                "PredictedAlive",
                LivenessState::Alive,
                LivenessAction::Suspect,
            ),
        ] {
            engine.register_agent(name, "codex-cli", None);
            engine.ensure_adaptive_threshold(name);
            engine.agents.get_mut(name).unwrap().state = state;
            engine.record_pending_liveness_feedback(name, action, 7.0, issued_at);
        }
        engine.set_safe_mode(true, issued_at);
        let policy_revision = engine.policy_revision;
        let loss_matrix = engine.liveness_core.loss_matrix.clone();

        engine.expire_stale_liveness_feedback(expires_at - 1);
        assert_eq!(engine.pending_liveness_feedback.len(), 3);
        assert_eq!(engine.censored_experience_count, 0);
        engine.expire_stale_liveness_feedback(expires_at);
        engine.expire_stale_liveness_feedback(i64::MAX);

        assert!(engine.pending_liveness_feedback.is_empty());
        assert_eq!(engine.censored_experience_count, 3);
        assert_eq!(engine.resolved_experience_count, 0);
        assert!(
            engine.is_safe_mode(),
            "silence cannot satisfy safe-mode recovery"
        );
        assert_eq!(engine.calibration.consecutive_correct(), 0);
        assert_eq!(
            engine.eprocess.global.sum_centered.to_bits(),
            0.0_f64.to_bits()
        );
        assert!(engine.eprocess.per_agent.is_empty());
        assert_eq!(engine.cusum.s_pos.to_bits(), 0.0_f64.to_bits());
        assert_eq!(engine.cusum.s_neg.to_bits(), 0.0_f64.to_bits());
        assert_eq!(engine.regret.outcome_count(), 0);
        assert!(engine.agent_intervention_counts.is_empty());
        assert_eq!(engine.policy_revision, policy_revision);
        assert_eq!(engine.liveness_core.loss_matrix, loss_matrix);
        let tuner = ATC_LIVENESS_TUNER.get().unwrap().lock().unwrap();
        assert_eq!(tuner.decisions_since_update, 0);
        assert!(tuner.regret_accum.is_empty());
        drop(tuner);
        let conformal = ATC_CONFORMAL.get().unwrap().lock().unwrap();
        assert!(conformal.sets[&AtcSubsystem::Liveness].scores.is_empty());
        drop(conformal);
        let thresholds = ATC_THRESHOLDS.get().unwrap().lock().unwrap();
        assert!(thresholds.values().all(|threshold| {
            threshold.alpha.to_bits() == 2.0_f64.to_bits()
                && threshold.beta_param.to_bits() == 2.0_f64.to_bits()
        }));
        drop(thresholds);
        assert!(ATC_SURVIVAL.get().unwrap().lock().unwrap().is_empty());
    }

    #[test]
    fn liveness_feedback_uses_observation_time_at_expiration_boundary() {
        if isolated_liveness_feedback_test() {
            return;
        }
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
        let mut engine = AtcEngine::new_for_testing();
        let issued_at = 10_000_000;
        let expires_at = issued_at + engine.liveness_feedback_window_micros();
        for (name, offset) in [("Observed", -1), ("AtDeadline", 0), ("AfterDeadline", 1)] {
            engine.register_agent(name, "codex-cli", None);
            engine.ensure_adaptive_threshold(name);
            engine.agents.get_mut(name).unwrap().state = LivenessState::Dead;
            engine.record_pending_liveness_feedback(
                name,
                LivenessAction::ReleaseReservations,
                1.0,
                issued_at,
            );
            engine.observe_activity(name, None, expires_at + offset);
            assert_eq!(engine.agent_liveness(name), Some(LivenessState::Alive));
        }
        assert!(engine.pending_liveness_feedback.is_empty());
        assert_eq!(engine.resolved_experience_count, 1);
        assert_eq!(engine.censored_experience_count, 2);
        assert!(engine.eprocess.per_agent.contains_key("Observed"));
        assert!(!engine.eprocess.per_agent.contains_key("AtDeadline"));
        assert!(!engine.eprocess.per_agent.contains_key("AfterDeadline"));
        let thresholds = ATC_THRESHOLDS.get().unwrap().lock().unwrap();
        assert!(thresholds["Observed"].precision_estimate() < 0.5);
        assert_eq!(
            thresholds["AtDeadline"].beta_param.to_bits(),
            2.0_f64.to_bits()
        );
        assert_eq!(
            thresholds["AfterDeadline"].beta_param.to_bits(),
            2.0_f64.to_bits()
        );
        drop(thresholds);
        let tuner = ATC_LIVENESS_TUNER.get().unwrap().lock().unwrap();
        assert_eq!(tuner.decisions_since_update, 1);
        assert_eq!(
            tuner.regret_accum[&(LivenessAction::ReleaseReservations, LivenessState::Alive)].1,
            1
        );
    }

    #[test]
    fn liveness_feedback_scores_observed_alive_against_issued_policy() {
        if isolated_liveness_feedback_test() {
            return;
        }
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
        let mut engine = AtcEngine::new(AtcConfig {
            enabled: true,
            safe_mode_recovery_count: 1,
            ..AtcConfig::default()
        });
        engine.set_safe_mode(true, 1);
        for (name, alive_loss) in [("DefaultPolicy", 8.0), ("TunedPolicy", 23.0)] {
            engine.liveness_core.set_loss_entry(
                LivenessAction::Suspect,
                LivenessState::Alive,
                alive_loss,
            );
            engine.liveness_core.set_loss_entry(
                LivenessAction::DeclareAlive,
                LivenessState::Alive,
                0.0,
            );
            engine.register_agent(name, "codex-cli", None);
            engine.ensure_adaptive_threshold(name);
            engine.record_pending_liveness_feedback(name, LivenessAction::Suspect, 2.0, 1);
            // Both the incurred cost and best action change while the outcome
            // is pending. Neither may rewrite the issued decision's score.
            engine.liveness_core.set_loss_entry(
                LivenessAction::Suspect,
                LivenessState::Alive,
                99.0,
            );
            engine.liveness_core.set_loss_entry(
                LivenessAction::DeclareAlive,
                LivenessState::Alive,
                1000.0,
            );
            assert_eq!(
                engine
                    .liveness_core
                    .best_action_for_state(LivenessState::Alive),
                LivenessAction::Suspect
            );
            engine.observe_activity(name, None, 2);
        }

        assert_eq!(engine.resolved_experience_count, 2);
        assert_eq!(engine.censored_experience_count, 0);
        assert!(
            engine.is_safe_mode(),
            "a false suspicion cannot recover calibration"
        );
        assert_eq!(engine.calibration.consecutive_correct(), 0);
        let thresholds = ATC_THRESHOLDS.get().unwrap().lock().unwrap();
        assert!(thresholds.values().all(|threshold| {
            threshold.alpha.to_bits() == 2.0_f64.to_bits()
                && threshold.beta_param.to_bits() == 3.0_f64.to_bits()
        }));
        drop(thresholds);
        let conformal = ATC_CONFORMAL.get().unwrap().lock().unwrap();
        let scores = &conformal.sets[&AtcSubsystem::Liveness].scores;
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0].to_bits(), 6.0_f64.to_bits());
        assert_eq!(scores[1].to_bits(), 21.0_f64.to_bits());
        drop(conformal);
        let tuner = ATC_LIVENESS_TUNER.get().unwrap().lock().unwrap();
        let (regret, count) = tuner.regret_accum[&(LivenessAction::Suspect, LivenessState::Alive)];
        assert_eq!(count, 2);
        assert_eq!(regret.to_bits(), 27.0_f64.to_bits());
    }

    #[test]
    fn liveness_feedback_tick_publishes_censorship_and_supersession() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Silent", "codex-cli", None);
        engine.agents.get_mut("Silent").unwrap().state = LivenessState::Dead;
        engine.record_pending_liveness_feedback("Silent", LivenessAction::Suspect, 2.0, 1);
        engine.record_pending_liveness_feedback(
            "Silent",
            LivenessAction::ReleaseReservations,
            1.0,
            2,
        );
        assert_eq!(engine.censored_experience_count, 1);
        let report = engine.run_tick(2 + engine.liveness_feedback_window_micros());
        assert_eq!(report.summary.experiences_open, 0);
        assert_eq!(report.summary.experiences_resolved, 0);
        assert_eq!(report.summary.experiences_censored, 2);
        assert_eq!(
            engine.eprocess.global.sum_centered.to_bits(),
            0.0_f64.to_bits()
        );
    }

    #[test]
    fn evaluate_liveness_skips_dead_agents() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Zombie", "claude-code", None);

        // Establish rhythm then set to Dead
        for i in 0..10 {
            engine.observe_activity("Zombie", None, i * 60_000_000);
        }
        if let Some(entry) = engine.agents.get_mut("Zombie") {
            entry.state = LivenessState::Dead;
        }

        // Long silence — but Dead agents should be skipped
        let now = 9 * 60_000_000 + 600_000_000; // 10 min silence
        let evaluation = engine.evaluate_liveness(now);

        // No actions should be generated for Dead agents
        let zombie_actions: Vec<_> = evaluation
            .actions
            .iter()
            .filter(|(name, _)| name == "Zombie")
            .collect();
        assert!(
            zombie_actions.is_empty(),
            "evaluate_liveness should skip Dead agents, got {zombie_actions:?}"
        );
    }

    #[test]
    fn observe_activity_for_unregistered_agent() {
        let mut engine = AtcEngine::new_for_testing();
        let agents_before = engine.tracked_agents().len();

        // Call observe_activity for an agent that was never registered
        engine.observe_activity("GhostAgent", None, 1_000_000);

        // Should not panic, should not create a new entry
        assert_eq!(
            engine.tracked_agents().len(),
            agents_before,
            "unregistered agent should not be auto-created"
        );
        assert_eq!(
            engine.agent_liveness("GhostAgent"),
            None,
            "unregistered agent should return None"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Session Synthesizer (Track 7)
// ──────────────────────────────────────────────────────────────────────

// These are observation budgets, not limits on mailbox identities or threads.
// Never retain arbitrary lifetime traffic in the daemon's in-memory summaries.
const MAX_SESSION_AGENTS: usize = 1024;
const MAX_SESSION_THREADS: usize = 4096;
const MAX_OBSERVATION_KEY_BYTES: usize = 512;

/// One recency entry per retained key, including under repeated observations.
/// Unlike an append-only access queue, hot keys cannot grow this index forever.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ObservationRecency {
    order: BTreeMap<u64, String>,
    by_key: HashMap<String, u64>,
    sequence: u64,
}

impl ObservationRecency {
    fn touch(&mut self, key: &str, capacity: usize) -> Option<String> {
        let retained_key = self
            .by_key
            .get(key)
            .and_then(|previous| self.order.remove(previous));
        if self.sequence == u64::MAX {
            // Keep relative order even after sequence exhaustion. The index is
            // bounded, so rebasing never reintroduces lifetime-sized work.
            self.sequence = 0;
            for (_, retained) in std::mem::take(&mut self.order) {
                self.sequence += 1;
                if let Some(sequence) = self.by_key.get_mut(&retained) {
                    *sequence = self.sequence;
                }
                self.order.insert(self.sequence, retained);
            }
        }
        self.sequence += 1;
        if let Some(sequence) = self.by_key.get_mut(key) {
            *sequence = self.sequence;
        } else {
            self.by_key.insert(key.to_owned(), self.sequence);
        }
        self.order.insert(
            self.sequence,
            retained_key.unwrap_or_else(|| key.to_owned()),
        );
        if self.by_key.len() > capacity
            && let Some((_, evicted)) = self.order.pop_first()
        {
            self.by_key.remove(&evicted);
            Some(evicted)
        } else {
            None
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(sequence) = self.by_key.remove(key) {
            self.order.remove(&sequence);
        }
    }
}

/// Lifetime event totals with bounded, recently observed entity detail.
///
/// Counters and timestamps never regress. Agent/thread sets and their counters
/// describe at most the most recently observed 1,024 agents and 4,096 threads;
/// an evicted entity starts fresh if observed again. The durable mailbox keeps
/// the complete history. Eviction is visible in the rendered summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSummary {
    // ── Monotone Counters (increment only) ──
    pub messages_sent: u64,
    pub messages_received: u64,
    pub build_slots_acquired: u64,
    pub build_slots_renewed: u64,
    pub build_slots_released: u64,
    pub reservations_granted: u64,
    pub reservations_released: u64,
    pub reservations_renewed: u64,
    pub reservations_force_released: u64,
    pub conflicts_detected: u64,
    pub conflicts_resolved: u64,
    pub atc_interventions: u64,

    // ── Bounded recent entity detail ──
    pub active_agents: HashSet<String>,
    pub active_threads: HashSet<String>,
    pub evicted_agent_details: u64,
    pub evicted_thread_details: u64,
    pub skipped_detail_observations: u64,
    agent_recency: ObservationRecency,
    thread_recency: ObservationRecency,

    // ── Timestamps (max only) ──
    /// First event ever absorbed (set once, never changes).
    pub first_event_ts: i64,
    /// Most recent event timestamp.
    pub last_event_ts: i64,

    // ── Per-entity counters ──
    pub agent_message_counts: HashMap<String, u64>,
    pub thread_message_counts: HashMap<String, u64>,

    // ── Incremental rendering ──
    input_generation: u64,
    rendered_generation: u64,
    cached_output: Option<String>,
}

/// Recognized event types for session synthesis.
#[derive(Debug, Clone)]
pub enum SynthesisEvent {
    MessageSent {
        from: String,
        to: Vec<String>,
        thread_id: Option<String>,
        timestamp_micros: i64,
    },
    MessageReceived {
        agent: String,
        timestamp_micros: i64,
    },
    BuildSlotAcquired {
        agent: String,
        timestamp_micros: i64,
    },
    BuildSlotRenewed {
        agent: String,
        timestamp_micros: i64,
    },
    BuildSlotReleased {
        agent: String,
        timestamp_micros: i64,
    },
    ReservationGranted {
        agent: String,
        timestamp_micros: i64,
    },
    ReservationReleased {
        agent: String,
        timestamp_micros: i64,
    },
    ReservationRenewed {
        agent: String,
        timestamp_micros: i64,
    },
    ReservationForceReleased {
        agent: String,
        timestamp_micros: i64,
    },
    ConflictDetected {
        timestamp_micros: i64,
    },
    ConflictResolved {
        timestamp_micros: i64,
    },
    AtcIntervention {
        timestamp_micros: i64,
    },
}

impl SynthesisEvent {
    /// Get the timestamp of this event.
    #[must_use]
    pub const fn timestamp_micros(&self) -> i64 {
        match self {
            Self::MessageSent {
                timestamp_micros, ..
            }
            | Self::MessageReceived {
                timestamp_micros, ..
            }
            | Self::BuildSlotAcquired {
                timestamp_micros, ..
            }
            | Self::BuildSlotRenewed {
                timestamp_micros, ..
            }
            | Self::BuildSlotReleased {
                timestamp_micros, ..
            }
            | Self::ReservationGranted {
                timestamp_micros, ..
            }
            | Self::ReservationReleased {
                timestamp_micros, ..
            }
            | Self::ReservationRenewed {
                timestamp_micros, ..
            }
            | Self::ReservationForceReleased {
                timestamp_micros, ..
            }
            | Self::ConflictDetected { timestamp_micros }
            | Self::ConflictResolved { timestamp_micros }
            | Self::AtcIntervention { timestamp_micros } => *timestamp_micros,
        }
    }
}

impl SessionSummary {
    fn observe_agent(&mut self, agent: &str) -> bool {
        if agent.len() > MAX_OBSERVATION_KEY_BYTES {
            self.skipped_detail_observations = self.skipped_detail_observations.saturating_add(1);
            return false;
        }
        if let Some(evicted) = self.agent_recency.touch(agent, MAX_SESSION_AGENTS) {
            self.active_agents.remove(&evicted);
            self.agent_message_counts.remove(&evicted);
            self.evicted_agent_details = self.evicted_agent_details.saturating_add(1);
        }
        self.active_agents.insert(agent.to_owned());
        true
    }

    fn observe_thread(&mut self, thread: &str) -> bool {
        if thread.len() > MAX_OBSERVATION_KEY_BYTES {
            self.skipped_detail_observations = self.skipped_detail_observations.saturating_add(1);
            return false;
        }
        if let Some(evicted) = self.thread_recency.touch(thread, MAX_SESSION_THREADS) {
            self.active_threads.remove(&evicted);
            self.thread_message_counts.remove(&evicted);
            self.evicted_thread_details = self.evicted_thread_details.saturating_add(1);
        }
        self.active_threads.insert(thread.to_owned());
        true
    }

    /// Absorb an event in O(log budget) per observed agent/thread.
    pub fn absorb(&mut self, event: &SynthesisEvent) {
        let ts = event.timestamp_micros();
        self.last_event_ts = self.last_event_ts.max(ts);
        if self.first_event_ts == 0 {
            self.first_event_ts = ts;
        }
        self.input_generation += 1;

        match event {
            SynthesisEvent::MessageSent {
                from,
                to,
                thread_id,
                ..
            } => {
                self.messages_sent += 1;
                for recipient in to {
                    self.observe_agent(recipient);
                }
                // Observe the sender last so even an oversized recipient list
                // cannot leave a counter whose identity was just evicted.
                if self.observe_agent(from) {
                    *self.agent_message_counts.entry(from.clone()).or_insert(0) += 1;
                }
                if let Some(tid) = thread_id
                    && self.observe_thread(tid)
                {
                    *self.thread_message_counts.entry(tid.clone()).or_insert(0) += 1;
                }
            }
            SynthesisEvent::MessageReceived { agent, .. } => {
                self.messages_received += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::BuildSlotAcquired { agent, .. } => {
                self.build_slots_acquired += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::BuildSlotRenewed { agent, .. } => {
                self.build_slots_renewed += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::BuildSlotReleased { agent, .. } => {
                self.build_slots_released += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::ReservationGranted { agent, .. } => {
                self.reservations_granted += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::ReservationReleased { agent, .. } => {
                self.reservations_released += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::ReservationRenewed { agent, .. } => {
                self.reservations_renewed += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::ReservationForceReleased { agent, .. } => {
                self.reservations_force_released += 1;
                self.observe_agent(agent);
            }
            SynthesisEvent::ConflictDetected { .. } => {
                self.conflicts_detected += 1;
            }
            SynthesisEvent::ConflictResolved { .. } => {
                self.conflicts_resolved += 1;
            }
            SynthesisEvent::AtcIntervention { .. } => {
                self.atc_interventions += 1;
            }
        }
    }

    /// Format a human-readable summary.  Uses incremental rendering —
    /// only regenerates the string when inputs have changed.
    pub fn formatted(&mut self) -> &str {
        if self.rendered_generation < self.input_generation {
            self.cached_output = Some(self.render());
            self.rendered_generation = self.input_generation;
        }
        self.cached_output.as_deref().unwrap_or("(no data)")
    }

    /// Force a fresh render (bypasses cache).
    #[must_use]
    pub fn render(&self) -> String {
        let mut lines = Vec::new();

        lines.push(format!(
            "Messages: {} sent, {} received; {} retained threads",
            self.messages_sent,
            self.messages_received,
            self.active_threads.len(),
        ));

        // Top agents by message count
        let mut agent_counts: Vec<(&str, u64)> = self
            .agent_message_counts
            .iter()
            .map(|(a, c)| (a.as_str(), *c))
            .collect();
        agent_counts.sort_by_key(|entry| (Reverse(entry.1), entry.0));
        if !agent_counts.is_empty() {
            let top: Vec<String> = agent_counts
                .iter()
                .take(5)
                .map(|(a, c)| format!("{a}: {c}"))
                .collect();
            lines.push(format!("Top agents: {}", top.join(", ")));
        }

        // Top threads by message count
        let mut thread_counts: Vec<(&str, u64)> = self
            .thread_message_counts
            .iter()
            .map(|(t, c)| (t.as_str(), *c))
            .collect();
        thread_counts.sort_by_key(|entry| (Reverse(entry.1), entry.0));
        if !thread_counts.is_empty() {
            let top: Vec<String> = thread_counts
                .iter()
                .take(5)
                .map(|(t, c)| format!("{t}: {c}"))
                .collect();
            lines.push(format!("Hot threads: {}", top.join(", ")));
        }

        if self.build_slots_acquired > 0
            || self.build_slots_renewed > 0
            || self.build_slots_released > 0
        {
            lines.push(format!(
                "Build slots: {} acquired, {} renewed, {} released",
                self.build_slots_acquired, self.build_slots_renewed, self.build_slots_released,
            ));
        }

        if self.reservations_granted > 0
            || self.reservations_released > 0
            || self.reservations_renewed > 0
            || self.reservations_force_released > 0
        {
            lines.push(format!(
                "Reservations: {} granted, {} released, {} renewed, {} force-released",
                self.reservations_granted,
                self.reservations_released,
                self.reservations_renewed,
                self.reservations_force_released,
            ));
        }

        if self.conflicts_detected > 0 {
            lines.push(format!(
                "Conflicts: {} detected, {} resolved",
                self.conflicts_detected, self.conflicts_resolved,
            ));
        }

        if self.atc_interventions > 0 {
            lines.push(format!("ATC interventions: {}", self.atc_interventions));
        }

        lines.push(format!(
            "Recent agents retained: {}",
            self.active_agents.len()
        ));
        if self.evicted_agent_details > 0
            || self.evicted_thread_details > 0
            || self.skipped_detail_observations > 0
        {
            lines.push(format!(
                "Detail window: {} agent evictions, {} thread evictions, {} oversized observations skipped; lifetime event totals preserved",
                self.evicted_agent_details,
                self.evicted_thread_details,
                self.skipped_detail_observations,
            ));
        }

        lines.join("\n")
    }

    /// Check counters and pre-eviction entity detail for monotonicity.
    /// Tests that cross a detail budget separately assert lifetime totals and
    /// recent-window semantics; detail sets cannot remain monotone after eviction.
    #[cfg(test)]
    fn is_monotone_vs(&self, previous: &Self) -> bool {
        self.messages_sent >= previous.messages_sent
            && self.messages_received >= previous.messages_received
            && self.build_slots_acquired >= previous.build_slots_acquired
            && self.build_slots_renewed >= previous.build_slots_renewed
            && self.build_slots_released >= previous.build_slots_released
            && self.reservations_granted >= previous.reservations_granted
            && self.reservations_released >= previous.reservations_released
            && self.reservations_renewed >= previous.reservations_renewed
            && self.reservations_force_released >= previous.reservations_force_released
            && self.conflicts_detected >= previous.conflicts_detected
            && self.conflicts_resolved >= previous.conflicts_resolved
            && self.atc_interventions >= previous.atc_interventions
            && self.last_event_ts >= previous.last_event_ts
            && previous.active_agents.is_subset(&self.active_agents)
            && previous.active_threads.is_subset(&self.active_threads)
            // Per-entity counters must also be monotone
            && previous.agent_message_counts.iter().all(|(agent, &prev_count)| {
                self.agent_message_counts.get(agent).copied().unwrap_or(0) >= prev_count
            })
            && previous.thread_message_counts.iter().all(|(thread, &prev_count)| {
                self.thread_message_counts.get(thread).copied().unwrap_or(0) >= prev_count
            })
    }
}

// ──────────────────────────────────────────────────────────────────────
// Track 7 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod synthesis_tests {
    use super::*;

    fn msg_sent(from: &str, to: &[&str], thread: Option<&str>, ts: i64) -> SynthesisEvent {
        SynthesisEvent::MessageSent {
            from: from.to_string(),
            to: to.iter().map(ToString::to_string).collect(),
            thread_id: thread.map(str::to_string),
            timestamp_micros: ts,
        }
    }

    #[test]
    fn empty_summary() {
        let summary = SessionSummary::default();
        assert_eq!(summary.messages_sent, 0);
        assert_eq!(summary.first_event_ts, 0);
        assert!(summary.active_agents.is_empty());
    }

    #[test]
    fn absorb_message_sent() {
        let mut summary = SessionSummary::default();
        summary.absorb(&msg_sent("BlueFox", &["RedHawk"], Some("t1"), 1_000_000));

        assert_eq!(summary.messages_sent, 1);
        assert!(summary.active_agents.contains("BlueFox"));
        assert!(summary.active_agents.contains("RedHawk"));
        assert!(summary.active_threads.contains("t1"));
        assert_eq!(summary.agent_message_counts.get("BlueFox"), Some(&1));
        assert_eq!(summary.thread_message_counts.get("t1"), Some(&1));
        assert_eq!(summary.first_event_ts, 1_000_000);
        assert_eq!(summary.last_event_ts, 1_000_000);
    }

    #[test]
    fn absorb_multiple_events() {
        let mut summary = SessionSummary::default();
        summary.absorb(&msg_sent("A", &["B"], Some("t1"), 1_000_000));
        summary.absorb(&msg_sent("B", &["A"], Some("t1"), 2_000_000));
        summary.absorb(&msg_sent("C", &["A", "B"], Some("t2"), 3_000_000));

        assert_eq!(summary.messages_sent, 3);
        assert_eq!(summary.active_agents.len(), 3);
        assert_eq!(summary.active_threads.len(), 2);
        assert_eq!(summary.first_event_ts, 1_000_000);
        assert_eq!(summary.last_event_ts, 3_000_000);
    }

    #[test]
    fn observation_churn_preserves_lifetime_totals_and_recent_detail() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("LiveAgent", "codex-cli", Some("/project"));
        engine.observe_activity("LiveAgent", Some("/project"), 1);
        let events = MAX_SESSION_THREADS + MAX_SESSION_AGENTS;
        for index in 0..events {
            let agent = format!("Agent{index}");
            let thread = format!("thread-{index}");
            let timestamp = i64::try_from(index).unwrap() + 1;
            engine.note_message_sent(&agent, &["Anchor".to_owned()], Some(&thread), timestamp);
            engine.note_message_sent("Anchor", &[], Some("hot-thread"), timestamp);
        }

        let summary = &mut engine.session_summary;
        assert_eq!(summary.messages_sent, u64::try_from(events * 2).unwrap());
        assert_eq!(summary.first_event_ts, 1);
        assert_eq!(summary.last_event_ts, i64::try_from(events).unwrap());
        assert_eq!(summary.active_agents.len(), MAX_SESSION_AGENTS);
        assert_eq!(summary.active_threads.len(), MAX_SESSION_THREADS);
        assert_eq!(
            summary.agent_message_counts.get("Anchor"),
            Some(&u64::try_from(events).unwrap())
        );
        assert_eq!(
            summary.thread_message_counts.get("hot-thread"),
            Some(&u64::try_from(events).unwrap())
        );
        assert!(!summary.active_agents.contains("Agent0"));
        assert!(!summary.agent_message_counts.contains_key("Agent0"));
        assert!(!summary.active_threads.contains("thread-0"));
        assert!(!summary.thread_message_counts.contains_key("thread-0"));
        assert!(
            summary
                .active_agents
                .contains(&format!("Agent{}", events - 1))
        );
        assert!(summary.evicted_agent_details > 0);
        assert!(summary.evicted_thread_details > 0);
        assert!(
            summary
                .formatted()
                .contains("lifetime event totals preserved")
        );
        assert_eq!(
            summary.agent_recency.by_key.len(),
            summary.active_agents.len()
        );
        assert_eq!(
            summary.agent_recency.order.len(),
            summary.active_agents.len()
        );
        assert_eq!(
            summary.thread_recency.by_key.len(),
            summary.active_threads.len()
        );
        assert_eq!(
            summary.thread_recency.order.len(),
            summary.active_threads.len()
        );
        assert!(
            summary
                .agent_message_counts
                .keys()
                .all(|name| summary.active_agents.contains(name))
        );
        assert!(
            summary
                .thread_message_counts
                .keys()
                .all(|name| summary.active_threads.contains(name))
        );

        // Observational eviction must never evict liveness/authorization state.
        assert_eq!(
            engine.agent_liveness("LiveAgent"),
            Some(LivenessState::Alive)
        );
        assert!(engine.thread_participation.participation_count() <= MAX_PARTICIPATION_EDGES);
        assert!(engine.thread_participation.evicted_participations() > 0);
    }

    #[test]
    fn detail_eviction_restarts_entity_counts_without_resetting_totals() {
        let mut summary = SessionSummary::default();
        summary.absorb(&msg_sent("Returning", &[], None, 1));
        for index in 0..MAX_SESSION_AGENTS {
            summary.absorb(&msg_sent(&format!("Agent{index}"), &[], None, 2));
        }
        assert!(!summary.agent_message_counts.contains_key("Returning"));
        summary.absorb(&msg_sent("Returning", &[], None, 3));
        assert_eq!(summary.agent_message_counts.get("Returning"), Some(&1));
        assert_eq!(
            summary.messages_sent,
            u64::try_from(MAX_SESSION_AGENTS + 2).unwrap()
        );
        assert_eq!(summary.active_agents.len(), MAX_SESSION_AGENTS);
    }

    #[test]
    fn oversized_detail_is_omitted_without_aliasing_or_losing_events() {
        let mut summary = SessionSummary::default();
        let oversized = "x".repeat(MAX_OBSERVATION_KEY_BYTES + 1);
        summary.absorb(&msg_sent(&oversized, &["Recipient"], Some(&oversized), 1));
        assert_eq!(summary.messages_sent, 1);
        assert_eq!(
            summary.active_agents,
            HashSet::from(["Recipient".to_owned()])
        );
        assert!(summary.agent_message_counts.is_empty());
        assert!(summary.active_threads.is_empty());
        assert_eq!(summary.skipped_detail_observations, 2);
        assert!(
            summary
                .render()
                .contains("2 oversized observations skipped")
        );
    }

    #[test]
    fn absorb_reservation_events() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::ReservationGranted {
            agent: "A".to_string(),
            timestamp_micros: 1,
        });
        summary.absorb(&SynthesisEvent::ReservationReleased {
            agent: "A".to_string(),
            timestamp_micros: 2,
        });

        assert_eq!(summary.reservations_granted, 1);
        assert_eq!(summary.reservations_released, 1);
    }

    #[test]
    fn absorb_build_slot_events() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::BuildSlotAcquired {
            agent: "A".to_string(),
            timestamp_micros: 1,
        });
        summary.absorb(&SynthesisEvent::BuildSlotRenewed {
            agent: "A".to_string(),
            timestamp_micros: 2,
        });
        summary.absorb(&SynthesisEvent::BuildSlotReleased {
            agent: "A".to_string(),
            timestamp_micros: 3,
        });

        assert_eq!(summary.build_slots_acquired, 1);
        assert_eq!(summary.build_slots_renewed, 1);
        assert_eq!(summary.build_slots_released, 1);
        assert!(summary.active_agents.contains("A"));
    }

    #[test]
    fn absorb_reservation_renewed_and_force_released_events() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::ReservationRenewed {
            agent: "A".to_string(),
            timestamp_micros: 1,
        });
        summary.absorb(&SynthesisEvent::ReservationForceReleased {
            agent: "B".to_string(),
            timestamp_micros: 2,
        });
        summary.absorb(&SynthesisEvent::ReservationRenewed {
            agent: "A".to_string(),
            timestamp_micros: 3,
        });

        assert_eq!(summary.reservations_renewed, 2);
        assert_eq!(summary.reservations_force_released, 1);
        assert!(summary.active_agents.contains("A"));
        assert!(summary.active_agents.contains("B"));
    }

    #[test]
    fn absorb_conflict_events() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::ConflictDetected {
            timestamp_micros: 1,
        });
        summary.absorb(&SynthesisEvent::ConflictResolved {
            timestamp_micros: 2,
        });

        assert_eq!(summary.conflicts_detected, 1);
        assert_eq!(summary.conflicts_resolved, 1);
    }

    #[test]
    fn reservation_event_log_tracks_grant_then_release() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_granted(
            "BlueLake",
            &["src/**".to_string()],
            true,
            "proj-alpha",
            1_000_000,
        );
        engine.note_reservation_released(
            "BlueLake",
            &["src/**".to_string()],
            "proj-alpha",
            2_000_000,
        );
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 1_000_000);
        assert_eq!(outcome, Some(ReservationEventKind::Released));
    }

    #[test]
    fn reservation_event_log_tracks_conflict() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_granted(
            "BlueLake",
            &["src/**".to_string()],
            true,
            "proj-alpha",
            1_000_000,
        );
        engine.note_reservation_conflicts(
            "RedHawk",
            "proj-alpha",
            &[(
                "BlueLake".to_string(),
                "src/**".to_string(),
                "src/**".to_string(),
            )],
            2_000_000,
        );
        let outcome = engine.reservation_outcome_for_agent("RedHawk", "proj-alpha", 1_000_000);
        assert_eq!(outcome, Some(ReservationEventKind::Conflicted));
    }

    #[test]
    fn reservation_event_log_returns_none_when_only_grants() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_granted(
            "BlueLake",
            &["src/**".to_string()],
            true,
            "proj-alpha",
            1_000_000,
        );
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 1_000_000);
        assert_eq!(outcome, None);
    }

    #[test]
    fn reservation_event_log_force_release_distinct_from_release() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_force_released(
            "BlueLake",
            &["src/**".to_string()],
            "proj-alpha",
            2_000_000,
        );
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 1_000_000);
        assert_eq!(outcome, Some(ReservationEventKind::ForceReleased));
    }

    #[test]
    fn reservation_event_log_renewed_outcome() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_renewed(
            "BlueLake",
            &["src/**".to_string()],
            "proj-alpha",
            2_000_000,
        );
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 1_000_000);
        assert_eq!(outcome, Some(ReservationEventKind::Renewed));
    }

    #[test]
    fn reservation_event_log_ring_buffer_bounded() {
        let mut engine = AtcEngine::new_for_testing();
        for i in 0..MAX_RESERVATION_EVENT_LOG + 100 {
            engine.note_reservation_granted(
                "BlueLake",
                &["src/**".to_string()],
                true,
                "proj-alpha",
                i64::try_from(i).unwrap_or(i64::MAX),
            );
        }
        assert_eq!(
            engine.reservation_event_log.len(),
            MAX_RESERVATION_EVENT_LOG
        );
    }

    #[test]
    fn reservation_outcome_survives_clock_skew() {
        let mut engine = AtcEngine::new_for_testing();
        // Event 1: BlueLake releases at t=5_000_000 (the outcome we want)
        engine.note_reservation_released(
            "BlueLake",
            &["src/**".to_string()],
            "proj-alpha",
            5_000_000,
        );
        // Event 2: a later event arrives with clock-skewed timestamp *below*
        // the query threshold — this sits later in the buffer but has ts < since_micros
        engine.note_reservation_granted(
            "RedHawk",
            &["lib/**".to_string()],
            true,
            "proj-alpha",
            1_000_000, // skewed: pushed after BlueLake's release but ts is very old
        );
        // Query since t=3_000_000.
        // Reverse iteration: RedHawk@1M (ts < 3M → break). Never reaches BlueLake@5M.
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 3_000_000);
        assert_eq!(
            outcome,
            Some(ReservationEventKind::Released),
            "clock-skewed events must not cause early break"
        );
    }

    #[test]
    fn reservation_outcome_survives_ring_buffer_eviction() {
        let mut engine = AtcEngine::new_for_testing();
        // Agent force-releases a reservation — this is the outcome sweep needs.
        engine.note_reservation_force_released(
            "BlueLake",
            &["src/**".to_string()],
            "proj-alpha",
            1_000_000,
        );
        // Attacker floods the ring buffer with grants from many agents,
        // pushing BlueLake's force-release off the front.
        for i in 0..MAX_RESERVATION_EVENT_LOG + 10 {
            engine.note_reservation_granted(
                &format!("Flood{i}"),
                &["x/**".to_string()],
                false,
                "proj-alpha",
                i64::try_from(2_000_000_usize.saturating_add(i)).unwrap_or(i64::MAX),
            );
        }
        // BlueLake's event is evicted from the ring buffer, but the
        // per-agent last-outcome cache preserves it.
        let outcome = engine.reservation_outcome_for_agent("BlueLake", "proj-alpha", 0);
        assert_eq!(
            outcome,
            Some(ReservationEventKind::ForceReleased),
            "per-agent outcome cache must survive ring buffer eviction"
        );
    }

    #[test]
    fn reservation_outcomes_are_project_scoped_before_and_after_eviction() {
        let mut engine = AtcEngine::new_for_testing();
        let paths = ["src/**".to_string()];
        engine.note_reservation_released("BlueLake", &paths, "/project/alpha", 5_000_000);
        engine.note_reservation_force_released("BlueLake", &paths, "/project/beta", 6_000_000);

        for evict in [false, true] {
            if evict {
                for i in 0..MAX_RESERVATION_EVENT_LOG {
                    engine.note_reservation_granted(
                        "FloodAgent",
                        &paths,
                        false,
                        "/project/other",
                        7_000_000 + i64::try_from(i).unwrap(),
                    );
                }
                assert!(
                    engine
                        .reservation_event_log
                        .iter()
                        .all(|event| { event.kind == ReservationEventKind::Granted })
                );
            }
            assert_eq!(
                engine.reservation_outcome_for_agent("bluelake", "/project/alpha", 4_000_000),
                Some(ReservationEventKind::Released),
                "another project's newer outcome must not replace this project's evidence"
            );
            assert_eq!(
                engine.reservation_outcome_for_agent("BlueLake", "/project/beta", 4_000_000),
                Some(ReservationEventKind::ForceReleased)
            );
            assert_eq!(
                engine.reservation_outcome_for_agent("BlueLake", "/project/unknown", 0),
                None
            );
            assert_eq!(
                engine.reservation_outcome_for_agent("BlueLake", "", 0),
                None
            );
            assert_eq!(
                engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 5_000_001),
                None
            );
        }
    }

    #[test]
    fn reservation_outcomes_do_not_merge_project_paths_with_colliding_slugs() {
        let mut engine = AtcEngine::new_for_testing();
        let first = "/tmp/atc-alpha/beta";
        let second = "/tmp/atc/alpha-beta";
        assert_eq!(
            mcp_agent_mail_db::queries::generate_slug(first),
            mcp_agent_mail_db::queries::generate_slug(second)
        );
        engine.note_reservation_released("BlueLake", &[], first, 1_000_000);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", first, 0),
            Some(ReservationEventKind::Released)
        );
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", second, 0),
            None,
            "display slug equality must not merge two full project identities"
        );
    }

    #[test]
    fn reservation_outcomes_keep_newest_evidence_when_events_arrive_out_of_order() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_released("BlueLake", &[], "/project/alpha", 5_000_000);
        engine.note_reservation_renewed("bluelake", &[], "/project/alpha", 2_000_000);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            Some(ReservationEventKind::Released),
            "arrival order must not overwrite a newer observation"
        );
        for i in 0..MAX_RESERVATION_EVENT_LOG {
            engine.note_reservation_granted(
                "FloodAgent",
                &[],
                false,
                "/project/alpha",
                6_000_000 + i64::try_from(i).unwrap(),
            );
        }
        assert_eq!(
            engine.reservation_outcome_for_agent("BLUELAKE", "/project/alpha", 4_000_000),
            Some(ReservationEventKind::Released),
            "eviction fallback must preserve the newest scoped observation"
        );
        assert_eq!(engine.reservation_last_outcome.len(), 1);
    }

    #[test]
    fn reservation_outcome_pressure_cannot_restore_older_ring_success() {
        let mut engine = AtcEngine::new_for_testing();
        engine.reservation_last_outcome = BoundedOutcomes::new(1);
        let mut observe = |kind, agent: &str, timestamp_micros| {
            engine.push_reservation_event(ReservationEvent {
                kind,
                agent: agent.to_string(),
                project: "/project/alpha".to_string(),
                timestamp_micros,
            });
        };
        observe(ReservationEventKind::Released, "BlueLake", 10);
        observe(ReservationEventKind::Conflicted, "BlueLake", 20);
        observe(ReservationEventKind::Renewed, "OtherAgent", 30);
        // An older positive outcome remains in the ring, while the newer
        // contradictory outcome has been evicted from the bounded index.
        assert_eq!(engine.reservation_last_outcome.len(), 1);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            None
        );
        engine.push_reservation_event(ReservationEvent {
            kind: ReservationEventKind::Released,
            agent: "BlueLake".to_string(),
            project: "/project/alpha".to_string(),
            timestamp_micros: 20,
        });
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            None,
            "out-of-order evidence at the forgetting floor stays inconclusive"
        );
        engine.note_reservation_released("BlueLake", &[], "/project/alpha", 40);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            Some(ReservationEventKind::Released),
            "strictly newer evidence can resolve an experience again"
        );
    }

    #[test]
    fn reservation_outcome_timestamp_disagreement_survives_ring_eviction() {
        let mut engine = AtcEngine::new_for_testing();
        engine.note_reservation_released("BlueLake", &[], "/project/alpha", 10);
        engine.note_reservation_renewed("bluelake", &[], "/project/alpha", 10);
        for evict in [false, true] {
            if evict {
                for timestamp in 0..MAX_RESERVATION_EVENT_LOG {
                    engine.note_reservation_granted(
                        "OtherAgent",
                        &[],
                        false,
                        "/project/other",
                        20 + i64::try_from(timestamp).unwrap(),
                    );
                }
            }
            assert_eq!(
                engine.reservation_outcome_for_agent("BLUELAKE", "/project/alpha", 0),
                None,
                "the clock cannot order different outcomes at the same timestamp"
            );
        }
        engine.note_reservation_released("BlueLake", &[], "/project/alpha", 11);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            Some(ReservationEventKind::Released)
        );
    }

    #[test]
    fn reservation_outcome_alias_disagreement_is_not_hash_iteration_dependent() {
        let mut engine = AtcEngine::new_for_testing();
        let project = "/tmp/atc-outcome-alias";
        let slug = mcp_agent_mail_db::queries::generate_slug(project);
        engine.note_reservation_released("BlueLake", &[], project, 10);
        engine.note_reservation_renewed("BlueLake", &[], &slug, 10);
        for query in [project, slug.as_str()] {
            assert_eq!(
                engine.reservation_outcome_for_agent("BlueLake", query, 0),
                None,
                "conflicting human-key/slug evidence must remain ambiguous"
            );
        }
        engine.note_reservation_released("BlueLake", &[], project, 11);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", &slug, 0),
            Some(ReservationEventKind::Released)
        );
    }

    #[test]
    fn invalid_reservation_outcome_identities_do_not_consume_retention() {
        let mut engine = AtcEngine::new_for_testing();
        engine.reservation_last_outcome = BoundedOutcomes::new(1);
        engine.note_reservation_released("BlueLake", &[], "/project/alpha", 10);
        for (agent, project) in [("", "/project/alpha"), ("BlueLake", "   ")] {
            engine.push_reservation_event(ReservationEvent {
                kind: ReservationEventKind::Conflicted,
                agent: agent.to_string(),
                project: project.to_string(),
                timestamp_micros: 20,
            });
        }
        assert_eq!(engine.reservation_last_outcome.len(), 1);
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "/project/alpha", 0),
            Some(ReservationEventKind::Released)
        );
        assert_eq!(
            engine.reservation_outcome_for_agent("", "/project/alpha", 0),
            None
        );
        assert_eq!(
            engine.reservation_outcome_for_agent("BlueLake", "", 0),
            None
        );
    }

    #[test]
    fn monotonicity_holds() {
        let mut summary = SessionSummary::default();

        for i in 0..20 {
            let prev = summary.clone();
            let from = format!("Agent{}", i % 3);
            let to_name = format!("Agent{}", (i + 1) % 3);
            let thread = format!("t{}", i % 5);
            summary.absorb(&msg_sent(&from, &[&to_name], Some(&thread), i * 1_000_000));
            assert!(
                summary.is_monotone_vs(&prev),
                "monotonicity violated at event {i}"
            );
        }
    }

    #[test]
    fn formatted_caches_output() {
        let mut summary = SessionSummary::default();
        summary.absorb(&msg_sent("A", &["B"], Some("t1"), 1));

        let out1 = summary.formatted().to_string();
        // Same generation → returns cached
        let out2 = summary.formatted().to_string();
        assert_eq!(out1, out2);

        // New event → re-renders
        summary.absorb(&msg_sent("C", &["D"], Some("t2"), 2));
        let out3 = summary.formatted().to_string();
        assert_ne!(out1, out3, "should re-render after new event");
    }

    #[test]
    fn formatted_includes_key_info() {
        let mut summary = SessionSummary::default();
        for i in 0..10 {
            summary.absorb(&msg_sent("BlueFox", &["RedHawk"], Some("feat-1"), i));
        }
        summary.absorb(&SynthesisEvent::ConflictDetected {
            timestamp_micros: 100,
        });
        summary.absorb(&SynthesisEvent::AtcIntervention {
            timestamp_micros: 101,
        });

        let output = summary.formatted().to_string();
        assert!(output.contains("10 sent"), "should show message count");
        assert!(output.contains("BlueFox"), "should show agent name");
        assert!(output.contains("feat-1"), "should show thread");
        assert!(output.contains("Conflicts: 1"), "should show conflicts");
        assert!(
            output.contains("ATC interventions: 1"),
            "should show interventions"
        );
    }

    #[test]
    fn determinism_same_events_same_output() {
        let events = vec![
            msg_sent("A", &["B"], Some("t1"), 1),
            msg_sent("B", &["C"], Some("t2"), 2),
            SynthesisEvent::ReservationGranted {
                agent: "A".to_string(),
                timestamp_micros: 3,
            },
        ];

        let mut s1 = SessionSummary::default();
        let mut s2 = SessionSummary::default();
        for e in &events {
            s1.absorb(e);
            s2.absorb(e);
        }

        assert_eq!(s1.messages_sent, s2.messages_sent);
        assert_eq!(s1.active_agents, s2.active_agents);
        assert_eq!(s1.reservations_granted, s2.reservations_granted);
    }
}

// ──────────────────────────────────────────────────────────────────────
// Load Router (Track 6)
// ──────────────────────────────────────────────────────────────────────

/// Per-agent load model for capacity-based routing.
#[derive(Debug, Clone)]
pub struct AgentLoadModel {
    /// EWMA of messages processed per hour.
    throughput_ewma: f64,
    /// Current active reservation count.
    pub active_reservations: u64,
    /// Current unread inbox count.
    pub pending_inbox: u64,
    /// Predicted capacity [0.0 = fully loaded, 1.0 = idle].
    predicted_capacity: f64,
    /// EWMA of prediction accuracy |predicted - actual|.
    prediction_accuracy: f64,
    /// Number of routing observations.
    observation_count: u64,
}

impl AgentLoadModel {
    /// Create a new load model.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            throughput_ewma: 0.0,
            active_reservations: 0,
            pending_inbox: 0,
            predicted_capacity: 1.0,  // assume idle initially
            prediction_accuracy: 0.5, // neutral accuracy
            observation_count: 0,
        }
    }

    /// Update from observed agent activity.
    pub fn observe_activity(&mut self, messages_processed: u64, interval_secs: f64) {
        if interval_secs > 0.0 {
            let rate = u64_to_f64(messages_processed) / interval_secs * 3600.0;
            self.throughput_ewma = 0.8_f64.mul_add(self.throughput_ewma, 0.2 * rate);
        }
        self.recompute_capacity();
    }

    /// Update reservation and inbox counts.
    pub fn update_counts(&mut self, reservations: u64, inbox: u64) {
        self.active_reservations = reservations;
        self.pending_inbox = inbox;
        self.recompute_capacity();
    }

    fn recompute_capacity(&mut self) {
        // Capacity decreases with more reservations and pending messages
        let reservation_load = (u64_to_f64(self.active_reservations) * 0.15).min(1.0);
        let inbox_load = (u64_to_f64(self.pending_inbox) * 0.05).min(1.0);
        self.predicted_capacity = (1.0 - reservation_load - inbox_load).max(0.0);
    }

    /// Record whether a routing prediction was accurate.
    pub fn record_accuracy(&mut self, actual_response_secs: f64, expected_response_secs: f64) {
        let error = ((actual_response_secs - expected_response_secs)
            / expected_response_secs.max(1.0))
        .abs();
        let correct = if error < 0.5 { 1.0 } else { 0.0 };
        self.prediction_accuracy = 0.9_f64.mul_add(self.prediction_accuracy, 0.1 * correct);
        self.observation_count += 1;
    }

    /// Classical routing score (no prediction needed): 1/(1 + reservations).
    #[must_use]
    pub fn classical_score(&self) -> f64 {
        1.0 / (1.0 + u64_to_f64(self.active_reservations))
    }

    /// Blended routing score using consistency-robustness tradeoff.
    ///
    /// `lambda = prediction_accuracy` (trust the predictor when it's been right).
    /// `score = lambda * predicted_capacity + (1 - lambda) * classical_score()`.
    #[must_use]
    pub fn routing_score(&self) -> f64 {
        let lambda = self.prediction_accuracy;
        lambda.mul_add(
            self.predicted_capacity,
            (1.0 - lambda) * self.classical_score(),
        )
    }
}

impl Default for AgentLoadModel {
    fn default() -> Self {
        Self::new()
    }
}

/// Select the best agent to route a message to.
///
/// Returns `None` if all agents are saturated (all scores below threshold).
#[must_use]
pub fn select_route_target<'a, S: BuildHasher>(
    agents: &'a HashMap<String, AgentLoadModel, S>,
    exclude: &str, // don't route to the requester
    min_score: f64,
) -> Option<&'a str> {
    agents
        .iter()
        .filter(|(name, _)| name.as_str() != exclude && name.as_str() != ATC_AGENT_NAME)
        .max_by(|(_, a), (_, b)| a.routing_score().total_cmp(&b.routing_score()))
        .filter(|(_, model)| model.routing_score() >= min_score)
        .map(|(name, _)| name.as_str())
}

// ──────────────────────────────────────────────────────────────────────
// Track 6 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod load_routing_tests {
    use super::*;

    #[test]
    fn new_agent_has_high_capacity() {
        let model = AgentLoadModel::new();
        assert!((model.predicted_capacity - 1.0).abs() < f64::EPSILON);
        assert!(model.routing_score() > 0.5);
    }

    #[test]
    fn reservations_reduce_capacity() {
        let mut model = AgentLoadModel::new();
        model.update_counts(5, 0);
        assert!(
            model.predicted_capacity < 0.5,
            "5 reservations should reduce capacity"
        );
        assert!(model.routing_score() < 0.5);
    }

    #[test]
    fn pending_inbox_reduces_capacity() {
        let mut model = AgentLoadModel::new();
        model.update_counts(0, 10);
        assert!(
            model.predicted_capacity < 0.8,
            "10 pending messages should reduce capacity"
        );
    }

    #[test]
    fn classical_score_inversely_proportional_to_reservations() {
        let mut m0 = AgentLoadModel::new();
        let mut m5 = AgentLoadModel::new();
        m0.update_counts(0, 0);
        m5.update_counts(5, 0);
        assert!(m0.classical_score() > m5.classical_score());
    }

    #[test]
    fn lambda_anneals_toward_classical_when_inaccurate() {
        let mut model = AgentLoadModel::new();
        // Record many inaccurate predictions
        for _ in 0..50 {
            model.record_accuracy(100.0, 10.0); // 10× off
        }
        // prediction_accuracy should be near 0 → routing_score ≈ classical
        let blended = model.routing_score();
        let classical = model.classical_score();
        assert!(
            (blended - classical).abs() < 0.15,
            "with low accuracy, blended should approach classical"
        );
    }

    #[test]
    fn select_route_picks_least_loaded() {
        let mut agents = HashMap::new();
        let mut heavy = AgentLoadModel::new();
        heavy.update_counts(8, 5);
        let idle = AgentLoadModel::new(); // 0 reservations, 0 inbox

        agents.insert("HeavyAgent".to_string(), heavy);
        agents.insert("IdleAgent".to_string(), idle);

        let target = select_route_target(&agents, "Requester", 0.1);
        assert_eq!(target, Some("IdleAgent"));
    }

    #[test]
    fn select_route_excludes_requester() {
        let mut agents = HashMap::new();
        agents.insert("OnlyAgent".to_string(), AgentLoadModel::new());

        let target = select_route_target(&agents, "OnlyAgent", 0.1);
        assert!(target.is_none(), "should not route to the requester");
    }

    #[test]
    fn select_route_excludes_atc() {
        let mut agents = HashMap::new();
        agents.insert(ATC_AGENT_NAME.to_string(), AgentLoadModel::new());
        agents.insert("RealAgent".to_string(), AgentLoadModel::new());

        let target = select_route_target(&agents, "Requester", 0.1);
        assert_eq!(target, Some("RealAgent"), "should not route to ATC");
    }

    #[test]
    fn select_route_none_when_all_saturated() {
        let mut agents = HashMap::new();
        let mut saturated = AgentLoadModel::new();
        saturated.update_counts(20, 30);
        agents.insert("SaturatedAgent".to_string(), saturated);

        let target = select_route_target(&agents, "Requester", 0.5);
        assert!(
            target.is_none(),
            "should return None when all below threshold"
        );
    }

    #[test]
    fn throughput_ewma_updates() {
        let mut model = AgentLoadModel::new();
        model.observe_activity(10, 60.0); // 10 msgs in 60s = 600/hr
        assert!(model.throughput_ewma > 0.0);
        let first = model.throughput_ewma;
        model.observe_activity(20, 60.0); // 20 msgs in 60s = 1200/hr
        assert!(model.throughput_ewma > first, "EWMA should increase");
    }
}

// ──────────────────────────────────────────────────────────────────────
// Predictive Coordination Intelligence (Track 12)
// ──────────────────────────────────────────────────────────────────────

const MAX_PARTICIPATION_AGENTS: usize = 1024;
const MAX_PARTICIPATION_THREADS: usize = 1024;
const MAX_PARTICIPATION_EDGES: usize = 4096;
const MAX_PARTICIPANTS_PER_THREAD: usize = 128;

/// Recent thread participation, bounded independently of daemon uptime.
///
/// Retains at most 1,024 agents, 1,024 threads, and 4,096 unique participation
/// edges, with at most 128 recently observed participants per thread. Repeated
/// observations refresh recency; pressure evicts the oldest detail from both
/// indexes. This observational graph never grants lifecycle/release authority.
#[derive(Debug, Clone, Default)]
pub struct ThreadParticipationGraph {
    /// `thread_id` → participating agent names and their observation sequence.
    thread_agents: HashMap<String, HashMap<String, u64>>,
    /// `agent` → set of `thread_id` values they are active in.
    agent_threads: HashMap<String, HashSet<String>>,
    agent_recency: ObservationRecency,
    thread_recency: ObservationRecency,
    /// One entry per edge; repeated participation replaces the old entry.
    edge_recency: BTreeMap<u64, (String, String)>,
    sequence: u64,
    evicted_participations: u64,
    skipped_participations: u64,
}

impl ThreadParticipationGraph {
    /// Record an agent participating in a thread.
    pub fn record_participation(&mut self, agent: &str, thread_id: &str) {
        if agent == ATC_AGENT_NAME {
            return;
        }
        if agent.len() > MAX_OBSERVATION_KEY_BYTES || thread_id.len() > MAX_OBSERVATION_KEY_BYTES {
            self.skipped_participations = self.skipped_participations.saturating_add(1);
            return;
        }
        if self.sequence == u64::MAX {
            self.sequence = 0;
            for (_, (retained_agent, retained_thread)) in std::mem::take(&mut self.edge_recency) {
                self.sequence += 1;
                if let Some(agents) = self.thread_agents.get_mut(&retained_thread)
                    && let Some(sequence) = agents.get_mut(&retained_agent)
                {
                    *sequence = self.sequence;
                }
                self.edge_recency
                    .insert(self.sequence, (retained_agent, retained_thread));
            }
        }
        self.sequence += 1;
        let retained_edge = if let Some(previous) = self
            .thread_agents
            .get_mut(thread_id)
            .and_then(|agents| agents.get_mut(agent))
        {
            let old_sequence = std::mem::replace(previous, self.sequence);
            self.edge_recency.remove(&old_sequence)
        } else {
            self.thread_agents
                .entry(thread_id.to_owned())
                .or_default()
                .insert(agent.to_owned(), self.sequence);
            self.agent_threads
                .entry(agent.to_owned())
                .or_default()
                .insert(thread_id.to_owned());
            None
        };
        self.edge_recency.insert(
            self.sequence,
            retained_edge.unwrap_or_else(|| (agent.to_owned(), thread_id.to_owned())),
        );
        self.enforce_participation_budgets(agent, thread_id);
    }

    fn enforce_participation_budgets(&mut self, agent: &str, thread_id: &str) {
        if let Some(evicted) = self.agent_recency.touch(agent, MAX_PARTICIPATION_AGENTS) {
            let threads: Vec<String> = self
                .agent_threads
                .get(&evicted)
                .into_iter()
                .flat_map(|threads| threads.iter().cloned())
                .collect();
            for thread in threads {
                self.evict_participation(&evicted, &thread);
            }
        }
        if let Some(evicted) = self
            .thread_recency
            .touch(thread_id, MAX_PARTICIPATION_THREADS)
        {
            let agents: Vec<String> = self
                .thread_agents
                .get(&evicted)
                .into_iter()
                .flat_map(|agents| agents.keys().cloned())
                .collect();
            for agent in agents {
                self.evict_participation(&agent, &evicted);
            }
        }
        let oldest_participant = self.thread_agents.get(thread_id).and_then(|agents| {
            if agents.len() <= MAX_PARTICIPANTS_PER_THREAD {
                return None;
            }
            agents
                .iter()
                .min_by(|(left_name, left_order), (right_name, right_order)| {
                    left_order
                        .cmp(right_order)
                        .then_with(|| left_name.cmp(right_name))
                })
                .map(|(name, _)| name.clone())
        });
        if let Some(oldest) = oldest_participant {
            self.evict_participation(&oldest, thread_id);
        }
        if self.edge_recency.len() > MAX_PARTICIPATION_EDGES
            && let Some((oldest_agent, oldest_thread)) = self
                .edge_recency
                .first_key_value()
                .map(|(_, edge)| edge.clone())
        {
            self.evict_participation(&oldest_agent, &oldest_thread);
        }
    }

    fn evict_participation(&mut self, agent: &str, thread: &str) {
        let Some(agents) = self.thread_agents.get_mut(thread) else {
            return;
        };
        let Some(sequence) = agents.remove(agent) else {
            return;
        };
        self.edge_recency.remove(&sequence);
        if agents.is_empty() {
            self.thread_agents.remove(thread);
            self.thread_recency.remove(thread);
        }
        if let Some(threads) = self.agent_threads.get_mut(agent) {
            threads.remove(thread);
            if threads.is_empty() {
                self.agent_threads.remove(agent);
                self.agent_recency.remove(agent);
            }
        }
        self.evicted_participations = self.evicted_participations.saturating_add(1);
    }

    /// Count how many threads two agents share.
    #[must_use]
    pub fn shared_thread_count(&self, agent_a: &str, agent_b: &str) -> usize {
        let Some(threads_a) = self.agent_threads.get(agent_a) else {
            return 0;
        };
        let Some(threads_b) = self.agent_threads.get(agent_b) else {
            return 0;
        };
        threads_a.intersection(threads_b).count()
    }

    /// Find retained agent pairs that share at least `min_shared` threads.
    ///
    /// Enumerate pairs inside each retained thread, never every pair in the
    /// lifetime roster. For a positive threshold, work is at most
    /// edges × (participants-per-thread - 1)/2 pair observations, and disjoint
    /// single-participant threads do no pair work. A zero threshold preserves
    /// the explicit request for every retained pair, including no overlap.
    #[must_use]
    pub fn high_risk_pairs(&self, min_shared: usize) -> Vec<(String, String, usize)> {
        self.high_risk_pairs_with_work(min_shared).0
    }

    fn high_risk_pairs_with_work(
        &self,
        min_shared: usize,
    ) -> (Vec<(String, String, usize)>, usize) {
        let mut counts: HashMap<(&str, &str), usize> = HashMap::new();
        let mut pair_observations = 0;
        for agents in self.thread_agents.values() {
            let mut agents: Vec<&str> = agents.keys().map(String::as_str).collect();
            agents.sort_unstable();
            for (index, &left) in agents.iter().enumerate() {
                for &right in &agents[index + 1..] {
                    *counts.entry((left, right)).or_default() += 1;
                    pair_observations += 1;
                }
            }
        }
        if min_shared == 0 {
            // Preserve the caller's explicit zero-overlap query. Only this
            // branch needs all pairs, bounded by the retained agent budget.
            let mut agents: Vec<&str> = self.agent_threads.keys().map(String::as_str).collect();
            agents.sort_unstable();
            for (index, &left) in agents.iter().enumerate() {
                for &right in &agents[index + 1..] {
                    counts.entry((left, right)).or_default();
                    pair_observations += 1;
                }
            }
        }
        let mut pairs: Vec<_> = counts
            .into_iter()
            .filter(|(_, count)| *count >= min_shared)
            .map(|((left, right), count)| (left.to_owned(), right.to_owned(), count))
            .collect();
        pairs.sort_by(|left, right| {
            right
                .2
                .cmp(&left.2)
                .then_with(|| left.0.cmp(&right.0))
                .then_with(|| left.1.cmp(&right.1))
        });
        (pairs, pair_observations)
    }

    /// Number of tracked agents.
    #[must_use]
    pub fn agent_count(&self) -> usize {
        self.agent_threads.len()
    }

    /// Number of tracked threads.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.thread_agents.len()
    }

    /// Number of retained unique agent/thread edges.
    #[must_use]
    pub fn participation_count(&self) -> usize {
        self.edge_recency.len()
    }

    /// Lifetime edges evicted by the recent-detail budgets.
    #[must_use]
    pub const fn evicted_participations(&self) -> u64 {
        self.evicted_participations
    }

    /// Oversized observations omitted without truncating or aliasing identity.
    #[must_use]
    pub const fn skipped_participations(&self) -> u64 {
        self.skipped_participations
    }
}

/// Compute the expected information gain from probing an agent.
///
/// Based on the entropy of the posterior belief about their liveness.
/// High entropy = high uncertainty = high info gain from probing.
/// Near-certain agents (entropy ≈ 0) don't need probes.
#[must_use]
pub fn probe_information_gain(posterior: &[(LivenessState, f64)]) -> f64 {
    posterior
        .iter()
        .filter(|(_, p)| *p > 0.0)
        .map(|(_, p)| -p * p.ln())
        .sum()
}

/// Rank agents by probe priority (highest information gain first).
///
/// Only includes agents above the `min_gain` threshold to avoid
/// wasting probes on agents we're already confident about.
#[must_use]
pub fn rank_probe_targets<S: BuildHasher>(
    agents: &HashMap<String, AgentLivenessEntry, S>,
    min_gain: f64,
) -> Vec<(String, f64)> {
    let mut targets: Vec<(String, f64)> = agents
        .iter()
        .filter(|(name, _)| name.as_str() != ATC_AGENT_NAME)
        .map(|(name, entry)| {
            let gain = probe_information_gain(entry.core.posterior());
            (name.clone(), gain)
        })
        .filter(|(_, gain)| *gain >= min_gain)
        .collect();
    targets.sort_by(|a, b| b.1.total_cmp(&a.1));
    targets
}

// ──────────────────────────────────────────────────────────────────────
// Track 12 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod predictive_tests {
    use super::*;

    fn assert_consistent_participation_indexes(graph: &ThreadParticipationGraph) {
        let forward: usize = graph.thread_agents.values().map(HashMap::len).sum();
        let reverse: usize = graph.agent_threads.values().map(HashSet::len).sum();
        assert_eq!(forward, reverse);
        assert_eq!(forward, graph.participation_count());
        assert!(forward <= MAX_PARTICIPATION_EDGES);
        assert!(graph.agent_count() <= MAX_PARTICIPATION_AGENTS);
        assert!(graph.thread_count() <= MAX_PARTICIPATION_THREADS);
        assert_eq!(graph.agent_recency.order.len(), graph.agent_count());
        assert_eq!(graph.agent_recency.by_key.len(), graph.agent_count());
        assert_eq!(graph.thread_recency.order.len(), graph.thread_count());
        assert_eq!(graph.thread_recency.by_key.len(), graph.thread_count());
        for (thread, agents) in &graph.thread_agents {
            assert!(!agents.is_empty());
            assert!(agents.len() <= MAX_PARTICIPANTS_PER_THREAD);
            for (agent, sequence) in agents {
                assert!(graph.agent_threads[agent].contains(thread));
                assert_eq!(
                    graph.edge_recency.get(sequence),
                    Some(&(agent.clone(), thread.clone()))
                );
            }
        }
        for (agent, threads) in &graph.agent_threads {
            assert!(!threads.is_empty());
            for thread in threads {
                assert!(graph.thread_agents[thread].contains_key(agent));
            }
        }
    }

    #[test]
    fn participation_churn_retains_recent_intersections_and_no_orphan_edges() {
        let mut graph = ThreadParticipationGraph::default();
        for index in 0..MAX_PARTICIPATION_THREADS * 2 {
            graph.record_participation(&format!("Old{index}"), &format!("thread-{index}"));
            for thread in ["hot-1", "hot-2"] {
                graph.record_participation("RecentA", thread);
                graph.record_participation("RecentB", thread);
            }
        }
        assert_consistent_participation_indexes(&graph);
        assert_eq!(graph.shared_thread_count("RecentA", "RecentB"), 2);
        assert_eq!(
            graph.high_risk_pairs(2),
            vec![("RecentA".into(), "RecentB".into(), 2)]
        );
        assert!(!graph.agent_threads.contains_key("Old0"));
        assert!(!graph.thread_agents.contains_key("thread-0"));
        assert!(graph.evicted_participations() > 0);

        // Repeated activity refreshes one entry rather than accumulating access
        // records. This was a separate lifetime-growth trap for queue-based LRU.
        let before = graph.participation_count();
        for _ in 0..10_000 {
            graph.record_participation("RecentA", "hot-1");
        }
        assert_eq!(graph.participation_count(), before);
        assert_consistent_participation_indexes(&graph);
    }

    #[test]
    fn participation_edge_and_fanout_budgets_bound_actual_pair_work() {
        let mut graph = ThreadParticipationGraph::default();
        let participants = MAX_PARTICIPANTS_PER_THREAD;
        let threads = MAX_PARTICIPATION_EDGES / participants * 2;
        for thread in 0..threads {
            for agent in 0..participants {
                graph
                    .record_participation(&format!("Agent{agent:02}"), &format!("thread-{thread}"));
            }
        }
        assert_consistent_participation_indexes(&graph);
        assert_eq!(graph.participation_count(), MAX_PARTICIPATION_EDGES);
        assert!(!graph.thread_agents.contains_key("thread-0"));
        let retained_threads = MAX_PARTICIPATION_EDGES / participants;
        assert_eq!(
            graph.shared_thread_count("Agent00", "Agent01"),
            retained_threads
        );
        let (pairs, observed) = graph.high_risk_pairs_with_work(retained_threads);
        assert_eq!(pairs.len(), participants * (participants - 1) / 2);
        assert!(pairs.iter().all(|(_, _, count)| *count == retained_threads));
        assert_eq!(observed, MAX_PARTICIPATION_EDGES * (participants - 1) / 2);

        for agent in 0..participants * 3 {
            graph.record_participation(&format!("Wide{agent:02}"), "wide-thread");
        }
        assert_eq!(graph.thread_agents["wide-thread"].len(), participants);
        assert!(!graph.agent_threads.contains_key("Wide00"));
        assert_consistent_participation_indexes(&graph);
        let (_, observed) = graph.high_risk_pairs_with_work(1);
        assert!(observed <= MAX_PARTICIPATION_EDGES * (participants - 1) / 2);
    }

    #[test]
    fn disjoint_threads_do_not_compare_the_whole_roster() {
        let mut graph = ThreadParticipationGraph::default();
        for index in 0..MAX_PARTICIPATION_AGENTS {
            graph.record_participation(&format!("Agent{index}"), &format!("thread-{index}"));
        }
        let (pairs, observed) = graph.high_risk_pairs_with_work(1);
        assert_eq!(pairs, Vec::<(String, String, usize)>::new());
        assert_eq!(observed, 0);
        assert_consistent_participation_indexes(&graph);
    }

    #[test]
    fn zero_overlap_query_preserves_all_retained_pairs() {
        let mut graph = ThreadParticipationGraph::default();
        graph.record_participation("A", "shared");
        graph.record_participation("B", "shared");
        graph.record_participation("C", "separate");
        assert_eq!(
            graph.high_risk_pairs(0),
            vec![
                ("A".into(), "B".into(), 1),
                ("A".into(), "C".into(), 0),
                ("B".into(), "C".into(), 0)
            ]
        );
    }

    #[test]
    fn observation_sequence_rebase_preserves_recent_keys_and_edges() {
        let mut recency = ObservationRecency::default();
        recency.touch("old", 2);
        recency.touch("hot", 2);
        recency.sequence = u64::MAX;
        assert_eq!(recency.touch("hot", 2), None);
        assert_eq!(recency.touch("new", 2), Some("old".to_owned()));
        assert_eq!(recency.order.len(), 2);
        assert_eq!(recency.by_key.len(), 2);

        let mut graph = ThreadParticipationGraph::default();
        graph.record_participation("Old", "shared");
        graph.record_participation("Hot", "shared");
        graph.sequence = u64::MAX;
        graph.record_participation("Hot", "shared");
        graph.record_participation("New", "shared");
        assert_consistent_participation_indexes(&graph);
        assert_eq!(graph.shared_thread_count("Old", "Hot"), 1);
        assert_eq!(graph.participation_count(), 3);
        assert_eq!(
            graph
                .edge_recency
                .first_key_value()
                .map(|(_, (name, _))| name.as_str()),
            Some("Old")
        );
        assert_eq!(
            graph
                .edge_recency
                .last_key_value()
                .map(|(_, (name, _))| name.as_str()),
            Some("New")
        );
    }

    #[test]
    fn oversized_participation_keeps_both_indexes_empty() {
        let mut graph = ThreadParticipationGraph::default();
        let oversized = "x".repeat(MAX_OBSERVATION_KEY_BYTES + 1);
        graph.record_participation(&oversized, "thread");
        graph.record_participation("Agent", &oversized);
        assert_eq!(graph.skipped_participations(), 2);
        assert_eq!(graph.agent_count(), 0);
        assert_eq!(graph.thread_count(), 0);
        assert_consistent_participation_indexes(&graph);
    }

    #[test]
    fn empty_graph() {
        let graph = ThreadParticipationGraph::default();
        assert_eq!(graph.agent_count(), 0);
        assert_eq!(graph.thread_count(), 0);
        assert_eq!(graph.shared_thread_count("A", "B"), 0);
    }

    #[test]
    fn record_participation() {
        let mut graph = ThreadParticipationGraph::default();
        graph.record_participation("BlueFox", "thread-1");
        graph.record_participation("RedHawk", "thread-1");
        graph.record_participation("BlueFox", "thread-2");

        assert_eq!(graph.agent_count(), 2);
        assert_eq!(graph.thread_count(), 2);
        assert_eq!(graph.shared_thread_count("BlueFox", "RedHawk"), 1);
    }

    #[test]
    fn shared_threads_symmetric() {
        let mut graph = ThreadParticipationGraph::default();
        graph.record_participation("A", "t1");
        graph.record_participation("B", "t1");
        graph.record_participation("A", "t2");
        graph.record_participation("B", "t2");

        assert_eq!(graph.shared_thread_count("A", "B"), 2);
        assert_eq!(graph.shared_thread_count("B", "A"), 2);
    }

    #[test]
    fn high_risk_pairs_filters_by_threshold() {
        let mut graph = ThreadParticipationGraph::default();
        // A and B share 3 threads
        for t in ["t1", "t2", "t3"] {
            graph.record_participation("A", t);
            graph.record_participation("B", t);
        }
        // A and C share 1 thread
        graph.record_participation("C", "t1");

        let pairs = graph.high_risk_pairs(2);
        assert_eq!(pairs.len(), 1, "only A-B should exceed threshold 2");
        assert_eq!(pairs[0].2, 3);

        let all_pairs = graph.high_risk_pairs(1);
        // A-B share 3, A-C share 1, B-C share 1 (both in t1) = 3 pairs
        assert_eq!(
            all_pairs.len(),
            3,
            "all three pairs should exceed threshold 1"
        );
    }

    #[test]
    fn atc_excluded_from_participation() {
        let mut graph = ThreadParticipationGraph::default();
        graph.record_participation(ATC_AGENT_NAME, "t1");
        graph.record_participation("BlueFox", "t1");
        assert_eq!(graph.agent_count(), 1, "ATC should be excluded");
        assert_eq!(graph.shared_thread_count(ATC_AGENT_NAME, "BlueFox"), 0);
    }

    #[test]
    fn probe_information_gain_high_for_uncertain() {
        // Uniform posterior = max entropy
        let uniform = vec![
            (LivenessState::Alive, 1.0 / 3.0),
            (LivenessState::Flaky, 1.0 / 3.0),
            (LivenessState::Dead, 1.0 / 3.0),
        ];
        let gain_uniform = probe_information_gain(&uniform);

        // Certain posterior = zero entropy
        let certain = vec![
            (LivenessState::Alive, 1.0),
            (LivenessState::Flaky, 0.0),
            (LivenessState::Dead, 0.0),
        ];
        let gain_certain = probe_information_gain(&certain);

        assert!(gain_uniform > gain_certain);
        assert!(
            gain_certain < 0.01,
            "certain posterior should have ~0 entropy"
        );
        assert!(gain_uniform > 1.0, "uniform should have high entropy");
    }

    #[test]
    fn rank_probe_targets_orders_by_gain() {
        let mut agents = HashMap::new();

        // Uncertain agent (uniform posterior)
        let mut uncertain = AgentLivenessEntry {
            name: "Uncertain".to_string(),
            project_key: None,
            program: "claude-code".to_string(),
            state: LivenessState::Alive,
            rhythm: AgentRhythm::new(60.0),
            suspect_since: 0,
            probe_sent_at: 0,
            sprt_log_lr: 0.0,
            core: default_liveness_core(),
            schedule_version: 0,
            next_review_micros: i64::MAX,
        };
        // Push posterior toward uncertainty by boosting Flaky/Dead
        // relative to the strong Alive prior (0.95)
        for _ in 0..20 {
            uncertain.core.update_posterior(&[
                (LivenessState::Alive, 0.3),
                (LivenessState::Flaky, 0.9),
                (LivenessState::Dead, 0.9),
            ]);
        }
        agents.insert("Uncertain".to_string(), uncertain);

        // Confident agent (strong alive posterior — default)
        let confident = AgentLivenessEntry {
            name: "Confident".to_string(),
            project_key: None,
            program: "claude-code".to_string(),
            state: LivenessState::Alive,
            rhythm: AgentRhythm::new(60.0),
            suspect_since: 0,
            probe_sent_at: 0,
            sprt_log_lr: 0.0,
            core: default_liveness_core(),
            schedule_version: 0,
            next_review_micros: i64::MAX,
        };
        agents.insert("Confident".to_string(), confident);

        let ranked = rank_probe_targets(&agents, 0.0);
        assert_ne!(ranked, [] as [(String, f64); 0]);
        assert_eq!(
            ranked[0].0, "Uncertain",
            "most uncertain should be probed first"
        );
    }

    #[test]
    fn rank_probe_targets_excludes_atc() {
        let mut agents = HashMap::new();
        agents.insert(
            ATC_AGENT_NAME.to_string(),
            AgentLivenessEntry {
                name: ATC_AGENT_NAME.to_string(),
                project_key: None,
                program: "mcp-agent-mail".to_string(),
                state: LivenessState::Alive,
                rhythm: AgentRhythm::new(60.0),
                suspect_since: 0,
                probe_sent_at: 0,
                sprt_log_lr: 0.0,
                core: default_liveness_core(),
                schedule_version: 0,
                next_review_micros: i64::MAX,
            },
        );

        let ranked = rank_probe_targets(&agents, 0.0);
        assert!(
            ranked.is_empty(),
            "ATC should be excluded from probe targets"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Mechanism Design — VCG Priority (Track 13)
// ──────────────────────────────────────────────────────────────────────

/// Participant in a conflict resolution auction.
#[derive(Debug, Clone)]
pub struct ConflictParticipant {
    pub agent: String,
    pub remaining_tasks: u64,
    pub estimated_completion_mins: u64,
    pub reservation_age_micros: i64,
}

/// Compute VCG-inspired priority for conflict resolution.
///
/// Each agent's priority = the externality they impose on others by
/// holding the resource.  The agent with the HIGHEST externality
/// (most blocking impact) should yield first.
///
/// Under VCG, truthful reporting of `remaining_tasks` is the dominant
/// strategy: lying increases your expected cost.
#[must_use]
pub fn vcg_priority(participants: &[ConflictParticipant]) -> Vec<(String, f64)> {
    let mut priorities: Vec<(String, f64)> = participants
        .iter()
        .enumerate()
        .map(|(i, agent)| {
            let externality: f64 = participants
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, other)| {
                    u64_to_f64(other.remaining_tasks)
                        * u64_to_f64(other.estimated_completion_mins.max(1))
                        / 60.0
                })
                .sum();
            (agent.agent.clone(), externality)
        })
        .collect();
    // Highest externality first (should yield first)
    priorities.sort_by(|a, b| b.1.total_cmp(&a.1));
    priorities
}

// ──────────────────────────────────────────────────────────────────────
// Queueing-Theoretic Load Model (Track 14)
// ──────────────────────────────────────────────────────────────────────

/// Pollaczek-Khinchine mean wait time for M/G/1 queue.
///
/// `rho` = utilization (lambda/mu), `cv_service` = coefficient of variation
/// of service time.  Returns `f64::INFINITY` if the queue is unstable.
#[must_use]
pub fn pk_wait_time(rho: f64, mu: f64, cv_service: f64) -> f64 {
    if rho >= 1.0 || mu <= 0.0 {
        return f64::INFINITY;
    }
    let cs_sq = cv_service * cv_service;
    rho * (1.0 + cs_sq) / (2.0 * mu * (1.0 - rho))
}

/// Kingman's approximation for G/G/1 wait time.
///
/// More accurate than P-K when arrival process also has variance.
#[must_use]
pub fn kingman_wait_time(rho: f64, mu: f64, cv_arrival: f64, cv_service: f64) -> f64 {
    if rho >= 1.0 || mu <= 0.0 {
        return f64::INFINITY;
    }
    let arrival_cv_sq = cv_arrival * cv_arrival;
    let service_cv_sq = cv_service * cv_service;
    arrival_cv_sq.midpoint(service_cv_sq) * rho / (mu * (1.0 - rho))
}

/// Little's Law consistency check: |L - λW| / L < tolerance.
///
/// Returns `true` if the measured metrics are consistent.
#[must_use]
pub fn littles_law_consistent(
    avg_queue_depth: f64,
    arrival_rate: f64,
    avg_sojourn_time: f64,
    tolerance: f64,
) -> bool {
    if avg_queue_depth <= 0.0 {
        return true; // empty queue is trivially consistent
    }
    let predicted = arrival_rate * avg_sojourn_time;
    ((avg_queue_depth - predicted) / avg_queue_depth).abs() < tolerance
}

// ──────────────────────────────────────────────────────────────────────
// PID Regret Controller (Track 15)
// ──────────────────────────────────────────────────────────────────────

/// PID controller state for one loss matrix entry.
#[derive(Debug, Clone)]
pub struct PidState {
    /// Current adjusted loss value.
    pub current_value: f64,
    /// Original configured value (for reset).
    original_value: f64,
    /// PID gains.
    kp: f64,
    ki: f64,
    kd: f64,
    /// Integral accumulator.
    integral: f64,
    /// Previous error (for derivative term).
    prev_error: f64,
    /// Anti-windup clamp for integral.
    integral_max: f64,
    /// Safety bounds.
    min_value: f64,
    max_value: f64,
}

impl PidState {
    /// Create a new PID state for a loss matrix entry.
    #[must_use]
    pub fn new(original_value: f64) -> Self {
        Self {
            current_value: original_value,
            original_value,
            kp: 0.1,
            ki: 0.01,
            kd: 0.02,
            integral: 0.0,
            prev_error: 0.0,
            integral_max: original_value * 2.0,
            min_value: original_value * 0.1,
            max_value: original_value * 10.0,
        }
    }

    /// Update the loss value based on regret error signal.
    ///
    /// `error` = recent average regret for this (action, state) pair.
    /// Positive error → loss too low (action chosen too often).
    /// Negative error → loss too high (action avoided too much).
    pub fn update(&mut self, error: f64, dt: f64) -> f64 {
        let p = self.kp * error;
        self.integral = error
            .mul_add(dt, self.integral)
            .clamp(-self.integral_max, self.integral_max);
        let i = self.ki * self.integral;
        let d = if dt > 0.0 {
            self.kd * (error - self.prev_error) / dt
        } else {
            0.0
        };
        self.prev_error = error;

        let delta = p + i + d;
        self.current_value = (self.current_value + delta).clamp(self.min_value, self.max_value);
        self.current_value
    }

    /// Reset to original value (operator override).
    pub const fn reset(&mut self) {
        self.current_value = self.original_value;
        self.integral = 0.0;
        self.prev_error = 0.0;
    }

    /// Current deviation from original.
    #[must_use]
    pub fn deviation(&self) -> f64 {
        self.current_value - self.original_value
    }
}

// ──────────────────────────────────────────────────────────────────────
// Tracks 13-15 Tests
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod advanced_tests {
    use super::*;

    // ── VCG Priority (Track 13) ──────────────────────────────────────

    #[test]
    fn vcg_highest_externality_first() {
        let participants = vec![
            ConflictParticipant {
                agent: "FastAgent".to_string(),
                remaining_tasks: 1,
                estimated_completion_mins: 5,
                reservation_age_micros: 100,
            },
            ConflictParticipant {
                agent: "SlowAgent".to_string(),
                remaining_tasks: 10,
                estimated_completion_mins: 60,
                reservation_age_micros: 200,
            },
        ];
        let priorities = vcg_priority(&participants);
        // SlowAgent has more remaining work → holding the resource blocks
        // FastAgent more (FastAgent would finish quickly).
        // But externality = sum of OTHER agents' cost.
        // FastAgent's externality = SlowAgent's cost = 10*60/60 = 10 agent-hours
        // SlowAgent's externality = FastAgent's cost = 1*5/60 ≈ 0.08 agent-hours
        // FastAgent has HIGHER externality → should yield first
        assert_eq!(priorities[0].0, "FastAgent");
    }

    #[test]
    fn vcg_single_participant() {
        let participants = vec![ConflictParticipant {
            agent: "Only".to_string(),
            remaining_tasks: 5,
            estimated_completion_mins: 30,
            reservation_age_micros: 0,
        }];
        let priorities = vcg_priority(&participants);
        assert_eq!(priorities.len(), 1);
        assert!(
            (priorities[0].1 - 0.0).abs() < f64::EPSILON,
            "single agent has 0 externality"
        );
    }

    // ── Queueing Theory (Track 14) ───────────────────────────────────

    #[test]
    fn pk_returns_infinity_for_saturated() {
        assert!(pk_wait_time(1.0, 1.0, 1.0).is_infinite());
        assert!(pk_wait_time(1.5, 1.0, 1.0).is_infinite());
    }

    #[test]
    fn pk_wait_increases_with_utilization() {
        let w_low = pk_wait_time(0.3, 1.0, 1.0);
        let w_high = pk_wait_time(0.8, 1.0, 1.0);
        assert!(w_high > w_low, "higher utilization should mean longer wait");
    }

    #[test]
    fn kingman_matches_pk_for_poisson() {
        // When cv_arrival = 1 (Poisson), Kingman ≈ PK for M/M/1 (cv_service = 1)
        let pk = pk_wait_time(0.5, 1.0, 1.0);
        let kingman = kingman_wait_time(0.5, 1.0, 1.0, 1.0);
        assert!(
            (pk - kingman).abs() < 0.01,
            "should match for Poisson/Exponential case"
        );
    }

    #[test]
    fn littles_law_consistent_check() {
        assert!(littles_law_consistent(10.0, 2.0, 5.0, 0.01)); // L=10, λ=2, W=5 → λW=10 ✓
        assert!(!littles_law_consistent(10.0, 2.0, 3.0, 0.1)); // L=10, λ=2, W=3 → λW=6 ✗
    }

    // ── PID Controller (Track 15) ────────────────────────────────────

    #[test]
    fn pid_converges_under_constant_error() {
        let mut pid = PidState::new(10.0);
        // Constant positive error → value should increase
        for _ in 0..100 {
            pid.update(1.0, 1.0);
        }
        assert!(
            pid.current_value > 10.0,
            "positive error should increase value"
        );
    }

    #[test]
    fn pid_stays_within_bounds() {
        let mut pid = PidState::new(10.0);
        // Extreme positive error
        for _ in 0..1000 {
            pid.update(100.0, 1.0);
        }
        assert!(pid.current_value <= 100.0, "should not exceed 10× original");
        assert!(
            pid.current_value >= 1.0,
            "should not go below 0.1× original"
        );
    }

    #[test]
    fn pid_reset_restores_original() {
        let mut pid = PidState::new(10.0);
        pid.update(5.0, 1.0);
        assert!((pid.current_value - 10.0).abs() > f64::EPSILON);
        pid.reset();
        assert!((pid.current_value - 10.0).abs() < f64::EPSILON);
        assert!((pid.integral - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn pid_anti_windup_clamps_integral() {
        let mut pid = PidState::new(10.0);
        // Drive integral to max
        for _ in 0..10000 {
            pid.update(100.0, 1.0);
        }
        assert!(
            pid.integral.abs() <= pid.integral_max,
            "integral should be clamped by anti-windup"
        );
    }

    #[test]
    fn pid_deviation_tracks_distance() {
        let mut pid = PidState::new(10.0);
        assert!((pid.deviation() - 0.0).abs() < f64::EPSILON);
        pid.update(1.0, 1.0);
        assert!(
            pid.deviation() > 0.0,
            "positive error should increase deviation"
        );
    }
}

// ──────────────────────────────────────────────────────────────────────
// Edge Case & Boundary Condition Tests (Test Coverage Beads)
// ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod edge_case_tests {
    use super::*;

    // ── DecisionCore edge cases (br-1u8gy) ───────────────────────────

    #[test]
    fn partial_likelihoods_only_update_specified_states() {
        let mut core = default_liveness_core();
        let before = core.posterior().to_vec();
        // Only update Alive likelihood, leave Flaky and Dead at default 1.0
        core.update_posterior(&[(LivenessState::Alive, 0.01)]);
        let after = core.posterior().to_vec();
        // Alive probability should decrease (low likelihood)
        let alive_before = before
            .iter()
            .find(|(s, _)| *s == LivenessState::Alive)
            .unwrap()
            .1;
        let alive_after = after
            .iter()
            .find(|(s, _)| *s == LivenessState::Alive)
            .unwrap()
            .1;
        assert!(
            alive_after < alive_before,
            "alive should decrease: before={alive_before:.4}, after={alive_after:.4}"
        );
        // Posterior should still be normalized
        let total: f64 = after.iter().map(|(_, p)| *p).sum();
        assert!(
            (total - 1.0).abs() < 1e-10,
            "should stay normalized: {total}"
        );
    }

    #[test]
    fn two_action_core_runner_up_is_other_action() {
        // Create a core with only 2 actions
        let core = DecisionCore::new(
            &[(LivenessState::Alive, 0.9), (LivenessState::Dead, 0.1)],
            &[
                (LivenessAction::DeclareAlive, LivenessState::Alive, 0.0),
                (LivenessAction::DeclareAlive, LivenessState::Dead, 50.0),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Alive,
                    100.0,
                ),
                (
                    LivenessAction::ReleaseReservations,
                    LivenessState::Dead,
                    1.0,
                ),
            ],
            0.3,
        );
        let (_best, best_loss, runner_up) = core.choose_action();
        assert!(
            runner_up.is_finite(),
            "runner_up should not be INFINITY with 2 actions"
        );
        assert!(runner_up > best_loss);
    }

    #[test]
    fn uniform_posterior_picks_globally_cheapest() {
        let core = DecisionCore::new(
            &[
                (ConflictState::NoConflict, 1.0 / 3.0),
                (ConflictState::MildOverlap, 1.0 / 3.0),
                (ConflictState::SevereCollision, 1.0 / 3.0),
            ],
            &[
                (ConflictAction::Ignore, ConflictState::NoConflict, 0.0),
                (ConflictAction::Ignore, ConflictState::MildOverlap, 15.0),
                (
                    ConflictAction::Ignore,
                    ConflictState::SevereCollision,
                    100.0,
                ),
                (
                    ConflictAction::AdvisoryMessage,
                    ConflictState::NoConflict,
                    3.0,
                ),
                (
                    ConflictAction::AdvisoryMessage,
                    ConflictState::MildOverlap,
                    1.0,
                ),
                (
                    ConflictAction::AdvisoryMessage,
                    ConflictState::SevereCollision,
                    8.0,
                ),
                (
                    ConflictAction::ForceReservation,
                    ConflictState::NoConflict,
                    12.0,
                ),
                (
                    ConflictAction::ForceReservation,
                    ConflictState::MildOverlap,
                    4.0,
                ),
                (
                    ConflictAction::ForceReservation,
                    ConflictState::SevereCollision,
                    2.0,
                ),
            ],
            0.3,
        );
        let (action, _, _) = core.choose_action();
        // Under uniform: Advisory=(3+1+8)/3=4, Ignore=(0+15+100)/3=38.3, Force=(12+4+2)/3=6
        assert_eq!(
            action,
            ConflictAction::AdvisoryMessage,
            "advisory has lowest expected loss under uniform"
        );
    }

    #[test]
    fn alpha_clamped_to_minimum() {
        let core = DecisionCore::new(
            &[(LivenessState::Alive, 1.0)],
            &[(LivenessAction::DeclareAlive, LivenessState::Alive, 0.0)],
            -5.0, // negative alpha
        );
        assert!(
            (core.alpha - 0.01).abs() < f64::EPSILON,
            "alpha should be clamped to 0.01"
        );
    }

    #[test]
    fn empty_likelihoods_no_change() {
        let mut core = default_liveness_core();
        let before = core.posterior().to_vec();
        core.update_posterior(&[]);
        let after = core.posterior().to_vec();
        // With empty likelihoods, all states get likelihood 1.0.
        // After raising to alpha and normalizing, proportions are unchanged.
        for i in 0..before.len() {
            assert!(
                (before[i].1 - after[i].1).abs() < 1e-10,
                "state {:?} should be unchanged: {:.6} vs {:.6}",
                before[i].0,
                before[i].1,
                after[i].1,
            );
        }
    }

    // ── EvidenceLedger edge cases (br-w5phh) ─────────────────────────

    #[test]
    fn ledger_all_returns_oldest_first() {
        let mut ledger = EvidenceLedger::new(100);
        let core = default_liveness_core();
        for i in 0_i64..5 {
            let subject = format!("Agent{i}");
            ledger.record(&DecisionBuilder {
                subsystem: AtcSubsystem::Liveness,
                decision_class: "test",
                subject: &subject,
                core: &core,
                action: LivenessAction::DeclareAlive,
                expected_loss: 1.0,
                runner_up_loss: 2.0,
                evidence_summary: "test",
                calibration_healthy: true,
                safe_mode_active: false,
                policy_id: None,
                fallback_reason: None,
                timestamp_micros: i,
            });
        }
        let ids: Vec<u64> = ledger.all().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5], "all() should return oldest first");
    }

    #[test]
    fn ledger_latest_id_when_empty() {
        let ledger = EvidenceLedger::new(100);
        assert_eq!(ledger.latest_id(), 0, "empty ledger should return 0");
    }

    #[test]
    fn format_message_with_empty_posterior() {
        let record = AtcDecisionRecord {
            id: 1,
            claim_id: "atc-claim-1".to_string(),
            evidence_id: "atc-evidence-1".to_string(),
            trace_id: "atc-trace-1".to_string(),
            timestamp_micros: 0,
            subsystem: AtcSubsystem::Liveness,
            decision_class: "test".to_string(),
            subject: "Test".to_string(),
            policy_id: None,
            posterior: vec![],
            action: "Test".to_string(),
            expected_loss: 0.0,
            runner_up_loss: 0.0,
            loss_table: Vec::new(),
            evidence_summary: "test".to_string(),
            calibration_healthy: true,
            safe_mode_active: false,
            fallback_reason: None,
        };
        let msg = record.format_message();
        assert!(
            msg.contains("Decision #1"),
            "should not panic with empty posterior"
        );
    }

    #[test]
    fn ledger_capacity_one() {
        let mut ledger = EvidenceLedger::new(1);
        let core = default_liveness_core();
        for i in 0_i64..3 {
            let subject = format!("Agent{i}");
            ledger.record(&DecisionBuilder {
                subsystem: AtcSubsystem::Liveness,
                decision_class: "test",
                subject: &subject,
                core: &core,
                action: LivenessAction::DeclareAlive,
                expected_loss: 1.0,
                runner_up_loss: 2.0,
                evidence_summary: "test",
                calibration_healthy: true,
                safe_mode_active: false,
                policy_id: None,
                fallback_reason: None,
                timestamp_micros: i,
            });
        }
        assert_eq!(
            ledger.len(),
            1,
            "capacity-1 ledger should hold only 1 record"
        );
        assert!(ledger.get(3).is_some(), "should hold the last record");
        assert!(ledger.get(1).is_none(), "first record should be evicted");
    }

    // ── AgentRhythm edge cases (br-oco5x) ────────────────────────────

    #[test]
    fn observe_out_of_order_timestamps() {
        let mut rhythm = AgentRhythm::new(60.0);
        rhythm.observe(100_000_000); // 100s
        rhythm.observe(50_000_000); // 50s (before previous!)
        // Delta should be clamped to 0 via .max(0)
        assert!(rhythm.avg_interval >= 0.0, "avg should not go negative");
        assert!(
            rhythm.var_interval >= 0.0,
            "variance should not go negative"
        );
    }

    #[test]
    fn observe_same_timestamp_twice() {
        let mut rhythm = AgentRhythm::new(60.0);
        rhythm.observe(100_000_000);
        rhythm.observe(100_000_000); // delta = 0
        assert!(rhythm.avg_interval.is_finite(), "should not produce NaN");
        assert!(rhythm.var_interval.is_finite(), "variance should be finite");
    }

    #[test]
    fn evaluate_liveness_skips_dead_agent() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("DeadAgent", "claude-code", None);
        // Force to Dead
        engine.agents.get_mut("DeadAgent").unwrap().state = LivenessState::Dead;
        for i in 0..10 {
            engine.observe_activity("DeadAgent", None, i * 60_000_000);
        }
        // Reset to Dead again (observe_activity resurrects)
        engine.agents.get_mut("DeadAgent").unwrap().state = LivenessState::Dead;

        let now = 9 * 60_000_000 + 600_000_000;
        let evaluation = engine.evaluate_liveness(now);
        assert!(
            !evaluation
                .actions
                .iter()
                .any(|(name, _)| name == "DeadAgent"),
            "should skip Dead agents"
        );
    }

    #[test]
    fn observe_activity_unregistered_agent_ignored() {
        let mut engine = AtcEngine::new_for_testing();
        // Don't register "Ghost" — just observe activity
        engine.observe_activity("Ghost", None, 1_000_000);
        assert!(
            engine.agent_liveness("Ghost").is_none(),
            "unregistered agent should not be auto-created"
        );
    }

    // ── Martingale edge cases (br-ems9z) ─────────────────────────────

    #[test]
    fn drift_sources_empty_when_well_calibrated() {
        let monitor = EProcessMonitor::new(0.85, 20.0);
        let sources = monitor.drift_sources();
        assert!(sources.is_empty(), "no observations → no drift sources");
    }

    #[test]
    fn cusum_recent_changes_ordering() {
        let mut cusum = CusumDetector::new(0.15, 3.0, 0.1);
        // Trigger 3 degradation detections by feeding errors in bursts
        for burst in 0..3 {
            for i in 0..50 {
                let ts = (burst * 100 + i) * 1_000_000;
                cusum.update(true, ts);
            }
        }
        let recent: Vec<_> = cusum.recent_changes(2).collect();
        assert!(recent.len() <= 2, "should return at most 2");
        if recent.len() == 2 {
            assert!(
                recent[0].timestamp >= recent[1].timestamp,
                "recent_changes should return newest first"
            );
        }
    }

    #[test]
    fn calibration_guard_dual_alert() {
        let mut guard = CalibrationGuard::new(20);
        // Both eprocess AND cusum in alert state
        let mut eprocess = EProcessMonitor::new(0.85, 20.0);
        for _ in 0..200 {
            eprocess.update(false, AtcSubsystem::Liveness, None);
        }
        let mut cusum = CusumDetector::new(0.15, 5.0, 0.1);
        for i in 0..100 {
            cusum.update(true, i * 1_000_000);
        }
        assert!(eprocess.miscalibrated());
        assert!(cusum.degradation_detected());

        guard.update(&eprocess, &cusum, false, 1_000_000);
        assert!(
            guard.is_safe_mode(),
            "both signals should trigger safe mode"
        );

        // Recovery requires BOTH to clear
        let healthy_ep = EProcessMonitor::new(0.85, 20.0);
        // cusum still degraded → should NOT exit
        for i in 0..25 {
            guard.update(&healthy_ep, &cusum, true, (i + 2) * 1_000_000);
        }
        assert!(
            guard.is_safe_mode(),
            "should stay in safe mode while cusum degraded"
        );
    }

    #[test]
    fn eprocess_target_coverage_one() {
        // alpha = 0.0 edge case
        let mut monitor = EProcessMonitor::new(1.0, 20.0);
        monitor.update(true, AtcSubsystem::Liveness, None);
        monitor.update(false, AtcSubsystem::Liveness, None);
        assert!(
            monitor.e_value().is_finite(),
            "should handle alpha=0 without panic"
        );
    }

    #[test]
    fn eprocess_target_coverage_zero() {
        // alpha = 1.0 edge case
        let mut monitor = EProcessMonitor::new(0.0, 20.0);
        monitor.update(true, AtcSubsystem::Liveness, None);
        monitor.update(false, AtcSubsystem::Liveness, None);
        assert!(
            monitor.e_value().is_finite(),
            "should handle alpha=1 without panic"
        );
    }

    #[test]
    fn regret_tracker_zero_capacity() {
        let mut tracker = RegretTracker::new(0);
        // Should not panic
        tracker.record_outcome(1, "A", 5.0, "B", 0.0, 1);
        assert_eq!(tracker.outcome_count(), 1);
        assert!((tracker.average_regret() - 5.0).abs() < f64::EPSILON);
    }

    // ── SessionSummary + LoadRouter edge cases (br-kgew5) ────────────

    #[test]
    fn absorb_message_received() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::MessageReceived {
            agent: "BlueFox".to_string(),
            timestamp_micros: 1_000_000,
        });
        assert_eq!(summary.messages_received, 1);
        assert!(summary.active_agents.contains("BlueFox"));
    }

    #[test]
    fn absorb_with_timestamp_zero() {
        let mut summary = SessionSummary::default();
        summary.absorb(&SynthesisEvent::MessageSent {
            from: "A".to_string(),
            to: vec!["B".to_string()],
            thread_id: None,
            timestamp_micros: 0,
        });
        assert_eq!(summary.first_event_ts, 0, "timestamp 0 should be accepted");
        assert_eq!(summary.last_event_ts, 0);
    }

    #[test]
    fn select_route_empty_agents() {
        let agents: HashMap<String, AgentLoadModel> = HashMap::new();
        let target = select_route_target(&agents, "Requester", 0.1);
        assert!(target.is_none(), "empty map should return None");
    }

    #[test]
    fn load_model_zero_interval() {
        let mut model = AgentLoadModel::new();
        model.observe_activity(10, 0.0); // zero interval
        // Should not panic or produce NaN
        assert!(model.throughput_ewma.is_finite());
    }

    #[test]
    fn pid_negative_error_decreases_value() {
        let mut pid = PidState::new(10.0);
        for _ in 0..50 {
            pid.update(-1.0, 1.0);
        }
        assert!(
            pid.current_value < 10.0,
            "negative error should decrease value"
        );
    }

    #[test]
    fn pid_zero_dt_no_panic() {
        let mut pid = PidState::new(10.0);
        let val = pid.update(1.0, 0.0);
        assert!(val.is_finite(), "dt=0 should not cause panic or NaN");
    }

    #[test]
    fn vcg_three_participants() {
        let participants = vec![
            ConflictParticipant {
                agent: "A".to_string(),
                remaining_tasks: 1,
                estimated_completion_mins: 10,
                reservation_age_micros: 0,
            },
            ConflictParticipant {
                agent: "B".to_string(),
                remaining_tasks: 5,
                estimated_completion_mins: 30,
                reservation_age_micros: 0,
            },
            ConflictParticipant {
                agent: "C".to_string(),
                remaining_tasks: 10,
                estimated_completion_mins: 60,
                reservation_age_micros: 0,
            },
        ];
        let priorities = vcg_priority(&participants);
        assert_eq!(priorities.len(), 3);
        // A's externality = B_cost + C_cost = (5*30/60) + (10*60/60) = 2.5 + 10 = 12.5
        // B's externality = A_cost + C_cost = (1*10/60) + (10*60/60) = 0.167 + 10 = 10.167
        // C's externality = A_cost + B_cost = (1*10/60) + (5*30/60) = 0.167 + 2.5 = 2.667
        // A has highest externality → should yield first
        assert_eq!(
            priorities[0].0, "A",
            "A should yield first (highest externality)"
        );
    }

    #[test]
    fn probe_gain_binary_posterior() {
        let binary = vec![(LivenessState::Alive, 0.5), (LivenessState::Dead, 0.5)];
        let gain = probe_information_gain(&binary);
        // Binary entropy at p=0.5 = ln(2) ≈ 0.693
        assert!(
            (gain - 2.0_f64.ln()).abs() < 0.01,
            "should be ln(2) for binary uniform"
        );
    }

    #[test]
    fn littles_law_zero_arrival_nonzero_queue() {
        assert!(
            !littles_law_consistent(10.0, 0.0, 5.0, 0.2),
            "nonzero queue with zero arrival should be inconsistent"
        );
    }

    #[test]
    fn kingman_lower_cv_means_shorter_wait() {
        let det = kingman_wait_time(0.5, 1.0, 0.0, 0.0); // deterministic
        let var = kingman_wait_time(0.5, 1.0, 1.0, 1.0); // variable
        assert!(
            det < var,
            "deterministic service should have shorter wait: {det} vs {var}"
        );
    }
}

// ══════════════════════════════════════════════════════════════════════
// ALIEN-ARTIFACT ENHANCEMENTS — Tracks 16–21
// ══════════════════════════════════════════════════════════════════════

// ── Track 16: Regret → PID → Loss Matrix Feedback Loop ──────────────

/// Maintains a PID controller per (action, state) pair in a loss matrix.
#[derive(Debug)]
pub struct LossMatrixTuner<A: AtcAction, S: AtcState> {
    pids: HashMap<(A, S), PidState>,
    regret_accum: HashMap<(A, S), (f64, u64)>,
    update_interval: u64,
    decisions_since_update: u64,
}

impl<A: AtcAction, S: AtcState> LossMatrixTuner<A, S> {
    #[must_use]
    pub fn from_core(core: &DecisionCore<S, A>, update_interval: u64) -> Self {
        let mut pids = HashMap::new();
        for &action in &core.actions {
            for &(state, _) in core.posterior() {
                let loss = core.loss_entry(action, state);
                pids.insert((action, state), PidState::new(loss));
            }
        }
        Self {
            pids,
            regret_accum: HashMap::new(),
            update_interval: update_interval.max(1),
            decisions_since_update: 0,
        }
    }

    pub fn record_outcome(&mut self, action: A, true_state: S, regret: f64) {
        let entry = self
            .regret_accum
            .entry((action, true_state))
            .or_insert((0.0, 0));
        entry.0 += regret;
        entry.1 += 1;
        self.decisions_since_update += 1;
    }

    pub fn maybe_update(&mut self, core: &mut DecisionCore<S, A>) -> bool {
        if self.decisions_since_update < self.update_interval {
            return false;
        }
        self.decisions_since_update = 0;
        let dt = 1.0;
        let mut any_changed = false;
        for ((action, state), pid) in &mut self.pids {
            let (total_regret, count) = self
                .regret_accum
                .get(&(*action, *state))
                .copied()
                .unwrap_or((0.0, 0));
            if count == 0 {
                continue;
            }
            let avg_regret = total_regret / u64_to_f64(count);
            let new_loss = pid.update(avg_regret, dt);
            core.set_loss_entry(*action, *state, new_loss);
            any_changed = true;
        }
        self.regret_accum.clear();
        any_changed
    }
}

// ── Track 17: Conformal Prediction Sets for ATC Decisions ───────────

#[derive(Debug, Clone)]
pub struct AtcConformalSet {
    pub sets: HashMap<AtcSubsystem, SubsystemConformal>,
}

#[derive(Debug, Clone)]
pub struct SubsystemConformal {
    scores: VecDeque<f64>,
    capacity: usize,
    coverage: f64,
}

impl SubsystemConformal {
    fn new(capacity: usize, coverage: f64) -> Self {
        Self {
            scores: VecDeque::with_capacity(capacity),
            capacity,
            coverage,
        }
    }

    pub fn observe(&mut self, predicted_loss: f64, actual_loss: f64) {
        let score = (predicted_loss - actual_loss).abs();
        if self.scores.len() >= self.capacity {
            self.scores.pop_front();
        }
        self.scores.push_back(score);
    }

    #[must_use]
    pub fn interval_width(&self) -> Option<f64> {
        if self.scores.len() < 5 {
            return None;
        }
        let mut sorted: Vec<f64> = self.scores.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        // Quantile index at configured coverage level
        let raw_idx = (self.coverage * usize_to_f64(sorted.len())).ceil();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let idx = (raw_idx as usize).min(sorted.len().saturating_sub(1));
        Some(sorted[idx])
    }

    #[must_use]
    pub fn is_uncertain(&self, max_possible_loss: f64) -> bool {
        // Uncertainty threshold is 20% of the maximum possible loss
        self.interval_width()
            .is_some_and(|w| w > max_possible_loss * 0.20)
    }
}

impl AtcConformalSet {
    #[must_use]
    pub fn new(capacity: usize, coverage: f64) -> Self {
        let mut sets = HashMap::new();
        for sub in [
            AtcSubsystem::Liveness,
            AtcSubsystem::Conflict,
            AtcSubsystem::LoadRouting,
            AtcSubsystem::Synthesis,
            AtcSubsystem::Calibration,
        ] {
            sets.insert(sub, SubsystemConformal::new(capacity, coverage));
        }
        Self { sets }
    }

    pub fn observe(&mut self, subsystem: AtcSubsystem, predicted_loss: f64, actual_loss: f64) {
        if let Some(sc) = self.sets.get_mut(&subsystem) {
            sc.observe(predicted_loss, actual_loss);
        }
    }

    #[must_use]
    pub fn is_uncertain(&self, subsystem: AtcSubsystem, max_possible_loss: f64) -> bool {
        self.sets
            .get(&subsystem)
            .is_some_and(|sc| sc.is_uncertain(max_possible_loss))
    }
}

// ── Track 18: Hierarchical Bayesian Agent Population Model ──────────

#[derive(Debug, Clone)]
pub struct HierarchicalAgentModel {
    populations: HashMap<String, PopulationStats>,
}

#[derive(Debug, Clone)]
pub struct PopulationStats {
    pub mean: f64,
    pub variance: f64,
    pub n: f64,
    pub agent_count: u64,
}

impl PopulationStats {
    fn new(prior_mean_secs: f64) -> Self {
        let prior_mean = prior_mean_secs * 1_000_000.0;
        Self {
            mean: prior_mean,
            variance: (prior_mean * 0.5).powi(2),
            n: 3.0,
            agent_count: 0,
        }
    }

    fn absorb_agent(&mut self, agent_avg: f64, agent_var: f64, agent_n: u64) {
        if agent_n == 0 {
            return;
        }
        let n_agent = u64_to_f64(agent_n);
        let total_n = self.n + n_agent;
        let delta = agent_avg - self.mean;
        self.mean += delta * n_agent / total_n;
        self.variance = (self.variance.mul_add(self.n, agent_var * n_agent)
            + (delta * delta * self.n * n_agent / total_n))
            / total_n;
        self.n = total_n;
        self.agent_count += 1;
    }

    #[must_use]
    const fn derive_prior(&self) -> (f64, f64) {
        // Use manual max instead of f64::max() for const context.
        let v = if self.variance > 1.0 {
            self.variance
        } else {
            1.0
        };
        (self.mean, v)
    }
}

impl HierarchicalAgentModel {
    #[must_use]
    pub fn new() -> Self {
        let mut populations = HashMap::new();
        for (program, secs) in [
            ("claude-code", 60.0),
            ("codex-cli", 120.0),
            ("gemini-cli", 120.0),
            ("copilot-cli", 120.0),
            ("unknown", 300.0),
        ] {
            populations.insert(program.to_string(), PopulationStats::new(secs));
        }
        Self { populations }
    }

    fn canonical_program(program: &str) -> &'static str {
        match program.to_ascii_lowercase().as_str() {
            "claude-code" | "claude_code" => "claude-code",
            "codex-cli" | "codex_cli" | "codex" => "codex-cli",
            "gemini-cli" | "gemini_cli" | "gemini" => "gemini-cli",
            "copilot-cli" | "copilot_cli" | "copilot" => "copilot-cli",
            _ => "unknown",
        }
    }

    #[must_use]
    pub fn prior_for(&self, program: &str) -> (f64, f64) {
        let key = Self::canonical_program(program);
        self.populations.get(key).map_or_else(
            || {
                let default_mean = 300.0 * 1_000_000.0;
                (default_mean, (default_mean * 0.5).powi(2))
            },
            PopulationStats::derive_prior,
        )
    }

    pub fn absorb_agent(&mut self, program: &str, rhythm: &AgentRhythm) {
        let key = Self::canonical_program(program).to_string();
        let stats = self
            .populations
            .entry(key)
            .or_insert_with(|| PopulationStats::new(300.0));
        stats.absorb_agent(
            rhythm.avg_interval,
            rhythm.var_interval,
            rhythm.observation_count,
        );
    }

    #[must_use]
    pub fn create_rhythm(&self, program: &str) -> AgentRhythm {
        let (mean, var) = self.prior_for(program);
        let mut rhythm = AgentRhythm::new(mean / 1_000_000.0);
        rhythm.var_interval = var;
        rhythm
    }
}

impl Default for HierarchicalAgentModel {
    fn default() -> Self {
        Self::new()
    }
}

// ── Track 19: Contextual Bandits for Adaptive Thresholds ────────────

/// Thompson-sampling-inspired adaptive suspicion threshold per agent.
/// Maintains a Beta(α, β) posterior for the true-positive rate.
#[derive(Debug, Clone)]
pub struct AdaptiveThreshold {
    alpha: f64,
    beta_param: f64,
    base_k: f64,
    min_k: f64,
    max_k: f64,
}

impl AdaptiveThreshold {
    #[must_use]
    pub const fn new(base_k: f64) -> Self {
        Self {
            alpha: 2.0,
            beta_param: 2.0,
            base_k,
            min_k: 1.5,
            max_k: 5.0,
        }
    }

    pub fn record_outcome(&mut self, true_positive: bool) {
        if true_positive {
            self.alpha += 1.0;
        } else {
            self.beta_param += 1.0;
        }
    }

    #[must_use]
    pub fn effective_k(&self) -> f64 {
        let precision = self.alpha / (self.alpha + self.beta_param);
        (0.5 - precision)
            .mul_add(self.max_k - self.min_k, self.base_k)
            .clamp(self.min_k, self.max_k)
    }

    #[must_use]
    pub fn precision_estimate(&self) -> f64 {
        self.alpha / (self.alpha + self.beta_param)
    }

    #[must_use]
    pub fn observation_count(&self) -> u64 {
        // Subtract the 4 pseudo-counts from the prior
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            (self.alpha + self.beta_param - 4.0).max(0.0) as u64
        }
    }
}

// ── Track 20: Submodular Probe Scheduling ───────────────────────────

#[must_use]
pub fn submodular_probe_schedule<S: BuildHasher>(
    agents: &HashMap<String, AgentLivenessEntry, S>,
    max_probes: usize,
    recency_decay: f64,
    now_micros: i64,
) -> Vec<(String, f64)> {
    if agents.is_empty() || max_probes == 0 {
        return Vec::new();
    }

    let mut candidates: Vec<(String, f64)> = Vec::with_capacity(max_probes);
    let mut agent_names: Vec<&String> = agents.keys().collect();
    agent_names.sort();
    for name in agent_names {
        let Some(entry) = agents.get(name) else {
            continue;
        };
        if name.as_str() == ATC_AGENT_NAME || entry.state == LivenessState::Dead {
            continue;
        }
        let gain = {
            let base_gain = probe_information_gain(entry.core.posterior());
            let time_since_probe = if entry.probe_sent_at > 0 {
                nonnegative_i64_to_f64(now_micros.saturating_sub(entry.probe_sent_at).max(0))
            } else {
                1_000_000_000.0
            };
            let recency = 1.0 - (-time_since_probe / (recency_decay * 1_000_000.0)).exp();
            base_gain * recency.max(0.01)
        };
        if gain <= 0.001 {
            continue;
        }
        let insert_at = candidates.partition_point(|(existing_name, existing_gain)| {
            match existing_gain.total_cmp(&gain) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => existing_name.as_str() <= name.as_str(),
                std::cmp::Ordering::Less => false,
            }
        });
        if insert_at >= max_probes {
            continue;
        }
        candidates.insert(insert_at, (name.clone(), gain));
        if candidates.len() > max_probes {
            candidates.pop();
        }
    }

    candidates
}

#[derive(Debug, Clone)]
struct AtcProbeCandidate {
    pub agent: String,
    pub gain_per_micro: f64,
}

#[must_use]
fn budgeted_probe_schedule<S: BuildHasher>(
    agents: &HashMap<String, AgentLivenessEntry, S>,
    excluded_agents: &HashSet<String>,
    policy: &AtcLivenessPolicyArtifact,
    mode: AtcBudgetMode,
    hard_probe_limit: usize,
    max_budget_micros: u64,
    estimated_probe_cost_micros: u64,
    now_micros: i64,
) -> Vec<AtcProbeCandidate> {
    if agents.is_empty() || max_budget_micros == 0 {
        return Vec::new();
    }

    let max_probes = policy.max_probes(mode).min(hard_probe_limit);
    if max_probes == 0 {
        return Vec::new();
    }

    let schedule = submodular_probe_schedule(
        agents,
        max_probes,
        policy.probe_recency_decay_secs,
        now_micros,
    );
    let probe_cost = estimated_probe_cost_micros.max(1);
    let budgeted_probe_count =
        usize::try_from((max_budget_micros / probe_cost).max(1)).unwrap_or(max_probes);
    let mut candidates = Vec::new();
    let mut spent_budget = 0_u64;

    for (agent, estimated_gain) in schedule {
        if excluded_agents.contains(&agent) || estimated_gain < policy.probe_gain_floor {
            continue;
        }
        if candidates.len() >= max_probes || candidates.len() >= budgeted_probe_count {
            break;
        }
        if spent_budget.saturating_add(probe_cost) > max_budget_micros {
            break;
        }
        spent_budget = spent_budget.saturating_add(probe_cost);
        candidates.push(AtcProbeCandidate {
            agent,
            gain_per_micro: estimated_gain / u64_to_f64(probe_cost),
        });
    }
    candidates
}

// ── Track 21: Survival Analysis for Agent Liveness ──────────────────

/// Kaplan-Meier survival estimator for agent silence durations.
#[derive(Debug, Clone)]
pub struct KaplanMeierEstimator {
    observations: VecDeque<(i64, bool)>,
    capacity: usize,
}

impl KaplanMeierEstimator {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            observations: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
        }
    }

    pub fn observe(&mut self, duration_micros: i64, is_death: bool) {
        if self.observations.len() >= self.capacity {
            self.observations.pop_front();
        }
        self.observations.push_back((duration_micros, is_death));
    }

    #[must_use]
    pub fn survival_probability(&self, t_micros: i64) -> f64 {
        if self.observations.is_empty() {
            return 1.0;
        }
        let mut sorted: Vec<(i64, bool)> = self.observations.iter().copied().collect();
        sorted.sort_by_key(|(d, _)| *d);

        let mut s = 1.0;
        let mut at_risk = usize_to_f64(sorted.len());

        for &(duration, is_death) in &sorted {
            if duration > t_micros {
                break;
            }
            if is_death && at_risk > 0.0 {
                s *= 1.0 - (1.0 / at_risk);
            }
            at_risk -= 1.0;
        }
        s.max(0.0)
    }

    #[must_use]
    pub fn hazard_rate(&self, t_micros: i64, window_micros: i64) -> f64 {
        let s_t = self.survival_probability(t_micros);
        let s_t_plus = self.survival_probability(t_micros + window_micros);
        if s_t <= 0.0 {
            return 1.0;
        }
        let window_secs = nonnegative_i64_to_f64(window_micros) / 1_000_000.0;
        if window_secs <= 0.0 {
            return 0.0;
        }
        (s_t - s_t_plus) / (s_t * window_secs)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.observations.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.observations.is_empty()
    }
}

// ── Global ATC Engine Singleton ─────────────────────────────────────

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

static ATC_ENGINE: OnceLock<Mutex<AtcEngine>> = OnceLock::new();
// The public server API supports sequential mailbox lifetimes in one process.
// Keep policy and its file authority together, and replace them with the engine.
// Lock order is ENGINE -> WRITE_POLICY. File operations retain an immutable
// lifetime and perform I/O without either global mutex.
static ATC_WRITE_POLICY: Mutex<Option<Arc<AtcWritePolicy>>> = Mutex::new(None);
static ATC_POPULATION: OnceLock<Mutex<HierarchicalAgentModel>> = OnceLock::new();
static ATC_CONFORMAL: OnceLock<Mutex<AtcConformalSet>> = OnceLock::new();
static ATC_THRESHOLDS: OnceLock<Mutex<HashMap<String, AdaptiveThreshold>>> = OnceLock::new();
static ATC_SURVIVAL: OnceLock<Mutex<HashMap<String, KaplanMeierEstimator>>> = OnceLock::new();
static ATC_LIVENESS_TUNER: OnceLock<Mutex<LossMatrixTuner<LivenessAction, LivenessState>>> =
    OnceLock::new();

struct AtcWritePolicy {
    mode: mcp_agent_mail_core::AtcWriteMode,
    kill_switch_path: std::path::PathBuf,
    kill_switch_active: AtomicBool,
}

impl AtcWritePolicy {
    fn effective_mode(&self) -> mcp_agent_mail_core::AtcWriteMode {
        if self.kill_switch_active.load(AtomicOrdering::Acquire) {
            mcp_agent_mail_core::AtcWriteMode::Off
        } else {
            self.mode
        }
    }
}

fn replace_global_atc_engine(config: &mcp_agent_mail_core::Config) {
    let atc_config = AtcEngine::config_from_env(config);
    let engine_lock = ATC_ENGINE.get_or_init(|| Mutex::new(AtcEngine::new(atc_config.clone())));
    // Construction may emit diagnostics. Never invoke subscribers under either
    // mutex, where a subscriber inspecting the current policy would deadlock.
    let fresh_engine = AtcEngine::new(atc_config);
    let fresh_policy = Arc::new(AtcWritePolicy {
        mode: config.atc_write_mode,
        kill_switch_path: config.storage_root.join(".atc_kill_switch"),
        // New state has no permission to write until its own marker is read.
        kill_switch_active: AtomicBool::new(true),
    });
    {
        let mut engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut policy = ATC_WRITE_POLICY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *engine = fresh_engine;
        *policy = Some(Arc::clone(&fresh_policy));
        mcp_agent_mail_core::global_metrics()
            .atc
            .set_kill_switch_enabled(true);
        // Both states were replaced wholesale; a failed previous lifetime supplies
        // no authority, but its poison flags do not invalidate this complete reset.
        engine_lock.clear_poison();
        ATC_WRITE_POLICY.clear_poison();
    }
    // A slow filesystem must not stall observers holding the engine mutex.
    // Initial observation is not a change from a previous lifetime's marker.
    let _ = refresh_kill_switch_policy(&fresh_policy);
}

fn current_adaptive_threshold_k(agent_name: &str) -> Option<f64> {
    ATC_THRESHOLDS
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|thresholds| {
            thresholds
                .get(agent_name)
                .map(AdaptiveThreshold::effective_k)
        })
}

#[derive(Debug, Clone)]
pub enum ReplayEvent {
    Decision(AtcDecisionRecord),
    Feedback {
        decision_id: u64,
        actual_loss: f64,
    },
    Activity(SynthesisEvent),
    Tick {
        total_micros: u64,
        tick_budget_micros: u64,
        utilization_ratio: f64,
        budget_exceeded: bool,
        baseline_probe_limit: usize,
    },
}

impl AtcEngine {
    /// Replay historical events to seamlessly reconstruct Bayesian posteriors, Conformal bounds,
    /// and PI Control Theory states without amnesia after a server restart.
    pub fn replay_from_ledger(&mut self, events: impl IntoIterator<Item = ReplayEvent>) {
        for event in events {
            match event {
                ReplayEvent::Decision(record) => {
                    if record.subsystem == AtcSubsystem::Liveness {
                        if let Some(entry) = self.agents.get_mut(&record.subject) {
                            let parsed_posterior: Vec<(LivenessState, f64)> = record
                                .posterior
                                .iter()
                                .filter_map(|(s, p)| {
                                    let state = match s.as_str() {
                                        "Alive" => LivenessState::Alive,
                                        "Flaky" => LivenessState::Flaky,
                                        "Dead" => LivenessState::Dead,
                                        _ => return None,
                                    };
                                    Some((state, *p))
                                })
                                .collect();
                            entry.core.posterior = parsed_posterior;
                        }
                    }
                    self.ledger.insert_raw(record);
                }
                ReplayEvent::Feedback {
                    decision_id,
                    actual_loss,
                } => {
                    if let Some(record) = self.ledger.get(decision_id).cloned() {
                        if let Some(conformal_lock) = ATC_CONFORMAL.get() {
                            if let Ok(mut conformal) = conformal_lock.lock() {
                                conformal.observe(
                                    record.subsystem,
                                    record.expected_loss,
                                    actual_loss,
                                );
                            }
                        }
                    }
                }
                ReplayEvent::Activity(synthesis_event) => {
                    self.session_summary.absorb(&synthesis_event);
                    match synthesis_event {
                        SynthesisEvent::MessageSent {
                            ref from,
                            timestamp_micros,
                            ..
                        } => {
                            self.observe_activity(from, None, timestamp_micros);
                        }
                        SynthesisEvent::MessageReceived {
                            ref agent,
                            timestamp_micros,
                        } => {
                            self.observe_activity(agent, None, timestamp_micros);
                        }
                        SynthesisEvent::ReservationGranted {
                            ref agent,
                            timestamp_micros,
                        } => {
                            self.observe_activity(agent, None, timestamp_micros);
                        }
                        SynthesisEvent::ReservationReleased {
                            ref agent,
                            timestamp_micros,
                        } => {
                            self.observe_activity(agent, None, timestamp_micros);
                        }
                        SynthesisEvent::ReservationRenewed {
                            ref agent,
                            timestamp_micros,
                        } => {
                            self.observe_activity(agent, None, timestamp_micros);
                        }
                        SynthesisEvent::ReservationForceReleased {
                            ref agent,
                            timestamp_micros,
                        } => {
                            self.observe_activity(agent, None, timestamp_micros);
                        }
                        _ => {}
                    }
                }
                ReplayEvent::Tick {
                    total_micros,
                    tick_budget_micros,
                    utilization_ratio,
                    budget_exceeded,
                    baseline_probe_limit,
                } => {
                    self.slow_controller.note_tick(
                        total_micros,
                        tick_budget_micros,
                        utilization_ratio,
                        budget_exceeded,
                        baseline_probe_limit,
                    );
                }
            }
        }
    }

    /// Build an `AtcConfig` from the core `Config` env vars.
    #[must_use]
    pub fn config_from_env(config: &mcp_agent_mail_core::Config) -> AtcConfig {
        AtcConfig {
            enabled: config.atc_enabled,
            policy_bundle_path: mcp_agent_mail_core::config::atc_policy_bundle_path(),
            probe_interval_micros: i64::try_from(config.atc_probe_interval_secs)
                .unwrap_or(120)
                .saturating_mul(1_000_000),
            advisory_cooldown_micros: i64::try_from(config.atc_advisory_cooldown_secs)
                .unwrap_or(300)
                .saturating_mul(1_000_000),
            summary_interval_micros: i64::try_from(config.atc_summary_interval_secs)
                .unwrap_or(300)
                .saturating_mul(1_000_000),
            safe_mode_recovery_count: config.atc_safe_mode_recovery_count,
            eprocess_alert_threshold: config.atc_eprocess_threshold,
            cusum_threshold: config.atc_cusum_threshold,
            cusum_delta: config.atc_cusum_delta,
            ledger_capacity: config.atc_ledger_capacity,
            max_tracked_agents: mcp_agent_mail_core::config::atc_population_limit(),
            tick_budget_micros: 5_000,
            suspicion_k: config.atc_suspicion_k,
        }
    }
}

/// Initialize the global ATC engine and policy for this server lifetime.
pub fn init_global_atc(config: &mcp_agent_mail_core::Config) {
    replace_global_atc_engine(config);

    let population_lock = ATC_POPULATION.get_or_init(|| Mutex::new(HierarchicalAgentModel::new()));
    *population_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = HierarchicalAgentModel::new();

    let conformal_lock = ATC_CONFORMAL.get_or_init(|| Mutex::new(AtcConformalSet::new(200, 0.90)));
    *conformal_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = AtcConformalSet::new(200, 0.90);

    let thresholds_lock = ATC_THRESHOLDS.get_or_init(|| Mutex::new(HashMap::new()));
    thresholds_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    let survival_lock = ATC_SURVIVAL.get_or_init(|| Mutex::new(HashMap::new()));
    survival_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    let tuner_lock = ATC_LIVENESS_TUNER
        .get_or_init(|| Mutex::new(LossMatrixTuner::from_core(&default_liveness_core(), 50)));
    *tuner_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        LossMatrixTuner::from_core(&default_liveness_core(), 50);
}

/// Whether the global ATC is initialized and enabled.
#[must_use]
pub fn atc_enabled() -> bool {
    ATC_ENGINE
        .get()
        .and_then(|m| m.lock().ok())
        .is_some_and(|e| e.enabled())
}

/// Recheck mandatory coverage before admitting a queued reservation release.
///
/// A capacity refusal completed before this check invalidates release authority
/// even if the effect was planned earlier. The engine lock is released before
/// runtime work begins. Optional policy fallback remains a planning decision;
/// unavailable or incomplete agent/conflict coverage always refuses execution
/// admission, independently of the policy's optional fallback guard.
#[allow(clippy::redundant_pub_crate)]
#[cfg(test)]
pub(crate) fn atc_release_capacity_admission() -> Result<(), &'static str> {
    release_capacity_admission_from_engine(ATC_ENGINE.get())
}

#[cfg(test)]
fn release_capacity_admission_from_engine(
    engine_lock: Option<&Mutex<AtcEngine>>,
) -> Result<(), &'static str> {
    lock_release_engine(engine_lock).map(|_| ())
}

fn lock_release_engine(
    engine_lock: Option<&Mutex<AtcEngine>>,
) -> Result<MutexGuard<'_, AtcEngine>, &'static str> {
    let engine_lock = engine_lock.ok_or("agent_coverage_unavailable")?;
    let engine = engine_lock
        .lock()
        .map_err(|_| "agent_coverage_unavailable")?;
    if !engine.enabled() {
        return Err("agent_coverage_unavailable");
    }
    if let Some(reason) = engine.capacity_guard_reason() {
        return Err(reason);
    }
    Ok(engine)
}

pub(super) fn atc_release_effect_admission(effect: &AtcEffectPlan) -> Result<i64, &'static str> {
    let engine = lock_release_engine(ATC_ENGINE.get())?;
    let last_activity = engine.release_effect_admission(effect)?;
    // Match planning's ENGINE -> CONFORMAL ordering. New uncertainty can arrive
    // after planning without changing the agent's stored Dead classification.
    // An unavailable calibration observation grants no execution permission.
    let conformal = ATC_CONFORMAL
        .get()
        .ok_or("release_calibration_unavailable")?
        .lock()
        .map_err(|_| "release_calibration_unavailable")?;
    if conformal.is_uncertain(
        AtcSubsystem::Liveness,
        engine.liveness_core.max_possible_loss(),
    ) {
        return Err("conformal_uncertainty");
    }
    Ok(last_activity)
}

/// Seed strong silence evidence, then use the real planner and public delivery
/// boundary. Callers hold `GLOBAL_ATC_TEST_LOCK` and reset before invoking this.
#[cfg(test)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn planned_release_for_test(
    agent: &str,
    project: &str,
    last_activity: i64,
) -> AtcEffectPlan {
    {
        let mut engine = ATC_ENGINE
            .get()
            .expect("engine initialized")
            .lock()
            .unwrap();
        // Exercise release authority, not host scheduling: the production 5 ms
        // budget can make a slow test tick revoke its own planned release before
        // the executor checks it. Keep the real controller and admission gates,
        // with enough fixture-only slack for an overloaded CI worker.
        engine.config.tick_budget_micros = 60_000_000;
        engine.register_agent(agent, "codex-cli", Some(project));
        engine.observe_activity(agent, Some(project), last_activity);
        let entry = engine
            .agents
            .get_mut(agent)
            .expect("tracked release target");
        for _ in 0..30 {
            entry.core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }
    }
    for step in 1..=4 {
        if let Some(report) = crate::atc::atc_tick_report(last_activity + step * 600_000_000)
            && let Some(effect) = report.effects.into_iter().find(|effect| {
                effect.agent == agent && effect.kind == "release_reservations_requested"
            })
        {
            return effect;
        }
    }
    panic!("real planner did not propose release for {agent}");
}

/// Record an agent registration in the ATC.
pub fn atc_register_agent(name: &str, program: &str) {
    atc_register_agent_with_project(name, program, None);
}

/// Record an agent registration in the ATC with optional project routing metadata.
pub fn atc_register_agent_with_project(name: &str, program: &str, project_key: Option<&str>) {
    let Some(engine) = ATC_ENGINE.get() else {
        return;
    };
    let Ok(mut e) = engine.lock() else {
        return;
    };
    if !e.enabled() {
        return;
    }
    if e.register_agent(name, program, project_key) {
        e.ensure_adaptive_threshold(name);
    }
}

/// Record agent activity (tool call, message, etc.) in the ATC.
pub fn atc_observe_activity(agent: &str, timestamp_micros: i64) {
    atc_observe_activity_with_project(agent, None, timestamp_micros);
}

/// Record agent activity (tool call, message, etc.) in the ATC with optional project metadata.
pub fn atc_observe_activity_with_project(
    agent: &str,
    project_key: Option<&str>,
    timestamp_micros: i64,
) {
    if agent.trim().is_empty() || agent == ATC_AGENT_NAME || timestamp_micros <= 0 {
        return;
    }
    let Some(engine) = ATC_ENGINE.get() else {
        return;
    };
    let Ok(mut e) = engine.lock() else {
        return;
    };
    if !e.enabled() {
        return;
    }
    if !e.agents.contains_key(agent) {
        // Tool-call activity frequently arrives after ATC startup for agents
        // that were registered in a previous process lifetime. Auto-register
        // unknown agents so liveness tracking can start from the first signal.
        if !e.register_agent(agent, "unknown-tool", project_key) {
            return;
        }
    }
    e.ensure_adaptive_threshold(agent);
    e.observe_activity(agent, project_key, timestamp_micros);
}

/// Merge an authoritative agent snapshot into the ATC engine.
///
/// This is intentionally monotonic for `last_activity_ts`: repeated syncs from
/// the durable DB/archive must never resurrect an agent based on stale data.
pub fn atc_sync_agent_snapshot(
    name: &str,
    program: &str,
    project_key: Option<&str>,
    last_activity_ts: i64,
) {
    if name.trim().is_empty() {
        return;
    }
    let Some(engine) = ATC_ENGINE.get() else {
        return;
    };
    let Ok(mut e) = engine.lock() else {
        return;
    };
    if !e.enabled() {
        return;
    }
    let program = if program.trim().is_empty() {
        "unknown-tool"
    } else {
        program
    };
    let project_key = project_key.map(str::trim).filter(|value| !value.is_empty());
    // A queued population row can predate a live tool call from a namesake in
    // a different project. Keep the newer route and its program together.
    // A bare slug can describe multiple directories and cannot prove a rebind.
    if let Some(entry) = e.agents.get(name)
        && last_activity_ts <= e.latest_route_activity(name, entry)
        && let (Some(current), Some(incoming)) = (entry.project_key.as_deref(), project_key)
        && current != incoming
        && incoming.len() <= ATC_POPULATION_MAX_PROJECT_BYTES
    {
        return;
    }
    let prior = e.agents.get(name).map(|entry| {
        (
            entry.rhythm.last_activity_ts,
            entry.program == program,
            project_key.is_none() || entry.project_key.as_deref() == project_key,
        )
    });
    if prior.is_some_and(|(prior_ts, same_program, same_project)| {
        same_program && same_project && last_activity_ts <= prior_ts
    }) {
        return;
    }
    let prior_last_activity = prior.map_or(0, |(prior_ts, _, _)| prior_ts);
    if !e.register_agent(name, program, project_key) {
        return;
    }
    e.ensure_adaptive_threshold(name);
    if last_activity_ts > prior_last_activity {
        e.observe_activity(name, project_key, last_activity_ts);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AtcPopulationSyncStats {
    pub projects: usize,
    pub agents: usize,
    pub active_agents: usize,
}

/// Maximum number of overdue liveness reviews evaluated by one ATC tick.
///
/// Durable population hydration can legitimately seed thousands of agents at
/// once. Draining every overdue scheduler entry in one tick turns that bounded
/// snapshot into an unbounded burst of effects for the 512-entry executor
/// queue. Eight reviews per tick clears a 940-agent cold start in under 30
/// seconds at the operator's 250ms floor while leaving ample headroom for
/// probes, deadlock advisories, and HTTP/MCP work.
const MAX_LIVENESS_REVIEWS_PER_TICK: usize = 8;

/// Includes stale versions and duplicates, not just completed reviews. Heap
/// memory is separately bounded; this cap limits cleanup work in one tick.
const MAX_LIVENESS_SCHEDULE_POPS_PER_TICK: usize = 64;

/// Hydrate the ATC engine from the durable DB snapshot.
///
/// This seeds pre-existing agents on cold start and refreshes their latest
/// known activity monotonically so periodic syncs cannot regress liveness.
///
/// Only agents whose `last_active_ts` falls within the recency window are
/// hydrated. Agents that have been completely silent for longer than the
/// window would immediately appear Dead to the liveness evaluator anyway,
/// so loading them generates an O(agents) burst of tick effects on every
/// cold start without any coordination value.
// Superseded by `atc_population::atc_sync_population_from_db`, which `atc.rs`
// re-exports explicitly; that explicit re-export shadows this one from
// `pub use engine::*`, so nothing outside this file's own tests can reach it.
// Kept (not deleted) because the ATC refactor is still in flight — see GH#264.
#[allow(dead_code)]
pub fn atc_sync_population_from_db(
    pool: &mcp_agent_mail_db::DbPool,
) -> Result<AtcPopulationSyncStats, String> {
    // Knob parsing (defaults, clamps, env layering) lives in core so the
    // `am flags` registry and this hydration path cannot drift (GH#290).
    let recency_micros = i64::try_from(mcp_agent_mail_core::config::atc_population_recency_secs())
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000_000);

    let now = mcp_agent_mail_core::timestamps::now_micros();
    let recency_cutoff = now.saturating_sub(recency_micros);
    let population_limit = mcp_agent_mail_core::config::atc_population_limit();

    let cx = crate::runtime_request_cx(asupersync::Budget::INFINITE);
    let agents =
        match fastmcp_core::block_on(mcp_agent_mail_db::queries::list_atc_population_snapshot(
            &cx,
            pool,
            recency_cutoff,
            population_limit,
        )) {
            asupersync::Outcome::Ok(rows) => rows,
            asupersync::Outcome::Err(error) => return Err(error.to_string()),
            asupersync::Outcome::Cancelled(reason) => {
                return Err(format!("cancelled: {reason:?}"));
            }
            asupersync::Outcome::Panicked(payload) => {
                return Err(format!("panicked: {}", payload.message()));
            }
        };

    let mut stats = AtcPopulationSyncStats::default();
    let mut projects = HashSet::new();
    for agent in agents {
        projects.insert(agent.project_id);
        stats.agents = stats.agents.saturating_add(1);
        if agent.last_active_ts > 0 {
            stats.active_agents = stats.active_agents.saturating_add(1);
        }
        let project_key = agent.project_key.trim();
        atc_sync_agent_snapshot(
            &agent.name,
            &agent.program,
            (!project_key.is_empty()).then_some(project_key),
            agent.last_active_ts,
        );
    }
    stats.projects = projects.len();
    Ok(stats)
}

#[derive(Debug, Clone)]
pub struct AtcConflictObservation {
    pub holder: String,
    pub requested_path: String,
    pub holder_path_pattern: String,
}

fn atc_write_mode() -> mcp_agent_mail_core::AtcWriteMode {
    ATC_WRITE_POLICY
        .lock()
        .ok()
        .and_then(|policy| policy.as_ref().map(|policy| policy.effective_mode()))
        .unwrap_or(mcp_agent_mail_core::AtcWriteMode::Off)
}

/// Acquire the engine before sampling policy, so a caller that waited through
/// reinitialization cannot apply the previous lifetime's Live mode to new state.
fn atc_write_engine() -> Option<(
    MutexGuard<'static, AtcEngine>,
    mcp_agent_mail_core::AtcWriteMode,
)> {
    // Default-Off observations need no engine admission. Live/Shadow callers
    // recheck after acquiring it because a reset may have changed the policy.
    if atc_write_mode().is_off() {
        return None;
    }
    let engine = ATC_ENGINE.get()?.lock().ok()?;
    if !engine.enabled() {
        return None;
    }
    let mode = atc_write_mode();
    (!mode.is_off()).then_some((engine, mode))
}

fn refresh_kill_switch_policy(policy: &Arc<AtcWritePolicy>) -> Option<bool> {
    // A retained policy binds both observation and publication to one lifetime.
    // Refused observations cannot authorize writes. A reset can proceed while
    // the filesystem is slow without an old refresh clearing its stop signal.
    let active = policy.kill_switch_path.try_exists().unwrap_or(true);
    let was_active = policy
        .kill_switch_active
        .swap(active, AtomicOrdering::AcqRel);
    if let Ok(current) = ATC_WRITE_POLICY.lock()
        && current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, policy))
    {
        mcp_agent_mail_core::global_metrics()
            .atc
            .set_kill_switch_enabled(active);
    }
    (active != was_active).then_some(active)
}

fn log_kill_switch_change(policy: &AtcWritePolicy, change: Option<bool>) {
    let Some(active) = change else {
        return;
    };
    // Subscribers can query policy. Diagnostics run only after releasing its
    // mutex, and name the exact lifetime whose state changed.
    if active {
        let reason = std::fs::read_to_string(&policy.kill_switch_path).unwrap_or_default();
        tracing::info!(
            event = "atc.kill_switch.change",
            from_state = "disabled",
            to_state = "enabled",
            reason,
            path = ?policy.kill_switch_path,
            "ATC kill switch ACTIVATED — all experience writes suppressed"
        );
    } else {
        tracing::info!(
            event = "atc.kill_switch.change",
            from_state = "enabled",
            to_state = "disabled",
            reason = "",
            path = ?policy.kill_switch_path,
            "ATC kill switch DEACTIVATED — experience writes resume per AM_ATC_WRITE_MODE"
        );
    }
}

pub fn refresh_kill_switch() {
    let Ok(policy) = current_atc_write_policy() else {
        return;
    };
    let change = refresh_kill_switch_policy(&policy);
    log_kill_switch_change(&policy, change);
}

pub fn atc_kill_switch_active() -> bool {
    ATC_WRITE_POLICY.lock().map_or(true, |policy| {
        policy
            .as_ref()
            .is_some_and(|policy| policy.kill_switch_active.load(AtomicOrdering::Acquire))
    })
}

fn current_atc_write_policy() -> std::io::Result<Arc<AtcWritePolicy>> {
    ATC_WRITE_POLICY
        .lock()
        .map_err(|_| std::io::Error::other("ATC write policy is unavailable"))?
        .clone()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "kill switch path not initialized",
            )
        })
}

pub fn activate_kill_switch(reason: &str) -> std::io::Result<()> {
    let policy = current_atc_write_policy()?;
    std::fs::write(&policy.kill_switch_path, reason)?;
    let change = refresh_kill_switch_policy(&policy);
    tracing::info!(reason, path = ?policy.kill_switch_path, "ATC kill switch file written");
    log_kill_switch_change(&policy, change);
    Ok(())
}

pub fn deactivate_kill_switch() -> std::io::Result<()> {
    let policy = current_atc_write_policy()?;
    let removed = policy.kill_switch_path.try_exists()?;
    if removed {
        std::fs::remove_file(&policy.kill_switch_path)?;
        tracing::info!(path = ?policy.kill_switch_path, "ATC kill switch file removed");
    }
    let change = refresh_kill_switch_policy(&policy);
    log_kill_switch_change(&policy, change);
    Ok(())
}

pub fn kill_switch_status() -> serde_json::Value {
    // One snapshot prevents old-path/new-mode mixtures during a server reset.
    let policy = match ATC_WRITE_POLICY.lock() {
        Ok(policy) => policy.clone(),
        Err(_) => {
            return serde_json::json!({
                "active": true,
                "reason": "ATC write policy is unavailable",
                "path": null,
                "write_mode": "off",
                "effective_mode": "off",
            });
        }
    };
    let active = policy
        .as_ref()
        .is_some_and(|policy| policy.kill_switch_active.load(AtomicOrdering::Acquire));
    let mode = policy
        .as_ref()
        .map_or(mcp_agent_mail_core::AtcWriteMode::Off, |policy| policy.mode);
    let effective_mode = if active {
        mcp_agent_mail_core::AtcWriteMode::Off
    } else {
        mode
    };
    let reason = policy
        .as_ref()
        .and_then(|policy| std::fs::read_to_string(&policy.kill_switch_path).ok())
        .unwrap_or_default();
    serde_json::json!({
        "active": active,
        "reason": if active { reason.as_str() } else { "" },
        "path": policy.as_ref().map(|policy| policy.kill_switch_path.display().to_string()),
        "write_mode": mode.to_string(),
        "effective_mode": effective_mode.to_string(),
    })
}

pub fn atc_note_message_sent(
    from: &str,
    to: &[String],
    thread_id: Option<&str>,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("message_sent");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "message_sent",
            from,
            ?to,
            ?thread_id,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_message_sent(from, to, thread_id, timestamp_micros);
}

pub fn atc_note_message_received(agent: &str, thread_id: Option<&str>, timestamp_micros: i64) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("message_received");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "message_received",
            agent,
            ?thread_id,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_message_received(agent, thread_id, timestamp_micros);
}

pub fn atc_note_reservation_granted(
    agent: &str,
    paths: &[String],
    exclusive: bool,
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("reservation_granted");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "reservation_granted",
            agent,
            ?paths,
            exclusive,
            project,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_reservation_granted(agent, paths, exclusive, project, timestamp_micros);
}

pub fn atc_note_reservation_released(
    agent: &str,
    paths: &[String],
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("reservation_released");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "reservation_released",
            agent,
            ?paths,
            project,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_reservation_released(agent, paths, project, timestamp_micros);
}

pub fn atc_note_reservation_conflicts(
    requester: &str,
    project: &str,
    conflicts: &[AtcConflictObservation],
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("reservation_conflicts");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "reservation_conflicts",
            requester,
            project,
            conflict_count = conflicts.len(),
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    // Borrow input detail so rejected oversized patterns are never cloned on
    // their way to bounded admission. Shadow mode allocates no projection.
    let conflicts: Vec<(&str, &str, &str)> = conflicts
        .iter()
        .map(|conflict| {
            (
                conflict.holder.as_str(),
                conflict.requested_path.as_str(),
                conflict.holder_path_pattern.as_str(),
            )
        })
        .collect();
    e.note_reservation_conflicts(requester, project, &conflicts, timestamp_micros);
}

pub fn atc_note_reservation_renewed(
    agent: &str,
    paths: &[String],
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("reservation_renewed");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "reservation_renewed",
            agent,
            ?paths,
            project,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_reservation_renewed(agent, paths, project, timestamp_micros);
}

pub fn atc_note_reservation_force_released(
    agent: &str,
    paths: &[String],
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("reservation_force_released");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "reservation_force_released",
            agent,
            ?paths,
            project,
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_reservation_force_released(agent, paths, project, timestamp_micros);
}

pub fn atc_note_build_slot_acquired(
    agent: &str,
    slot: &str,
    branch: Option<&str>,
    ttl_seconds: Option<i64>,
    exclusive: bool,
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("build_slot_acquired");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "build_slot_acquired",
            agent,
            slot,
            ?branch,
            ttl_seconds,
            exclusive,
            project,
            timestamp_micros,
            "shadow: would insert build-slot experience row"
        );
        return;
    }
    e.note_build_slot_acquired(agent, timestamp_micros);
}

pub fn atc_note_build_slot_renewed(
    agent: &str,
    slot: &str,
    extend_seconds: Option<i64>,
    project: &str,
    timestamp_micros: i64,
) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("build_slot_renewed");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "build_slot_renewed",
            agent,
            slot,
            extend_seconds,
            project,
            timestamp_micros,
            "shadow: would insert build-slot experience row"
        );
        return;
    }
    e.note_build_slot_renewed(agent, timestamp_micros);
}

pub fn atc_note_build_slot_released(agent: &str, slot: &str, project: &str, timestamp_micros: i64) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("build_slot_released");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "build_slot_released",
            agent,
            slot,
            project,
            timestamp_micros,
            "shadow: would insert build-slot experience row"
        );
        return;
    }
    e.note_build_slot_released(agent, timestamp_micros);
}

/// Query the engine's reservation event log for the most recent outcome affecting
/// `agent` in `project` since `since_micros`. Returns None without scoped evidence.
#[must_use]
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn atc_reservation_outcome_for_agent(
    agent: &str,
    project: &str,
    since_micros: i64,
) -> Option<ReservationEventKind> {
    let engine_lock = ATC_ENGINE.get()?;
    let engine = engine_lock.lock().ok()?;
    engine.reservation_outcome_for_agent(agent, project, since_micros)
}

pub fn atc_note_intervention(timestamp_micros: i64) {
    let Some((mut e, mode)) = atc_write_engine() else {
        return;
    };
    if mode.is_shadow() {
        mcp_agent_mail_core::global_metrics()
            .atc
            .record_shadow_event("intervention");
        tracing::trace!(
            event = "atc.shadow.would_insert",
            family = "intervention",
            timestamp_micros,
            "shadow: would insert experience row"
        );
        return;
    }
    e.note_atc_intervention(timestamp_micros);
}

/// Actionable outputs from an ATC tick.
#[derive(Debug, Clone)]
pub enum AtcTickAction {
    SendAdvisory { agent: String, message: String },
    ReleaseReservations { agent: String },
    ProbeAgent { agent: String },
}

/// Run one ATC tick: evaluate liveness, detect deadlocks, update calibration.
// Superseded by `atc::atc_tick`, which is defined directly in `atc.rs` and
// therefore shadows this one from `pub use engine::*`. Only this file's own
// tests still call it. Kept (not deleted) while GH#264 ATC work is in flight.
#[allow(dead_code)]
#[must_use]
pub fn atc_tick(now_micros: i64) -> Vec<AtcTickAction> {
    atc_tick_report(now_micros).map_or_else(Vec::new, |report| report.actions)
}

/// Run one ATC tick and return both actions and the fully-populated summary snapshot.
#[must_use]
pub fn atc_tick_report(now_micros: i64) -> Option<AtcTickReport> {
    let lock_started = Instant::now();
    let engine_lock = ATC_ENGINE.get()?;
    // Recover from poisoned mutex: if a previous tick panicked, clear the
    // poison and continue. A permanently disabled ATC engine is worse than
    // operating with potentially inconsistent state (which the calibration
    // guard and safe mode are designed to handle).
    let mut engine = match engine_lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            tracing::error!("ATC engine mutex was poisoned (a previous tick panicked); recovering");
            poisoned.into_inner()
        }
    };
    let lock_wait_micros = elapsed_micros(lock_started);
    if !engine.enabled() {
        return None;
    }
    let mut report = engine.run_tick(now_micros);
    report.summary.kernel.lock_wait_micros = lock_wait_micros;
    engine.last_kernel_telemetry.lock_wait_micros = lock_wait_micros;
    Some(report)
}

/// Fetch a cloned ATC decision record by ID from the in-memory evidence ledger.
#[must_use]
pub fn atc_decision_record(decision_id: u64) -> Option<AtcDecisionRecord> {
    let engine_lock = ATC_ENGINE.get()?;
    let engine = engine_lock.lock().ok()?;
    engine.ledger.get(decision_id).cloned()
}

/// Query the last observed activity timestamp for an agent.
///
/// Returns `Some(timestamp_micros)` if the agent has been observed,
/// or `None` if the agent is unknown to the ATC engine.
#[must_use]
pub fn atc_agent_last_activity(agent: &str) -> Option<i64> {
    let engine_lock = ATC_ENGINE.get()?;
    let engine = engine_lock.lock().ok()?;
    engine
        .agents
        .get(agent)
        .map(|entry| entry.rhythm.last_activity_ts)
        .filter(|ts| *ts > 0)
}

#[cfg(test)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn atc_agent_scope_and_activity_for_test(agent: &str) -> Option<(Option<String>, i64)> {
    let engine = ATC_ENGINE.get()?.lock().ok()?;
    let entry = engine.agents.get(agent)?;
    Some((entry.project_key.clone(), entry.rhythm.last_activity_ts))
}

/// Record the outcome of an ATC decision for calibration feedback.
pub fn atc_record_outcome(
    subsystem: AtcSubsystem,
    agent: Option<&str>,
    predicted_loss: f64,
    actual_loss: f64,
    correct: bool,
) {
    if !atc_enabled() {
        return;
    }

    // Feed e-process, CUSUM, and calibration guard
    if let Some(engine_lock) = ATC_ENGINE.get()
        && let Ok(mut engine) = engine_lock.lock()
    {
        // Outcomes for unknown/refused identities still inform aggregate safety,
        // but cannot bypass population admission by allocating per-agent state.
        let tracked_agent = agent.filter(|name| engine.agents.contains_key(*name));
        engine.eprocess.update(correct, subsystem, tracked_agent);
        let now = mcp_agent_mail_core::timestamps::now_micros();
        engine.cusum.update(!correct, now);

        // Clone to satisfy borrow checker (calibration borrows eprocess/cusum)
        let ep_snapshot = engine.eprocess.clone();
        let cusum_snapshot = engine.cusum.clone();
        let was_safe_mode = engine.calibration.is_safe_mode();
        let safe_mode_since = engine.calibration.safe_mode_since();
        let changed = engine
            .calibration
            .update(&ep_snapshot, &cusum_snapshot, correct, now);
        engine.restart_eprocess_alarm_in_safe_mode();
        if changed {
            let safe_mode_active = engine.calibration.is_safe_mode();
            mcp_agent_mail_core::global_metrics()
                .atc
                .record_safe_mode_transition(safe_mode_active);
            if safe_mode_active {
                tracing::warn!(
                    event = "atc.safe_mode.enter",
                    reason = format!(
                        "eprocess={} cusum={}",
                        ep_snapshot.miscalibrated(),
                        cusum_snapshot.degradation_detected()
                    ),
                    triggered_by = ?subsystem,
                    "ATC safe mode entered"
                );
            } else if was_safe_mode {
                tracing::info!(
                    event = "atc.safe_mode.exit",
                    duration = now.saturating_sub(safe_mode_since),
                    remediation = "consecutive_correct_recovery",
                    triggered_by = ?subsystem,
                    "ATC safe mode exited"
                );
            }
            engine.mark_agents_dirty();
        }
    }

    // Feed conformal predictor
    if let Some(conformal_lock) = ATC_CONFORMAL.get()
        && let Ok(mut conformal) = conformal_lock.lock()
    {
        conformal.observe(subsystem, predicted_loss, actual_loss);
    }

    // Feed adaptive threshold (liveness only)
    if subsystem == AtcSubsystem::Liveness
        && let Some(agent_name) = agent
        && let Some(thresholds_lock) = ATC_THRESHOLDS.get()
        && let Ok(mut thresholds) = thresholds_lock.lock()
        && let Some(adaptive) = thresholds.get_mut(agent_name)
    {
        adaptive.record_outcome(correct);
    }

    // Match tick/activity feedback's ENGINE -> TUNER lock order.
    // Never wait for ENGINE while holding TUNER: that deadlocks with ticks.
    if subsystem == AtcSubsystem::Liveness
        && let Some(engine_lock) = ATC_ENGINE.get()
        && let Some(tuner_lock) = ATC_LIVENESS_TUNER.get()
    {
        let action = if correct {
            LivenessAction::DeclareAlive
        } else {
            LivenessAction::Suspect
        };
        let state = if correct {
            LivenessState::Alive
        } else {
            LivenessState::Dead
        };
        if let Ok(mut engine) = engine_lock.lock()
            && engine.enabled()
        {
            let changed = tuner_lock.lock().is_ok_and(|mut tuner| {
                tuner.record_outcome(action, state, (predicted_loss - actual_loss).abs());
                tuner.maybe_update(&mut engine.liveness_core)
            });
            // Do not hold the tuner lock during policy fan-out.
            if changed {
                engine.propagate_liveness_policy();
            }
        }
    }

    // Feed survival estimator.
    // Extract silence duration from engine first, then lock survival separately
    // to avoid holding two locks (SURVIVAL + ENGINE) simultaneously.
    if subsystem == AtcSubsystem::Liveness
        && let Some(agent_name) = agent
    {
        let silence = ATC_ENGINE
            .get()
            .and_then(|l| l.lock().ok())
            .and_then(|engine| {
                engine.agents.get(agent_name).map(|entry| {
                    entry
                        .rhythm
                        .silence_duration(mcp_agent_mail_core::timestamps::now_micros())
                })
            });
        if let Some(silence) = silence
            && let Some(survival_lock) = ATC_SURVIVAL.get()
            && let Ok(mut survival) = survival_lock.lock()
        {
            let estimator = survival
                .entry("all".to_string())
                .or_insert_with(|| KaplanMeierEstimator::new(1000));
            estimator.observe(silence, !correct);
        }
    }
}

/// Get ATC summary for robot mode / TUI display.
#[must_use]
pub fn atc_summary() -> Option<AtcSummarySnapshot> {
    let engine_lock = ATC_ENGINE.get()?;
    let mut engine = engine_lock.lock().ok()?;
    let timings = engine.last_stage_timings.clone();
    let kernel = engine.last_kernel_telemetry.clone();
    let budget = engine.last_budget_telemetry.clone();
    let policy = engine.last_policy_telemetry.clone();
    Some(engine.build_summary_snapshot_with(
        mcp_agent_mail_core::timestamps::now_micros(),
        &timings,
        &kernel,
        &budget,
        &policy,
    ))
}

/// Whether the ATC system is exercising normal authority, operating
/// cautiously, or fully locked down. Derived from safe-mode, budget
/// pressure, and eprocess state — not stored separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPosture {
    /// All subsystems nominal; full intervention authority.
    Normal,
    /// Budget is under pressure or eprocess is elevated; interventions
    /// proceed but with reduced probe frequency.
    Cautious,
    /// Calibration guard is active (safe mode); only advisory actions
    /// are permitted.
    SafeMode,
}

impl ExecutionPosture {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Cautious => "cautious",
            Self::SafeMode => "safe_mode",
        }
    }
}

/// How complete the snapshot is.
///
/// A `Full` snapshot reads all maintained
/// statistics; `Partial` indicates unavailable data or incomplete agent/conflict coverage;
/// `Fallback` means only cached/stale data was available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotCompleteness {
    /// All subsystem data was freshly read.
    Full,
    /// Some subsystem data, agent identities, or conflict evidence could not be retained.
    Partial,
    /// Only cached/stale data was used (lock contention or startup).
    Fallback,
}

/// Concise regime state for the summary: is the system stable, changing,
/// or recovering from a detected change?
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryRegimeState {
    /// No regime change detected; system is stationary.
    Stable,
    /// A degradation was detected and has not recovered.
    Degraded,
    /// An improvement was detected; system has shifted for the better.
    Improved,
}

/// Direction indicator for a trend (computed from recent vs. lifetime).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrendDirection {
    /// Recent values are lower than lifetime average.
    Improving,
    /// Recent values are close to lifetime average.
    Flat,
    /// Recent values are higher than lifetime average.
    Worsening,
}

/// Stable delta hint: tells consumers what materially changed since the
/// last snapshot without requiring a full diff.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SummaryDelta {
    /// Whether the execution posture changed.
    pub posture_changed: bool,
    /// Whether the regime state changed.
    pub regime_changed: bool,
    /// Whether the policy revision changed.
    pub policy_revision_changed: bool,
    /// Number of agents added since the prior snapshot.
    pub agents_added: usize,
    /// Number of agents removed since the prior snapshot.
    pub agents_removed: usize,
    /// Whether safe mode was entered or exited.
    pub safe_mode_transition: bool,
}

#[derive(Debug, Clone)]
pub struct AtcSummarySnapshot {
    // ── identity & freshness (machine-facing) ────────────────────────
    /// Monotonically increasing snapshot sequence for change detection.
    pub snapshot_seq: u64,
    /// Timestamp when this snapshot was generated (micros since epoch).
    pub generated_at_micros: i64,
    /// How complete this snapshot is.
    pub completeness: SnapshotCompleteness,

    // ── top-level state (operator-facing) ────────────────────────────
    pub enabled: bool,
    pub safe_mode: bool,
    /// Derived posture: normal, cautious, or safe-mode.
    pub execution_posture: ExecutionPosture,
    pub tick_count: u64,

    // ── agent liveness (operator-facing, deterministic order) ────────
    pub tracked_agents: Vec<AgentStateSnapshot>,
    /// Observed cycles in retained conflict evidence. If conflict coverage is
    /// incomplete, zero does not certify that the full population is deadlock-free.
    pub deadlock_cycles: usize,

    // ── learning state (machine-facing) ──────────────────────────────
    /// E-process martingale value (>threshold = miscalibrated).
    pub eprocess_value: f64,
    /// Whether the eprocess has crossed the alert threshold.
    pub eprocess_alert: bool,
    /// Lifetime average regret per decision.
    pub regret_avg: f64,
    /// Recent-window average regret.
    pub regret_recent_avg: f64,
    /// Trend direction for regret (recent vs. lifetime).
    pub regret_trend: TrendDirection,
    /// Total decisions recorded in the evidence ledger.
    pub decisions_total: u64,
    /// Process-local liveness decisions awaiting independent feedback.
    pub experiences_open: usize,
    /// Process-local liveness decisions with independent feedback received.
    pub experiences_resolved: u64,
    /// Process-local liveness decisions expired or superseded without an
    /// independent outcome. These do not update any learning controller.
    pub experiences_censored: u64,

    // ── calibration & regime (operator-facing) ───────────────────────
    /// Calibration guard state: consecutive correct predictions toward
    /// recovery (0 if not in safe mode).
    pub calibration_consecutive_correct: u64,
    /// Required consecutive correct predictions to exit safe mode.
    pub calibration_recovery_target: u64,
    /// Regime state: stable, degraded, or improved.
    pub regime_state: SummaryRegimeState,
    /// How long the current regime has been active (microseconds).
    pub regime_dwell_micros: i64,
    /// Number of regime changes detected in history.
    pub regime_change_count: usize,

    // ── policy (machine-facing) ─────────────────────────────────────
    /// Monotonic policy revision counter.
    pub policy_revision: u64,

    // ── fairness / concentration (operator-facing) ──────────────────
    /// Name of the agent bearing the most interventions, if any.
    /// `None` if no agents have been intervened on or all share equal load.
    pub most_impacted_agent: Option<String>,

    // ── delta hints (machine-facing) ────────────────────────────────
    /// What materially changed vs. the previous snapshot.
    pub delta: SummaryDelta,

    // ── detailed telemetry (machine-facing) ─────────────────────────
    pub recent_decisions: Vec<AtcDecisionRecord>,
    pub stage_timings: AtcStageTimings,
    pub kernel: AtcKernelTelemetry,
    pub budget: AtcBudgetTelemetry,
    pub policy: AtcPolicyTelemetry,
}

#[derive(Debug, Clone)]
pub struct AgentStateSnapshot {
    pub name: String,
    pub state: LivenessState,
    pub silence_secs: i64,
    pub posterior_alive: f64,
    /// Number of decisions targeting this agent (for concentration detection).
    pub intervention_count: u64,
}

// ── Shared test helpers (accessible from sibling crate modules) ─────

/// Shared lock for tests that mutate global ATC state.
#[cfg(test)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) static GLOBAL_ATC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reset all global ATC state for a fresh test run.
#[cfg(test)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) fn reset_global_atc_state_for_test(config: &mcp_agent_mail_core::Config) {
    replace_global_atc_engine(config);

    let population_lock = ATC_POPULATION.get_or_init(|| Mutex::new(HierarchicalAgentModel::new()));
    *population_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = HierarchicalAgentModel::new();

    let conformal_lock = ATC_CONFORMAL.get_or_init(|| Mutex::new(AtcConformalSet::new(200, 0.90)));
    *conformal_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = AtcConformalSet::new(200, 0.90);

    let thresholds_lock = ATC_THRESHOLDS.get_or_init(|| Mutex::new(HashMap::new()));
    thresholds_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    let survival_lock = ATC_SURVIVAL.get_or_init(|| Mutex::new(HashMap::new()));
    survival_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();

    let tuner_lock = ATC_LIVENESS_TUNER
        .get_or_init(|| Mutex::new(LossMatrixTuner::from_core(&default_liveness_core(), 10)));
    *tuner_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        LossMatrixTuner::from_core(&default_liveness_core(), 10);
}

// ── Tests for alien-artifact enhancements ───────────────────────────

#[cfg(test)]
mod alien_enhancement_tests {
    use super::*;

    // Use the crate-level shared lock and reset function.
    #[allow(unused_imports)]
    use super::{GLOBAL_ATC_TEST_LOCK, reset_global_atc_state_for_test};

    #[allow(dead_code)]
    fn reset_global_atc_state_for_test_local(config: &mcp_agent_mail_core::Config) {
        let atc_config = AtcEngine::config_from_env(config);
        let fresh_engine = AtcEngine::new(atc_config);

        let engine_lock = ATC_ENGINE.get_or_init(|| Mutex::new(AtcEngine::new_for_testing()));
        *engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh_engine;

        let population_lock =
            ATC_POPULATION.get_or_init(|| Mutex::new(HierarchicalAgentModel::new()));
        *population_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = HierarchicalAgentModel::new();

        let conformal_lock =
            ATC_CONFORMAL.get_or_init(|| Mutex::new(AtcConformalSet::new(200, 0.90)));
        *conformal_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = AtcConformalSet::new(200, 0.90);

        let thresholds_lock = ATC_THRESHOLDS.get_or_init(|| Mutex::new(HashMap::new()));
        thresholds_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let survival_lock = ATC_SURVIVAL.get_or_init(|| Mutex::new(HashMap::new()));
        survival_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        let tuner_lock = ATC_LIVENESS_TUNER
            .get_or_init(|| Mutex::new(LossMatrixTuner::from_core(&default_liveness_core(), 10)));
        *tuner_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            LossMatrixTuner::from_core(&default_liveness_core(), 10);
    }

    #[test]
    fn tuner_from_core_creates_pids() {
        let core = default_liveness_core();
        let tuner = LossMatrixTuner::from_core(&core, 10);
        assert_eq!(tuner.pids.len(), 9);
    }

    #[test]
    fn tuner_update_interval_respected() {
        let mut core = default_liveness_core();
        let mut tuner = LossMatrixTuner::from_core(&core, 5);
        for _ in 0..4 {
            tuner.record_outcome(LivenessAction::DeclareAlive, LivenessState::Alive, 1.0);
        }
        assert!(!tuner.maybe_update(&mut core));
        tuner.record_outcome(LivenessAction::DeclareAlive, LivenessState::Alive, 1.0);
        assert!(tuner.maybe_update(&mut core));
    }

    #[test]
    fn tuner_adjusts_loss_values() {
        let mut core = default_liveness_core();
        let original_loss = core.loss_entry(LivenessAction::Suspect, LivenessState::Alive);
        let mut tuner = LossMatrixTuner::from_core(&core, 3);
        for _ in 0..3 {
            tuner.record_outcome(LivenessAction::Suspect, LivenessState::Alive, 20.0);
        }
        tuner.maybe_update(&mut core);
        let new_loss = core.loss_entry(LivenessAction::Suspect, LivenessState::Alive);
        assert!(
            (new_loss - original_loss).abs() > 0.001,
            "PID should adjust loss: original={original_loss}, new={new_loss}"
        );
    }

    #[test]
    fn tuned_liveness_policy_propagates_to_existing_and_new_agents() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Existing", "claude-code", None);

        let original_loss = engine
            .agents
            .get("Existing")
            .expect("existing agent")
            .core
            .loss_entry(LivenessAction::Suspect, LivenessState::Alive);

        let mut tuner = LossMatrixTuner::from_core(&engine.liveness_core, 1);
        tuner.record_outcome(LivenessAction::Suspect, LivenessState::Alive, 20.0);
        assert!(tuner.maybe_update(&mut engine.liveness_core));
        engine.propagate_liveness_policy();

        let tuned_loss = engine
            .liveness_core
            .loss_entry(LivenessAction::Suspect, LivenessState::Alive);
        let existing_loss = engine
            .agents
            .get("Existing")
            .expect("existing agent after propagate")
            .core
            .loss_entry(LivenessAction::Suspect, LivenessState::Alive);

        assert!(
            (tuned_loss - original_loss).abs() > 0.001,
            "tuned template should change: original={original_loss}, tuned={tuned_loss}"
        );
        assert!(
            (existing_loss - tuned_loss).abs() < 1e-9,
            "existing agent should receive tuned policy: existing={existing_loss}, tuned={tuned_loss}"
        );

        engine.register_agent("NewAgent", "claude-code", None);
        let new_loss = engine
            .agents
            .get("NewAgent")
            .expect("new agent")
            .core
            .loss_entry(LivenessAction::Suspect, LivenessState::Alive);
        assert!(
            (new_loss - tuned_loss).abs() < 1e-9,
            "new agent should inherit tuned policy: new={new_loss}, tuned={tuned_loss}"
        );
    }

    #[test]
    fn conformal_set_has_all_subsystems() {
        let cs = AtcConformalSet::new(100, 0.90);
        assert!(cs.sets.contains_key(&AtcSubsystem::Liveness));
        assert!(cs.sets.contains_key(&AtcSubsystem::Conflict));
    }

    #[test]
    fn conformal_interval_widens_with_variance() {
        let mut sc = SubsystemConformal::new(100, 0.90);
        for _ in 0..20 {
            sc.observe(5.0, 5.1);
        }
        let tight = sc.interval_width().unwrap();

        let mut sc2 = SubsystemConformal::new(100, 0.90);
        for i in 0..20 {
            sc2.observe(5.0, f64::from(i) * 2.0);
        }
        let wide = sc2.interval_width().unwrap();
        assert!(wide > tight, "tight={tight}, wide={wide}");
    }

    #[test]
    fn conformal_needs_minimum_data() {
        let sc = SubsystemConformal::new(100, 0.90);
        assert!(sc.interval_width().is_none());
    }

    #[test]
    fn hierarchical_model_default_priors() {
        let model = HierarchicalAgentModel::new();
        let (mean, _) = model.prior_for("claude-code");
        assert!((mean - 60_000_000.0).abs() < 1.0);
    }

    #[test]
    fn hierarchical_model_absorbs_agents() {
        let mut model = HierarchicalAgentModel::new();
        let mut rhythm = AgentRhythm::new(60.0);
        for i in 1..=10 {
            rhythm.observe(i * 30_000_000);
        }
        model.absorb_agent("claude-code", &rhythm);
        let (mean, _) = model.prior_for("claude-code");
        assert!(mean < 60_000_000.0, "mean should shift: {mean}");
    }

    #[test]
    fn engine_population_snapshot_uses_agent_programs() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Claude", "claude-code", None);
        engine.register_agent("Codex", "codex-cli", None);

        let claude = engine.agents.get_mut("Claude").expect("claude entry");
        for i in 1..=10 {
            claude.rhythm.observe(i * 30_000_000);
        }

        let codex = engine.agents.get_mut("Codex").expect("codex entry");
        for i in 1..=10 {
            codex.rhythm.observe(i * 120_000_000);
        }

        let mut population = HierarchicalAgentModel::new();
        engine.refresh_population_snapshot(&mut population);

        let (claude_mean, _) = population.prior_for("claude-code");
        let (codex_mean, _) = population.prior_for("codex-cli");
        assert!(
            claude_mean < 60_000_000.0,
            "claude prior should shift: {claude_mean}"
        );
        assert!(
            (codex_mean - 120_000_000.0).abs() < 1.0,
            "codex prior should stay near baseline when cadence matches it: {codex_mean}"
        );
    }

    fn population_snapshot_values(population: &HierarchicalAgentModel) -> BTreeMap<&str, [u64; 4]> {
        population
            .populations
            .iter()
            .map(|(program, stats)| {
                (
                    program.as_str(),
                    [
                        stats.mean.to_bits(),
                        stats.variance.to_bits(),
                        stats.n.to_bits(),
                        stats.agent_count,
                    ],
                )
            })
            .collect()
    }

    #[test]
    fn engine_population_refresh_counts_each_observed_interval_once() {
        let mut engine = AtcEngine::new_for_testing();
        for (name, interval) in [("Quiet", 30_000_000), ("Busy", 90_000_000)] {
            assert!(engine.register_agent(name, "claude-code", None));
            // Use explicit priors so unrelated global ATC tests cannot seed
            // this fixture's local rhythms with a learned population.
            engine.agents.get_mut(name).unwrap().rhythm = AgentRhythm::new(60.0);
            for i in 1..=4 {
                engine.observe_activity(name, None, i * interval);
            }
        }
        assert!(engine.register_agent("Unobserved", "claude-code", None));
        let mut population = HierarchicalAgentModel::new();
        engine.refresh_population_snapshot(&mut population);
        let first = population.clone();
        let stats = &population.populations["claude-code"];
        assert_eq!(stats.agent_count, 2, "unobserved agents add no evidence");
        assert_eq!(stats.n.to_bits(), 9.0_f64.to_bits()); // 3 prior + 3 + 3 intervals

        for _ in 0..100 {
            engine.refresh_population_snapshot(&mut population);
            assert_eq!(
                population_snapshot_values(&population),
                population_snapshot_values(&first),
                "an idle population refresh must not manufacture observations"
            );
        }

        engine.observe_activity("Busy", None, 450_000_000);
        engine.refresh_population_snapshot(&mut population);
        let quiet = &engine.agents["Quiet"].rhythm;
        let busy = &engine.agents["Busy"].rhythm;
        assert_eq!((quiet.observation_count, busy.observation_count), (3, 4));
        let stats = &population.populations["claude-code"];
        assert_eq!(stats.agent_count, 2);
        assert_eq!(stats.n.to_bits(), 10.0_f64.to_bits());
        // Independent pooled-moment oracle: the fixed prior plus the current
        // three quiet and four busy observations, never the old snapshot too.
        let expected_mean =
            (3.0 * 60_000_000.0 + 3.0 * quiet.avg_interval + 4.0 * busy.avg_interval) / 10.0;
        let expected_variance = (3.0 * (30_000_000.0_f64.powi(2) + 60_000_000.0_f64.powi(2))
            + 3.0 * (quiet.var_interval + quiet.avg_interval.powi(2))
            + 4.0 * (busy.var_interval + busy.avg_interval.powi(2)))
            / 10.0
            - expected_mean.powi(2);
        assert!((stats.mean - expected_mean).abs() < 1.0);
        assert!((stats.variance - expected_variance).abs() < expected_variance * 1e-12);
        let updated = population.clone();
        engine.observe_activity("Busy", None, 450_000_000); // replayed activity
        engine.observe_activity("Busy", None, 440_000_000); // stale activity
        for _ in 0..100 {
            engine.refresh_population_snapshot(&mut population);
            assert_eq!(
                population_snapshot_values(&population),
                population_snapshot_values(&updated)
            );
        }
    }

    #[test]
    fn engine_population_refresh_replaces_changed_program_and_reset_rhythm() {
        let mut engine = AtcEngine::new_for_testing();
        assert!(engine.register_agent("Agent", "claude-code", None));
        engine.agents.get_mut("Agent").unwrap().rhythm = AgentRhythm::new(60.0);
        for i in 1..=6 {
            engine.observe_activity("Agent", None, i * 30_000_000);
        }
        let mut population = HierarchicalAgentModel::new();
        engine.refresh_population_snapshot(&mut population);
        assert_eq!(population.populations["claude-code"].agent_count, 1);

        assert!(engine.register_agent("Agent", "codex_cli", None));
        engine.refresh_population_snapshot(&mut population);
        let defaults = HierarchicalAgentModel::new();
        assert_eq!(
            population_snapshot_values(&population)["claude-code"],
            population_snapshot_values(&defaults)["claude-code"],
            "reclassification must not leave stale evidence in the old cohort"
        );
        assert_eq!(population.populations["codex-cli"].agent_count, 1);
        assert_eq!(
            population.populations["codex-cli"].n.to_bits(),
            8.0_f64.to_bits()
        );

        engine.agents.get_mut("Agent").unwrap().rhythm = AgentRhythm::new(120.0);
        engine.observe_activity("Agent", None, 1_000_000); // anchor, not an interval
        engine.refresh_population_snapshot(&mut population);
        assert_eq!(
            population_snapshot_values(&population),
            population_snapshot_values(&defaults),
            "a reset rhythm must not retain its previous lifetime's evidence"
        );
    }

    #[test]
    fn engine_population_refresh_is_independent_of_registration_order() {
        let cases = [
            ("Zeta", "claude-code", 17_000_003, 12),
            ("Alpha", "claude_code", 921_001, 23),
            ("Mu", "CLAUDE_CODE", 90_123_456, 7),
            ("Beta", "claude-code", 1_700_900_013, 49),
        ];
        let build = |cases: &[(&str, &str, i64, i64)]| {
            let mut engine = AtcEngine::new_for_testing();
            for &(name, program, interval, count) in cases {
                assert!(engine.register_agent(name, program, None));
                engine.agents.get_mut(name).unwrap().rhythm = AgentRhythm::new(60.0);
                for i in 1..=count {
                    engine.observe_activity(name, None, i * interval);
                }
            }
            engine
        };
        let mut forward = build(&cases);
        let mut reverse_cases = cases;
        reverse_cases.reverse();
        let mut reverse = build(&reverse_cases);
        let mut forward_population = HierarchicalAgentModel::new();
        let mut reverse_population = HierarchicalAgentModel::new();
        forward.refresh_population_snapshot(&mut forward_population);
        reverse.refresh_population_snapshot(&mut reverse_population);
        assert_eq!(
            population_snapshot_values(&forward_population),
            population_snapshot_values(&reverse_population),
            "equivalent agent histories must produce bit-identical population priors"
        );
        assert_eq!(forward_population.populations["claude-code"].agent_count, 4);
        assert_eq!(
            forward_population.populations["claude-code"].n.to_bits(),
            90.0_f64.to_bits()
        );
    }

    #[test]
    fn hierarchical_unknown_uses_default() {
        let model = HierarchicalAgentModel::new();
        let (mean, _) = model.prior_for("totally-new");
        assert!((mean - 300_000_000.0).abs() < 1.0);
    }

    #[test]
    fn adaptive_threshold_starts_near_base() {
        let at = AdaptiveThreshold::new(3.0);
        assert!((at.effective_k() - 3.0).abs() < 0.5);
    }

    #[test]
    fn adaptive_threshold_decreases_with_tp() {
        let mut at = AdaptiveThreshold::new(3.0);
        let before = at.effective_k();
        for _ in 0..20 {
            at.record_outcome(true);
        }
        assert!(at.effective_k() < before);
    }

    #[test]
    fn adaptive_threshold_increases_with_fp() {
        let mut at = AdaptiveThreshold::new(3.0);
        let before = at.effective_k();
        for _ in 0..20 {
            at.record_outcome(false);
        }
        assert!(at.effective_k() > before);
    }

    #[test]
    fn adaptive_threshold_k_bounded() {
        let mut at = AdaptiveThreshold::new(3.0);
        for _ in 0..1000 {
            at.record_outcome(true);
        }
        assert!(at.effective_k() >= at.min_k);
        let mut at2 = AdaptiveThreshold::new(3.0);
        for _ in 0..1000 {
            at2.record_outcome(false);
        }
        assert!(at2.effective_k() <= at2.max_k);
    }

    #[test]
    fn submodular_schedule_empty() {
        let agents: HashMap<String, AgentLivenessEntry> = HashMap::new();
        assert_eq!(
            submodular_probe_schedule(&agents, 5, 60.0, 1_000_000),
            [] as [(String, f64); 0]
        );
    }

    #[test]
    fn submodular_schedule_respects_max() {
        let mut agents = HashMap::new();
        for i in 0..10 {
            let name = format!("Agent{i}");
            agents.insert(
                name.clone(),
                AgentLivenessEntry {
                    name,
                    project_key: None,
                    program: "claude-code".to_string(),
                    state: LivenessState::Alive,
                    rhythm: AgentRhythm::new(60.0),
                    suspect_since: 0,
                    probe_sent_at: 0,
                    sprt_log_lr: 0.0,
                    core: default_liveness_core(),
                    schedule_version: 0,
                    next_review_micros: i64::MAX,
                },
            );
        }
        let schedule = submodular_probe_schedule(&agents, 3, 60.0, 1_000_000);
        assert!(schedule.len() <= 3);
    }

    #[test]
    fn submodular_schedule_skips_dead_agents() {
        let mut agents = HashMap::new();
        let mut dead_core = default_liveness_core();
        for _ in 0..30 {
            dead_core.update_posterior(&[
                (LivenessState::Alive, 0.01),
                (LivenessState::Flaky, 0.05),
                (LivenessState::Dead, 0.95),
            ]);
        }
        agents.insert(
            "DeadProbe".to_string(),
            AgentLivenessEntry {
                name: "DeadProbe".to_string(),
                project_key: None,
                program: "claude-code".to_string(),
                state: LivenessState::Dead,
                rhythm: AgentRhythm::new(60.0),
                suspect_since: 0,
                probe_sent_at: 0,
                sprt_log_lr: 0.0,
                core: dead_core,
                schedule_version: 0,
                next_review_micros: i64::MAX,
            },
        );
        agents.insert(
            "LiveProbe".to_string(),
            AgentLivenessEntry {
                name: "LiveProbe".to_string(),
                project_key: None,
                program: "claude-code".to_string(),
                state: LivenessState::Alive,
                rhythm: AgentRhythm::new(60.0),
                suspect_since: 0,
                probe_sent_at: 0,
                sprt_log_lr: 0.0,
                core: default_liveness_core(),
                schedule_version: 0,
                next_review_micros: i64::MAX,
            },
        );

        let schedule = submodular_probe_schedule(&agents, 2, 60.0, 1_000_000);
        assert!(
            !schedule.iter().any(|(name, _)| name == "DeadProbe"),
            "dead agents should not consume probe budget"
        );
    }

    #[test]
    fn kaplan_meier_no_data() {
        let km = KaplanMeierEstimator::new(100);
        assert!((km.survival_probability(1_000_000) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn kaplan_meier_survival_decreases() {
        let mut km = KaplanMeierEstimator::new(100);
        for i in 1..=10 {
            km.observe(i * 60_000_000, true);
        }
        let s_early = km.survival_probability(60_000_000);
        let s_late = km.survival_probability(600_000_000);
        assert!(s_early > s_late, "S(1m)={s_early}, S(10m)={s_late}");
    }

    #[test]
    fn kaplan_meier_censored() {
        let mut km = KaplanMeierEstimator::new(100);
        for i in 1..=5 {
            km.observe(i * 60_000_000, true);
            km.observe(i * 60_000_000, false);
        }
        let s = km.survival_probability(300_000_000);
        assert!(s > 0.0 && s < 1.0, "s={s}");
    }

    #[test]
    fn kaplan_meier_hazard_nonneg() {
        let mut km = KaplanMeierEstimator::new(100);
        for i in 1..=10 {
            km.observe(i * 60_000_000, true);
        }
        assert!(km.hazard_rate(300_000_000, 60_000_000) >= 0.0);
    }

    #[test]
    fn hazard_rate_zero_window() {
        let mut km = KaplanMeierEstimator::new(100);
        km.observe(120_000_000, true);
        // Zero window at a point where survival > 0 should return 0.0
        // (no time passes, so no additional risk).
        let h = km.hazard_rate(30_000_000, 0);
        assert!(
            h.abs() < f64::EPSILON,
            "zero window should yield zero hazard, got {h}"
        );
    }

    #[test]
    fn atc_config_from_env_defaults() {
        let config = mcp_agent_mail_core::Config::default();
        let atc_config = AtcEngine::config_from_env(&config);
        assert!(atc_config.enabled);
        assert_eq!(atc_config.probe_interval_micros, 120_000_000);
    }

    #[test]
    fn liveness_capacity_uses_the_population_limit_override() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_ATC_POPULATION_LIMIT", "7")],
            || {
                let config = mcp_agent_mail_core::Config::default();
                assert_eq!(AtcEngine::config_from_env(&config).max_tracked_agents, 7);
            },
        );
    }

    #[test]
    fn global_liveness_capacity_bounds_all_admission_paths_and_thresholds() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        *engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = AtcEngine::new(AtcConfig {
            max_tracked_agents: 3,
            ..AtcConfig::default()
        });

        for name in ["", " \t ", ATC_AGENT_NAME] {
            atc_register_agent(name, "claude-code");
            atc_observe_activity(name, 1_000_000);
            atc_sync_agent_snapshot(name, "claude-code", None, 1_000_000);
        }
        let initial = atc_summary().expect("initial summary");
        assert!(initial.tracked_agents.is_empty());
        assert_eq!(initial.kernel.max_tracked_agents, 3);
        assert_eq!(initial.kernel.agent_capacity_refusals, 0);
        assert_eq!(initial.completeness, SnapshotCompleteness::Full);
        assert!(ATC_THRESHOLDS.get().unwrap().lock().unwrap().is_empty());

        atc_register_agent("Registered", "claude-code");
        atc_observe_activity("Observed", 1_000_000);
        atc_sync_agent_snapshot("Synced", "codex-cli", Some("/project"), 1_000_000);
        assert_eq!(
            atc_summary().unwrap().completeness,
            SnapshotCompleteness::Full
        );
        for index in 0..128 {
            let refused = format!("Refused{index}");
            atc_register_agent(&refused, "claude-code");
            atc_observe_activity(&refused, 2_000_000);
            atc_sync_agent_snapshot(&refused, "codex-cli", None, 2_000_000);
        }
        for name in ["", " \t ", ATC_AGENT_NAME] {
            atc_register_agent(name, "claude-code");
            atc_observe_activity(name, 2_000_000);
            atc_sync_agent_snapshot(name, "claude-code", None, 2_000_000);
        }
        atc_observe_activity("InvalidTimestamp", 0);
        atc_sync_agent_snapshot("Registered", "codex-cli", Some("/new"), 3_000_000);
        atc_observe_activity("Observed", 4_000_000);
        atc_register_agent("Synced", "claude-code");

        let summary = atc_summary().expect("live summary before any tick");
        assert_eq!(summary.completeness, SnapshotCompleteness::Partial);
        assert_eq!(summary.execution_posture, ExecutionPosture::Cautious);
        assert_eq!(summary.kernel.tracked_agents, 3);
        assert_eq!(summary.kernel.max_tracked_agents, 3);
        assert_eq!(summary.kernel.agent_capacity_refusals, 384);
        assert!(summary.kernel.agent_coverage_incomplete);
        assert!(summary.policy.fallback_active);
        assert_eq!(
            summary.policy.fallback_reason.as_deref(),
            Some("agent_capacity")
        );
        {
            let engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(engine.agents.len(), 3);
            assert_eq!(engine.agents["Registered"].program, "codex-cli");
            assert_eq!(
                engine.agents["Registered"].rhythm.last_activity_ts,
                3_000_000
            );
            assert_eq!(engine.agents["Observed"].rhythm.last_activity_ts, 4_000_000);
            assert_eq!(engine.agents["Synced"].program, "claude-code");
            assert!(engine.pending_liveness_feedback.is_empty());
            assert_eq!(engine.resolved_experience_count, 0);
            let thresholds = ATC_THRESHOLDS.get().unwrap().lock().unwrap();
            assert_eq!(thresholds.len(), 3);
            assert!(
                engine
                    .agents
                    .keys()
                    .all(|name| thresholds.contains_key(name))
            );
        }

        reset_global_atc_state_for_test(&config);
        let reset = atc_summary().expect("reset summary");
        assert_eq!(reset.completeness, SnapshotCompleteness::Full);
        assert!(!reset.kernel.agent_coverage_incomplete);
        assert_eq!(reset.kernel.agent_capacity_refusals, 0);
        assert!(ATC_THRESHOLDS.get().unwrap().lock().unwrap().is_empty());
    }

    #[test]
    fn global_atc_init_and_query() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        assert!(atc_enabled());
        atc_register_agent("TestAlpha", "claude-code");
        atc_observe_activity("TestAlpha", 1_000_000);
        assert!(atc_summary().is_some());
    }

    #[test]
    fn atc_summary_sorts_tracked_agents_by_name() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        atc_register_agent("Zulu", "claude-code");
        atc_register_agent("Alpha", "claude-code");
        atc_register_agent("Mike", "claude-code");

        let summary = atc_summary().expect("summary available");
        let names: Vec<&str> = summary
            .tracked_agents
            .iter()
            .map(|agent| agent.name.as_str())
            .collect();
        assert_eq!(names, vec!["Alpha", "Mike", "Zulu"]);

        // Verify new learning-state fields have sane defaults.
        assert_eq!(summary.execution_posture, ExecutionPosture::Normal);
        assert_eq!(summary.completeness, SnapshotCompleteness::Full);
        assert_eq!(summary.regime_state, SummaryRegimeState::Stable);
        assert_eq!(summary.regret_trend, TrendDirection::Flat);
        assert!(!summary.eprocess_alert);
        assert_eq!(summary.experiences_open, 0);
        assert_eq!(summary.experiences_resolved, 0);
        assert_eq!(summary.regime_change_count, 0);
        assert!(summary.snapshot_seq > 0);
        assert!(summary.generated_at_micros > 0);
        assert!(summary.most_impacted_agent.is_none());
        // All agents should have zero interventions initially.
        for agent in &summary.tracked_agents {
            assert_eq!(agent.intervention_count, 0);
        }
    }

    #[test]
    fn disabled_global_atc_ignores_registration_and_activity() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config {
            atc_enabled: false,
            ..Default::default()
        };
        reset_global_atc_state_for_test(&config);

        atc_register_agent("IgnoredAgent", "claude-code");
        atc_observe_activity("IgnoredAgent", 1_000_000);

        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!engine.enabled(), "test setup should keep ATC disabled");
        assert!(
            engine.agents.is_empty(),
            "disabled ATC should not accumulate tracked agents"
        );
    }

    #[test]
    fn observe_activity_auto_registers_unknown_agent() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        atc_observe_activity_with_project("DriftAgent", Some("/tmp/project"), 1_000_000);

        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = engine.agents.get("DriftAgent").expect("agent tracked");
        assert_eq!(entry.program, "unknown-tool");
        assert_eq!(entry.project_key.as_deref(), Some("/tmp/project"));
        assert_eq!(entry.rhythm.last_activity_ts, 1_000_000);
    }

    #[test]
    fn queued_population_cannot_reroute_a_namesake_or_retarget_an_issued_release() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        let name = "BlueFox";
        let last_active = 1_700_000_000_000_000;
        let mut effect = planned_release_for_test(name, "/alpha", last_active);
        for (incoming, stale) in [
            ("/beta", last_active - 1),
            ("/beta", last_active),
            ("alpha", last_active),
        ] {
            atc_sync_agent_snapshot(name, "other-program", Some(incoming), stale);
            let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
            assert_eq!(engine.agents[name].project_key.as_deref(), Some("/alpha"));
            assert_eq!(engine.agents[name].program, "codex-cli");
            assert_eq!(engine.release_effect_admission(&effect), Ok(last_active));
        }

        atc_register_agent_with_project(name, "other-program", Some("/beta"));
        effect.project_key = Some("/beta".into());
        let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
        assert_eq!(
            engine.release_effect_admission(&effect),
            Err("release_project_changed")
        );
        drop(engine);

        // Re-registration alone cannot erase the old time boundary. A queued
        // population snapshot cannot undo the rebind while beta has no rhythm.
        atc_sync_agent_snapshot(name, "stale-program", Some("/alpha"), last_active);
        {
            let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
            assert_eq!(engine.agents[name].project_key.as_deref(), Some("/beta"));
            assert_eq!(engine.agents[name].rhythm.last_activity_ts, 0);
        }
        atc_register_agent_with_project(name, "codex-cli", Some("/alpha"));
        atc_observe_activity_with_project(name, Some("/alpha"), last_active);
        effect.project_key = Some("/alpha".into());
        let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
        assert_eq!(engine.agents[name].rhythm.last_activity_ts, 0);
        assert_eq!(
            engine.release_effect_admission(&effect),
            Err("release_liveness_changed")
        );
        drop(engine);
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn sync_agent_snapshot_does_not_resurrect_from_stale_activity() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        atc_sync_agent_snapshot(
            "BootstrapAgent",
            "claude-code",
            Some("/tmp/project"),
            5_000_000,
        );

        {
            let engine_lock = ATC_ENGINE.get().expect("engine initialized");
            let mut engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = engine
                .agents
                .get_mut("BootstrapAgent")
                .expect("agent tracked");
            entry.state = LivenessState::Dead;
            entry.suspect_since = 4_000_000;
        }

        atc_sync_agent_snapshot(
            "BootstrapAgent",
            "codex-cli",
            Some("/tmp/project"),
            5_000_000,
        );

        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = engine.agents.get("BootstrapAgent").expect("agent tracked");
        assert_eq!(entry.program, "codex-cli");
        assert_eq!(entry.state, LivenessState::Dead);
        assert_eq!(entry.rhythm.last_activity_ts, 5_000_000);
    }

    #[test]
    fn identical_registration_does_not_churn_liveness_schedule() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("StableAgent", "claude-code", Some("/tmp/project"));
        engine.observe_activity("StableAgent", Some("/tmp/project"), 5_000_000);
        let before = engine.agents.get("StableAgent").expect("agent tracked");
        let schedule_version = before.schedule_version;
        let next_review_micros = before.next_review_micros;
        let heap_len = engine.liveness_schedule.len();

        for _ in 0..128 {
            engine.register_agent("StableAgent", "claude-code", Some("/tmp/project"));
        }

        let after = engine.agents.get("StableAgent").expect("agent tracked");
        assert_eq!(after.schedule_version, schedule_version);
        assert_eq!(after.next_review_micros, next_review_micros);
        assert_eq!(engine.liveness_schedule.len(), heap_len);
    }

    #[test]
    fn overdue_population_reviews_are_bounded_and_make_fair_progress() {
        const POPULATION: usize = 940;
        let mut engine = AtcEngine::new_for_testing();
        let observed_at = 1_000_000_i64;
        let review_at = observed_at.saturating_add(30 * 24 * 60 * 60 * 1_000_000);

        for index in 0..POPULATION {
            let agent = format!("HydratedAgent{index:04}");
            engine.register_agent(&agent, "codex-cli", Some("/tmp/hydration"));
            engine.observe_activity(&agent, Some("/tmp/hydration"), observed_at);
        }

        let mut reviewed = HashSet::with_capacity(POPULATION);
        let mut batches = 0_usize;
        loop {
            let due = engine.pop_due_agents(review_at, MAX_LIVENESS_REVIEWS_PER_TICK);
            if due.is_empty() {
                break;
            }
            assert!(
                due.len() <= MAX_LIVENESS_REVIEWS_PER_TICK,
                "one tick exceeded its liveness review budget"
            );
            for agent in due {
                assert!(
                    reviewed.insert(agent),
                    "an overdue agent was reviewed twice"
                );
            }
            batches = batches.saturating_add(1);
        }

        assert_eq!(reviewed.len(), POPULATION);
        assert_eq!(batches, POPULATION.div_ceil(MAX_LIVENESS_REVIEWS_PER_TICK));
    }

    #[test]
    fn dirty_population_reviews_remain_bounded_without_losing_agents() {
        const POPULATION: usize = 940;
        let mut engine = AtcEngine::new_for_testing();
        for index in 0..POPULATION {
            let agent = format!("DirtyAgent{index:04}");
            engine.register_agent(&agent, "codex-cli", Some("/tmp/dirty"));
        }
        engine.liveness_schedule.clear();
        engine.mark_agents_dirty();

        let mut reviewed = HashSet::with_capacity(POPULATION);
        let first_batch = engine.pop_due_agents(i64::MAX, MAX_LIVENESS_REVIEWS_PER_TICK);
        assert_eq!(
            first_batch,
            (0..MAX_LIVENESS_REVIEWS_PER_TICK)
                .map(|index| format!("DirtyAgent{index:04}"))
                .collect::<Vec<_>>(),
            "dirty hydration order must be stable across processes and restarts"
        );
        reviewed.extend(first_batch);
        while !engine.dirty_agents.is_empty() {
            let due = engine.pop_due_agents(i64::MAX, MAX_LIVENESS_REVIEWS_PER_TICK);
            assert!(
                !due.is_empty(),
                "dirty review batching stopped making progress"
            );
            assert!(due.len() <= MAX_LIVENESS_REVIEWS_PER_TICK);
            reviewed.extend(due);
        }

        assert_eq!(reviewed.len(), POPULATION);
    }

    #[test]
    fn policy_dirty_reviews_progress_under_continuously_due_work() {
        let mut engine = AtcEngine::new_for_testing();
        let now_micros = 42_000_000;
        for index in 0..MAX_LIVENESS_REVIEWS_PER_TICK {
            let agent = format!("Scheduled{index:04}");
            engine.register_agent(&agent, "codex-cli", None);
            engine.schedule_entry_for_push(&agent, now_micros);
        }
        let policy_agents: Vec<_> = (0..12).map(|index| format!("Policy{index:04}")).collect();
        for agent in &policy_agents {
            engine.register_agent(agent, "codex-cli", None);
            engine.dirty_agents.insert(agent.clone());
        }

        let mut policy_reviews = Vec::new();
        let mut scheduled_reviews = HashSet::new();
        for _ in 0..3 {
            let due = engine.pop_due_agents(now_micros, MAX_LIVENESS_REVIEWS_PER_TICK);
            assert_eq!(due.len(), MAX_LIVENESS_REVIEWS_PER_TICK);
            assert_eq!(due.iter().collect::<HashSet<_>>().len(), due.len());
            let before = policy_reviews.len();
            for agent in due {
                if agent.starts_with("Scheduled") {
                    scheduled_reviews.insert(agent.clone());
                    // Keep real scheduler work overdue on every pass. Simply
                    // draining a fixed heap cannot expose queue starvation.
                    engine.schedule_entry_for_push(&agent, now_micros);
                } else {
                    policy_reviews.push(agent);
                }
            }
            assert_eq!(
                policy_reviews.len() - before,
                MAX_LIVENESS_REVIEWS_PER_TICK / 2
            );
        }
        assert_eq!(
            policy_reviews, policy_agents,
            "retain policy queue ordering"
        );
        assert_eq!(scheduled_reviews.len(), MAX_LIVENESS_REVIEWS_PER_TICK);
        assert!(engine.dirty_agents.is_empty());
    }

    #[test]
    fn one_review_budget_alternates_between_ready_queues() {
        let mut engine = AtcEngine::new_for_testing();
        for agent in ["Scheduled", "PolicyA", "PolicyB"] {
            engine.register_agent(agent, "codex-cli", None);
        }
        engine.schedule_entry_for_push("Scheduled", 1);
        engine
            .dirty_agents
            .extend(["PolicyA".to_string(), "PolicyB".to_string()]);

        for expected in ["Scheduled", "PolicyA", "Scheduled", "PolicyB"] {
            let dirty_before = engine.dirty_agents.clone();
            let heap_before = engine.liveness_schedule.len();
            let turn_before = engine.dirty_review_next;
            assert_eq!(engine.pop_due_agents(1, 0), [] as [String; 0]);
            assert_eq!(engine.dirty_agents, dirty_before);
            assert_eq!(engine.liveness_schedule.len(), heap_before);
            assert_eq!(engine.dirty_review_next, turn_before);

            assert_eq!(engine.pop_due_agents(1, 1), vec![expected]);
            if expected == "Scheduled" {
                engine.schedule_entry_for_push(expected, 1);
            }
        }
    }

    #[test]
    fn policy_and_timed_review_of_the_same_agent_is_not_duplicated() {
        let mut engine = AtcEngine::new_for_testing();
        for agent in ["AgentA", "AgentB", "AgentC"] {
            engine.register_agent(agent, "codex-cli", None);
            engine.schedule_entry_for_push(agent, 1);
        }
        engine.mark_agents_dirty();
        let due = engine.pop_due_agents(1, MAX_LIVENESS_REVIEWS_PER_TICK);
        assert_eq!(due, vec!["AgentA", "AgentB", "AgentC"]);
        assert!(engine.dirty_agents.is_empty());
        assert!(engine.liveness_schedule.is_empty());
        assert_eq!(
            engine.pop_due_agents(1, MAX_LIVENESS_REVIEWS_PER_TICK),
            [] as [String; 0]
        );
    }

    #[test]
    fn stale_schedule_cleanup_yields_and_keeps_a_due_resume_deadline() {
        const POPULATION: usize = 940;
        let mut engine = AtcEngine::new_for_testing();
        for index in 0..POPULATION {
            let agent = format!("Rescheduled{index:04}");
            engine.register_agent(&agent, "codex-cli", None);
            // These are active, recently probed agents. Otherwise the full
            // tick legitimately selects never-probed identities and replaces
            // their artificial deadlines while this test counts heap pops.
            let entry = engine.agents.get_mut(&agent).expect("registered agent");
            entry.rhythm.observe(1);
            entry.probe_sent_at = 1;
            // Use the production reschedule path to retain two obsolete
            // versions ahead of the actual future review for each identity.
            engine.schedule_entry_for_push(&agent, 1);
            engine.schedule_entry_for_push(&agent, 2);
            engine.schedule_entry_for_push(&agent, 1_000_000);
        }
        let original_entries = engine.liveness_schedule.len();
        assert_eq!(original_entries, POPULATION * 3);

        let now_micros = 3;
        let report = engine.run_tick(now_micros);
        assert!(engine.agents.values().all(|entry| entry.probe_sent_at == 1));
        assert_eq!(report.summary.kernel.due_agents, 0);
        assert_eq!(report.summary.kernel.scheduled_agents, POPULATION);
        assert_eq!(
            original_entries - engine.liveness_schedule.len(),
            MAX_LIVENESS_SCHEDULE_POPS_PER_TICK,
            "a tick must bound stale work as well as completed reviews"
        );
        assert!(
            report
                .summary
                .kernel
                .next_due_micros
                .is_some_and(|due| due <= now_micros)
        );

        let remaining_entries = engine.liveness_schedule.len();
        for _ in 0..100 {
            assert!(
                engine
                    .next_scheduled_review_micros()
                    .is_some_and(|due| due <= now_micros)
            );
        }
        assert_eq!(
            engine.liveness_schedule.len(),
            remaining_entries,
            "health/deadline observation must not drain deferred cleanup"
        );

        let mut passes = 1;
        while engine.liveness_schedule.len() > POPULATION {
            let before = engine.liveness_schedule.len();
            assert_eq!(
                engine.pop_due_agents(now_micros, MAX_LIVENESS_REVIEWS_PER_TICK),
                [] as [String; 0]
            );
            let popped = before - engine.liveness_schedule.len();
            assert!((1..=MAX_LIVENESS_SCHEDULE_POPS_PER_TICK).contains(&popped));
            passes += 1;
            assert!(passes <= (POPULATION * 2).div_ceil(MAX_LIVENESS_SCHEDULE_POPS_PER_TICK));
        }
        assert_eq!(engine.next_scheduled_review_micros(), Some(1_000_000));
        assert_eq!(engine.scheduled_agent_count(), POPULATION);

        let mut reviewed = HashSet::new();
        while !engine.liveness_schedule.is_empty() {
            let due = engine.pop_due_agents(1_000_000, MAX_LIVENESS_REVIEWS_PER_TICK);
            assert_ne!(due, [] as [String; 0]);
            for agent in due {
                assert!(
                    reviewed.insert(agent),
                    "cleanup must not duplicate valid work"
                );
            }
        }
        assert_eq!(
            reviewed.len(),
            POPULATION,
            "cleanup must preserve every valid review"
        );
    }

    #[test]
    fn dirty_backlog_publishes_an_immediate_resume_deadline() {
        let mut engine = AtcEngine::new_for_testing();
        for index in 0..=MAX_LIVENESS_REVIEWS_PER_TICK {
            engine.register_agent(&format!("ResumeAgent{index:04}"), "codex-cli", None);
        }
        engine.liveness_schedule.clear();
        engine.mark_agents_dirty();

        let now_micros = 42_000_000;
        let report = engine.run_tick(now_micros);
        assert_eq!(
            report.summary.kernel.due_agents,
            MAX_LIVENESS_REVIEWS_PER_TICK
        );
        assert_eq!(report.summary.kernel.dirty_agents, 1);
        assert_eq!(
            report.summary.kernel.next_due_micros,
            Some(now_micros),
            "remaining dirty work must keep the operator loop at its bounded tick floor"
        );
    }

    #[test]
    fn sync_population_from_db_seeds_existing_agents() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        let cx = asupersync::Cx::for_testing();
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("atc-sync-population.db");

        let init_conn =
            mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string()).expect("open db");
        init_conn
            .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
            .expect("apply init pragmas");
        init_conn
            .execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
            .expect("initialize base schema");
        match fastmcp_core::block_on(mcp_agent_mail_db::schema::migrate_to_latest_base(
            &cx, &init_conn,
        )) {
            asupersync::Outcome::Ok(_) => {}
            asupersync::Outcome::Err(error) => panic!("apply migrations: {error}"),
            other => panic!("unexpected migration outcome: {other:?}"),
        }
        drop(init_conn);

        let pool =
            mcp_agent_mail_db::create_pool_without_startup_init(&mcp_agent_mail_db::DbPoolConfig {
                database_url: format!("sqlite:///{}", db_path.display()),
                min_connections: 1,
                max_connections: 1,
                run_migrations: false,
                warmup_connections: 0,
                ..Default::default()
            })
            .expect("create pool");

        let project = match fastmcp_core::block_on(mcp_agent_mail_db::queries::ensure_project(
            &cx,
            &pool,
            "/tmp/atc-sync-population",
        )) {
            asupersync::Outcome::Ok(project) => project,
            other => panic!("ensure project: {other:?}"),
        };
        let project_id = project.id.expect("project id");

        let agent = match fastmcp_core::block_on(mcp_agent_mail_db::queries::register_agent(
            &cx,
            &pool,
            project_id,
            "BlueLake",
            "claude-code",
            "gpt5",
            Some("ATC hydration test"),
            None,
            None,
        )) {
            asupersync::Outcome::Ok(agent) => agent,
            other => panic!("register agent: {other:?}"),
        };

        let query_tracker = std::sync::Arc::new(mcp_agent_mail_db::QueryTracker::new());
        query_tracker.enable(None);
        let _query_guard = mcp_agent_mail_db::tracking::set_active_tracker(query_tracker.clone());
        let stats = atc_sync_population_from_db(&pool).expect("sync population");
        assert_eq!(stats.projects, 1);
        assert_eq!(stats.agents, 1);
        assert_eq!(stats.active_agents, 1);
        assert_eq!(
            query_tracker.snapshot().total,
            1,
            "population hydration must stay a single joined query"
        );
        assert_eq!(
            atc_agent_last_activity("BlueLake"),
            Some(agent.last_active_ts)
        );

        let (schedule_version, next_review_micros, schedule_len) = {
            let engine_lock = ATC_ENGINE.get().expect("engine initialized");
            let engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = engine.agents.get("BlueLake").expect("agent tracked");
            (
                entry.schedule_version,
                entry.next_review_micros,
                engine.liveness_schedule.len(),
            )
        };

        const REPEATED_REFRESHES: u64 = 256;
        for _ in 0..REPEATED_REFRESHES {
            let repeated = atc_sync_population_from_db(&pool).expect("repeat population sync");
            assert_eq!(repeated, stats);
        }
        assert_eq!(
            query_tracker.snapshot().total,
            1 + REPEATED_REFRESHES,
            "each population refresh must issue exactly one query"
        );
        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = engine.agents.get("BlueLake").expect("agent tracked");
        assert_eq!(entry.schedule_version, schedule_version);
        assert_eq!(entry.next_review_micros, next_review_micros);
        assert_eq!(engine.liveness_schedule.len(), schedule_len);
        drop(engine);

        let summary = atc_summary().expect("summary");
        assert!(
            summary
                .tracked_agents
                .iter()
                .any(|tracked| tracked.name == "BlueLake"),
            "BlueLake should be present in hydrated ATC population"
        );
    }

    #[test]
    fn sync_population_from_db_clamps_negative_recency_override() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mcp_agent_mail_core::config::with_process_env_overrides_for_test(
            &[("AM_ATC_POPULATION_RECENCY_SECS", "-1")],
            || {
                let config = mcp_agent_mail_core::Config::default();
                reset_global_atc_state_for_test(&config);

                let cx = asupersync::Cx::for_testing();
                let dir = tempfile::tempdir().expect("tempdir");
                let db_path = dir.path().join("atc-sync-population-negative-recency.db");

                let init_conn = mcp_agent_mail_db::DbConn::open_file(db_path.display().to_string())
                    .expect("open db");
                init_conn
                    .execute_raw(mcp_agent_mail_db::schema::PRAGMA_DB_INIT_SQL)
                    .expect("apply init pragmas");
                init_conn
                    .execute_raw(&mcp_agent_mail_db::schema::init_schema_sql_base())
                    .expect("initialize base schema");
                match fastmcp_core::block_on(mcp_agent_mail_db::schema::migrate_to_latest_base(
                    &cx, &init_conn,
                )) {
                    asupersync::Outcome::Ok(_) => {}
                    asupersync::Outcome::Err(error) => panic!("apply migrations: {error}"),
                    other => panic!("unexpected migration outcome: {other:?}"),
                }
                drop(init_conn);

                let pool = mcp_agent_mail_db::create_pool_without_startup_init(
                    &mcp_agent_mail_db::DbPoolConfig {
                        database_url: format!("sqlite:///{}", db_path.display()),
                        min_connections: 1,
                        max_connections: 1,
                        run_migrations: false,
                        warmup_connections: 0,
                        ..Default::default()
                    },
                )
                .expect("create pool");

                let project =
                    match fastmcp_core::block_on(mcp_agent_mail_db::queries::ensure_project(
                        &cx,
                        &pool,
                        "/tmp/atc-sync-population-negative-recency",
                    )) {
                        asupersync::Outcome::Ok(project) => project,
                        other => panic!("ensure project: {other:?}"),
                    };
                let project_id = project.id.expect("project id");

                let agent =
                    match fastmcp_core::block_on(mcp_agent_mail_db::queries::register_agent(
                        &cx,
                        &pool,
                        project_id,
                        "AmberLake",
                        "claude-code",
                        "gpt5",
                        Some("ATC negative recency test"),
                        None,
                        None,
                    )) {
                        asupersync::Outcome::Ok(agent) => agent,
                        other => panic!("register agent: {other:?}"),
                    };

                let stats = atc_sync_population_from_db(&pool).expect("sync population");
                assert_eq!(stats.projects, 1);
                assert_eq!(stats.agents, 1);
                assert_eq!(stats.active_agents, 1);
                assert_eq!(
                    atc_agent_last_activity("AmberLake"),
                    Some(agent.last_active_ts)
                );

                let summary = atc_summary().expect("summary");
                assert!(
                    summary
                        .tracked_agents
                        .iter()
                        .any(|tracked| tracked.name == "AmberLake"),
                    "AmberLake should remain hydrated even when the recency override is negative"
                );
            },
        );
    }

    #[test]
    fn unknown_outcome_identities_do_not_grow_per_agent_calibration() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config {
            atc_enabled: true,
            ..Default::default()
        };
        reset_global_atc_state_for_test(&config);
        atc_register_agent("Tracked", "codex-cli");
        atc_record_outcome(AtcSubsystem::Liveness, Some("Tracked"), 1.0, 100.0, false);
        for index in 0..1_000 {
            atc_record_outcome(
                AtcSubsystem::Liveness,
                Some(&format!("Untracked{index}")),
                1.0,
                100.0,
                false,
            );
        }
        atc_record_outcome(
            AtcSubsystem::Liveness,
            Some(&"x".repeat(ATC_POPULATION_MAX_NAME_BYTES + 1)),
            1.0,
            100.0,
            false,
        );
        let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
        assert_eq!(engine.agents.len(), 1);
        assert_eq!(engine.eprocess.per_agent.len(), 1);
        assert!(engine.eprocess.per_agent.contains_key("Tracked"));
        assert_eq!(ATC_THRESHOLDS.get().unwrap().lock().unwrap().len(), 1);
        // The global process alarmed on the aggregate errors; in safe mode each
        // alarm restarts it (br-vhu2j), so count the alarms rather than read the
        // latest value.
        assert!(
            engine.eprocess.global_restarts() > 0,
            "aggregate errors from unknown identities must still raise the alarm"
        );
        assert!(
            engine.calibration.is_safe_mode(),
            "refused per-agent detail must not discard aggregate safety evidence"
        );
        drop(engine);
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn safe_mode_entered_on_an_eprocess_alarm_exits_after_recovery() {
        // br-vhu2j: an e-value does not fall back below its line once accuracy
        // recovers, so before the restart a real alarm kept ATC in safe mode for
        // good. A sustained run of errors must enter safe mode and raise the
        // alarm; a sustained run of correct outcomes must then let ATC out.
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config {
            atc_enabled: true,
            ..Default::default()
        };
        reset_global_atc_state_for_test(&config);
        for _ in 0..200 {
            atc_record_outcome(AtcSubsystem::Liveness, None, 1.0, 100.0, false);
        }
        {
            let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
            assert!(engine.calibration.is_safe_mode(), "errors enter safe mode");
            assert!(
                engine.eprocess.global_restarts() > 0,
                "the e-process alarmed while in safe mode"
            );
        }
        for _ in 0..400 {
            atc_record_outcome(AtcSubsystem::Liveness, None, 100.0, 1.0, true);
        }
        let engine = ATC_ENGINE.get().unwrap().lock().unwrap();
        assert!(
            !engine.calibration.is_safe_mode(),
            "recovered accuracy must let ATC leave safe mode (e={}, cusum degraded={})",
            engine.eprocess.e_value(),
            engine.cusum.degradation_detected()
        );
        assert!(!engine.eprocess.miscalibrated());
        drop(engine);
        reset_global_atc_state_for_test(&config);
    }

    #[test]
    fn liveness_feedback_alarm_in_safe_mode_restarts_and_recovers() {
        // br-vhu2j: resolved liveness decisions reach the calibration guard
        // through apply_liveness_feedback, not atc_record_outcome. That path must
        // restart an alarm raised in safe mode too, or ATC never leaves it.
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut engine = AtcEngine::new_for_testing();
        let mut t = 1_000_000_i64;
        for _ in 0..200 {
            t += 1_000_000;
            engine.apply_liveness_feedback(
                "BlueLake",
                LivenessAction::DeclareAlive,
                LivenessState::Dead,
                1.0,
                100.0,
                false,
                t,
            );
        }
        assert!(engine.calibration.is_safe_mode(), "errors enter safe mode");
        assert!(
            engine.eprocess.global_restarts() > 0,
            "the alarm raised in safe mode restarted the global test"
        );
        for _ in 0..400 {
            t += 1_000_000;
            engine.apply_liveness_feedback(
                "BlueLake",
                LivenessAction::DeclareAlive,
                LivenessState::Alive,
                1.0,
                1.0,
                true,
                t,
            );
        }
        assert!(
            !engine.calibration.is_safe_mode(),
            "recovered accuracy must let ATC leave safe mode (e={}, cusum degraded={})",
            engine.eprocess.e_value(),
            engine.cusum.degradation_detected()
        );
        assert!(!engine.eprocess.miscalibrated());
    }

    #[test]
    fn disabled_global_atc_ignores_recorded_outcomes() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config {
            atc_enabled: false,
            ..Default::default()
        };
        reset_global_atc_state_for_test(&config);

        atc_record_outcome(
            AtcSubsystem::Liveness,
            Some("IgnoredAgent"),
            10.0,
            90.0,
            false,
        );

        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!engine.enabled(), "test setup should keep ATC disabled");
        assert!(
            (engine.eprocess().e_value() - 1.0).abs() < f64::EPSILON,
            "disabled ATC should not update calibration state"
        );
    }

    #[test]
    fn init_global_atc_rebinds_write_mode_and_kill_switch_to_current_mailbox() {
        use mcp_agent_mail_core::AtcWriteMode;

        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first_root = tempfile::tempdir().expect("first mailbox");
        let second_root = tempfile::tempdir().expect("second mailbox");
        let first_marker = first_root.path().join(".atc_kill_switch");
        let second_marker = second_root.path().join(".atc_kill_switch");
        let mut config = mcp_agent_mail_core::Config {
            storage_root: first_root.path().to_path_buf(),
            atc_enabled: true,
            atc_write_mode: AtcWriteMode::Live,
            ..Default::default()
        };

        crate::atc::init_global_atc(&config);
        assert_eq!(atc_write_mode(), AtcWriteMode::Live);
        activate_kill_switch("first mailbox remains stopped").expect("stop first mailbox");
        assert!(atc_kill_switch_active());

        config.storage_root = second_root.path().to_path_buf();
        config.atc_write_mode = AtcWriteMode::Off;
        crate::atc::init_global_atc(&config);
        let status = kill_switch_status();
        assert_eq!(status["path"], second_marker.display().to_string());
        assert_eq!(status["write_mode"], "off");
        assert_eq!(status["effective_mode"], "off");
        assert_eq!(status["active"], false);
        // A grant is never an outcome (d06682b60), so only a release can show
        // whether this mode recorded the observation.
        atc_note_reservation_released("BlueFox", &[], "/second", 100);
        assert_eq!(
            atc_reservation_outcome_for_agent("BlueFox", "/second", 0),
            None
        );

        activate_kill_switch("second mailbox stopped").expect("stop second mailbox");
        assert_eq!(
            std::fs::read_to_string(&second_marker).expect("second marker"),
            "second mailbox stopped"
        );
        assert_eq!(
            std::fs::read_to_string(&first_marker).expect("first marker retained"),
            "first mailbox remains stopped"
        );
        deactivate_kill_switch().expect("resume second mailbox");
        assert!(!second_marker.exists());
        assert!(first_marker.exists());

        config.atc_write_mode = AtcWriteMode::Live;
        crate::atc::init_global_atc(&config);
        atc_note_reservation_released("BlueFox", &[], "/second", 200);
        assert_eq!(
            atc_reservation_outcome_for_agent("BlueFox", "/second", 0),
            Some(ReservationEventKind::Released)
        );
        activate_kill_switch("suppress new observations").expect("stop live observation");
        atc_note_reservation_released("BlueFox", &[], "/second", 300);
        assert_eq!(
            atc_reservation_outcome_for_agent("BlueFox", "/second", 201),
            None,
            "a stopped mailbox must not record the later release"
        );
        assert_eq!(
            atc_reservation_outcome_for_agent("BlueFox", "/second", 0),
            Some(ReservationEventKind::Released),
            "the earlier release stays recorded"
        );

        config.atc_write_mode = AtcWriteMode::Shadow;
        crate::atc::init_global_atc(&config);
        assert!(atc_kill_switch_active());
        assert_eq!(atc_write_mode(), AtcWriteMode::Off);
        deactivate_kill_switch().expect("resume shadow observation");
        assert_eq!(atc_write_mode(), AtcWriteMode::Shadow);
        atc_note_reservation_released("BlueFox", &[], "/second", 400);
        assert_eq!(
            atc_reservation_outcome_for_agent("BlueFox", "/second", 0),
            None
        );

        config.storage_root = first_root.path().to_path_buf();
        config.atc_write_mode = AtcWriteMode::Live;
        crate::atc::init_global_atc(&config);
        assert!(
            atc_kill_switch_active(),
            "returning to the first mailbox honors its marker"
        );
        assert_eq!(atc_write_mode(), AtcWriteMode::Off);
        assert_eq!(
            std::fs::read_to_string(&first_marker).expect("first marker unchanged"),
            "first mailbox remains stopped"
        );
        assert!(!second_marker.exists());
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
    }

    #[test]
    fn init_global_atc_rebinds_failed_kill_switch_write_without_touching_prior_mailbox() {
        use mcp_agent_mail_core::AtcWriteMode;

        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = tempfile::tempdir().expect("mailbox roots");
        let first_marker = root.path().join(".atc_kill_switch");
        let mut config = mcp_agent_mail_core::Config {
            storage_root: root.path().to_path_buf(),
            atc_enabled: true,
            atc_write_mode: AtcWriteMode::Live,
            ..Default::default()
        };
        crate::atc::init_global_atc(&config);
        activate_kill_switch("retain prior authority").expect("first marker");

        config.storage_root = root.path().join("unavailable-mailbox");
        config.atc_write_mode = AtcWriteMode::Off;
        crate::atc::init_global_atc(&config);
        let error = activate_kill_switch("must not write the old mailbox")
            .expect_err("new unavailable authority must refuse");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(atc_write_mode(), AtcWriteMode::Off);
        assert_eq!(
            std::fs::read_to_string(&first_marker).expect("prior marker retained"),
            "retain prior authority"
        );
        assert!(!config.storage_root.exists());
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
    }

    #[test]
    fn init_global_atc_rebinds_without_a_stale_refresh_changing_current_stop_state() {
        use mcp_agent_mail_core::AtcWriteMode;

        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first_root = tempfile::tempdir().expect("first mailbox");
        let second_root = tempfile::tempdir().expect("second mailbox");
        let first_marker = first_root.path().join(".atc_kill_switch");
        let second_marker = second_root.path().join(".atc_kill_switch");
        let mut config = mcp_agent_mail_core::Config {
            storage_root: first_root.path().to_path_buf(),
            atc_enabled: true,
            atc_write_mode: AtcWriteMode::Live,
            ..Default::default()
        };
        crate::atc::init_global_atc(&config);
        // A refresh that captured its authority before reset can finish later.
        let previous = current_atc_write_policy().expect("first lifetime");
        assert_eq!(previous.effective_mode(), AtcWriteMode::Live);

        std::fs::write(&second_marker, "current mailbox stopped").expect("current stop marker");
        config.storage_root = second_root.path().to_path_buf();
        crate::atc::init_global_atc(&config);
        assert!(atc_kill_switch_active());
        let _ = refresh_kill_switch_policy(&previous);
        assert!(atc_kill_switch_active());
        assert_eq!(atc_write_mode(), AtcWriteMode::Off);
        assert_eq!(
            mcp_agent_mail_core::global_metrics()
                .atc
                .snapshot()
                .kill_switch_enabled_gauge,
            1,
            "an old absent marker cannot clear current stop telemetry"
        );

        deactivate_kill_switch().expect("resume current mailbox");
        std::fs::write(&first_marker, "old mailbox stopped").expect("old stop marker");
        assert_eq!(refresh_kill_switch_policy(&previous), Some(true));
        assert!(!atc_kill_switch_active());
        assert_eq!(atc_write_mode(), AtcWriteMode::Live);
        assert_eq!(
            mcp_agent_mail_core::global_metrics()
                .atc
                .snapshot()
                .kill_switch_enabled_gauge,
            0,
            "an old present marker cannot stop the current mailbox"
        );
        assert!(!second_marker.exists());
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
    }

    #[cfg(unix)]
    #[test]
    fn init_global_atc_rebinds_unreadable_stop_authority_fail_closed() {
        use mcp_agent_mail_core::AtcWriteMode;

        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = tempfile::tempdir().expect("mailbox root");
        let blocked_root = root.path().join("not-a-directory");
        std::fs::write(&blocked_root, "retain this file").expect("invalid parent authority");
        let config = mcp_agent_mail_core::Config {
            storage_root: blocked_root.clone(),
            atc_enabled: true,
            atc_write_mode: AtcWriteMode::Live,
            ..Default::default()
        };
        crate::atc::init_global_atc(&config);
        assert!(atc_kill_switch_active());
        assert_eq!(atc_write_mode(), AtcWriteMode::Off);
        assert!(activate_kill_switch("refused").is_err());
        assert!(deactivate_kill_switch().is_err());
        assert_eq!(
            std::fs::read_to_string(&blocked_root).expect("authority preserved"),
            "retain this file"
        );
        reset_global_atc_state_for_test(&mcp_agent_mail_core::Config::default());
    }

    #[test]
    fn init_global_atc_reinitializes_engine_and_clears_stale_agents() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let seeded_config = mcp_agent_mail_core::Config {
            atc_enabled: true,
            atc_probe_interval_secs: 7,
            ..Default::default()
        };
        init_global_atc(&seeded_config);
        atc_register_agent("StickyAgent", "claude-code");
        atc_observe_activity("StickyAgent", 1_000_000);

        {
            let engine_lock = ATC_ENGINE.get().expect("engine initialized");
            let engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                engine.enabled(),
                "seed config should allow tracked agents before reinit"
            );
            assert_eq!(engine.config.probe_interval_micros, 7_000_000);
            assert!(
                engine.agents.contains_key("StickyAgent"),
                "setup should register a tracked agent before reinit"
            );
        }

        let enabled_config = mcp_agent_mail_core::Config {
            atc_enabled: true,
            atc_probe_interval_secs: 13,
            ..Default::default()
        };
        init_global_atc(&enabled_config);

        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(engine.enabled(), "reinit should refresh enabled state");
        assert_eq!(engine.config.probe_interval_micros, 13_000_000);
        assert!(
            engine.agents.is_empty(),
            "reinit should discard stale tracked agents from prior runtime"
        );
    }

    #[test]
    fn atc_tick_no_actions_for_active_agent() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);
        let now = mcp_agent_mail_core::timestamps::now_micros();
        atc_register_agent("TickTest", "claude-code");
        atc_observe_activity("TickTest", now);
        let actions = atc_tick(now + 1_000_000);
        assert!(!actions.iter().any(
            |a| matches!(a, AtcTickAction::ReleaseReservations { agent } if agent == "TickTest")
        ));
    }

    #[test]
    fn atc_tick_release_candidate_is_not_probed_in_same_tick() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        let now = 9 * 60_000_000 + 600_000_000;
        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        {
            let mut engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            engine.register_agent("ReleaseNoProbe", "claude-code", None);
            for i in 0..10 {
                engine.observe_activity("ReleaseNoProbe", None, i * 60_000_000);
            }
            let entry = engine.agents.get_mut("ReleaseNoProbe").expect("agent");
            for _ in 0..30 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.01),
                    (LivenessState::Flaky, 0.05),
                    (LivenessState::Dead, 0.95),
                ]);
            }
        }

        let actions = atc_tick(now);
        assert!(
            actions.iter().any(|action| matches!(
                action,
                AtcTickAction::ReleaseReservations { agent } if agent == "ReleaseNoProbe"
            )),
            "severely silent agent should still surface a release recommendation"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                AtcTickAction::ProbeAgent { agent } if agent == "ReleaseNoProbe"
            )),
            "same tick should not both release and probe the same agent"
        );
    }

    #[test]
    fn atc_tick_uncertainty_withholds_release_without_false_release_notice() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        let now = 9 * 60_000_000 + 600_000_000;
        let engine_lock = ATC_ENGINE.get().expect("engine initialized");
        {
            let mut engine = engine_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            engine.register_agent("ConformalTick", "claude-code", None);
            for i in 0..10 {
                engine.observe_activity("ConformalTick", None, i * 60_000_000);
            }
            let entry = engine.agents.get_mut("ConformalTick").expect("agent");
            for _ in 0..30 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.01),
                    (LivenessState::Flaky, 0.05),
                    (LivenessState::Dead, 0.95),
                ]);
            }
        }

        let conformal_lock = ATC_CONFORMAL.get().expect("conformal initialized");
        {
            let mut conformal = conformal_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for _ in 0..6 {
                conformal.observe(AtcSubsystem::Liveness, 100.0, 0.0);
            }
        }

        let actions = atc_tick(now);
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                AtcTickAction::ReleaseReservations { agent } if agent == "ConformalTick"
            )),
            "uncertain liveness should suppress automated release"
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                AtcTickAction::SendAdvisory { agent, message }
                    if agent == "ConformalTick"
                        && message.contains("withheld automated release")
            )),
            "suppressed release should emit a softer advisory"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                AtcTickAction::SendAdvisory { agent, message }
                    if agent == "ConformalTick"
                        && message.contains("requested reservation release")
            )),
            "suppressed release should not claim a release request was made"
        );
        let engine = engine_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_ne!(
            engine.agent_liveness("ConformalTick"),
            Some(LivenessState::Dead),
            "suppressed release should not leave the agent in Dead state"
        );
    }

    #[test]
    fn deadlock_cycles_remain_advisory_without_independent_dead_agent_evidence() {
        let mut engine = AtcEngine::new_for_testing();
        let mut graph = ProjectConflictGraph::default();
        graph.generation = 1;
        // `HardEdge::since` must be within `conflict_edge_ttl_micros()` of
        // `now_micros`; anything older gets pruned by
        // `prune_stale_conflicts` at the top of `run_tick`, which would
        // erase the cycle before `detect_deadlocks` ever ran and leave
        // `actions`/`effects` empty. Anchor both edges slightly before
        // `now_micros` so the cycle survives into the deadlock stage.
        let now_micros = 1_700_000_000_000_000_i64;
        let fresh_since = now_micros - 1_000_000; // 1s old → well inside TTL
        graph.hard_edges.insert(
            "AgentA".to_string(),
            vec![HardEdge {
                holder: "AgentA".to_string(),
                blocked: "AgentB".to_string(),
                contested_patterns: vec!["src/lib.rs".to_string()],
                since: fresh_since,
            }],
        );
        graph.hard_edges.insert(
            "AgentB".to_string(),
            vec![HardEdge {
                holder: "AgentB".to_string(),
                blocked: "AgentA".to_string(),
                contested_patterns: vec!["src/main.rs".to_string()],
                since: fresh_since,
            }],
        );
        engine
            .conflict_graphs
            .insert("deadlock-project".to_string(), graph);
        engine.dirty_projects.insert("deadlock-project".to_string());

        let report = engine.run_tick(now_micros);
        assert!(
            !report
                .actions
                .iter()
                .any(|action| matches!(action, AtcTickAction::ReleaseReservations { .. })),
            "deadlock remediation should not auto-release reservations without separate liveness evidence"
        );
        assert!(
            report.actions.iter().any(|action| matches!(
                action,
                AtcTickAction::SendAdvisory { agent, message }
                    if (agent == "AgentA" || agent == "AgentB")
                        && message.contains("Deadlock in deadlock-project")
                        && message.contains("release only inactive work")
            )),
            "deadlock remediation should emit a targeted advisory instead"
        );
        assert!(
            !report
                .effects
                .iter()
                .any(|effect| effect.kind == "release_reservations_requested"),
            "deadlock remediation effects must stay advisory-only"
        );
        assert!(
            report.effects.iter().any(|effect| {
                effect.kind == "send_advisory"
                    && effect.category == "conflict"
                    && effect.semantics.family == "deadlock_remediation"
            }),
            "deadlock remediation should still publish a durable advisory effect"
        );
    }

    #[test]
    fn detect_deadlocks_reuses_cache_until_generation_changes() {
        let mut engine = AtcEngine::new_for_testing();
        let mut graph = ProjectConflictGraph::default();
        graph.generation = 1;
        graph.hard_edges.insert(
            "AgentA".to_string(),
            vec![HardEdge {
                holder: "AgentA".to_string(),
                blocked: "AgentB".to_string(),
                contested_patterns: vec!["src/lib.rs".to_string()],
                since: 1,
            }],
        );
        graph.hard_edges.insert(
            "AgentB".to_string(),
            vec![HardEdge {
                holder: "AgentB".to_string(),
                blocked: "AgentA".to_string(),
                contested_patterns: vec!["src/main.rs".to_string()],
                since: 2,
            }],
        );
        engine
            .conflict_graphs
            .insert("cache-project".to_string(), graph.clone());
        engine.dirty_projects.insert("cache-project".to_string());

        let first = engine.detect_deadlocks();
        assert_eq!(first.len(), 1);
        assert_eq!(engine.deadlock_cache_misses, 1);
        assert_eq!(engine.deadlock_cache_hits, 0);

        let second = engine.detect_deadlocks();
        assert_eq!(second.len(), 1);
        assert_eq!(engine.deadlock_cache_hits, 1);

        engine
            .conflict_graphs
            .get_mut("cache-project")
            .expect("graph")
            .generation += 1;
        engine.dirty_projects.insert("cache-project".to_string());
        let third = engine.detect_deadlocks();
        assert_eq!(third.len(), 1);
        assert_eq!(engine.deadlock_cache_misses, 2);
    }

    #[test]
    fn budgeted_probe_schedule_respects_budget_and_exclusions() {
        let mut agents = HashMap::new();
        for name in ["Alpha", "Beta", "Gamma"] {
            let mut entry = AgentLivenessEntry {
                name: name.to_string(),
                project_key: None,
                program: "claude-code".to_string(),
                state: LivenessState::Alive,
                rhythm: AgentRhythm::new(60.0),
                suspect_since: 0,
                probe_sent_at: 0,
                sprt_log_lr: 0.0,
                core: default_liveness_core(),
                schedule_version: 0,
                next_review_micros: i64::MAX,
            };
            for _ in 0..20 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.3),
                    (LivenessState::Flaky, 0.9),
                    (LivenessState::Dead, 0.9),
                ]);
            }
            agents.insert(name.to_string(), entry);
        }

        let policy = AtcLivenessPolicyArtifact::from_core(
            "probe-test".to_string(),
            &default_liveness_core(),
            3.0,
        );
        let mut excluded = HashSet::new();
        excluded.insert("Alpha".to_string());

        let selected = budgeted_probe_schedule(
            &agents,
            &excluded,
            &policy,
            AtcBudgetMode::Nominal,
            3,
            10,
            10,
            1_000_000,
        );
        assert_eq!(selected.len(), 1, "probe budget should cap the schedule");
        assert_ne!(
            selected[0].agent, "Alpha",
            "excluded agents must be skipped"
        );
    }

    #[test]
    fn budgeted_probe_schedule_respects_slow_controller_limit() {
        let mut agents = HashMap::new();
        for name in ["Alpha", "Beta", "Gamma"] {
            let mut entry = AgentLivenessEntry {
                name: name.to_string(),
                project_key: None,
                program: "claude-code".to_string(),
                state: LivenessState::Alive,
                rhythm: AgentRhythm::new(60.0),
                suspect_since: 0,
                probe_sent_at: 0,
                sprt_log_lr: 0.0,
                core: default_liveness_core(),
                schedule_version: 0,
                next_review_micros: i64::MAX,
            };
            for _ in 0..20 {
                entry.core.update_posterior(&[
                    (LivenessState::Alive, 0.3),
                    (LivenessState::Flaky, 0.9),
                    (LivenessState::Dead, 0.9),
                ]);
            }
            agents.insert(name.to_string(), entry);
        }

        let policy = AtcLivenessPolicyArtifact::from_core(
            "probe-test".to_string(),
            &default_liveness_core(),
            3.0,
        );

        let selected = budgeted_probe_schedule(
            &agents,
            &HashSet::new(),
            &policy,
            AtcBudgetMode::Nominal,
            1,
            1_000_000,
            10,
            1_000_000,
        );
        assert_eq!(
            selected.len(),
            1,
            "slow controller probe limit should cap probe selection"
        );
    }

    #[test]
    fn atc_replay_tick_fixture_records_budget_overrun_debt() {
        let mut engine = AtcEngine::new_for_testing();

        engine.replay_from_ledger([ReplayEvent::Tick {
            total_micros: 186_000,
            tick_budget_micros: 5_000,
            utilization_ratio: 37.2,
            budget_exceeded: true,
            baseline_probe_limit: 3,
        }]);

        assert_eq!(engine.slow_controller.budget_debt_micros(), 181_000);
        assert!(
            engine.slow_controller.probe_budget_fraction <= 0.051,
            "overrun should clamp probe budget fraction near minimum, got {}",
            engine.slow_controller.probe_budget_fraction
        );
        assert_eq!(engine.slow_controller.probe_limit, 1);

        engine.replay_from_ledger([ReplayEvent::Tick {
            total_micros: 1_000,
            tick_budget_micros: 5_000,
            utilization_ratio: 0.2,
            budget_exceeded: false,
            baseline_probe_limit: 3,
        }]);

        assert!(
            engine.slow_controller.budget_debt_micros() < 181_000,
            "subsequent cheap tick should repay some budget debt"
        );
        assert!(
            engine.slow_controller.budget_debt_micros() > 0,
            "one cheap tick should not erase the 186ms overrun debt"
        );
    }

    #[test]
    fn shadow_policy_probe_disagreement_does_not_dilute_regret_average() {
        let mut shadow = AtcShadowPolicyState::default();
        shadow.record_decision_pair(
            LivenessAction::DeclareAlive,
            LivenessAction::Suspect,
            10.0,
            2.0,
        );
        assert!((shadow.average_regret() - 8.0).abs() < f64::EPSILON);

        shadow.record_probe_disagreement(&["Alpha".to_string()], &["Beta".to_string()]);
        assert!(
            (shadow.average_regret() - 8.0).abs() < f64::EPSILON,
            "probe disagreements should not dilute regret averages"
        );
    }

    #[test]
    fn schedule_compaction_discards_stale_heap_entries() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("HeapAgent", "claude-code", None);

        for tick in 1..=65 {
            engine.schedule_entry_for_push("HeapAgent", tick);
        }

        assert_eq!(
            engine.liveness_schedule.len(),
            1,
            "compaction should keep only the latest schedule entry per agent"
        );
        assert_eq!(engine.scheduled_agent_count(), 1);
    }

    #[test]
    fn schedule_compaction_keeps_large_population_bounded_without_roster_scans() {
        const POPULATION: usize = 940;
        let mut engine = AtcEngine::new_for_testing();
        for index in 0..POPULATION {
            let agent = format!("HeapAgent{index:04}");
            engine.register_agent(&agent, "codex-cli", None);
            engine.schedule_entry_for_push(&agent, 1_000_000);
        }

        let bound = POPULATION * 4;
        for generation in 1_i64..=8 {
            for index in 0..POPULATION {
                let agent = format!("HeapAgent{index:04}");
                engine.schedule_entry_for_push(&agent, 1_000_000 + generation);
                assert!(engine.liveness_schedule.len() <= bound);
            }
        }

        // Force one final rebuild and verify exactly one current entry survives
        // for each live scheduled agent.
        while engine.liveness_schedule.len() <= bound {
            engine.liveness_schedule.push(Reverse(ScheduledAgentReview {
                review_at_micros: 1,
                schedule_version: 0,
                agent: "obsolete".to_string(),
            }));
        }
        engine.compact_liveness_schedule_if_needed();
        assert_eq!(engine.liveness_schedule.len(), POPULATION);
        assert_eq!(engine.scheduled_agent_count(), POPULATION);
    }

    #[test]
    fn stale_flaky_agent_reschedules_into_future() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("LaggingAgent", "claude-code", None);

        let now = 600_000_000;
        let old_activity = 1_000_000;
        {
            let entry = engine
                .agents
                .get_mut("LaggingAgent")
                .expect("registered agent");
            entry.state = LivenessState::Flaky;
            entry.rhythm.last_activity_ts = old_activity;
            entry.probe_sent_at = old_activity;
        }

        let incumbent_k = engine.incumbent_policy.suspicion_k;
        engine.reschedule_agent("LaggingAgent", now, incumbent_k);

        let entry = engine.agents.get("LaggingAgent").expect("registered agent");
        let minimum_future_delay = (engine.config.probe_interval_micros / 2).max(250_000);
        assert_eq!(
            entry.next_review_micros,
            now.saturating_add(minimum_future_delay)
        );
        assert!(
            engine
                .next_scheduled_review_micros()
                .is_some_and(|due| due > now),
            "stale flaky agents must not be requeued at an already-overdue timestamp"
        );
    }

    #[test]
    fn observe_activity_reschedules_with_single_agent_adaptive_threshold() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("Adaptive", "claude-code", None);

        let thresholds_lock = ATC_THRESHOLDS.get_or_init(|| Mutex::new(HashMap::new()));
        {
            let mut thresholds = thresholds_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let adaptive = thresholds
                .entry("Adaptive".to_string())
                .or_insert_with(|| AdaptiveThreshold::new(engine.config.suspicion_k));
            for _ in 0..8 {
                adaptive.record_outcome(true);
            }
        }

        let observed_at = 60_000_000;
        engine.observe_activity("Adaptive", None, observed_at);

        let expected_k = AtcEngine::effective_threshold(
            engine.incumbent_policy.suspicion_k,
            current_adaptive_threshold_k("Adaptive"),
            false,
        );
        let entry = engine.agents.get("Adaptive").expect("adaptive agent");
        let expected_review = engine.next_review_time_for_policy(entry, expected_k, observed_at);
        assert_eq!(entry.next_review_micros, expected_review);
    }

    #[test]
    fn atc_tick_report_surfaces_budget_policy_and_kernel_telemetry() {
        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config::default();
        reset_global_atc_state_for_test(&config);

        let now = 10 * 60_000_000;
        atc_register_agent("TelemetryAgent", "claude-code");
        for i in 0..5 {
            atc_observe_activity("TelemetryAgent", i * 60_000_000);
        }

        let report = atc_tick_report(now).expect("tick report");
        assert!(report.summary.budget.tick_budget_micros > 0);
        assert_ne!(report.summary.policy.incumbent_policy_id, "");
        assert!(report.summary.policy.shadow_enabled);
        assert!(
            report.summary.stage_timings.total_micros
                >= report.summary.stage_timings.liveness_micros
        );
        assert!(report.summary.kernel.scheduled_agents >= report.summary.tracked_agents.len());
    }

    #[test]
    fn effect_plan_carries_registered_project_key() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("ProjectAgent", "claude-code", Some("/tmp/project-agent"));

        let core = default_liveness_core();
        let decision_id = engine.ledger.record(&DecisionBuilder {
            subsystem: AtcSubsystem::Liveness,
            decision_class: "liveness_transition",
            subject: "ProjectAgent",
            core: &core,
            action: LivenessAction::Suspect,
            expected_loss: 1.0,
            runner_up_loss: 2.0,
            evidence_summary: "silence threshold exceeded",
            calibration_healthy: true,
            safe_mode_active: false,
            policy_id: Some("policy-test"),
            fallback_reason: None,
            timestamp_micros: 1_000_000,
        });

        let effect = engine
            .effect_plan_for_decision_id(
                decision_id,
                1_000_000,
                "send_advisory",
                "liveness",
                "liveness_monitoring",
                "ProjectAgent".to_string(),
                engine.agent_project_key("ProjectAgent"),
                Some("project-aware advisory".to_string()),
            )
            .expect("effect plan");

        assert_eq!(effect.project_key.as_deref(), Some("/tmp/project-agent"));
        assert_eq!(effect.semantics.family, "liveness_monitoring");
        assert!(effect.semantics.requires_project);
        assert!(!effect.semantics.ack_required);
        assert_eq!(
            effect.semantics.cooldown_key,
            "liveness_monitoring:/tmp/project-agent:ProjectAgent"
        );
    }

    #[test]
    fn effect_ids_are_unique_per_effect_variant() {
        let mut engine = AtcEngine::new_for_testing();
        engine.register_agent("EffectAgent", "claude-code", Some("/tmp/effect-agent"));

        let core = default_liveness_core();
        let decision_id = engine.ledger.record(&DecisionBuilder {
            subsystem: AtcSubsystem::Liveness,
            decision_class: "liveness_transition",
            subject: "EffectAgent",
            core: &core,
            action: LivenessAction::ReleaseReservations,
            expected_loss: 0.5,
            runner_up_loss: 1.5,
            evidence_summary: "posterior dead state crossed release threshold",
            calibration_healthy: true,
            safe_mode_active: false,
            policy_id: Some("policy-test"),
            fallback_reason: None,
            timestamp_micros: 1_000_000,
        });

        let release = engine
            .effect_plan_for_decision_id(
                decision_id,
                1_000_000,
                "release_reservations_requested",
                "liveness",
                "reservation_release",
                "EffectAgent".to_string(),
                engine.agent_project_key("EffectAgent"),
                None,
            )
            .expect("release effect");
        let advisory = engine
            .effect_plan_for_decision_id(
                decision_id,
                1_000_000,
                "send_advisory",
                "liveness",
                "release_notice",
                "EffectAgent".to_string(),
                engine.agent_project_key("EffectAgent"),
                Some("release requested".to_string()),
            )
            .expect("advisory effect");

        assert_ne!(release.effect_id, advisory.effect_id);
        assert!(release.semantics.high_risk_intervention);
        assert_eq!(release.semantics.family, "reservation_release");
        assert_eq!(advisory.semantics.family, "release_notice");
    }

    fn restarted_identity_effect(
        config: &mcp_agent_mail_core::Config,
        timestamp_micros: i64,
    ) -> AtcEffectPlan {
        reset_global_atc_state_for_test(config);
        let mut engine = ATC_ENGINE
            .get()
            .expect("engine initialized")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        engine.register_agent("RestartAgent", "claude-code", Some("/tmp/atc-restart"));
        let core = default_liveness_core();
        let decision_id = engine.ledger.record(&DecisionBuilder {
            subsystem: AtcSubsystem::Liveness,
            decision_class: "liveness_transition",
            subject: "RestartAgent",
            core: &core,
            action: LivenessAction::ReleaseReservations,
            expected_loss: 0.5,
            runner_up_loss: 1.5,
            evidence_summary: "posterior dead state crossed release threshold",
            calibration_healthy: true,
            safe_mode_active: false,
            policy_id: Some("policy-test"),
            fallback_reason: None,
            timestamp_micros,
        });
        engine
            .effect_plan_for_decision_id(
                decision_id,
                timestamp_micros,
                "release_reservations_requested",
                "liveness",
                "reservation_release",
                "RestartAgent".to_string(),
                Some("/tmp/atc-restart".to_string()),
                None,
            )
            .expect("release effect")
    }

    fn reopened_identity_rows(
        db_path: &std::path::Path,
    ) -> Vec<mcp_agent_mail_db::sqlmodel_core::Row> {
        let sidecar = mcp_agent_mail_db::pool::atc_sidecar_sqlite_path(&db_path.to_string_lossy());
        let conn = mcp_agent_mail_db::CanonicalDbConn::open_file(sidecar.as_str())
            .expect("reopen durable experience sidecar");
        conn.query_sync(
            "SELECT experience_id, decision_id, trace_id, state, outcome_json \
             FROM atc_experiences ORDER BY experience_id",
            &[],
        )
        .expect("read persisted decision lifetimes")
    }

    #[test]
    fn restarted_decisions_preserve_independent_durable_outcomes() {
        use mcp_agent_mail_core::{AtcWriteMode, ExperienceOutcome, ExperienceState};

        let _guard = GLOBAL_ATC_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config = mcp_agent_mail_core::Config {
            atc_enabled: true,
            atc_write_mode: AtcWriteMode::Live,
            ..Default::default()
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("atc-restart.sqlite3");
        let pool = mcp_agent_mail_db::DbPool::new(&mcp_agent_mail_db::DbPoolConfig {
            database_url: format!("sqlite:///{}", db_path.display()),
            min_connections: 0,
            max_connections: 1,
            warmup_connections: 0,
            ..Default::default()
        })
        .expect("create file-backed pool");
        assert!(crate::atc_durable_writes_enabled(
            config.atc_write_mode,
            crate::AtcExecutorMode::Live,
            Some(&pool),
            false,
        ));

        let first_ts = 1_700_000_000_000_000;
        let first_effect = restarted_identity_effect(&config, first_ts);
        let append = |effect: &crate::atc::AtcEffectPlan| {
            let row = crate::build_atc_experience_row(effect);
            crate::append_atc_experience_for_effect(&pool, effect, row)
        };
        let first = append(&first_effect).expect("append first lifetime");
        assert_eq!(first.state, ExperienceState::Planned);
        crate::capture_atc_execution_result(
            &pool,
            Some(first.experience_id),
            "live",
            "executed",
            first_ts + 1_000,
        );
        let outcome = ExperienceOutcome {
            observed_ts_micros: first_ts + 2_000,
            label: "clean_release".to_string(),
            correct: true,
            actual_loss: Some(0.0),
            regret: Some(0.0),
            evidence: None,
        };
        crate::block_on(mcp_agent_mail_db::queries::resolve_atc_observed_outcome(
            &asupersync::Cx::for_testing(),
            &pool,
            first.experience_id,
            &outcome,
        ))
        .into_result()
        .expect("resolve first lifetime");
        let first_rows = reopened_identity_rows(&db_path);
        assert_eq!(first_rows.len(), 1);
        let first_outcome = first_rows[0]
            .get_named::<String>("outcome_json")
            .expect("persisted first outcome");

        let second_ts = first_ts + 1_000_000;
        let second_effect = restarted_identity_effect(&config, second_ts);
        assert_eq!(first_effect.decision_id, second_effect.decision_id);
        assert_ne!(first_effect.trace_id, second_effect.trace_id);
        assert_ne!(first_effect.effect_id, second_effect.effect_id);
        let stale_error = append(&first_effect)
            .expect_err("a stale effect cannot attach to a reused decision ID");
        assert!(stale_error.contains("no longer matches"));
        let second = append(&second_effect).expect("append second lifetime");
        assert_ne!(first.experience_id, second.experience_id);
        assert_eq!(second.state, ExperienceState::Planned);
        let repeated = append(&second_effect).expect("repeated append is idempotent");
        assert_eq!(repeated.experience_id, second.experience_id);
        crate::capture_atc_execution_result(
            &pool,
            Some(second.experience_id),
            "live",
            "executed",
            second_ts + 1_000,
        );
        drop(pool);

        let rows = reopened_identity_rows(&db_path);
        assert_eq!(rows.len(), 2);
        let old = &rows[0];
        let new = &rows[1];
        let old_outcome: String = old.get_named("outcome_json").unwrap();
        let new_outcome: Option<String> = new.get_named("outcome_json").unwrap();
        let old_trace: String = old.get_named("trace_id").unwrap();
        let new_trace: String = new.get_named("trace_id").unwrap();
        assert_eq!(old.get_named::<String>("state").unwrap(), "resolved");
        assert_eq!(old_outcome, first_outcome);
        assert_eq!(new.get_named::<String>("state").unwrap(), "executed");
        assert_eq!(new_outcome, None);
        assert_eq!(old_trace, first_effect.trace_id);
        assert_eq!(new_trace, second_effect.trace_id);
    }

    #[test]
    fn engine_loads_policy_bundle_from_disk() {
        let incumbent = AtcLivenessPolicyArtifact::from_core(
            "liveness-incumbent-r99".to_string(),
            &default_liveness_core(),
            4.25,
        );
        let bundle = AtcLivenessPolicyBundle::from_live_policies(
            &incumbent,
            Some(&AtcLivenessPolicyArtifact::candidate_from_incumbent(
                &incumbent,
            )),
            99,
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle_path = dir.path().join("atc-policy-bundle.json");
        std::fs::write(
            &bundle_path,
            serde_json::to_vec_pretty(&bundle).expect("serialize bundle"),
        )
        .expect("write bundle");

        let engine = AtcEngine::new(AtcConfig {
            policy_bundle_path: Some(bundle_path.display().to_string()),
            ..AtcConfig::default()
        });

        assert_eq!(engine.policy_bundle.bundle_hash, bundle.bundle_hash);
        assert_eq!(engine.incumbent_policy.policy_id, "liveness-incumbent-r99");
        assert!((engine.incumbent_policy.suspicion_k - 4.25).abs() < f64::EPSILON);
    }
}
