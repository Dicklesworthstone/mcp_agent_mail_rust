# SPEC: ATC Privacy & Data-Minimization Policy

> Audited 2026-04-18. Covers all fields entering the ATC experience pipeline.

## Design Principle

ATC stores **metrics, not content**. Raw message bodies, subjects, file paths, and secrets
must never enter the experience ledger, feature vectors, or transparency cards.

## Field Classification

### Category A — Metadata (No Privacy Concern)

Timestamps, counters, flags, enum variants, quantized probabilities, loss values.
These reveal operational state but not content.

Examples: `experience_id`, `state`, `posterior`, `expected_loss`, `calibration_healthy`,
all `FeatureVector` fields (quantized basis points, capped counters).

### Category B — Derived / Hashed (Low Risk)

Values computed from content but not reversible. Includes `non_execution_reason`
(budget names and thresholds), `FeatureExtension` (i64 key-value pairs).

### Category C — Pseudonymous Identifiers (Medium Risk)

Agent names (`subject`, `most_connected_agent`), project slugs (`project_key`),
thread IDs, policy IDs. Pseudonymous but correlatable over time.

**Mitigation**: Agent names are ephemeral by design (GreenCastle, BlueLake).
Project keys may reveal organizational structure — consider hashing in future.

### Category D — Content Fields (High Risk — Must Not Store Raw Content)

These fields accept freeform strings or `serde_json::Value` and **could** leak
sensitive content if populated incorrectly:

| Field | Location | Current Risk | Mitigation |
|-------|----------|-------------|------------|
| `evidence_summary` | ExperienceRow | HIGH | Must be metric-level summary, never raw text |
| `outcome.label` | ExperienceOutcome | MEDIUM | Should use constrained vocabulary |
| `outcome.evidence` | ExperienceOutcome | HIGH | Unschematized JSON — validate at write time |
| `context` | ExperienceRow | HIGH | Audit metadata — must not contain bodies/paths |
| `evidence` | EvidenceLedgerEntry | CRITICAL | Unschematized JSON — validate at write time |
| `expected` / `actual` | EvidenceLedgerEntry | MEDIUM | Short-lived (30d) but validate |
| `rationale` | CardEvidence | MEDIUM | Summary-level only |

### Category E — Participation Features (Medium Risk)

`ParticipationSnapshot` tracks coordination patterns: `co_participant_count`,
`high_risk_pair_count`, `most_connected_agent`, `recipients` lists.

**Risk**: Enables social graph inference (who coordinates with whom).

**Mitigation**: Participation events are not archived to Git. Summaries use
counts, not names. The `most_connected_agent` field stores a name — consider
replacing with count-only in future.

### Category F — Timing Features (Low Risk)

`silence_secs`, `throughput_per_min`, `active_agent_count`. Bucketized and
capped, revealing operational tempo but not schedules.

## Data-Minimization Rules

1. **No Category D content in feature vectors.** FeatureVector uses only
   quantized numerics — this is already enforced by the type system.

2. **No raw message bodies or subjects** in `evidence_summary`, `context`,
   `outcome.label`, or `outcome.evidence`. Callers must use structured
   summaries (e.g., "agent_responded_within_window" not "RE: Auth refactor").

3. **No file paths** in experience rows. Reservation counts are tracked as
   `reservation_count` (u8) in FeatureVector — paths are never stored.

4. **No secrets** in any field. Message content may contain AWS keys, tokens,
   etc. — ATC must never copy this into the learning pipeline.

5. **Evidence ledger entries are ephemeral.** Keep detail hot for 7 days.
   The 30-day limit requires a verified summary of material decisions.
   Do not archive individual entries to Git. The configured JSONL writer
   currently appends without automatic age rotation.

6. **Raw experience rows must stay out of Git.** The archive publisher
   excludes the root and configured ATC sidecar families, the configured
   evidence ledger and its dot-suffixed rotations. This applies to explicit
   writes and full-tree snapshots. It leaves prior commits intact. Keep
   exports, renamed ledgers and private backups outside the Git worktree.

7. **Transparency cards are batched into summaries.** Individual cards
   are not archived; only periodic audit summaries reach Git.

## Retention Summary

| Artifact | Policy window | Git Archive | Notes |
|----------|-----------------|-------------|-------|
| Open experience rows | Stale at 7 days, terminalize or hold at 30 days | Never | Executed and open rows can expire. Unconfirmed execution remains visible. |
| Resolved experience rows | 30 days of detail, 365 days to witnessed compaction | Never | The hard cap may evict earlier. |
| Experience rollups | At least 730 days of live availability | Never | Aggregate only. The retention registry defines no automatic drop. |
| Evidence ledger entries | 7 days hot, 30 days to disposal | Never | Pending summary and authorized disposal |
| Transparency cards | 180 days hot, 365 days to disposal | Never (folded into summaries) | Pending batched audit witness |
| Audit summaries | At least 730 days of discoverability | Archived | Aggregated, no raw content |
| Feature vectors | With parent row | Never | Quantized only |

## Validation Contract

The `ExperienceRow::validate()` method checks structural invariants. Future
work should add content validation:

- Reject `evidence_summary` longer than 256 chars or containing common
  secret patterns (AWS key prefix, Bearer token, etc.)
- Constrain `outcome.label` to a known vocabulary enum
- Schema-validate `context` and `outcome.evidence` JSON against an allowlist

## Privacy Strengths (Existing)

1. FeatureVector is pure quantized numerics — no content leakage possible
2. Archive checks precede blob writes for the sidecar and configured ledger.
3. Agent names are structurally pseudonymous (adjective+noun)
4. Hybrid search evidence uses query class and numeric budgets without the query text or thread ID.
5. Build-slot observations store conflict counts without copying conflict objects.
6. Activity and reservation outcomes keep the matching scope on the original
   experience. Their evidence holds only event labels and timing metrics.
