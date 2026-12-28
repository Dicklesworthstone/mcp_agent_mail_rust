# SPEC: ATC Data-Minimization — Field-Level Classification

> Audited 2026-04-18. Covers every field in `ExperienceRow`, `FeatureVector`,
> `FeatureExtension`, `ExperienceOutcome`, and `NonExecutionReason`.
> Category D mutation-boundary enforcement updated 2026-10-27.

## Principle

ATC stores **metrics, not content**. The type system enforces this for the
hot path (FeatureVector is pure quantized numerics). Freeform fields are
validated at write time by the shared `ExperienceRow::validate_content()`,
`ExperienceOutcome::validate()` and bounded decoded-JSON validator. Public
append, context/state transition, resolve and outcome-amend APIs enforce these
checks before either the file-backed sidecar or in-memory backend writes.

## Privacy Categories

| Cat | Name | Risk | Description |
|-----|------|------|-------------|
| A | Metadata | None | Timestamps, counters, flags, enum variants, quantized values |
| B | Derived/Hashed | Low | Computed from content, not reversible |
| C | Pseudonymous ID | Medium | Correlatable over time but not personally identifying |
| D | Content | **High** | Freeform strings that could leak sensitive data |
| E | Participation | Medium | Coordination patterns enabling social graph inference |
| F | Timing | Low | Bucketized operational tempo metrics |

---

## ExperienceRow Field Classification

| Field | Type | Cat | Rationale |
|-------|------|-----|-----------|
| `experience_id` | u64 | A | Monotonic counter |
| `decision_id` | u64 | A | Monotonic counter |
| `effect_id` | u64 | A | Monotonic counter |
| `trace_id` | String | B | FNV-1a hash of decision context |
| `claim_id` | String | B | Artifact-graph reference (opaque ID) |
| `evidence_id` | String | B | Artifact-graph reference (opaque ID) |
| `state` | enum | A | Lifecycle state (11 fixed variants) |
| `subsystem` | enum | A | ATC subsystem (5 fixed variants) |
| `decision_class` | String | B | Constrained vocabulary (e.g. "liveness.check") |
| `subject` | String | **C** | Agent name (pseudonymous: adjective+noun) |
| `project_key` | Option\<String\> | **C** | Project slug, never the path — may reveal org structure |
| `policy_id` | Option\<String\> | B | Policy artifact reference |
| `effect_kind` | enum | A | Effect taxonomy (7 fixed variants) |
| `action` | String | B | Action label from constrained vocabulary |
| `posterior` | Vec\<(String, f64)\> | A | State labels are constrained; probabilities are numeric |
| `expected_loss` | f64 | A | Numeric metric |
| `runner_up_action` | Option\<String\> | B | Action label from constrained vocabulary |
| `runner_up_loss` | Option\<f64\> | A | Numeric metric |
| `evidence_summary` | String | **D** | Freeform — validated by `contains_secret()`, max 256 UTF-8 bytes |
| `calibration_healthy` | bool | A | Flag |
| `safe_mode_active` | bool | A | Flag |
| `non_execution_reason` | Option\<enum\> | B | Structured enum with numeric fields |
| `outcome` | Option\<struct\> | **D** | Contains freeform `label` and unschematized `evidence` JSON |
| `created_ts_micros` | i64 | A | Timestamp |
| `dispatched_ts_micros` | Option\<i64\> | A | Timestamp |
| `executed_ts_micros` | Option\<i64\> | A | Timestamp |
| `resolved_ts_micros` | Option\<i64\> | A | Timestamp |
| `features` | Option\<FeatureVector\> | A | Pure quantized numerics (see below) |
| `feature_ext` | Option\<FeatureExtension\> | B | Key-value i64 pairs (keys are constrained) |
| `context` | Option\<Value\> | **D** | Unschematized JSON — validated by `contains_secret()` |

## FeatureVector Field Classification

Every field is **Category A (Metadata)** — quantized numerics with no content.

| Field | Type | Range | Subcategory |
|-------|------|-------|-------------|
| `version` | u16 | Fixed | Schema metadata |
| `posterior_alive_bp` | u16 | 0..10000 | Liveness — quantized probability |
| `posterior_flaky_bp` | u16 | 0..10000 | Liveness — quantized probability |
| `silence_secs` | u16 | 0..65535 | Timing (F) — capped at 18.2h |
| `observation_count` | u16 | 0..65535 | Counter |
| `reservation_count` | u8 | 0..255 | Conflict — count only, no file paths |
| `conflict_count` | u8 | 0..255 | Conflict — count only |
| `in_deadlock_cycle` | bool | 0/1 | Conflict — flag |
| `throughput_per_min` | u8 | 0..255 | Timing (F) — capped |
| `inbox_depth` | u8 | 0..255 | Counter |
| `expected_loss_bp` | u16 | 0..10000 | Decision quality — quantized |
| `loss_gap_bp` | u16 | 0..10000 | Decision quality — quantized |
| `calibration_healthy` | bool | 0/1 | Flag |
| `safe_mode_active` | bool | 0/1 | Flag |
| `tick_utilization_bp` | u16 | 0..10000 | Budget — quantized |
| `controller_mode` | u8 | 0..2 | Budget — enum ordinal |
| `risk_tier` | u8 | 0..2 | Stratification — enum ordinal |

**Privacy guarantee:** FeatureVector is `Copy` + all-numeric. No `String`,
no `Value`, no `Vec<u8>`. Content leakage is structurally impossible.

## ExperienceOutcome Field Classification

| Field | Type | Cat | Rationale |
|-------|------|-----|-----------|
| `observed_ts_micros` | i64 | A | Timestamp |
| `label` | String | **D** | Freeform — validated by `contains_secret()` |
| `correct` | bool | A | Flag |
| `actual_loss` | Option\<f64\> | A | Numeric metric |
| `regret` | Option\<f64\> | A | Numeric metric |
| `evidence` | Option\<Value\> | **D** | Unschematized JSON — must be metric-level only |

## NonExecutionReason Field Classification

All variants are **Category B (Derived)** — structured enums with numeric fields.

| Variant | Fields | Cat | Rationale |
|---------|--------|-----|-----------|
| `BudgetExhausted` | budget_name (String), current (f64), threshold (f64) | B | Budget names are constrained vocabulary |
| `SafetyGate` | gate_name (String), risk_score (f64), gate_threshold (f64) | B | Gate names are constrained vocabulary |
| `DeliberateInaction` | no_action_loss (f64), best_action_loss (f64) | A | Pure numerics |
| `CalibrationFallback` | reason (String) | B | Should use constrained vocabulary |

## FeatureExtension Field Classification

| Field | Type | Cat | Rationale |
|-------|------|-----|-----------|
| `ext_version` | u16 | A | Schema version |
| `fields` | Vec\<(String, i64)\> | B | Keys should be constrained vocabulary; values are numeric |

---

## Secret Detection (`contains_secret()`)

Applied to Category D fields by the shared content validator at durable mutation
boundaries. This is heuristic detection of recognizable credential patterns,
not a guarantee that arbitrary content is safe or that every credential format
is recognized.

### Patterns Detected

| Pattern | Type | Match Method |
|---------|------|-------------|
| `AKIA...` / `ASIA...` | AWS access key | Prefix |
| `ghp_` / `gho_` / `ghu_` / `ghs_` / `ghr_` / `github_pat_` | GitHub token | Prefix |
| `xoxb-` / `xoxp-` / `xoxs-` / `xoxa-` | Slack token | Prefix |
| `sk-` / `sk-ant-` | OpenAI/Anthropic key | Token-boundary prefix for short keys; concatenated long-key patterns are also checked |
| `glpat-` | GitLab PAT | Prefix |
| `npm_` | npm token | Prefix |
| `pypi-AgEIcHlwaS5` | PyPI token | Prefix |
| `Bearer ` / `token ` | Authorization header | Prefix |
| `-----BEGIN ... -----` | PEM block | Regex |
| `eyJ...` (3-segment base64) | JWT | Regex |
| `AWS_SECRET_ACCESS_KEY` | AWS env var | Substring |
| `PRIVATE KEY` | Key material | Substring |
| `password=` / `secret=` / `api_key=` / `apikey=` | Credential assignment | Substring |

### Validation Integration

The shared content checks cover:

- `evidence_summary`: secret scan and max 256 UTF-8 bytes.
- `outcome.label` and individual metadata/JSON strings: secret scan and max
  4,096 UTF-8 bytes each.
- `context` and nested `outcome.evidence`: iterative scans of decoded strings
  and object keys, including escaped credential patterns. Each JSON payload is
  limited to depth 16. One aggregate budget covers the row's dynamic fields:
  4,096 inspected values/keys/text fields and 64 KiB including JSON escaping,
  punctuation and numeric encodings. Numeric and boolean metrics remain accepted.
- Context patches: validate both existing and incoming values before recursive
  merge, then validate the result, preventing individually valid patches from
  growing an oversized durable context.

Rejected mutations report fixed field/reason categories without echoing rejected
bytes. Invalid updates preserve the existing row and rollups. These checks do
not redact historical rows or change retention or default ATC write/executor modes.

Before scheduling a message or build-slot observation, the server also checks
the exact fields and scalar types for that event. The summary must match the
event class. A message can carry a numeric ID, thread presence, a subject hash
and delivery metrics. Build-slot events accept a bounded slot identifier,
durations, exclusivity and conflict counts. Both reject extra keys. The generic
database API still accepts other bounded metric contexts for direct callers.

`ExperienceRow::validate()` retains the stricter Bayesian/lifecycle requirements
for learning inserts. Direct append also serves event-only observations such as
deadlock advisories with no posterior, so it enforces shared content validation
without imposing those additional learning-insert requirements.

The API-key detector admits ordinary thread metadata such as `task-build`
and `risk-check`; short `sk-`/`sk-ant-` tokens require a boundary. Long vendor
prefixes and long bare alphanumeric keys are also recognized when concatenated
with an alphanumeric prefix. Authorization and credential-assignment patterns
are scanned after JSON decoding as well. Category B vocabulary classification
describes producer intent; metadata and non-execution reason strings also receive
the shared bounds and secret checks before persistence.

---

## Retention & Archive Rules

| Artifact | Policy window | Git Archive | Current handling |
|----------|-----------|-------------|-------------|
| Open experience rows | 7d stale, 30d terminalize or hold | Never | Scheduled age sweep for open and executed rows |
| Resolved experience rows | 30d detail, 365d with verified rollup | Never | Bounded age sweep and independent hard cap |
| Experience rollups | 730d minimum availability | Never | Aggregate only, no automatic drop |
| Evidence ledger entries | 7d hot, 30d limit | Never | JSONL disposal pending summary and authorization |
| Transparency cards | 180d hot, 365d limit | Never (folded) | Pending batched audit witness |
| Audit summaries | 730d minimum discoverability | Archived | Aggregated only |
| Feature vectors | With parent | Never | Parent denylist |

## Operator Privacy Report

`am robot atc --project <path> --format json` includes a `privacy` report when
the local SQLite mailbox is available. The report is intentionally inventory-only:

- row counts by lifecycle state and privacy classification
- suspected-secret and redaction-candidate counts
- per-project counts keyed by a domain-separated SHA-256 prefix, never by raw
  `project_key`
- per-stratum counts using `{subsystem}:{effect_kind}:{state}` only
- retention windows, redaction options, and schema classification summary from
  this document
- outstanding age counts and last committed cursor progress in `retention_debt`
  (see the [operator runbook](OPERATOR_RUNBOOK.md#atc-retention))

The local rollup fallback groups unrecognized subsystem, effect or risk
labels under `unknown` and includes their counts in the total.

The report never renders raw `subject`, `project_key`, `evidence_summary`,
`outcome_json`, or `context_json` values.

A row is stored as `metadata_only` once its content has passed the checks above.
Rows written before that was recorded keep `legacy_unclassified`, also when they
were checked. Rows are counted as redaction candidates when they have
`contained_suspected_secret = 1` or any class other than `metadata_only` and
`derived_pseudonymous`. The checks recognize known credential patterns; they do
not prove that a row holds nothing private. `category_d_payload_rows` therefore
counts every row with a non-empty Category D column, whatever its class.
