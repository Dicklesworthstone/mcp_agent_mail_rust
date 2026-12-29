//! `SQLite` integrity checking for corruption detection and recovery.
//!
//! Provides three levels of checking:
//!
//! 1. **Quick check** (`PRAGMA quick_check`): Fast subset of integrity checks.
//!    Run on pool initialization when `INTEGRITY_CHECK_ON_STARTUP=true`.
//!
//! 2. **Incremental check** (`PRAGMA integrity_check(1)`): First-error-only check.
//!    Suitable for periodic connection-recycle validation.
//!
//! 3. **Full check** (`PRAGMA integrity_check`): Complete scan of the database.
//!    Run on a background schedule (default: every 24 hours).
//!
//! When corruption is detected, the system:
//! - Logs a CRITICAL error with the raw check output.
//! - Returns an `IntegrityCorruption` error so callers can set health to Red.
//! - Optionally attempts recovery via checkpoint + `VACUUM` + validated file copy.

use crate::DbConn;
use crate::error::{DbError, DbResult};
use serde::{Deserialize, Serialize};
use sqlmodel_core::{Row, Value};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

/// Result of an integrity check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityCheckResult {
    /// Whether the check passed (no corruption detected).
    pub ok: bool,
    /// Raw output lines from the PRAGMA.
    pub details: Vec<String>,
    /// Duration of the check in microseconds.
    pub duration_us: u64,
    /// Which kind of check was run.
    pub kind: CheckKind,
}

/// The kind of integrity check that was run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckKind {
    /// `PRAGMA quick_check` — fast subset.
    Quick,
    /// `PRAGMA integrity_check(1)` — first error only.
    Incremental,
    /// `PRAGMA integrity_check` — full scan.
    Full,
}

impl CheckKind {
    const fn as_storage_u8(self) -> u8 {
        match self {
            Self::Quick => 1,
            Self::Incremental => 2,
            Self::Full => 3,
        }
    }

    const fn from_storage_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Quick),
            2 => Some(Self::Incremental),
            3 => Some(Self::Full),
            _ => None,
        }
    }
}

impl std::fmt::Display for CheckKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quick => write!(f, "quick_check"),
            Self::Incremental => write!(f, "integrity_check(1)"),
            Self::Full => write!(f, "integrity_check"),
        }
    }
}

/// Outcome of an integrity check retained for the current process lifetime.
///
/// A passing `quick_check` is weaker evidence than a complete
/// `integrity_check`; callers that need a durable health verdict must inspect
/// [`IntegrityMetrics::last_full_check_outcome`] separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityCheckOutcome {
    /// No check of this class has completed in this process.
    #[default]
    Unknown,
    /// The check completed without reporting corruption.
    Passed,
    /// The check reported corruption or returned no usable result rows.
    Failed,
}

impl IntegrityCheckOutcome {
    const fn as_storage_u8(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Passed => 1,
            Self::Failed => 2,
        }
    }

    const fn from_storage_u8(value: u8) -> Self {
        match value {
            1 => Self::Passed,
            2 => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// Global state tracking the last integrity check result.
static LAST_CHECK: OnceLock<IntegrityCheckState> = OnceLock::new();

#[derive(Debug)]
struct IntegrityCheckState {
    /// Timestamp (microseconds since epoch) of the last successful check.
    last_ok_ts: AtomicI64,
    /// Timestamp (microseconds since epoch) of the last check (success or fail).
    last_check_ts: AtomicI64,
    /// Timestamp (microseconds since epoch) of the last completed full check.
    last_full_check_ts: AtomicI64,
    /// Kind of the latest check. Zero denotes that no check has completed.
    last_check_kind: AtomicU8,
    /// Outcome of the latest check, independent of historical counters.
    last_check_outcome: AtomicU8,
    /// Outcome of the latest full `PRAGMA integrity_check`.
    ///
    /// This deliberately is not cleared by a later `quick_check` success: a
    /// weaker probe cannot attest that corruption found by the complete scan
    /// has been repaired.
    last_full_check_outcome: AtomicU8,
    /// Total number of checks run.
    checks_total: AtomicU64,
    /// Total number of failures detected.
    failures_total: AtomicU64,
    /// Number of failures observed *since the last clean check* — reset to 0
    /// on every passing check. Unlike `failures_total` (a monotonic lifetime
    /// tally), this reflects *current* integrity state: a daemon that saw a
    /// transient failure earlier but is healthy now reports 0 here even while
    /// `failures_total` stays elevated (#164).
    failures_since_last_ok: AtomicU64,
    /// Never-written orphan pages the latest full check was accepted with
    /// (see [`record_reconciled_acceptance`]); zero after any other full check.
    never_written_orphan_pages: AtomicU64,
}

impl IntegrityCheckState {
    const fn new() -> Self {
        Self {
            last_ok_ts: AtomicI64::new(0),
            last_check_ts: AtomicI64::new(0),
            last_full_check_ts: AtomicI64::new(0),
            last_check_kind: AtomicU8::new(0),
            last_check_outcome: AtomicU8::new(IntegrityCheckOutcome::Unknown.as_storage_u8()),
            last_full_check_outcome: AtomicU8::new(IntegrityCheckOutcome::Unknown.as_storage_u8()),
            checks_total: AtomicU64::new(0),
            failures_total: AtomicU64::new(0),
            failures_since_last_ok: AtomicU64::new(0),
            never_written_orphan_pages: AtomicU64::new(0),
        }
    }
}

fn state() -> &'static IntegrityCheckState {
    LAST_CHECK.get_or_init(IntegrityCheckState::new)
}

/// Snapshot of integrity check metrics for health reporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityMetrics {
    pub last_ok_ts: i64,
    pub last_check_ts: i64,
    /// Timestamp of the most recent complete `PRAGMA integrity_check`.
    #[serde(default)]
    pub last_full_check_ts: i64,
    /// The probe that produced `last_check_outcome`, if a probe has run.
    #[serde(default)]
    pub last_check_kind: Option<CheckKind>,
    /// Result of the most recently completed check of any kind.
    #[serde(default)]
    pub last_check_outcome: IntegrityCheckOutcome,
    /// Result of the most recently completed full `PRAGMA integrity_check`.
    ///
    /// This remains `failed` until another full check succeeds; a passing
    /// quick or incremental check cannot overwrite it.
    #[serde(default)]
    pub last_full_check_outcome: IntegrityCheckOutcome,
    pub checks_total: u64,
    /// Monotonic lifetime tally of failed checks since this process started.
    /// This NEVER decreases, so it does not reflect the *current* integrity
    /// verdict — read `failures_since_last_ok` for that (#164).
    pub failures_total: u64,
    /// Failures observed since the last clean check (reset to 0 on each pass).
    /// `0` here with `last_ok_ts == last_check_ts` means the DB is currently
    /// healthy regardless of how large `failures_total` is.
    #[serde(default)]
    pub failures_since_last_ok: u64,
    /// Pages the latest full check reported as never used and the canonical
    /// second opinion proved never written (zero-filled, unreferenced). They
    /// are leaked space, not data damage: the full check counts as passed and
    /// a `VACUUM`-class rewrite reclaims them. Zero when the latest full check
    /// had no such finding.
    #[serde(default)]
    pub never_written_orphan_pages: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxIntegrityStatus {
    Healthy,
    Suspect,
    Broken,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxIntegrityVerdict {
    pub status: MailboxIntegrityStatus,
    pub metrics: IntegrityMetrics,
    pub check: Option<IntegrityCheckResult>,
    pub detail: String,
}

/// Get current integrity check metrics.
#[must_use]
pub fn integrity_metrics() -> IntegrityMetrics {
    let s = state();
    let runtime_failures = mcp_agent_mail_core::global_metrics()
        .db
        .integrity_failures_total
        .load();
    IntegrityMetrics {
        last_ok_ts: s.last_ok_ts.load(Ordering::Relaxed),
        last_check_ts: s.last_check_ts.load(Ordering::Relaxed),
        last_full_check_ts: s.last_full_check_ts.load(Ordering::Relaxed),
        last_check_kind: CheckKind::from_storage_u8(s.last_check_kind.load(Ordering::Relaxed)),
        last_check_outcome: IntegrityCheckOutcome::from_storage_u8(
            s.last_check_outcome.load(Ordering::Relaxed),
        ),
        last_full_check_outcome: IntegrityCheckOutcome::from_storage_u8(
            s.last_full_check_outcome.load(Ordering::Relaxed),
        ),
        checks_total: s.checks_total.load(Ordering::Relaxed),
        failures_total: s
            .failures_total
            .load(Ordering::Relaxed)
            .saturating_add(runtime_failures),
        failures_since_last_ok: s.failures_since_last_ok.load(Ordering::Relaxed),
        never_written_orphan_pages: s.never_written_orphan_pages.load(Ordering::Relaxed),
    }
}

/// Record that the reconciled verdict accepted a check the primary probe failed.
///
/// [`evaluate_check_rows`] stores the primary engine's raw outcome. When the
/// pool then reconciles that failure against the canonical second opinion and
/// accepts the file (`crate::pool`'s reconcile step), the stored outcome must
/// follow the reconciled verdict: the guard's sticky "latest full check failed"
/// gate and the health surface both read it, and would otherwise keep refusing
/// a file the pool has just certified.
///
/// `never_written_orphan_pages` is the size of the proven never-written class
/// the acceptance rests on (zero for every other accepted class). It is
/// retained for full checks so the leak stays visible while it stands.
/// The lifetime `failures_total` tally is left as recorded.
pub fn record_reconciled_acceptance(kind: CheckKind, never_written_orphan_pages: u64) {
    let s = state();
    let passed = IntegrityCheckOutcome::Passed.as_storage_u8();
    s.last_check_outcome.store(passed, Ordering::Relaxed);
    if kind == CheckKind::Full {
        s.last_full_check_outcome.store(passed, Ordering::Relaxed);
        s.never_written_orphan_pages
            .store(never_written_orphan_pages, Ordering::Relaxed);
    }
    s.last_ok_ts.store(crate::now_micros(), Ordering::Relaxed);
    s.failures_since_last_ok.store(0, Ordering::Relaxed);
}

#[must_use]
pub fn inspect_mailbox_integrity(db_path: &Path, kind: CheckKind) -> MailboxIntegrityVerdict {
    let metrics_before = integrity_metrics();
    if db_path.as_os_str() == ":memory:" {
        return MailboxIntegrityVerdict {
            status: MailboxIntegrityStatus::Skipped,
            metrics: metrics_before,
            check: None,
            detail: "In-memory database (integrity check skipped)".to_string(),
        };
    }

    // `DbConn::open_file` opens SQLite with `SQLITE_OPEN_CREATE`, which would
    // silently materialize an empty DB stub for a missing mailbox.  Integrity
    // inspection is read-only diagnostics — refuse gracefully so external
    // callers of this `pub` surface can't inadvertently leave behind a
    // zero-byte `.sqlite3` file.
    if !db_path.exists() {
        return MailboxIntegrityVerdict {
            status: MailboxIntegrityStatus::Skipped,
            metrics: metrics_before,
            check: None,
            detail: format!("Database file not found: {}", db_path.display()),
        };
    }

    // Engine-dispatching: a family without a FrankenSQLite namespace pair
    // (canonical-written, restored, reconstructed) is checked through
    // canonical SQLite instead of being reported Broken at open time.
    let conn = match crate::pool::open_guarded_read_only_sqlite_file(
        db_path,
        "mailbox integrity diagnostic",
    ) {
        Ok(conn) => conn,
        Err(error) => {
            if !crate::error::classify_db_error_message(&error.to_string()).safe_to_retry {
                mcp_agent_mail_core::global_metrics()
                    .corruption
                    .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::OpenFailure);
            }
            return MailboxIntegrityVerdict {
                status: MailboxIntegrityStatus::Broken,
                metrics: metrics_before,
                check: None,
                detail: format!("Cannot open database for integrity check: {error}"),
            };
        }
    };
    match run_check_with(|sql| conn.query_sync(sql, &[]), kind) {
        Ok(check) => MailboxIntegrityVerdict {
            status: MailboxIntegrityStatus::Healthy,
            metrics: integrity_metrics(),
            detail: format!("{} passed", check.kind),
            check: Some(check),
        },
        Err(DbError::IntegrityCorruption { details, .. })
            if integrity_details_are_suspect(&details) =>
        {
            MailboxIntegrityVerdict {
                status: MailboxIntegrityStatus::Suspect,
                metrics: integrity_metrics(),
                detail: format!(
                    "{} reported benign/suspect findings: {}",
                    kind,
                    details.join("; ")
                ),
                check: Some(IntegrityCheckResult {
                    ok: false,
                    details,
                    duration_us: 0,
                    kind,
                }),
            }
        }
        Err(error) => MailboxIntegrityVerdict {
            status: MailboxIntegrityStatus::Broken,
            metrics: integrity_metrics(),
            check: None,
            detail: error.to_string(),
        },
    }
}

/// GH#247: how many unused-page rows (`Page N: never used` / `Page N is never used`)
/// an integrity check may report before the "benign freelist/accounting
/// slack" classification stops applying.
///
/// A handful of unaccounted pages is the known benign residual class (engine
/// page-accounting slack after crash recovery). But `PRAGMA integrity_check`
/// reports each orphaned page as its own row, so whole-file page loss looks
/// like the SAME class at a vastly larger magnitude — fleet incidents showed
/// 59–72% of all pages orphaned while the bare (100-error-capped) check
/// reported exactly 100 `never used` rows that this classifier then waved
/// through as benign. Bounding the class by row count keeps the false-positive
/// tolerance for genuine slack while refusing to call mass page loss healthy.
pub const BENIGN_UNUSED_PAGE_ROW_LIMIT: usize = 16;

/// GH#247: explicit error-row ceiling for the full `PRAGMA integrity_check`.
///
/// The bare pragma stops after 100 errors by default, which both under-reports
/// severity and lets magnitude-sensitive classifiers
/// ([`integrity_details_are_suspect`]) misread whole-file page loss as a
/// small benign residual. Every full check issued through this module passes
/// this limit explicitly.
pub const INTEGRITY_CHECK_MAX_ERROR_ROWS: usize = 1_000_000;

#[must_use]
pub fn integrity_details_are_suspect(details: &[String]) -> bool {
    if details.is_empty() {
        return false;
    }
    let mut unused_page_rows = 0_usize;
    for detail in details {
        let trimmed = detail.trim();
        let lower = trimmed.to_ascii_lowercase();
        // Section headers like "*** in database main ***" carry no verdict.
        // Only the complete sidecar advisory is harmless: the same words
        // inside a constraint diagnostic can be a table or column name.
        if lower == "ok"
            || lower == "wal without shm"
            || (trimmed.starts_with("***") && trimmed.ends_with("***"))
        {
            continue;
        }
        if crate::never_written_pages::never_used_page_number(trimmed).is_some() {
            unused_page_rows += 1;
            continue;
        }
        return false;
    }
    // GH#247: the unused-page class is only benign in small numbers. Beyond
    // the slack limit it is page loss and must be treated as corruption.
    unused_page_rows <= BENIGN_UNUSED_PAGE_ROW_LIMIT
}

/// br-mdfpz: names of damaged indexes when EVERY integrity-check detail row
/// is index-level-only damage that a plain `REINDEX` can rebuild.
///
/// This is the class behind the 2026-08-12 csd incident, where two corrupt
/// `file_reservations` indexes routed startup into a nine-day archive
/// reconstruction crash loop that a seconds-long `REINDEX` would have healed
/// (the table b-trees were intact throughout).
///
/// Returns `Some(index_names)` only when at least one row is index-class
/// damage (`wrong # of entries in index <name>` or `row <N> missing from
/// index <name>`, or FrankenSQLite's exact complaint about an index's key
/// order or free list) and every other row is either the `*** in database ... ***`
/// section header or a benign finding (freelist/sidecar slack, per
/// [`integrity_details_are_suspect`]'s classes). Any other row — page-level
/// damage, fragmentation accounting, b-tree errors — disqualifies the fast
/// path and `None` is returned so callers escalate to repair/reconstruct.
///
/// The returned names are **diagnostic witnesses, not a complete repair
/// target list**. SQLite's checker can identify one damaged secondary index
/// while a sibling index on the same table also needs rebuilding. A repair
/// caller must resolve each name to its owner table and issue `REINDEX` for
/// every distinct owner table, which rebuilds all of that table's indexes.
#[must_use]
pub fn index_only_corruption_index_names(details: &[String]) -> Option<Vec<String>> {
    fn detail_is_ignorable(detail: &str) -> bool {
        let trimmed = detail.trim();
        let lower = trimmed.to_ascii_lowercase();
        // Match complete orphan-page diagnostics. A constraint failure in a
        // table or column named "unused" is structural damage, not slack.
        (trimmed.starts_with("***") && trimmed.ends_with("***"))
            || lower == "ok"
            || crate::never_written_pages::never_used_page_number(trimmed).is_some()
            || lower == "wal without shm"
    }

    let mut names: Vec<String> = Vec::new();
    let mut unused_page_rows = 0_usize;
    for detail in details {
        if let Some(name) = index_damage_index_name(detail) {
            if name.is_empty() {
                return None;
            }
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_string());
            }
        } else if detail_is_ignorable(detail) {
            // GH#247: unused-page rows are only ignorable as small freelist
            // slack. Mass page loss alongside index damage must escalate to
            // repair/reconstruct, never the REINDEX fast path.
            if crate::never_written_pages::never_used_page_number(detail).is_some() {
                unused_page_rows += 1;
                if unused_page_rows > BENIGN_UNUSED_PAGE_ROW_LIMIT {
                    return None;
                }
            }
        } else {
            return None;
        }
    }
    if names.is_empty() { None } else { Some(names) }
}

/// Share the exact index-damage grammar between repair and typed diagnostics.
fn index_damage_index_name(detail: &str) -> Option<&str> {
    let trimmed = detail.trim();
    if let Some(name) = trimmed.strip_prefix("wrong # of entries in index ") {
        return Some(name.trim());
    }
    if trimmed.starts_with("row ")
        && let Some(pos) = trimmed.find(" missing from index ")
    {
        let name = trimmed[pos + " missing from index ".len()..].trim();
        let rowid = &trimmed["row ".len()..pos];
        if !rowid.is_empty() && rowid.chars().all(|c| c.is_ascii_digit()) {
            return Some(name);
        }
    }

    // FrankenSQLite 0.3.18 returns this complete diagnostic as an
    // integrity_check row. Match the whole message: a broad substring match
    // could mistake a structural error mentioning an index for repairable
    // index-only damage. Backtick-ambiguous names remain unclassified.
    let franken = trimmed
        .strip_prefix("database disk image is malformed: ")
        .unwrap_or(trimmed);
    let named = franken.strip_prefix("index `")?;
    let name = named
        .strip_suffix("` entries are out of order for their declared key directions")
        .or_else(|| stale_free_list_index_name(named))?;
    (!name.is_empty() && !name.contains('`') && !name.chars().any(char::is_control)).then_some(name)
}

/// The name in FrankenSQLite's complete report of an index page whose free
/// list is invalid, without the leading ``index ` ``.
///
/// Releasing many reservations on v0.3.41 could leave such a page: its free
/// list pointed into its own cells (GH#439). The table and every index entry
/// are intact, so rebuilding the index is the whole repair.
///
/// The page follows the name as `: page 5` or ` root page 5`. The full check
/// gives the way to it from the root: ` root -> child[3] -> right_child: page 5`.
fn stale_free_list_index_name(named: &str) -> Option<&str> {
    fn is_number(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
    }
    fn is_step(step: &str) -> bool {
        step == "right_child"
            || step
                .strip_prefix("child[")
                .and_then(|rest| rest.strip_suffix(']'))
                .is_some_and(is_number)
    }

    let (place, block) = named.split_once(" freeblocks invalid: invalid freeblock: offset=")?;
    let (offset, sizes) = block.split_once(" size=")?;
    let (size, usable_size) = sizes.split_once(" usable_size=")?;
    let (place, page) = place.rsplit_once("page ")?;
    let (name, way) = place.split_once('`')?;
    let is_known_place = matches!(way, ": " | " root " | " root: ")
        || way
            .strip_prefix(" root -> ")
            .and_then(|rest| rest.strip_suffix(": "))
            .is_some_and(|steps| steps.split(" -> ").all(is_step));
    (is_known_place && [page, offset, size, usable_size].into_iter().all(is_number)).then_some(name)
}

/// GH#293: index names when every integrity-check row is a collated-index
/// ordering or lookup complaint.
///
/// Matches when EVERY non-benign integrity-check row is
/// an index *ordering* or *lookup* complaint — canonical SQLite's
/// `row <N> missing from index <name>` or the primary engine's
/// ``index `<name>` entries are out of order …`` — and no row reports an
/// entry-count mismatch or any other damage.
///
/// That exact signature is what two engines produce when they fold a
/// `COLLATE NOCASE` key in opposite directions: every entry is present (the
/// counts agree), but the checker's binary search misses the rows whose
/// position depends on how `[` (0x5B) compares to ASCII letters. Callers
/// confirm each named index really declares a non-BINARY collation before
/// treating the verdict as a collation disagreement rather than damage. A
/// genuinely torn index also loses entries, which surfaces as
/// `wrong # of entries in index …` and disqualifies this class.
/// Each row must match a complete checker diagnostic; words embedded in a
/// constraint error or another diagnostic are not index-order evidence.
#[must_use]
pub fn collated_index_disagreement_index_names(details: &[String]) -> Option<Vec<String>> {
    fn detail_is_ignorable(detail: &str) -> bool {
        let trimmed = detail.trim();
        let lower = trimmed.to_ascii_lowercase();
        (trimmed.starts_with("***") && trimmed.ends_with("***"))
            || lower == "ok"
            || lower == "wal without shm"
    }

    let mut names: Vec<String> = Vec::new();
    for detail in details {
        if detail_is_ignorable(detail) {
            continue;
        }
        let name = collated_index_detail_name(detail)?.to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() { None } else { Some(names) }
}

/// Extract a name only from a complete individual checker row.
fn collated_index_detail_name(detail: &str) -> Option<&str> {
    fn quoted_name_is_valid(name: &str) -> bool {
        !name.is_empty() && !name.contains('`') && !name.chars().any(char::is_control)
    }

    let trimmed = detail.trim();
    let diagnostic = trimmed
        .strip_prefix("database disk image is malformed: ")
        .unwrap_or(trimmed);
    // Reuse the bounded canonical lookup and primary key-order grammar,
    // excluding entry-count damage from the collation-disagreement class.
    if diagnostic.starts_with("row ") || diagnostic.starts_with("index `") {
        return index_damage_index_name(diagnostic)
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
    }

    let (owner, quoted_index) = diagnostic.split_once(" is missing from index `")?;
    let index = quoted_index.strip_suffix('`')?;
    if !quoted_name_is_valid(index) {
        return None;
    }
    let table = if let Some(rest) = owner.strip_prefix("table `") {
        let (table, rowid) = rest.split_once("` rowid ")?;
        rowid.parse::<i64>().ok()?;
        table
    } else {
        owner
            .strip_prefix("a row of WITHOUT ROWID table `")?
            .strip_suffix('`')?
    };
    quoted_name_is_valid(table).then_some(index)
}

/// The index a rendered primary ordering/lookup complaint names.
///
/// Understands every spelling the two engines use: ``index `NAME` entries are out of order …`` and
/// ``table `t` rowid N is missing from index `NAME` `` (primary engine),
/// `row N missing from index NAME` (canonical SQLite), and the older
/// `… for index NAME` form, including existing rendered wrappers. Individual
/// checker rows use the complete grammar in
/// [`collated_index_disagreement_index_names`]. Returns `None` for
/// `wrong # of entries in index NAME`, which is a real count mismatch.
#[must_use]
pub fn index_order_complaint_index_name(detail: &str) -> Option<String> {
    let lower = detail.to_ascii_lowercase();
    if !(lower.contains("entries are out of order") || lower.contains("missing from index")) {
        return None;
    }
    let name_token = |rest: &str| -> Option<String> {
        let rest = rest.trim_start().trim_start_matches(['`', '"']);
        let name: String = rest
            .chars()
            .take_while(|c| !(c.is_whitespace() || matches!(c, '`' | '"' | ';' | ',' | ')')))
            .collect();
        (!name.is_empty()).then_some(name)
    };
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find("index ") {
        let after = search_from + rel + "index ".len();
        if let Some(name) = name_token(&detail[after..])
            && !matches!(name.as_str(), "entries" | "entry" | "is" | "for")
        {
            return Some(name);
        }
        search_from = after;
    }
    None
}

/// Run `PRAGMA quick_check` on an open connection.
///
/// This is fast (typically <100ms) and catches most common corruption.
/// Suitable for startup validation.
pub fn quick_check(conn: &DbConn) -> DbResult<IntegrityCheckResult> {
    run_check(conn, CheckKind::Quick)
}

/// Run `PRAGMA integrity_check(1)` — stops after the first error.
///
/// Faster than a full check but provides less detail. Suitable for
/// periodic connection-recycle checks.
pub fn incremental_check(conn: &DbConn) -> DbResult<IntegrityCheckResult> {
    run_check(conn, CheckKind::Incremental)
}

/// Run a full `PRAGMA integrity_check`.
///
/// This scans the entire database and can take seconds on large databases.
/// Run on a dedicated connection, not from the pool hot path.
pub fn full_check(conn: &DbConn) -> DbResult<IntegrityCheckResult> {
    run_check(conn, CheckKind::Full)
}

#[must_use]
pub const fn preferred_check_sql(kind: CheckKind) -> &'static str {
    check_sql_candidates(kind)[0]
}

#[must_use]
pub const fn fallback_check_sql(kind: CheckKind) -> &'static str {
    match kind {
        CheckKind::Quick => "PRAGMA quick_check",
        CheckKind::Incremental => "PRAGMA integrity_check(1)",
        CheckKind::Full => "PRAGMA integrity_check(1000000)",
    }
}

/// Candidate SQL forms for one integrity probe, in preference order.
///
/// GH#247: the full check passes an explicit error-row limit
/// ([`INTEGRITY_CHECK_MAX_ERROR_ROWS`]) because the bare pragma caps at 100
/// errors, which masked whole-file page loss (100 reported rows vs 59–72% of
/// all pages actually orphaned) behind the "small benign residual" class. The
/// bare forms remain as final fallbacks for engines that reject the argument.
#[must_use]
pub const fn check_sql_candidates(kind: CheckKind) -> &'static [&'static str] {
    match kind {
        CheckKind::Quick => &[
            "SELECT quick_check FROM pragma_quick_check()",
            "PRAGMA quick_check",
        ],
        CheckKind::Incremental => &[
            "SELECT integrity_check FROM pragma_integrity_check() LIMIT 1",
            "PRAGMA integrity_check(1)",
        ],
        CheckKind::Full => &[
            "SELECT integrity_check FROM pragma_integrity_check(1000000)",
            "PRAGMA integrity_check(1000000)",
            "SELECT integrity_check FROM pragma_integrity_check()",
            "PRAGMA integrity_check",
        ],
    }
}

/// Run an integrity probe across the candidate SQL forms for `kind`.
///
/// Best-effort fallback order: table-valued pragma first, then the classic
/// PRAGMA statement; for the full check the explicitly-uncapped forms come
/// before the bare 100-error-capped legacy forms.
///
/// Some SQLite-compatible engines in this workspace still do not implement the
/// table-valued `pragma_*` functions or pragma arguments. Callers should use
/// this helper instead of hardcoding the preferred SQL so runtime probes,
/// doctor flows, and recovery all behave consistently.
pub fn probe_check_rows<F>(mut query: F, kind: CheckKind) -> Result<Vec<Row>, String>
where
    F: FnMut(&str) -> Result<Vec<Row>, String>,
{
    let candidates = check_sql_candidates(kind);
    let mut errors: Vec<String> = Vec::new();
    let mut empty_ok = false;
    for sql in candidates {
        match query(sql) {
            Ok(rows) if !rows.is_empty() => return Ok(rows),
            Ok(_) => {
                // An empty result is not authoritative (a healthy check always
                // yields at least the "ok" row); remember it and try the next
                // form, but treat it as success if nothing better exists.
                empty_ok = true;
            }
            Err(error) => errors.push(format!("`{sql}`: {error}")),
        }
    }
    if empty_ok {
        return Ok(Vec::new());
    }
    Err(format!(
        "every {kind}{PROBE_FORMS_EXHAUSTED_MARKER} — {}",
        errors.join("; ")
    ))
}

/// Message fragment [`probe_check_rows`] emits when every SQL form of one
/// check failed, i.e. the connection opened but the check statement itself
/// could not run.
const PROBE_FORMS_EXHAUSTED_MARKER: &str = " probe form failed";

/// Whether `message` is (or wraps) a [`probe_check_rows`] failure in which
/// every probe form of a check failed on an open connection.
///
/// Callers use this to tell "SQLite opened the file but could not execute
/// `integrity_check` on it" apart from open/staging failures.
#[must_use]
pub fn is_probe_forms_exhausted_message(message: &str) -> bool {
    message.contains(PROBE_FORMS_EXHAUSTED_MARKER)
}

/// Compact, bounded rendering of integrity-check detail rows.
///
/// An uncapped full check (GH#247) can return hundreds of thousands of rows;
/// joining them verbatim into logs or verdict strings would flood journals
/// and truncate away the magnitude, which is the most important signal.
/// Shows the first few rows plus an explicit total and unused-page-row count.
#[must_use]
pub fn summarize_check_details(details: &[String]) -> String {
    /// Repetitive unused-page rows shown before eliding.
    const SHOWN_UNUSED: usize = 5;
    /// Distinctive (non-unused-page) rows shown before eliding. Generous so
    /// class-signature substrings (e.g. the known `NOCASE` index-order false
    /// positive that [`crate::pool`] greps from the message) survive the
    /// summary for realistic outputs.
    const SHOWN_DISTINCTIVE: usize = 50;

    if details.len() <= SHOWN_UNUSED {
        return details.join("; ");
    }
    let mut shown: Vec<&str> = Vec::new();
    let mut unused_page_rows = 0_usize;
    let mut distinctive_rows = 0_usize;
    for detail in details {
        if crate::never_written_pages::never_used_page_number(detail).is_some() {
            unused_page_rows += 1;
            if unused_page_rows <= SHOWN_UNUSED {
                shown.push(detail);
            }
        } else {
            distinctive_rows += 1;
            if distinctive_rows <= SHOWN_DISTINCTIVE {
                shown.push(detail);
            }
        }
    }
    let elided = details.len() - shown.len();
    if elided == 0 {
        return shown.join("; ");
    }
    format!(
        "{}; … {} more row(s) elided ({} unused-page row(s) of {} total)",
        shown.join("; "),
        elided,
        unused_page_rows,
        details.len()
    )
}

#[must_use]
pub fn extract_check_details(rows: &[Row], kind: CheckKind) -> Vec<String> {
    let primary_column = match kind {
        CheckKind::Quick => "quick_check",
        CheckKind::Incremental | CheckKind::Full => "integrity_check",
    };

    let mut details: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            // A present but non-text authoritative column is invalid evidence;
            // do not replace it with an unrelated text column or silently drop
            // the row. Otherwise `[ok, NULL]` would become a healthy verdict.
            let value = row
                .get_by_name(primary_column)
                .or_else(|| row.get_by_name("integrity_check"))
                .or_else(|| row.get_by_name("quick_check"))
                .or_else(|| row.values().next());
            match value {
                Some(Value::Text(text)) if !text.trim().is_empty() => text.clone(),
                Some(Value::Text(_)) => {
                    format!("{kind} row {} contained empty check output", index + 1)
                }
                _ => format!(
                    "{kind} row {} had no extractable text check value",
                    index + 1
                ),
            }
        })
        // GH#247: some drivers return the ENTIRE check output as one
        // newline-joined text value. Before this split, a single row holding
        // "*** in database main ***\nPage 2: never used\n…\nPage 137: never
        // used" counted as ONE detail — so magnitude-sensitive classifiers
        // ([`integrity_details_are_suspect`]) saw one benign-looking row no
        // matter how many pages were lost, and a multi-line row mixing benign
        // and corruption text could match a benign substring class. Normalize
        // to one detail per reported line so every consumer sees the same
        // per-finding granularity.
        .flat_map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();

    if details.is_empty() {
        if rows.is_empty() {
            details.push(format!("{kind} returned no rows"));
        } else {
            details.push(format!(
                "{kind} returned {} row(s) but none had extractable text values",
                rows.len()
            ));
        }
    }

    details
}

/// The first `limit` detail rows joined for a one-line diagnostic.
///
/// Integrity output can run to hundreds of rows (one per orphaned page); a
/// verdict detail only needs the leading ones, plus a count of the rest.
#[must_use]
pub fn first_detail_rows(details: &[String], limit: usize) -> String {
    let shown: Vec<&str> = details
        .iter()
        .map(|row| row.trim())
        .filter(|row| !row.is_empty())
        .take(limit)
        .collect();
    let total = details.iter().filter(|row| !row.trim().is_empty()).count();
    if shown.is_empty() {
        return "(no detail rows)".to_string();
    }
    let mut text = shown.join("; ");
    if total > shown.len() {
        use std::fmt::Write as _;
        let _ = write!(text, " (+{} more)", total - shown.len());
    }
    text
}

#[must_use]
pub fn details_indicate_ok(details: &[String]) -> bool {
    details.len() == 1 && details[0].trim().eq_ignore_ascii_case("ok")
}

/// GH#286: machine-readable class of an integrity-check verdict.
///
/// `PRAGMA integrity_check` reports space-accounting waste (`Page N: never
/// used`) and genuine structural damage in one undifferentiated stream, so a
/// single P0 "possible corruption" verdict covered both "206 MB of dead space,
/// every row readable" and "b-tree pages cross-linked". Operators (and alert
/// rules) need to tell those apart without shelling out to canonical `sqlite3`
/// and re-parsing its English error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityClass {
    /// Every detail row is benign (`ok`, section headers, WAL/sidecar slack).
    Clean,
    /// Only orphaned/unaccounted pages (`Page N: never used`): space
    /// accounting waste. Every b-tree and index is intact and every row is
    /// readable — reclaim (VACUUM) is the remediation, not reconstruct.
    LeakedPagesOnly,
    /// Only index-level damage that a `REINDEX` can rebuild (possibly
    /// alongside benign rows / small page slack).
    IndexOnly,
    /// At least one structural error (b-tree damage, cross-linked pages,
    /// unreadable cells, …). Repair/reconstruct territory.
    Structural,
}

impl IntegrityClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::LeakedPagesOnly => "leaked_pages_only",
            Self::IndexOnly => "index_only",
            Self::Structural => "structural",
        }
    }
}

/// GH#286: classification of one integrity-check detail set, with the counts
/// an alerting rule needs to branch on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityClassification {
    pub class: IntegrityClass,
    /// Complete `Page N: never used` (or `Page N is never used`) rows.
    pub leaked_pages: usize,
    /// Rows that are neither benign nor index-only damage.
    pub structural_errors: usize,
    /// Index-level damage rows (`wrong # of entries in index …`,
    /// `row N missing from index …`, or the runtime's exact key-order error).
    pub index_errors: usize,
    /// First structural error verbatim, for triage without the full stream.
    pub first_structural_error: Option<String>,
}

/// GH#286: classify integrity-check detail rows into a typed verdict.
///
/// Row taxonomy matches the existing classifiers exactly
/// ([`integrity_details_are_suspect`] for the benign/unused classes,
/// [`index_only_corruption_index_names`] for the index-damage grammar), so
/// this adds a machine-readable label without changing what any of those
/// callers decide.
#[must_use]
pub fn classify_check_details(details: &[String]) -> IntegrityClassification {
    let mut leaked_pages = 0_usize;
    let mut structural_errors = 0_usize;
    let mut index_errors = 0_usize;
    let mut first_structural_error: Option<String> = None;
    for detail in details {
        let trimmed = detail.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower == "ok"
            || lower == "wal without shm"
            || (trimmed.starts_with("***") && trimmed.ends_with("***"))
        {
            continue;
        }
        if crate::never_written_pages::never_used_page_number(trimmed).is_some() {
            leaked_pages += 1;
            continue;
        }
        if index_damage_index_name(trimmed).is_some_and(|name| !name.is_empty()) {
            index_errors += 1;
            continue;
        }
        structural_errors += 1;
        if first_structural_error.is_none() {
            first_structural_error = Some(trimmed.to_string());
        }
    }
    let class = if structural_errors > 0 {
        IntegrityClass::Structural
    } else if index_errors > 0 {
        IntegrityClass::IndexOnly
    } else if leaked_pages > 0 {
        IntegrityClass::LeakedPagesOnly
    } else {
        IntegrityClass::Clean
    };
    IntegrityClassification {
        class,
        leaked_pages,
        structural_errors,
        index_errors,
        first_structural_error,
    }
}

fn run_check(conn: &DbConn, kind: CheckKind) -> DbResult<IntegrityCheckResult> {
    run_check_with(|sql| conn.query_sync(sql, &[]), kind)
}

/// Run an integrity check through any query function, so a check can be
/// issued over whichever engine the guarded read-only opener dispatched to.
fn run_check_with<F>(mut query: F, kind: CheckKind) -> DbResult<IntegrityCheckResult>
where
    F: FnMut(&str) -> Result<Vec<Row>, sqlmodel_core::Error>,
{
    let start = std::time::Instant::now();
    let rows: Vec<Row> =
        probe_check_rows(|sql| query(sql).map_err(|error| error.to_string()), kind).map_err(
            |error| {
                if crate::error::contains_fts_index_corruption(&error) {
                    mcp_agent_mail_core::global_metrics()
                        .corruption
                        .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::FtsCheck);
                }
                if crate::error::contains_foreign_key_inconsistency(&error) {
                    mcp_agent_mail_core::global_metrics()
                        .corruption
                        .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::FkCheck);
                }
                DbError::Sqlite(format!("{kind} failed: {error}"))
            },
        )?;

    let duration_us =
        u64::try_from(start.elapsed().as_micros().min(u128::from(u64::MAX))).unwrap_or(u64::MAX);

    evaluate_check_rows(&rows, kind, duration_us)
}

/// Report a `quick_check` as passed that has just passed on a private copy of
/// the same bytes.
///
/// The copy was read by the same engine, so reading the original again would
/// only repeat the answer. Health still has to show that the check was made;
/// the duration of zero says that this call did not make it.
pub(crate) fn quick_check_passed_on_a_private_copy() -> DbResult<IntegrityCheckResult> {
    let row = Row::new(
        vec!["quick_check".to_string()],
        vec![Value::Text("ok".to_string())],
    );
    evaluate_check_rows(&[row], CheckKind::Quick, 0)
}

/// Evaluate integrity/quick-check pragma rows and update global integrity metrics.
///
/// Shared helper to keep integrity semantics consistent across all callers.
pub fn evaluate_check_rows(
    rows: &[Row],
    kind: CheckKind,
    duration_us: u64,
) -> DbResult<IntegrityCheckResult> {
    let details = extract_check_details(rows, kind);
    let ok = details_indicate_ok(&details);

    // Update global state.
    let s = state();
    let now = crate::now_micros();
    s.last_check_ts.store(now, Ordering::Relaxed);
    s.last_check_kind
        .store(kind.as_storage_u8(), Ordering::Relaxed);
    let outcome = if ok {
        IntegrityCheckOutcome::Passed
    } else {
        IntegrityCheckOutcome::Failed
    };
    s.last_check_outcome
        .store(outcome.as_storage_u8(), Ordering::Relaxed);
    if kind == CheckKind::Full {
        s.last_full_check_ts.store(now, Ordering::Relaxed);
        s.last_full_check_outcome
            .store(outcome.as_storage_u8(), Ordering::Relaxed);
        // A reconciled acceptance re-records the proven class afterwards.
        s.never_written_orphan_pages.store(0, Ordering::Relaxed);
    }
    s.checks_total.fetch_add(1, Ordering::Relaxed);
    if ok {
        s.last_ok_ts.store(now, Ordering::Relaxed);
        // #164: a clean check means the DB is healthy *now*. Reset the
        // since-last-ok counter so `failures_since_last_ok` reflects current
        // state (0), while `failures_total` stays as the lifetime trend tally.
        s.failures_since_last_ok.store(0, Ordering::Relaxed);
        // Decoded rows carry neither mailbox identity nor the corruption
        // epoch at probe start. In particular, a quick check or a successful
        // recovery-copy diagnostic must not reopen writes to the live store.
        // The live-mailbox guard authorizes recovery after a full check via
        // begin_recovery_check()/reset_if_unchanged().
    } else {
        s.failures_total.fetch_add(1, Ordering::Relaxed);
        s.failures_since_last_ok.fetch_add(1, Ordering::Relaxed);
        // A5 (br-bvq1x.1.5): record the corruption-class detection keyed by
        // probe source so operators get trend visibility, not a one-shot scare.
        let source = match kind {
            CheckKind::Quick => mcp_agent_mail_core::CorruptionDetectionSource::QuickCheck,
            CheckKind::Incremental | CheckKind::Full => {
                mcp_agent_mail_core::CorruptionDetectionSource::IntegrityCheck
            }
        };
        mcp_agent_mail_core::global_metrics()
            .corruption
            .record_detection(source);
        if details
            .iter()
            .any(|detail| crate::error::contains_fts_index_corruption(detail))
        {
            mcp_agent_mail_core::global_metrics()
                .corruption
                .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::FtsCheck);
        }
        if details
            .iter()
            .any(|detail| crate::error::contains_foreign_key_inconsistency(detail))
        {
            mcp_agent_mail_core::global_metrics()
                .corruption
                .record_detection(mcp_agent_mail_core::CorruptionDetectionSource::FkCheck);
        }
    }

    let result = IntegrityCheckResult {
        ok,
        details,
        duration_us,
        kind,
    };

    if !ok {
        return Err(DbError::IntegrityCorruption {
            message: format!(
                "{kind} detected corruption ({duration_us}us): {}",
                summarize_check_details(&result.details)
            ),
            details: result.details,
        });
    }

    Ok(result)
}

/// Attempt recovery by checkpointing then copying the database file.
///
/// Returns the path of the clean copy on success.
pub fn attempt_vacuum_recovery(conn: &DbConn, original_path: &str) -> DbResult<String> {
    let recovery_path = format!("{original_path}.recovery");

    // Remove any leftover recovery file.
    cleanup_recovery_artifacts(&recovery_path);

    // Use PASSIVE checkpoint to flush what we can without modifying the
    // corrupt database aggressively. TRUNCATE could propagate WAL-resident
    // corruption into the main file. VACUUM on a corrupt DB risks partial
    // overwrite of the original before failing.
    let _ = conn.query_sync("PRAGMA wal_checkpoint(PASSIVE)", &[]);

    // Copy the database file as-is (preserving corruption evidence).
    std::fs::copy(original_path, &recovery_path)
        .map_err(|e| DbError::Sqlite(format!("copy recovery failed: {e}")))?;
    // Also copy WAL/SHM so the recovery copy has the full state.
    // These are best-effort (the files may not exist in rollback-journal mode),
    // but failures are logged because a missing WAL means recent writes are lost.
    if let Err(e) = std::fs::copy(
        format!("{original_path}-wal"),
        format!("{recovery_path}-wal"),
    ) {
        tracing::warn!(path = %original_path, error = %e, "WAL copy failed during recovery — recent writes may be missing");
    }
    if let Err(e) = std::fs::copy(
        format!("{original_path}-shm"),
        format!("{recovery_path}-shm"),
    ) {
        tracing::debug!(path = %original_path, error = %e, "SHM copy skipped during recovery");
    }

    // Verify the recovery copy is valid.
    let recovery_conn = DbConn::open_file(&recovery_path).map_err(|e| {
        cleanup_recovery_artifacts(&recovery_path);
        DbError::Sqlite(format!("failed to open recovery copy: {e}"))
    })?;
    let verdict = quick_check(&recovery_conn);
    // Closed before its files are handed on or removed.
    crate::close_db_conn(recovery_conn, "recovery copy check");

    match verdict {
        Ok(_) => Ok(recovery_path),
        Err(e) => {
            cleanup_recovery_artifacts(&recovery_path);
            Err(DbError::Internal(format!(
                "recovery copy also corrupt: {e}"
            )))
        }
    }
}

fn cleanup_recovery_artifacts(recovery_path: &str) {
    let _ = std::fs::remove_file(recovery_path);
    let _ = std::fs::remove_file(format!("{recovery_path}-wal"));
    let _ = std::fs::remove_file(format!("{recovery_path}-shm"));
}

/// Check whether enough time has elapsed since the last full check
/// to warrant running another one.
///
/// Returns `true` if `interval_hours` have elapsed since the last full check,
/// or if no full check has ever been run.
#[must_use]
pub fn is_full_check_due(interval_hours: u64) -> bool {
    if interval_hours == 0 {
        return false;
    }
    let s = state();
    let last = s.last_full_check_ts.load(Ordering::Relaxed);
    if last == 0 {
        return true;
    }
    let now = crate::now_micros();
    let elapsed_hours = u64::try_from((now - last).max(0)).unwrap_or(0) / (3_600 * 1_000_000);
    elapsed_hours >= interval_hours
}

/// One index-vs-table row-count disagreement found by
/// [`index_table_cross_count`] (GH#214 desync class).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossCountMismatch {
    pub table: String,
    pub index: String,
    /// Rows visible through the table btree (`SELECT count(*) ... NOT INDEXED`).
    pub table_rows: i64,
    /// Rows visible through the named index (`... INDEXED BY "<index>" WHERE 1`).
    pub index_rows: i64,
}

impl CrossCountMismatch {
    /// Render the mismatch as a corruption-classifiable message.
    ///
    /// The leading `database disk image is malformed` phrase is deliberate: it
    /// routes the finding through the same corruption classification
    /// (`error::is_corruption_error`) and recovery flow as a failing
    /// `PRAGMA integrity_check`, so a desynced-but-PRAGMA-green database
    /// (the GH#213 Linux presentation) is treated as the corruption it is.
    #[must_use]
    pub fn as_corruption_message(&self) -> String {
        format!(
            "database disk image is malformed: index \"{}\" returns {} rows but table \"{}\" holds {} rows (GH#214 index/table cross-count desync)",
            self.index, self.index_rows, self.table, self.table_rows
        )
    }
}

/// Arithmetic tripwire for the index/table desync class that `PRAGMA
/// quick_check` can miss at the single-row stage (GH#213/GH#214).
///
/// For each named table that exists, counts the rows through the table btree
/// (`NOT INDEXED`) and through every eligible named index (`INDEXED BY
/// "<index>" WHERE 1` — the `WHERE 1` defeats the count(*) covering-index
/// optimization, which would otherwise resolve the hint and then discard it,
/// silently comparing an index to itself; measured by the GH#213 reporter).
/// Any disagreement is returned as a [`CrossCountMismatch`].
/// All probes share a read snapshot: a writer committing between the table
/// and index scans must not turn a healthy database into a corruption finding.
/// A savepoint preserves an existing caller transaction and is released even
/// if a query fails. It neither enables writes nor reserves a writer lock.
///
/// Skipped, by design:
/// - missing tables (fresh/partial schemas are not findings);
/// - `sqlite_autoindex_*` (cannot be named in `INDEXED BY`; UNIQUE-constraint
///   coverage belongs to per-row point lookups);
/// - partial indexes (`CREATE INDEX ... WHERE ...` legitimately holds fewer
///   entries than the table);
///
/// A failed forced probe is unavailable evidence, not corruption by itself.
/// It returns an error rather than a successful empty mismatch list, so the
/// recovery guard cannot mistake incomplete coverage for a verified pass.
///
/// Honest scope note: this catches the loud desync class (index and table
/// btrees disagree). It cannot see the GH#213 Windows silent-loss class,
/// where table and indexes are mutually consistent but acknowledged rows are
/// absent — only a client-side acknowledgement ledger sees that.
pub fn index_table_cross_count(
    conn: &impl crate::pool::SyncQuery,
    tables: &[&str],
) -> DbResult<Vec<CrossCountMismatch>> {
    conn.execute_raw("SAVEPOINT am_integrity_cross_count")
        .map_err(|error| DbError::Sqlite(format!("cross-count snapshot start failed: {error}")))?;
    let result = index_table_cross_count_snapshot(conn, tables);
    // Release only our savepoint, including on the error path. An enclosing
    // transaction remains owned by the caller; never COMMIT or ROLLBACK it.
    conn.execute_raw("RELEASE SAVEPOINT am_integrity_cross_count")
        .map_err(|error| {
            DbError::Sqlite(format!("cross-count snapshot release failed: {error}"))
        })?;
    result
}

/// Missing, mistyped, or multiple count rows are unavailable evidence, not
/// an empty table/index. Returning an error preserves that distinction all
/// the way to the live-mailbox recovery gate.
fn cross_count_value(rows: &[Row], context: &str) -> DbResult<i64> {
    let [row] = rows else {
        return Err(DbError::Sqlite(format!(
            "cross-count {context}: expected one count row, received {}",
            rows.len()
        )));
    };
    let count = row.get_named::<i64>("c").map_err(|error| {
        DbError::Sqlite(format!(
            "cross-count {context}: invalid count value: {error}"
        ))
    })?;
    if count < 0 {
        return Err(DbError::Sqlite(format!(
            "cross-count {context}: negative count {count}"
        )));
    }
    Ok(count)
}

fn quote_cross_count_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Detect the partial-index WHERE keyword without confusing it with text in
/// identifiers, literals, or comments. Schema DDL is engine-owned, but an
/// unreadable/unterminated definition still cannot authorize a skipped probe.
fn cross_count_index_is_partial(sql: &str) -> DbResult<bool> {
    if sql.trim().is_empty() {
        return Err(DbError::Sqlite(
            "cross-count index DDL is empty".to_string(),
        ));
    }
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut partial = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' | b'[' => {
                let opening = bytes[i];
                let closing = if opening == b'[' { b']' } else { opening };
                i += 1;
                loop {
                    if i == bytes.len() {
                        return Err(DbError::Sqlite(
                            "cross-count index DDL contains unterminated quoting".to_string(),
                        ));
                    }
                    if bytes[i] == closing {
                        i += 1;
                        if opening != b'[' && bytes.get(i) == Some(&closing) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                    i += 1;
                }
                if i + 1 >= bytes.len() {
                    return Err(DbError::Sqlite(
                        "cross-count index DDL contains an unterminated comment".to_string(),
                    ));
                }
                i += 2;
            }
            byte if byte.is_ascii_alphanumeric()
                || byte == b'_'
                || byte == b'$'
                || byte >= 0x80 =>
            {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || matches!(bytes[i], b'_' | b'$')
                        || bytes[i] >= 0x80)
                {
                    i += 1;
                }
                partial |= bytes[start..i].eq_ignore_ascii_case(b"where");
            }
            _ => i += 1,
        }
    }
    Ok(partial)
}

fn index_table_cross_count_snapshot(
    conn: &impl crate::pool::SyncQuery,
    tables: &[&str],
) -> DbResult<Vec<CrossCountMismatch>> {
    let mut mismatches = Vec::new();
    for table in tables {
        let exists_rows = conn
            .query_sync(
                "SELECT count(*) AS c FROM sqlite_master WHERE type = 'table' AND name = ?",
                &[Value::Text((*table).to_string())],
            )
            .map_err(|error| DbError::Sqlite(format!("cross-count table probe failed: {error}")))?;
        let exists = cross_count_value(&exists_rows, &format!("catalog lookup for {table}"))?;
        if exists == 0 {
            continue;
        }

        let quoted_table = quote_cross_count_identifier(table);
        let table_sql = format!("SELECT count(*) AS c FROM {quoted_table} NOT INDEXED");
        let table_count_rows = conn.query_sync(&table_sql, &[]).map_err(|error| {
            DbError::Sqlite(format!(
                "cross-count NOT INDEXED scan of {table} failed: {error}"
            ))
        })?;
        let table_rows = cross_count_value(&table_count_rows, &format!("table scan of {table}"))?;

        let index_rows = conn
            .query_sync(
                "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ? ORDER BY name",
                &[Value::Text((*table).to_string())],
            )
            .map_err(|error| DbError::Sqlite(format!("cross-count index list failed: {error}")))?;
        for row in &index_rows {
            let index = row.get_named::<String>("name").map_err(|error| {
                DbError::Sqlite(format!(
                    "cross-count index name for {table} is unreadable: {error}"
                ))
            })?;
            if index.starts_with("sqlite_autoindex_") {
                continue;
            }
            // Partial indexes legitimately hold fewer entries than the table.
            // Match a SQL keyword, not names such as `idx_somewhere`, quoted
            // identifiers, string literals, or comments containing WHERE.
            let create_sql = row.get_named::<String>("sql").map_err(|error| {
                DbError::Sqlite(format!(
                    "cross-count DDL for {index} is unreadable: {error}"
                ))
            })?;
            if cross_count_index_is_partial(&create_sql)? {
                continue;
            }
            let quoted_index = quote_cross_count_identifier(&index);
            let forced_sql = format!(
                "SELECT count(*) AS c FROM {quoted_table} INDEXED BY {quoted_index} WHERE 1"
            );
            let rows = conn.query_sync(&forced_sql, &[]).map_err(|error| {
                DbError::Sqlite(format!(
                    "cross-count forced-index scan of {table}/{index} failed: {error}"
                ))
            })?;
            let forced = cross_count_value(&rows, &format!("index scan of {table}/{index}"))?;
            if forced != table_rows {
                mismatches.push(CrossCountMismatch {
                    table: (*table).to_string(),
                    index,
                    table_rows,
                    index_rows: forced,
                });
            }
        }
    }
    Ok(mismatches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    #[test]
    fn mixed_ok_and_nontext_integrity_rows_fail_closed() {
        for invalid in [Value::Null, Value::BigInt(0)] {
            let rows = vec![
                Row::new(
                    vec!["integrity_check".to_string()],
                    vec![Value::Text("ok".to_string())],
                ),
                Row::new(vec!["integrity_check".to_string()], vec![invalid]),
            ];
            let details = extract_check_details(&rows, CheckKind::Full);
            assert_eq!(details.len(), 2);
            assert!(!details_indicate_ok(&details));
            assert!(details[1].contains("row 2"));
        }
    }

    #[test]
    fn mixed_ok_and_blank_integrity_rows_fail_closed() {
        for blank in ["", " ", "\n\r\t"] {
            let rows = vec![
                Row::new(
                    vec!["quick_check".to_string()],
                    vec![Value::Text("ok".to_string())],
                ),
                Row::new(
                    vec!["quick_check".to_string()],
                    vec![Value::Text(blank.to_string())],
                ),
            ];
            let details = extract_check_details(&rows, CheckKind::Quick);
            assert_eq!(details.len(), 2);
            assert!(!details_indicate_ok(&details));
        }
    }

    #[test]
    fn invalid_named_verdict_is_not_replaced_by_unrelated_ok_text() {
        let rows = vec![Row::new(
            vec!["other".to_string(), "integrity_check".to_string()],
            vec![Value::Text("ok".to_string()), Value::Null],
        )];
        let details = extract_check_details(&rows, CheckKind::Full);
        assert!(!details_indicate_ok(&details));
        assert!(details[0].contains("no extractable text"));
    }

    #[test]
    fn unnamed_text_verdict_remains_supported() {
        let rows = vec![Row::new(
            vec!["driver_result".to_string()],
            vec![Value::Text("ok".to_string())],
        )];
        assert!(details_indicate_ok(&extract_check_details(
            &rows,
            CheckKind::Full
        )));
    }

    // GH#286: typed classification of integrity-check detail rows.
    #[test]
    fn classify_clean_details() {
        let c = classify_check_details(&["ok".to_string()]);
        assert_eq!(c.class, IntegrityClass::Clean);
        assert_eq!(
            (c.leaked_pages, c.structural_errors, c.index_errors),
            (0, 0, 0)
        );
        assert!(c.first_structural_error.is_none());

        let c = classify_check_details(&[]);
        assert_eq!(c.class, IntegrityClass::Clean);
    }

    #[test]
    fn classify_leaked_pages_only_details() {
        let mut details = vec!["*** in database main ***".to_string()];
        details.extend((2..=50_291).map(|n| format!("Page {n}: never used")));
        let c = classify_check_details(&details);
        assert_eq!(c.class, IntegrityClass::LeakedPagesOnly);
        assert_eq!(c.leaked_pages, 50_290);
        assert_eq!(c.structural_errors, 0);
        assert_eq!(c.index_errors, 0);
        assert!(c.first_structural_error.is_none());
    }

    #[test]
    fn unused_words_in_corruption_details_never_authorize_slack_or_reindex() {
        for detail in [
            "NULL value in agents.unused",
            "CHECK constraint failed in unused_values",
            "NULL value in agents.never used",
            "Page 9: never used; b-tree page is malformed",
            "Tree 12 page 9: never used",
            "Page 0: never used",
            "Page 4294967296: never used",
        ] {
            let details = vec![detail.to_string()];
            let classification = classify_check_details(&details);
            assert_eq!(classification.class, IntegrityClass::Structural, "{detail}");
            assert_eq!(classification.leaked_pages, 0, "{detail}");
            assert_eq!(classification.structural_errors, 1, "{detail}");
            assert!(!integrity_details_are_suspect(&details), "{detail}");

            let mut with_index_damage = details;
            with_index_damage.push("wrong # of entries in index idx_agents_name".to_string());
            assert!(
                index_only_corruption_index_names(&with_index_damage).is_none(),
                "{detail}"
            );
        }
    }

    #[test]
    fn orphan_classifiers_share_the_exact_canonical_and_runtime_grammar() {
        for detail in [
            "Page 9: never used",
            "  Page 9 is never used  ",
            "page 9 is never used",
            "database disk image is malformed: page 9 is never used",
        ] {
            let details = vec![detail.to_string()];
            let classification = classify_check_details(&details);
            assert_eq!(
                classification.class,
                IntegrityClass::LeakedPagesOnly,
                "{detail}"
            );
            assert_eq!(classification.leaked_pages, 1, "{detail}");
            assert_eq!(classification.structural_errors, 0, "{detail}");
            assert!(integrity_details_are_suspect(&details), "{detail}");

            let mut with_index_damage = details;
            with_index_damage.push("wrong # of entries in index idx_agents_name".to_string());
            assert_eq!(
                index_only_corruption_index_names(&with_index_damage),
                Some(vec!["idx_agents_name".to_string()]),
                "{detail}"
            );
        }
    }

    #[test]
    fn standalone_wal_sidecar_advisory_preserves_repair_classification() {
        for advisory in ["wal without shm", "  WAL without SHM  "] {
            let details = vec![advisory.to_string()];
            assert_eq!(
                classify_check_details(&details).class,
                IntegrityClass::Clean
            );
            assert!(integrity_details_are_suspect(&details));

            let mut index_damage = details.clone();
            index_damage.push("wrong # of entries in index idx_probe".to_string());
            assert_eq!(
                index_only_corruption_index_names(&index_damage),
                Some(vec!["idx_probe".to_string()])
            );

            let mut order_damage = details;
            order_damage.push("row 1 missing from index idx_probe".to_string());
            assert_eq!(
                collated_index_disagreement_index_names(&order_damage),
                Some(vec!["idx_probe".to_string()])
            );
        }
    }

    #[test]
    fn canonical_constraint_with_wal_advisory_name_remains_structural() {
        let conn = crate::CanonicalDbConn::open_memory().expect("canonical constraint fixture");
        conn.execute_raw(
            "CREATE TABLE \"wal without shm\" (value INTEGER CHECK(value > 0)); \
             INSERT INTO \"wal without shm\" VALUES (1);",
        )
        .expect("create valid table whose name resembles a sidecar advisory");
        let probe = || {
            probe_check_rows(
                |sql| conn.query_sync(sql, &[]).map_err(|error| error.to_string()),
                CheckKind::Full,
            )
            .expect("execute real canonical integrity probe")
        };
        let healthy = extract_check_details(&probe(), CheckKind::Full);
        assert_eq!(healthy, vec!["ok".to_string()]);
        assert_eq!(
            classify_check_details(&healthy).class,
            IntegrityClass::Clean
        );

        // SQLite permits this explicit corruption fixture without editing
        // database bytes or substituting a fabricated integrity result.
        conn.execute_raw(
            "PRAGMA ignore_check_constraints=ON; \
             INSERT INTO \"wal without shm\" VALUES (-1); \
             PRAGMA ignore_check_constraints=OFF;",
        )
        .expect("plant a real CHECK violation");
        let details = extract_check_details(&probe(), CheckKind::Full);
        let expected = "CHECK constraint failed in wal without shm";
        assert_eq!(details, vec![expected.to_string()]);
        let classification = classify_check_details(&details);
        assert_eq!(classification.class, IntegrityClass::Structural);
        assert_eq!(classification.structural_errors, 1);
        assert_eq!(
            classification.first_structural_error.as_deref(),
            Some(expected)
        );
        assert!(!integrity_details_are_suspect(&details));

        let mut index_damage = details.clone();
        index_damage.push("wrong # of entries in index idx_probe".to_string());
        assert!(index_only_corruption_index_names(&index_damage).is_none());
        let mut order_damage = details;
        order_damage.push("row 1 missing from index idx_probe".to_string());
        assert!(collated_index_disagreement_index_names(&order_damage).is_none());
    }

    #[test]
    fn canonical_constraint_with_index_complaint_name_is_not_collation_disagreement() {
        for table in [
            "row 1 missing from index idx_probe",
            "index `idx_probe` entries are out of order for their declared key directions",
            "entries are out of order for index idx_probe under NOCASE",
            "integrity_check reported: row 1 missing from index idx_probe",
        ] {
            let conn = crate::CanonicalDbConn::open_memory().expect("canonical collation fixture");
            conn.execute_raw(
                "CREATE TABLE collated_data (name TEXT COLLATE NOCASE); \
                 CREATE INDEX idx_probe ON collated_data(name); \
                 INSERT INTO collated_data VALUES ('a'), ('B');",
            )
            .expect("create a real healthy NOCASE index");
            let quoted_table = format!("\"{}\"", table.replace('"', "\"\""));
            conn.execute_raw(&format!(
                "CREATE TABLE {quoted_table} (value INTEGER CHECK(value > 0)); \
                 INSERT INTO {quoted_table} VALUES (1);"
            ))
            .expect("create a valid table whose name resembles an index complaint");
            let probe = || {
                let rows = probe_check_rows(
                    |sql| conn.query_sync(sql, &[]).map_err(|error| error.to_string()),
                    CheckKind::Full,
                )
                .expect("execute the real canonical checker");
                extract_check_details(&rows, CheckKind::Full)
            };
            assert_eq!(probe(), vec!["ok".to_string()]);
            // A complete lookup complaint remains eligible on this actual
            // NOCASE schema; the structural diagnostic below must not be.
            assert!(
                crate::pool::canonical_details_are_collated_index_disagreement(
                    &conn,
                    &["row 1 missing from index idx_probe".to_string()]
                )
            );
            conn.execute_raw(&format!(
                "PRAGMA ignore_check_constraints=ON; \
                 INSERT INTO {quoted_table} VALUES (-1); \
                 PRAGMA ignore_check_constraints=OFF;"
            ))
            .expect("plant a real CHECK violation");
            let details = probe();
            assert_eq!(details, vec![format!("CHECK constraint failed in {table}")]);
            assert_eq!(
                classify_check_details(&details).class,
                IntegrityClass::Structural
            );
            assert!(!integrity_details_are_suspect(&details));
            assert!(
                !crate::pool::canonical_details_are_collated_index_disagreement(&conn, &details),
                "a real CHECK failure must not be waived as collation disagreement: {details:?}"
            );
            assert!(collated_index_disagreement_index_names(&details).is_none());
        }
    }

    #[test]
    fn canonical_binary_index_damage_is_not_waived_by_unrelated_nocase_column() {
        let conn = crate::CanonicalDbConn::open_memory().expect("canonical index damage fixture");
        conn.execute_raw(
            "CREATE TABLE collated_data (name TEXT COLLATE BINARY, unrelated TEXT COLLATE NOCASE); \
             CREATE INDEX idx_probe ON collated_data(name COLLATE NOCASE); \
             INSERT INTO collated_data VALUES ('a', 'x'), ('B', 'y');",
        )
        .expect("create a real healthy NOCASE index");
        let probe = || {
            let rows = probe_check_rows(
                |sql| conn.query_sync(sql, &[]).map_err(|error| error.to_string()),
                CheckKind::Full,
            )
            .expect("execute the real canonical checker");
            extract_check_details(&rows, CheckKind::Full)
        };
        assert_eq!(probe(), vec!["ok".to_string()]);
        assert!(
            crate::pool::canonical_details_are_collated_index_disagreement(
                &conn,
                &["row 2 missing from index idx_probe".to_string()]
            )
        );
        let schema_version = conn
            .query_sync("PRAGMA schema_version", &[])
            .expect("read the fixture schema version")[0]
            .get_named::<i64>("schema_version")
            .expect("integer schema version")
            .checked_add(1)
            .expect("fixture schema version has room to advance");
        // Deliberately mismatch this private index's physical order and
        // declared collation, then make SQLite reload that real schema.
        conn.execute_raw(&format!(
            "PRAGMA writable_schema=ON; \
             UPDATE sqlite_master SET sql='CREATE INDEX idx_probe ON collated_data(name COLLATE BINARY)' \
             WHERE type='index' AND name='idx_probe'; \
             PRAGMA writable_schema=OFF; PRAGMA schema_version={schema_version};"
        ))
        .expect("plant real BINARY index-order damage");
        let metadata = conn
            .query_sync("PRAGMA index_xinfo('idx_probe')", &[])
            .expect("independently inspect actual index collations");
        assert_eq!(metadata.len(), 2);
        for column in metadata {
            assert_eq!(column.get_named::<String>("coll").unwrap(), "BINARY");
        }
        let details = probe();
        assert_eq!(
            details,
            vec!["row 2 missing from index idx_probe".to_string()]
        );
        assert!(
            !crate::pool::canonical_details_are_collated_index_disagreement(&conn, &details),
            "an unrelated NOCASE column cannot excuse real BINARY index damage: {details:?}"
        );
    }

    #[test]
    fn canonical_collation_exception_tracks_index_fields_in_real_schemas() {
        for (schema, index, expected) in [
            (
                "CREATE TABLE t(name TEXT, unrelated TEXT COLLATE NOCASE); CREATE INDEX idx_probe ON t(name);",
                "idx_probe",
                false,
            ),
            (
                "CREATE TABLE t(name TEXT COLLATE NOCASE); CREATE INDEX idx_probe ON t(name COLLATE BINARY);",
                "idx_probe",
                false,
            ),
            (
                "CREATE TABLE t(name TEXT, unrelated TEXT COLLATE NOCASE); CREATE INDEX idx_probe ON t(lower(name) COLLATE BINARY);",
                "idx_probe",
                false,
            ),
            (
                "CREATE TABLE t(name TEXT COLLATE NOCASE); CREATE INDEX idx_probe ON t(name);",
                "idx_probe",
                true,
            ),
            (
                "CREATE TABLE t(name TEXT); CREATE INDEX idx_probe ON t(name COLLATE NOCASE);",
                "idx_probe",
                true,
            ),
            (
                "CREATE TABLE t(name TEXT COLLATE NOCASE UNIQUE);",
                "sqlite_autoindex_t_1",
                true,
            ),
            (
                "CREATE TABLE t(id TEXT COLLATE NOCASE PRIMARY KEY, name TEXT) WITHOUT ROWID; CREATE INDEX idx_probe ON t(name);",
                "idx_probe",
                true,
            ),
            (
                "CREATE TABLE idx_probe(id TEXT COLLATE NOCASE PRIMARY KEY) WITHOUT ROWID;",
                "idx_probe",
                false,
            ),
            (
                "CREATE TABLE t(name TEXT COLLATE NOCASE);",
                "missing_index",
                false,
            ),
            (
                "CREATE TABLE t(name TEXT COLLATE NOCASE); CREATE INDEX \"idx ' Δ\" ON t(name);",
                "idx ' Δ",
                true,
            ),
        ] {
            let conn = crate::CanonicalDbConn::open_memory().expect("canonical metadata fixture");
            conn.execute_raw(schema)
                .expect("create the real index schema");
            // Diagnostic parsing is independently covered; this unit control
            // asks the public consumer to consult each actual index schema.
            assert_eq!(
                crate::pool::canonical_details_are_collated_index_disagreement(
                    &conn,
                    &[format!("row 1 missing from index {index}")]
                ),
                expected,
                "{schema}"
            );
        }
    }

    #[test]
    fn collated_index_rows_require_complete_supported_grammar() {
        for detail in [
            "row 7 missing from index idx_probe",
            "index `idx_probe` entries are out of order for their declared key directions",
            "database disk image is malformed: index `idx_probe` entries are out of order for their declared key directions",
            "table `t` rowid -7 is missing from index `idx_probe`",
            "a row of WITHOUT ROWID table `t` is missing from index `idx_probe`",
        ] {
            assert_eq!(
                collated_index_disagreement_index_names(&[detail.to_string()]),
                Some(vec!["idx_probe".to_string()]),
                "{detail}"
            );
        }
        for detail in [
            "row X missing from index idx_probe",
            "CHECK constraint failed in row 1 missing from index idx_probe",
            "NOT NULL constraint failed: index idx_probe entries are out of order",
            "page 7 malformed: index `idx_probe` entries are out of order for their declared key directions",
            "table `t` rowid X is missing from index `idx_probe`",
            "table `t` rowid 7 is missing from index `idx_probe`; page 3 is corrupt",
            "a row of WITHOUT ROWID table `t` is missing from index `idx_probe` with missing cells",
            "index `idx_probe` entries are out of order on a malformed page",
            "index `idx_probe` entries are out of order for their declared key directions; page 3 is corrupt",
            "wrong # of entries in index idx_probe",
            "row 7 missing from index ",
            "table `` rowid 7 is missing from index `idx_probe`",
            "table `t` rowid 7 is missing from index ``",
            "table `t` rowid 7 is missing from index `idx\nprobe`",
        ] {
            assert!(
                collated_index_disagreement_index_names(&[detail.to_string()]).is_none(),
                "{detail}"
            );
            assert!(
                collated_index_disagreement_index_names(&[
                    "row 1 missing from index idx_probe".to_string(),
                    detail.to_string(),
                ])
                .is_none(),
                "a valid lookup row cannot hide another diagnostic: {detail}"
            );
        }
    }

    #[test]
    fn collated_index_rows_preserve_complete_identifiers() {
        for detail in [
            "row 7 missing from index idx with spaces",
            "index `idx with spaces` entries are out of order for their declared key directions",
            "table `odd table` rowid -7 is missing from index `idx with spaces`",
            "a row of WITHOUT ROWID table `odd table` is missing from index `idx with spaces`",
        ] {
            assert_eq!(
                collated_index_disagreement_index_names(&[detail.to_string()]),
                Some(vec!["idx with spaces".to_string()]),
                "{detail}"
            );
        }
        assert_eq!(
            collated_index_disagreement_index_names(&[
                "row 7 missing from index idx_Δ with spaces".to_string()
            ]),
            Some(vec!["idx_Δ with spaces".to_string()])
        );
    }

    #[test]
    fn constraint_failures_with_unused_names_survive_orphan_log_compaction() {
        let mut details: Vec<String> = (2..=201)
            .map(|page| format!("Page {page}: never used"))
            .collect();
        details.push("NULL value in agents.unused".to_string());
        details.push("CHECK constraint failed in unused_values".to_string());
        let summary = summarize_check_details(&details);
        assert!(summary.contains("NULL value in agents.unused"));
        assert!(summary.contains("CHECK constraint failed in unused_values"));
        assert!(summary.contains("200 unused-page row(s) of 202 total"));
    }

    #[test]
    fn classify_structural_details_even_with_leaked_page_flood() {
        // GH#286's field trap: the structural rows arrive AFTER the
        // never-used flood, so a magnitude-capped reader misses them.
        let mut details: Vec<String> = (2..=201).map(|n| format!("Page {n}: never used")).collect();
        details.push("Tree 60 page 93829: btreeInitPage() returns error code 11".to_string());
        details.push("wrong # of entries in index idx_msg_thread_created".to_string());
        let c = classify_check_details(&details);
        assert_eq!(c.class, IntegrityClass::Structural);
        assert_eq!(c.leaked_pages, 200);
        assert_eq!(c.structural_errors, 1);
        assert_eq!(c.index_errors, 1);
        assert_eq!(
            c.first_structural_error.as_deref(),
            Some("Tree 60 page 93829: btreeInitPage() returns error code 11")
        );
    }

    #[test]
    fn classify_index_only_details() {
        let details = vec![
            "*** in database main ***".to_string(),
            "wrong # of entries in index idx_inbox_delivery_events_agent_seq".to_string(),
            "row 17 missing from index sqlite_autoindex_inbox_delivery_events_1".to_string(),
            "Page 9: never used".to_string(),
        ];
        let c = classify_check_details(&details);
        assert_eq!(c.class, IntegrityClass::IndexOnly);
        assert_eq!(c.index_errors, 2);
        assert_eq!(c.leaked_pages, 1);
        assert_eq!(c.structural_errors, 0);
    }

    #[test]
    fn cross_count_rejects_missing_or_invalid_count_evidence() {
        assert!(cross_count_value(&[], "empty result").is_err());
        assert!(cross_count_value(&[Row::new(vec![], vec![])], "missing column").is_err());
        for value in [
            Value::Null,
            Value::Text("ok".to_string()),
            Value::BigInt(-1),
        ] {
            let rows = vec![Row::new(vec!["c".to_string()], vec![value])];
            assert!(cross_count_value(&rows, "invalid value").is_err());
        }
        let count_row = || Row::new(vec!["c".to_string()], vec![Value::BigInt(0)]);
        assert!(cross_count_value(&[count_row(), count_row()], "multiple rows").is_err());
        assert_eq!(cross_count_value(&[count_row()], "empty table").unwrap(), 0);
    }

    #[test]
    fn cross_count_quotes_embedded_identifier_quotes() {
        assert_eq!(quote_cross_count_identifier("ordinary"), "\"ordinary\"");
        assert_eq!(quote_cross_count_identifier("odd\"name"), "\"odd\"\"name\"");
    }

    #[test]
    fn cross_count_partial_detection_ignores_names_literals_and_comments() {
        for sql in [
            "CREATE INDEX idx_somewhere ON t(x)",
            "CREATE INDEX where_suffix ON t(x)",
            "CREATE INDEX i ON t(\"WHERE\")",
            "CREATE INDEX i ON t([where])",
            "CREATE INDEX i ON t(`where`)",
            "CREATE INDEX i ON t((x || 'WHERE'))",
            "CREATE INDEX i ON t((x || 'it''s WHERE'))",
            "CREATE INDEX \"odd\"\"where\" ON t(x)",
            "CREATE INDEX i ON t(x) /* WHERE x > 1 */",
            "CREATE INDEX i ON t(x) -- WHERE x > 1\n",
        ] {
            assert!(!cross_count_index_is_partial(sql).unwrap(), "{sql}");
        }
    }

    #[test]
    fn cross_count_partial_detection_recognizes_real_predicates() {
        for sql in [
            "CREATE INDEX i ON t(x) WHERE x > 1",
            "CREATE INDEX i ON t(x)\nwhere x IS NOT NULL",
            "CREATE INDEX i ON t(x) /* comment */ WHERE x = 1",
            "CREATE INDEX i ON t(x) WHERE/* comment */x = 1",
        ] {
            assert!(cross_count_index_is_partial(sql).unwrap(), "{sql}");
        }
    }

    #[test]
    fn cross_count_partial_detection_rejects_unreadable_ddl() {
        for sql in [
            "",
            " ",
            "CREATE INDEX \"unfinished",
            "CREATE INDEX i ON t([x)",
            "CREATE INDEX i ON t(x) /* unfinished",
        ] {
            assert!(cross_count_index_is_partial(sql).is_err(), "{sql:?}");
        }
    }

    static TEST_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    fn open_test_db() -> DbConn {
        let conn = DbConn::open_memory().expect("open memory db");
        conn.execute_raw("CREATE TABLE test (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("create table");
        conn
    }

    fn set_state_for_tests(
        last_ok_ts: i64,
        last_check_ts: i64,
        last_full_check_ts: i64,
        checks_total: u64,
        failures_total: u64,
    ) {
        let s = state();
        s.last_ok_ts.store(last_ok_ts, Ordering::Relaxed);
        s.last_check_ts.store(last_check_ts, Ordering::Relaxed);
        s.last_full_check_ts
            .store(last_full_check_ts, Ordering::Relaxed);
        s.last_check_kind.store(0, Ordering::Relaxed);
        s.last_check_outcome.store(
            IntegrityCheckOutcome::Unknown.as_storage_u8(),
            Ordering::Relaxed,
        );
        s.last_full_check_outcome.store(
            IntegrityCheckOutcome::Unknown.as_storage_u8(),
            Ordering::Relaxed,
        );
        s.checks_total.store(checks_total, Ordering::Relaxed);
        s.failures_total.store(failures_total, Ordering::Relaxed);
        s.failures_since_last_ok
            .store(failures_total, Ordering::Relaxed);
        s.never_written_orphan_pages.store(0, Ordering::Relaxed);
    }

    #[test]
    fn clean_check_resets_failures_since_last_ok_but_keeps_lifetime_total() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        // Simulate a process that saw transient failures earlier.
        set_state_for_tests(0, 0, 0, 10, 7);
        assert_eq!(integrity_metrics().failures_since_last_ok, 7);

        // A subsequent clean check on a healthy DB.
        let conn = open_test_db();
        let result = quick_check(&conn).expect("quick check should run");
        assert!(result.ok, "healthy DB should pass quick_check");

        let m = integrity_metrics();
        assert_eq!(
            m.failures_since_last_ok, 0,
            "a clean check must reset the since-last-ok counter (#164)"
        );
        assert!(
            m.failures_total >= 7,
            "lifetime tally must NOT decrease on a clean check (got {})",
            m.failures_total
        );
        assert_eq!(
            m.last_ok_ts, m.last_check_ts,
            "last_ok_ts should advance to last_check_ts on a clean check"
        );
    }

    #[test]
    fn failed_check_increments_both_total_and_since_last_ok() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        set_state_for_tests(0, 0, 0, 0, 0);
        // Drive a failing evaluation directly (empty rows == corruption verdict).
        let _ = evaluate_check_rows(&[], CheckKind::Quick, 0);
        let m = integrity_metrics();
        assert!(
            m.failures_since_last_ok >= 1,
            "a failed check must increment failures_since_last_ok"
        );
        assert!(m.failures_total >= 1);
    }

    /// A failed primary full check that the pool reconciles and accepts must
    /// not leave the sticky "latest full check failed" outcome behind, and the
    /// accepted never-written orphan class stays visible until the next raw
    /// full result.
    #[test]
    fn reconciled_acceptance_replaces_the_failed_full_outcome_and_records_orphans() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        set_state_for_tests(0, 0, 0, 0, 0);

        let _ = evaluate_check_rows(&[], CheckKind::Full, 0)
            .expect_err("empty full-check rows must record a failed full outcome");
        let failed = integrity_metrics();
        assert_eq!(
            failed.last_full_check_outcome,
            IntegrityCheckOutcome::Failed
        );
        assert!(failed.last_ok_ts < failed.last_check_ts);

        record_reconciled_acceptance(CheckKind::Full, 425);
        let accepted = integrity_metrics();
        assert_eq!(
            accepted.last_full_check_outcome,
            IntegrityCheckOutcome::Passed
        );
        assert_eq!(accepted.last_check_outcome, IntegrityCheckOutcome::Passed);
        assert_eq!(accepted.never_written_orphan_pages, 425);
        assert_eq!(accepted.failures_since_last_ok, 0);
        assert!(
            accepted.last_ok_ts >= accepted.last_check_ts,
            "the CLI health probe reads last_ok_ts < last_check_ts as a failed latest check"
        );
        assert!(
            accepted.failures_total >= 1,
            "the lifetime tally keeps the primary engine's failure"
        );

        // A reconciled quick acceptance says nothing about the full check.
        let _ = evaluate_check_rows(&[], CheckKind::Full, 0);
        record_reconciled_acceptance(CheckKind::Quick, 0);
        let quick_only = integrity_metrics();
        assert_eq!(
            quick_only.last_full_check_outcome,
            IntegrityCheckOutcome::Failed
        );
        assert_eq!(
            quick_only.never_written_orphan_pages, 0,
            "a later raw full result clears the recorded class"
        );
    }

    #[test]
    fn quick_check_cannot_clear_a_failed_full_check_outcome() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        set_state_for_tests(0, 0, 0, 0, 0);

        let _ = evaluate_check_rows(&[], CheckKind::Full, 0)
            .expect_err("empty full-check rows must record a failed full outcome");
        let failed = integrity_metrics();
        assert_eq!(
            failed.last_full_check_outcome,
            IntegrityCheckOutcome::Failed
        );

        let conn = open_test_db();
        quick_check(&conn).expect("healthy quick_check should pass");
        let after_quick = integrity_metrics();
        assert_eq!(after_quick.last_check_kind, Some(CheckKind::Quick));
        assert_eq!(
            after_quick.last_check_outcome,
            IntegrityCheckOutcome::Passed
        );
        assert_eq!(
            after_quick.last_full_check_outcome,
            IntegrityCheckOutcome::Failed,
            "a weaker quick_check must not clear failed full-check evidence"
        );

        full_check(&conn).expect("healthy full check should pass");
        assert_eq!(
            integrity_metrics().last_full_check_outcome,
            IntegrityCheckOutcome::Passed,
            "only a succeeding full check clears failed full-check evidence"
        );
    }

    #[test]
    fn quick_check_passes_on_healthy_db() {
        let conn = open_test_db();
        let result = quick_check(&conn).expect("quick_check should pass");
        assert!(result.ok);
        assert_eq!(result.details, vec!["ok"]);
        assert_eq!(result.kind, CheckKind::Quick);
        assert!(result.duration_us < 1_000_000); // < 1s
    }

    #[test]
    fn incremental_check_passes_on_healthy_db() {
        let conn = open_test_db();
        let result = incremental_check(&conn).expect("incremental check should pass");
        assert!(result.ok);
        assert_eq!(result.details, vec!["ok"]);
        assert_eq!(result.kind, CheckKind::Incremental);
    }

    #[test]
    fn full_check_passes_on_healthy_db() {
        let conn = open_test_db();
        let result = full_check(&conn).expect("full check should pass");
        assert!(result.ok);
        assert_eq!(result.details, vec!["ok"]);
        assert_eq!(result.kind, CheckKind::Full);
    }

    #[test]
    fn check_kind_display() {
        assert_eq!(CheckKind::Quick.to_string(), "quick_check");
        assert_eq!(CheckKind::Incremental.to_string(), "integrity_check(1)");
        assert_eq!(CheckKind::Full.to_string(), "integrity_check");
    }

    #[test]
    fn integrity_metrics_tracks_checks() {
        let conn = open_test_db();
        let before = integrity_metrics();
        let before_total = before.checks_total;

        let _ = quick_check(&conn);
        let _ = full_check(&conn);

        let after = integrity_metrics();
        assert!(
            after.checks_total >= before_total + 2,
            "checks_total should increase by at least 2"
        );
        assert!(after.last_ok_ts > 0, "last_ok_ts should be set");
        assert!(after.last_check_ts > 0, "last_check_ts should be set");
    }

    #[test]
    fn is_full_check_due_when_never_run() {
        // This test checks the logic; the global state may have been
        // modified by other tests, but interval=0 should always be false.
        assert!(!is_full_check_due(0), "interval=0 means disabled");
    }

    #[test]
    fn integrity_metrics_serializable() {
        let m = integrity_metrics();
        let json = serde_json::to_value(&m).expect("serialize IntegrityMetrics");
        assert!(json.get("last_ok_ts").is_some());
        assert!(json.get("last_check_ts").is_some());
        assert!(json.get("last_full_check_ts").is_some());
        assert!(json.get("last_check_kind").is_some());
        assert!(json.get("last_check_outcome").is_some());
        assert!(json.get("last_full_check_outcome").is_some());
        assert!(json.get("checks_total").is_some());
        assert!(json.get("failures_total").is_some());
    }

    #[test]
    fn check_kind_equality() {
        assert_eq!(CheckKind::Quick, CheckKind::Quick);
        assert_ne!(CheckKind::Quick, CheckKind::Incremental);
        assert_ne!(CheckKind::Incremental, CheckKind::Full);
    }

    #[test]
    fn integrity_check_result_clone() {
        let conn = open_test_db();
        let result = quick_check(&conn).expect("quick_check");
        let cloned = result.clone();
        assert_eq!(cloned.ok, result.ok);
        assert_eq!(cloned.details, result.details);
        assert_eq!(cloned.kind, result.kind);
    }

    #[test]
    fn extract_check_details_empty_rows_are_not_ok() {
        let details = extract_check_details(&[], CheckKind::Quick);
        assert_eq!(details, vec!["quick_check returned no rows"]);
        assert!(
            !details_indicate_ok(&details),
            "empty integrity probes must not be normalized to success"
        );
    }

    #[test]
    fn evaluate_check_rows_empty_rows_reports_corruption() {
        let err = evaluate_check_rows(&[], CheckKind::Incremental, 0)
            .expect_err("empty integrity rows should fail");
        assert!(
            err.to_string().contains("returned no rows"),
            "unexpected empty-row verdict: {err}"
        );
    }

    #[test]
    fn probe_check_rows_falls_back_after_preferred_error() {
        let mut calls = Vec::new();
        let rows = probe_check_rows(
            |sql| {
                calls.push(sql.to_string());
                if sql == preferred_check_sql(CheckKind::Quick) {
                    Err("table-valued pragma unsupported".to_string())
                } else {
                    Ok(Vec::new())
                }
            },
            CheckKind::Quick,
        )
        .expect("fallback probe should succeed");

        assert!(
            rows.is_empty(),
            "test fallback intentionally returns empty rows"
        );
        assert_eq!(
            calls,
            vec![
                preferred_check_sql(CheckKind::Quick).to_string(),
                fallback_check_sql(CheckKind::Quick).to_string()
            ]
        );
    }

    #[test]
    fn probe_check_rows_falls_back_after_empty_preferred_rows() {
        let mut calls = Vec::new();
        let rows = probe_check_rows(
            |sql| {
                calls.push(sql.to_string());
                Ok(Vec::new())
            },
            CheckKind::Incremental,
        )
        .expect("fallback probe should succeed");

        assert!(
            rows.is_empty(),
            "test fallback intentionally returns empty rows"
        );
        assert_eq!(
            calls,
            vec![
                preferred_check_sql(CheckKind::Incremental).to_string(),
                fallback_check_sql(CheckKind::Incremental).to_string()
            ]
        );
    }

    #[test]
    fn full_check_candidates_are_explicitly_uncapped_first() {
        // GH#247: the bare `PRAGMA integrity_check` caps at 100 error rows,
        // which masked 59–72% whole-file page loss as a small benign residual.
        // Every preferred full-check form must carry an explicit high limit.
        let candidates = check_sql_candidates(CheckKind::Full);
        assert!(candidates[0].contains("pragma_integrity_check(1000000)"));
        assert!(candidates[1].contains("integrity_check(1000000)"));
        assert_eq!(preferred_check_sql(CheckKind::Full), candidates[0]);
        assert_eq!(
            fallback_check_sql(CheckKind::Full),
            "PRAGMA integrity_check(1000000)"
        );
    }

    #[test]
    fn probe_check_rows_full_falls_back_to_bare_forms_when_arg_unsupported() {
        // An engine that rejects the pragma argument must still be probed via
        // the legacy bare forms rather than erroring out entirely.
        let mut calls = Vec::new();
        let rows = probe_check_rows(
            |sql| {
                calls.push(sql.to_string());
                if sql.contains("1000000") {
                    Err("integrity_check does not accept arguments".to_string())
                } else {
                    Ok(vec![Row::new(
                        vec!["integrity_check".to_string()],
                        vec![Value::Text("ok".to_string())],
                    )])
                }
            },
            CheckKind::Full,
        )
        .expect("bare-form fallback should succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(calls.len(), 3, "two uncapped forms then first bare form");
    }

    #[test]
    fn extract_check_details_splits_newline_joined_driver_output() {
        // GH#247: the canonical driver can return the whole integrity_check
        // output as ONE multi-line text value. It must be normalized to one
        // detail per line, or magnitude-sensitive classifiers see a single
        // "row" no matter how many pages were lost.
        let joined = "*** in database main ***\nPage 2: never used\nPage 3: never used";
        let rows = vec![Row::new(
            vec!["integrity_check".to_string()],
            vec![Value::Text(joined.to_string())],
        )];
        let details = extract_check_details(&rows, CheckKind::Full);
        assert_eq!(details.len(), 3);
        assert_eq!(details[0], "*** in database main ***");
        assert_eq!(details[2], "Page 3: never used");
    }

    #[test]
    fn suspect_class_ignores_section_headers() {
        let details = vec![
            "*** in database main ***".to_string(),
            "Page 5: never used".to_string(),
        ];
        assert!(
            integrity_details_are_suspect(&details),
            "the database-section header carries no verdict of its own"
        );
    }

    #[test]
    fn suspect_class_accepts_small_unused_page_slack() {
        let details: Vec<String> = (1..=BENIGN_UNUSED_PAGE_ROW_LIMIT)
            .map(|page| format!("Page {page}: never used"))
            .collect();
        assert!(
            integrity_details_are_suspect(&details),
            "a small unused-page residual stays the benign/suspect class"
        );
    }

    #[test]
    fn suspect_class_rejects_mass_unused_page_loss() {
        // GH#247 regression: the capped 100-row output of a 59–72%-orphaned DB
        // was classified benign, so `am doctor triage` reported ok/0 findings
        // on a file stock SQLite calls malformed. Magnitude must disqualify
        // the benign class.
        let details: Vec<String> = (1..=100)
            .map(|page| format!("Page {page}: never used"))
            .collect();
        assert!(
            !integrity_details_are_suspect(&details),
            "mass unused-page loss must be treated as corruption, not slack"
        );
    }

    #[test]
    fn index_only_fast_path_disqualified_by_mass_unused_pages() {
        let mut details: Vec<String> = (1..=(BENIGN_UNUSED_PAGE_ROW_LIMIT + 1))
            .map(|page| format!("Page {page}: never used"))
            .collect();
        details.push("wrong # of entries in index idx_agents_name".to_string());
        assert!(
            index_only_corruption_index_names(&details).is_none(),
            "mass page loss must escalate to repair/reconstruct, never REINDEX"
        );
    }

    #[test]
    fn summarize_check_details_bounds_output_and_reports_magnitude() {
        let details: Vec<String> = (1..=250)
            .map(|page| format!("Page {page}: never used"))
            .collect();
        let summary = summarize_check_details(&details);
        assert!(summary.len() < 400, "summary must stay bounded: {summary}");
        assert!(summary.contains("245 more row(s) elided"));
        assert!(summary.contains("250 unused-page row(s) of 250 total"));
        let short = vec!["ok".to_string()];
        assert_eq!(summarize_check_details(&short), "ok");
    }

    #[test]
    fn summarize_check_details_keeps_distinctive_rows_over_unused_noise() {
        // A class-signature row (e.g. the NOCASE index-order false positive)
        // must survive the summary even when buried under unused-page noise,
        // because `reconcile_with_canonical` classifies from the message.
        let mut details: Vec<String> = (1..=200)
            .map(|page| format!("Page {page}: never used"))
            .collect();
        details.push(
            "entries are out of order for their declared key directions \
             in index idx_agents_project_name_nocase"
                .to_string(),
        );
        let summary = summarize_check_details(&details);
        assert!(
            summary.contains("nocase"),
            "distinctive row elided: {summary}"
        );
    }

    #[test]
    fn is_full_check_due_zero_interval_always_false() {
        // Regardless of state, interval=0 means disabled
        assert!(!is_full_check_due(0));
    }

    #[test]
    fn integrity_check_result_debug() {
        let result = IntegrityCheckResult {
            ok: true,
            details: vec!["ok".to_string()],
            duration_us: 42,
            kind: CheckKind::Quick,
        };
        let debug = format!("{result:?}");
        assert!(debug.contains("ok: true"));
        assert!(debug.contains("Quick"));
    }

    #[test]
    fn quick_and_incremental_both_pass_on_same_db() {
        let conn = open_test_db();
        // Insert some data
        conn.execute_raw("INSERT INTO test (id, name) VALUES (1, 'alpha')")
            .expect("insert");
        conn.execute_raw("INSERT INTO test (id, name) VALUES (2, 'beta')")
            .expect("insert");
        let qr = quick_check(&conn).expect("quick_check");
        assert!(qr.ok);
        let ir = incremental_check(&conn).expect("incremental_check");
        assert!(ir.ok);
        let fr = full_check(&conn).expect("full_check");
        assert!(fr.ok);
    }

    // ── br-3h13: Additional integrity.rs test coverage ─────────────

    #[test]
    fn quick_check_with_populated_db() {
        let conn = open_test_db();
        for i in 0..100 {
            conn.execute_raw(&format!(
                "INSERT INTO test (id, name) VALUES ({i}, 'item{i}')"
            ))
            .expect("insert");
        }
        let result = quick_check(&conn).expect("quick_check on populated DB");
        assert!(result.ok);
        assert_eq!(result.details, vec!["ok"]);
    }

    #[test]
    fn full_check_with_multiple_tables() {
        let conn = open_test_db();
        conn.execute_raw("CREATE TABLE other (val REAL)")
            .expect("create other");
        conn.execute_raw("INSERT INTO other VALUES (3.14)")
            .expect("insert");
        let result = full_check(&conn).expect("full check with multiple tables");
        assert!(result.ok);
    }

    #[test]
    fn integrity_metrics_failures_start_at_zero_or_above() {
        let m = integrity_metrics();
        // failures_total is cumulative from all tests, but should be non-negative
        assert!(m.failures_total < 1000, "unexpected failure count");
    }

    #[test]
    fn integrity_check_result_debug_with_failure_details() {
        let result = IntegrityCheckResult {
            ok: false,
            details: vec![
                "*** in database main ***".to_string(),
                "row 5 missing from index idx_test_name".to_string(),
            ],
            duration_us: 12345,
            kind: CheckKind::Full,
        };
        let debug = format!("{result:?}");
        assert!(debug.contains("ok: false"));
        assert!(debug.contains("Full"));
        assert!(debug.contains("12345"));
    }

    // ── br-mdfpz: index-only corruption classifier ─────────────────

    #[test]
    fn index_only_classifier_accepts_pure_index_damage() {
        // The exact shape from the 2026-08-12 csd incident: two damaged
        // file_reservations indexes, nothing else.
        let details = vec![
            "wrong # of entries in index idx_file_reservations_project_agent_released".to_string(),
            "wrong # of entries in index idx_file_reservations_project_released_expires"
                .to_string(),
        ];
        let names = index_only_corruption_index_names(&details).expect("index-only class");
        assert_eq!(
            names,
            vec![
                "idx_file_reservations_project_agent_released",
                "idx_file_reservations_project_released_expires"
            ]
        );
    }

    #[test]
    fn index_only_classifier_accepts_missing_rows_and_headers_and_dedups() {
        let details = vec![
            "*** in database main ***".to_string(),
            "row 21 missing from index idx_r_pa".to_string(),
            "row 35 missing from index idx_r_pa".to_string(),
            "wrong # of entries in index idx_r_pa".to_string(),
        ];
        let names = index_only_corruption_index_names(&details).expect("index-only class");
        assert_eq!(names, vec!["idx_r_pa"]);
    }

    #[test]
    fn index_only_classifier_rejects_mixed_damage() {
        // A fragmentation/page row alongside index rows must disqualify —
        // REINDEX cannot be assumed to fix page-level accounting damage.
        let details = vec![
            "Fragmentation of 33 bytes reported as 0 on page 3".to_string(),
            "wrong # of entries in index idx_r_pa".to_string(),
        ];
        assert!(index_only_corruption_index_names(&details).is_none());
    }

    #[test]
    fn index_only_classifier_accepts_runtime_key_order_damage() {
        for prefix in ["", "database disk image is malformed: "] {
            let details = vec![format!(
                "{prefix}index `idx_agents_project_name` entries are out of order for their declared key directions"
            )];
            assert_eq!(
                index_only_corruption_index_names(&details),
                Some(vec!["idx_agents_project_name".to_string()])
            );
            let classification = classify_check_details(&details);
            assert_eq!(classification.index_errors, 1);
            assert_eq!(classification.structural_errors, 0);

            let mut mixed = details;
            mixed.push("Page 3: b-tree page is malformed".to_string());
            assert!(index_only_corruption_index_names(&mixed).is_none());
            assert_eq!(classify_check_details(&mixed).structural_errors, 1);
        }
    }

    #[test]
    fn index_only_classifier_accepts_a_stale_free_list_on_an_index_page() {
        // GH#439: the first report is from a mailbox that v0.3.41 damaged.
        const NAME: &str = "idx_file_reservations_released_expires_id";
        const BLOCK: &str = "invalid freeblock: offset=2721 size=0 usable_size=4096";
        for detail in [
            format!(
                "database disk image is malformed: index `{NAME}`: page 51 freeblocks invalid: {BLOCK}"
            ),
            format!("index `{NAME}` root page 51 freeblocks invalid: {BLOCK}"),
            // The full check, which decides about the repair.
            format!(
                "database disk image is malformed: index `{NAME}` root: page 51 freeblocks invalid: {BLOCK}"
            ),
            format!(
                "index `{NAME}` root -> child[12] -> right_child: page 51 freeblocks invalid: {BLOCK}"
            ),
        ] {
            let details = vec![detail];
            assert_eq!(
                index_only_corruption_index_names(&details),
                Some(vec![NAME.to_string()])
            );
            let classification = classify_check_details(&details);
            assert_eq!(classification.index_errors, 1);
            assert_eq!(classification.structural_errors, 0);
        }
        for detail in [
            // Damage in the table itself: rebuilding its indexes does not help.
            format!("table `messages`: page 51 freeblocks invalid: {BLOCK}"),
            format!("index ``: page 51 freeblocks invalid: {BLOCK}"),
            format!("index `a`b`: page 51 freeblocks invalid: {BLOCK}"),
            format!("table `messages` root: page 51 freeblocks invalid: {BLOCK}"),
            format!("index `idx` root -> cell[3]: page 51 freeblocks invalid: {BLOCK}"),
            format!("index `idx` root -> child[]: page 51 freeblocks invalid: {BLOCK}"),
            format!("index `idx`: page x freeblocks invalid: {BLOCK}"),
            format!("index `idx`: page 51 cell pointers invalid: {BLOCK}"),
            format!("index `idx`: page 51 freeblocks invalid: {BLOCK}; page 3 is corrupt"),
            "index `idx`: page 51 freeblocks invalid: freeblock loop at offset 2721".to_string(),
        ] {
            let details = vec![detail];
            assert!(
                index_only_corruption_index_names(&details).is_none(),
                "must not authorize REINDEX for {details:?}"
            );
            assert_eq!(
                classify_check_details(&details).structural_errors,
                1,
                "{details:?}"
            );
        }
    }

    #[test]
    fn index_only_classifier_rejects_ambiguous_runtime_order_messages() {
        for detail in [
            "index `` entries are out of order for their declared key directions",
            "index `idx`extra` entries are out of order for their declared key directions",
            "index `idx\nname` entries are out of order for their declared key directions",
            "index `idx` entries are out of order on a malformed page",
            "index `idx` entries are out of order for their declared key directions; page 3 is corrupt",
            "page corruption: index `idx` entries are out of order for their declared key directions",
        ] {
            let details = vec![detail.to_string()];
            assert!(
                index_only_corruption_index_names(&details).is_none(),
                "must not authorize REINDEX for {detail:?}"
            );
            let classification = classify_check_details(&details);
            assert_eq!(classification.index_errors, 0, "{detail:?}");
            assert_eq!(classification.structural_errors, 1, "{detail:?}");
        }
    }

    #[test]
    fn index_only_classifier_rejects_non_index_and_healthy_inputs() {
        for details in [
            vec!["ok".to_string()],
            vec![],
            vec!["database disk image is malformed".to_string()],
            vec!["Page 5 is never used".to_string()], // benign-only: nothing to reindex
            vec!["row X missing from index idx_r".to_string()], // non-numeric rowid form
        ] {
            assert!(
                index_only_corruption_index_names(&details).is_none(),
                "should reject: {details:?}"
            );
        }
    }

    #[test]
    fn index_only_classifier_tolerates_benign_rows_alongside_index_damage() {
        let details = vec![
            "wrong # of entries in index idx_r_pa".to_string(),
            "Page 7 is never used".to_string(),
        ];
        let names = index_only_corruption_index_names(&details).expect("benign rows tolerated");
        assert_eq!(names, vec!["idx_r_pa"]);
    }

    #[test]
    fn check_kind_all_display_values_are_distinct() {
        let displays: Vec<String> = [CheckKind::Quick, CheckKind::Incremental, CheckKind::Full]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(displays.len(), 3);
        // All must be unique
        let mut sorted = displays;
        sorted.sort();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            3,
            "all CheckKind display values must be distinct"
        );
    }

    #[test]
    fn integrity_metrics_serde_has_all_fields() {
        let m = integrity_metrics();
        let json = serde_json::to_value(&m).expect("serialize");
        let obj = json.as_object().expect("should be object");
        assert_eq!(
            obj.len(),
            10,
            "IntegrityMetrics should have exactly 10 fields"
        );
        for key in &[
            "last_ok_ts",
            "last_check_ts",
            "last_full_check_ts",
            "last_check_kind",
            "last_check_outcome",
            "last_full_check_outcome",
            "checks_total",
            "failures_total",
            "failures_since_last_ok",
            "never_written_orphan_pages",
        ] {
            assert!(obj.contains_key(*key), "missing field: {key}");
        }
    }

    #[test]
    fn is_full_check_due_with_large_interval_is_false_after_recent_check() {
        // Run a full check to update last_full_check_ts to now.
        let conn = open_test_db();
        let _ = full_check(&conn);
        // interval of 1 billion hours should NOT be due
        assert!(!is_full_check_due(1_000_000_000));
    }

    #[test]
    fn is_full_check_due_ignores_recent_non_full_checks() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        let now = crate::now_micros();
        set_state_for_tests(now, now, now - 25 * 3_600 * 1_000_000, 10, 0);
        assert!(
            is_full_check_due(24),
            "recent quick/incremental checks must not hide an overdue full scan"
        );
    }

    #[test]
    fn integrity_metrics_include_runtime_corruption_failures() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        let metrics = mcp_agent_mail_core::global_metrics();
        let runtime_before = metrics.db.integrity_failures_total.load();
        let s = state();
        let state_before = (
            s.last_ok_ts.load(Ordering::Relaxed),
            s.last_check_ts.load(Ordering::Relaxed),
            s.last_full_check_ts.load(Ordering::Relaxed),
            s.checks_total.load(Ordering::Relaxed),
            s.failures_total.load(Ordering::Relaxed),
        );

        set_state_for_tests(0, 0, 0, 0, 0);
        metrics
            .db
            .integrity_failures_total
            .store(runtime_before.saturating_add(1));

        let snapshot = integrity_metrics();
        assert_eq!(
            snapshot.failures_total,
            runtime_before.saturating_add(1),
            "runtime corruption failures should surface in integrity metrics"
        );

        metrics.db.integrity_failures_total.store(runtime_before);
        set_state_for_tests(
            state_before.0,
            state_before.1,
            state_before.2,
            state_before.3,
            state_before.4,
        );
    }

    #[test]
    fn integrity_metrics_add_runtime_and_pragma_failures() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        let metrics = mcp_agent_mail_core::global_metrics();
        let runtime_before = metrics.db.integrity_failures_total.load();
        let s = state();
        let state_before = (
            s.last_ok_ts.load(Ordering::Relaxed),
            s.last_check_ts.load(Ordering::Relaxed),
            s.last_full_check_ts.load(Ordering::Relaxed),
            s.checks_total.load(Ordering::Relaxed),
            s.failures_total.load(Ordering::Relaxed),
        );

        set_state_for_tests(0, 0, 0, 0, 3);
        metrics
            .db
            .integrity_failures_total
            .store(runtime_before.saturating_add(7));

        let snapshot = integrity_metrics();
        assert_eq!(
            snapshot.failures_total,
            runtime_before.saturating_add(10),
            "integrity metrics should include both PRAGMA-detected and runtime failures"
        );

        metrics.db.integrity_failures_total.store(runtime_before);
        set_state_for_tests(
            state_before.0,
            state_before.1,
            state_before.2,
            state_before.3,
            state_before.4,
        );
    }

    #[test]
    fn integrity_check_result_clone_preserves_all_fields() {
        let original = IntegrityCheckResult {
            ok: false,
            details: vec!["error1".into(), "error2".into()],
            duration_us: 99999,
            kind: CheckKind::Incremental,
        };
        let cloned = original.clone();
        assert!(!cloned.ok);
        assert_eq!(cloned.details.len(), 2);
        // Use original after clone to prove independent copy.
        assert!(!original.ok);
        assert_eq!(cloned.details[0], "error1");
        assert_eq!(cloned.duration_us, 99999);
        assert_eq!(cloned.kind, CheckKind::Incremental);
    }

    #[test]
    fn vacuum_recovery_on_healthy_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let db_str = db_path.to_str().expect("path str");

        let conn = DbConn::open_file(db_str).expect("open db");
        conn.execute_raw("CREATE TABLE foo (id INTEGER PRIMARY KEY)")
            .expect("create table");
        conn.execute_raw("INSERT INTO foo VALUES (1)")
            .expect("insert");

        let recovery_path = attempt_vacuum_recovery(&conn, db_str).expect("vacuum recovery");
        assert!(
            std::path::Path::new(&recovery_path).exists(),
            "recovery file should exist"
        );

        // Verify recovery copy has data.
        let recovery_conn = DbConn::open_file(&recovery_path).expect("open recovery");
        let rows: Vec<Row> = recovery_conn
            .query_sync("SELECT COUNT(*) AS cnt FROM foo", &[])
            .expect("query");
        let cnt = rows
            .first()
            .and_then(|r| match r.get_by_name("cnt") {
                Some(Value::BigInt(n)) => Some(*n),
                Some(Value::Int(n)) => Some(i64::from(*n)),
                _ => None,
            })
            .unwrap_or(0);
        assert_eq!(cnt, 1, "recovery copy should have the data");
    }

    #[test]
    fn cleanup_recovery_artifacts_removes_sidecars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let recovery = dir.path().join("test.db.recovery");
        std::fs::write(&recovery, b"db").expect("write recovery db");
        std::fs::write(format!("{}-wal", recovery.display()), b"wal").expect("write recovery wal");
        std::fs::write(format!("{}-shm", recovery.display()), b"shm").expect("write recovery shm");

        cleanup_recovery_artifacts(recovery.to_str().expect("recovery path"));

        assert!(!recovery.exists(), "recovery db should be removed");
        assert!(
            !dir.path().join("test.db.recovery-wal").exists(),
            "recovery wal should be removed"
        );
        assert!(
            !dir.path().join("test.db.recovery-shm").exists(),
            "recovery shm should be removed"
        );
    }

    #[test]
    fn cross_count_is_clean_on_a_healthy_table() {
        let conn = DbConn::open_memory().expect("open memory db");
        conn.execute_raw("CREATE TABLE cc (id INTEGER PRIMARY KEY, name TEXT, other TEXT)")
            .expect("create table");
        conn.execute_raw("CREATE INDEX idx_cc_name ON cc(name)")
            .expect("create index");
        conn.execute_raw("CREATE INDEX idx_cc_other ON cc(other)")
            .expect("create second index");
        for i in 0..3 {
            conn.execute_raw(&format!(
                "INSERT INTO cc (name, other) VALUES ('n{i}', 'o{i}')"
            ))
            .expect("insert row");
        }

        let mismatches = index_table_cross_count(&conn, &["cc"]).expect("cross count");
        assert!(
            mismatches.is_empty(),
            "healthy table must not report desync: {mismatches:?}"
        );
    }

    /// Runs every query against the real reader, committing one real writer
    /// insert after the table scan. No query results or errors are substituted.
    struct CrossCountConcurrentInsert<'a, C> {
        reader: &'a C,
        writer: &'a C,
        inserted: std::cell::Cell<bool>,
    }

    impl<C: crate::pool::SyncQuery> crate::pool::SyncQuery for CrossCountConcurrentInsert<'_, C> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            let rows = self.reader.query_sync(sql, params)?;
            if sql.contains("NOT INDEXED") && !self.inserted.replace(true) {
                self.writer
                    .execute_raw("INSERT INTO cc_race (name) VALUES ('committed-between-scans')")?;
            }
            Ok(rows)
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.reader.execute_raw(sql)
        }
    }

    fn cross_count_concurrent_insert_is_not_corruption<C: crate::pool::SyncQuery>(
        reader: &C,
        writer: &C,
    ) {
        writer
            .execute_raw("PRAGMA journal_mode=WAL")
            .expect("enable concurrent WAL reads");
        writer
            .execute_raw("CREATE TABLE cc_race (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("create real table");
        writer
            .execute_raw("CREATE INDEX idx_cc_race_name ON cc_race(name)")
            .expect("create real index");
        reader
            .execute_raw("PRAGMA query_only=ON")
            .expect("keep the observer query-only");
        let scheduled = CrossCountConcurrentInsert {
            reader,
            writer,
            inserted: std::cell::Cell::new(false),
        };
        let mismatches = index_table_cross_count(&scheduled, &["cc_race"])
            .expect("cross-count concurrent real writer");
        assert!(scheduled.inserted.get(), "the competing write must execute");
        let durable = writer
            .query_sync("SELECT count(*) AS c FROM cc_race", &[])
            .expect("independent committed row witness");
        assert_eq!(durable[0].get_named::<i64>("c").expect("row count"), 1);
        assert!(
            mismatches.is_empty(),
            "a committed insert between probes is not corruption: {mismatches:?}"
        );
        // Ending the diagnostic snapshot must expose the committed row to the
        // next observer query without making the observer writable.
        let visible = reader
            .query_sync("SELECT count(*) AS c FROM cc_race", &[])
            .expect("read after diagnostic snapshot");
        assert_eq!(visible[0].get_named::<i64>("c").expect("row count"), 1);
        assert!(
            reader
                .execute_raw("INSERT INTO cc_race (name) VALUES ('forbidden-observer-write')")
                .is_err()
        );
    }

    #[test]
    fn cross_count_canonical_concurrent_insert_is_not_corruption() {
        let directory = tempfile::tempdir()
            .expect("retained canonical fixture")
            .keep();
        let path = directory.join("canonical-cross-count.sqlite3");
        let writer = crate::CanonicalDbConn::open_file(path.to_string_lossy().as_ref())
            .expect("open canonical writer");
        let reader = crate::CanonicalDbConn::open_file(path.to_string_lossy().as_ref())
            .expect("open canonical reader");
        cross_count_concurrent_insert_is_not_corruption(&reader, &writer);
    }

    #[test]
    fn cross_count_franken_concurrent_insert_is_not_corruption() {
        let directory = tempfile::tempdir()
            .expect("retained runtime fixture")
            .keep();
        let path = directory.join("franken-cross-count.sqlite3");
        let writer =
            DbConn::open_file(path.to_string_lossy().as_ref()).expect("open runtime writer");
        let reader =
            DbConn::open_file(path.to_string_lossy().as_ref()).expect("open runtime reader");
        cross_count_concurrent_insert_is_not_corruption(&reader, &writer);
    }

    fn cross_count_preserves_caller_transaction(conn: &impl crate::pool::SyncQuery) {
        conn.execute_raw("CREATE TABLE cc_scope (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("create transaction fixture");
        conn.execute_raw("CREATE INDEX idx_cc_scope_name ON cc_scope(name)")
            .expect("create transaction fixture index");
        conn.execute_raw("BEGIN").expect("begin caller transaction");
        conn.execute_raw("INSERT INTO cc_scope (name) VALUES ('caller-owned')")
            .expect("write uncommitted caller row");
        assert_eq!(
            index_table_cross_count(conn, &["cc_scope"]).expect("probe inside caller transaction"),
            Vec::<CrossCountMismatch>::new()
        );
        conn.execute_raw("ROLLBACK")
            .expect("caller still owns its transaction");
        let rows = conn
            .query_sync("SELECT count(*) AS c FROM cc_scope", &[])
            .expect("read rolled-back caller state");
        assert_eq!(rows[0].get_named::<i64>("c").expect("row count"), 0);
    }

    #[test]
    fn cross_count_canonical_preserves_caller_transaction() {
        cross_count_preserves_caller_transaction(
            &crate::CanonicalDbConn::open_memory().expect("canonical transaction fixture"),
        );
    }

    #[test]
    fn cross_count_snapshot_still_reports_a_real_index_mismatch() {
        let conn = crate::CanonicalDbConn::open_memory().expect("canonical corruption fixture");
        conn.execute_raw(
            "CREATE TABLE cc_corrupt (id INTEGER PRIMARY KEY, name TEXT); \
             CREATE INDEX idx_cc_corrupt_name ON cc_corrupt(name); \
             INSERT INTO cc_corrupt (name) VALUES ('first'), ('second'); \
             CREATE TABLE cc_empty (id INTEGER PRIMARY KEY, name TEXT); \
             CREATE INDEX idx_cc_empty_name ON cc_empty(name);",
        )
        .expect("create real table and index btrees");
        // Redirect only this private in-memory index to an empty index btree.
        // The forced-index scan now returns real inconsistent data; no query
        // result is mocked, and no mailbox file is opened or modified.
        conn.execute_raw(
            "PRAGMA writable_schema=ON; \
             UPDATE sqlite_master SET rootpage=( \
                 SELECT rootpage FROM sqlite_master WHERE name='idx_cc_empty_name' \
             ) WHERE name='idx_cc_corrupt_name'; \
             PRAGMA writable_schema=OFF; \
             PRAGMA schema_version=100;",
        )
        .expect("create owned index/table inconsistency and reload the schema");
        assert_eq!(
            index_table_cross_count(&conn, &["cc_corrupt"])
                .expect("scan actual inconsistent index"),
            vec![CrossCountMismatch {
                table: "cc_corrupt".to_string(),
                index: "idx_cc_corrupt_name".to_string(),
                table_rows: 2,
                index_rows: 0,
            }]
        );
    }

    #[test]
    fn cross_count_franken_preserves_caller_transaction() {
        cross_count_preserves_caller_transaction(
            &DbConn::open_memory().expect("runtime transaction fixture"),
        );
    }

    /// Exercise cleanup with a real SQL query error, rather than a synthetic
    /// error value. All transaction control is still delegated unchanged.
    struct CrossCountQueryError<'a, C>(&'a C);

    impl<C: crate::pool::SyncQuery> crate::pool::SyncQuery for CrossCountQueryError<'_, C> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            if sql.contains("NOT INDEXED") {
                self.0
                    .query_sync("SELECT missing FROM nonexistent_cross_count_fixture", &[])
            } else {
                self.0.query_sync(sql, params)
            }
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.0.execute_raw(sql)
        }
    }

    fn cross_count_releases_snapshot_after_query_error(conn: &impl crate::pool::SyncQuery) {
        conn.execute_raw("CREATE TABLE cc_error (id INTEGER PRIMARY KEY)")
            .expect("create real query-error fixture");
        let error = index_table_cross_count(&CrossCountQueryError(conn), &["cc_error"])
            .expect_err("actual engine error must propagate");
        assert!(
            error
                .to_string()
                .contains("NOT INDEXED scan of cc_error failed")
        );
        conn.execute_raw("BEGIN")
            .expect("diagnostic must release its snapshot on error");
        conn.execute_raw("INSERT INTO cc_error (id) VALUES (1)")
            .expect("write caller transaction");
        index_table_cross_count(&CrossCountQueryError(conn), &["cc_error"])
            .expect_err("nested diagnostic query error");
        conn.execute_raw("ROLLBACK")
            .expect("nested diagnostic must leave caller transaction open");
        let rows = conn
            .query_sync("SELECT count(*) AS c FROM cc_error", &[])
            .expect("read rollback witness");
        assert_eq!(rows[0].get_named::<i64>("c").expect("row count"), 0);
        assert_eq!(
            index_table_cross_count(conn, &["cc_error"])
                .expect("connection remains usable after diagnostic errors"),
            Vec::<CrossCountMismatch>::new()
        );
    }

    #[test]
    fn cross_count_canonical_releases_snapshot_after_query_error() {
        cross_count_releases_snapshot_after_query_error(
            &crate::CanonicalDbConn::open_memory().expect("canonical error fixture"),
        );
    }

    #[test]
    fn cross_count_franken_releases_snapshot_after_query_error() {
        cross_count_releases_snapshot_after_query_error(
            &DbConn::open_memory().expect("runtime error fixture"),
        );
    }

    /// Every call still reaches the real engine. Only the forced-index SQL
    /// is changed to an invalid statement to exercise actual probe failure.
    struct CrossCountForcedIndexFailure<'a, C>(&'a C);

    impl<C: crate::pool::SyncQuery> crate::pool::SyncQuery for CrossCountForcedIndexFailure<'_, C> {
        fn query_sync(
            &self,
            sql: &str,
            params: &[Value],
        ) -> Result<Vec<Row>, sqlmodel_core::Error> {
            if sql.contains("INDEXED BY") {
                self.0
                    .query_sync("SELECT missing FROM absent_forced_index_fixture", &[])
            } else {
                self.0.query_sync(sql, params)
            }
        }

        fn execute_raw(&self, sql: &str) -> Result<(), sqlmodel_core::Error> {
            self.0.execute_raw(sql)
        }
    }

    fn assert_failed_forced_index_probe_is_inconclusive(conn: &impl crate::pool::SyncQuery) {
        conn.execute_raw("CREATE TABLE cc_force_error (id INTEGER PRIMARY KEY, name TEXT)")
            .expect("create table");
        conn.execute_raw("CREATE INDEX idx_cc_force_error ON cc_force_error(name)")
            .expect("create index");
        let error =
            index_table_cross_count(&CrossCountForcedIndexFailure(conn), &["cc_force_error"])
                .expect_err("a failed forced scan cannot certify agreement");
        assert!(error.to_string().contains("forced-index scan"));
        conn.execute_raw("BEGIN")
            .expect("failed forced probe must release its read savepoint");
        conn.execute_raw("ROLLBACK")
            .expect("finish caller transaction");
    }

    #[test]
    fn canonical_failed_forced_index_probe_is_not_a_clean_cross_count() {
        assert_failed_forced_index_probe_is_inconclusive(
            &crate::CanonicalDbConn::open_memory().expect("canonical fixture"),
        );
    }

    #[test]
    fn franken_failed_forced_index_probe_is_not_a_clean_cross_count() {
        assert_failed_forced_index_probe_is_inconclusive(
            &DbConn::open_memory().expect("runtime fixture"),
        );
    }

    #[test]
    fn canonical_cross_count_checks_full_indexes_named_somewhere() {
        let conn = crate::CanonicalDbConn::open_memory().expect("canonical fixture");
        conn.execute_raw(
            "CREATE TABLE cc_keyword (id INTEGER PRIMARY KEY, name TEXT); \
             CREATE INDEX idx_somewhere ON cc_keyword(name); \
             INSERT INTO cc_keyword (name) VALUES ('first'), ('second'); \
             CREATE TABLE cc_keyword_empty (id INTEGER PRIMARY KEY, name TEXT); \
             CREATE INDEX idx_keyword_empty ON cc_keyword_empty(name);",
        )
        .expect("create real btrees");
        conn.execute_raw(
            "PRAGMA writable_schema=ON; \
             UPDATE sqlite_master SET rootpage=( \
                 SELECT rootpage FROM sqlite_master WHERE name='idx_keyword_empty' \
             ) WHERE name='idx_somewhere'; \
             PRAGMA writable_schema=OFF; \
             PRAGMA schema_version=101;",
        )
        .expect("redirect only the private fixture index to an empty btree");
        assert_eq!(
            index_table_cross_count(&conn, &["cc_keyword"]).expect("real cross count"),
            vec![CrossCountMismatch {
                table: "cc_keyword".to_string(),
                index: "idx_somewhere".to_string(),
                table_rows: 2,
                index_rows: 0,
            }]
        );
    }

    #[test]
    fn canonical_cross_count_accepts_quoted_table_and_index_names() {
        let conn = crate::CanonicalDbConn::open_memory().expect("canonical fixture");
        conn.execute_raw(
            r#"CREATE TABLE "mail""box" (id INTEGER PRIMARY KEY, body TEXT);
               CREATE INDEX "idx""body" ON "mail""box"(body);
               INSERT INTO "mail""box" (body) VALUES ('first'), ('second');"#,
        )
        .expect("create quoted identifiers");
        assert_eq!(
            index_table_cross_count(&conn, &["mail\"box"]).expect("quoted identifier cross count"),
            Vec::new()
        );
    }

    #[test]
    fn cross_count_skips_missing_tables() {
        let conn = DbConn::open_memory().expect("open memory db");
        let mismatches = index_table_cross_count(&conn, &["does_not_exist"]).expect("cross count");
        assert!(mismatches.is_empty(), "missing table is not a finding");
    }

    #[test]
    fn cross_count_skips_partial_indexes() {
        let conn = DbConn::open_memory().expect("open memory db");
        conn.execute_raw("CREATE TABLE ccp (id INTEGER PRIMARY KEY, flag INTEGER)")
            .expect("create table");
        // A partial index legitimately holds fewer entries than the table;
        // it must never be reported as a desync. If this engine build does
        // not support partial indexes, the skip path is moot — bail out.
        if conn
            .execute_raw("CREATE INDEX idx_ccp_flag ON ccp(flag) WHERE flag = 1")
            .is_err()
        {
            return;
        }
        conn.execute_raw("INSERT INTO ccp (flag) VALUES (1)")
            .expect("insert matching row");
        conn.execute_raw("INSERT INTO ccp (flag) VALUES (0)")
            .expect("insert non-matching row");

        let mismatches = index_table_cross_count(&conn, &["ccp"]).expect("cross count");
        assert!(
            mismatches.is_empty(),
            "partial index must be skipped, not reported: {mismatches:?}"
        );
    }

    #[test]
    fn cross_count_mismatch_message_classifies_as_corruption() {
        let mismatch = CrossCountMismatch {
            table: "agents".to_string(),
            index: "idx_agents_last_active_id_desc".to_string(),
            table_rows: 5,
            index_rows: 7,
        };
        let message = mismatch.as_corruption_message();
        assert!(
            crate::error::is_corruption_error(&message),
            "cross-count message must route through the corruption class: {message}"
        );
        assert!(message.contains("idx_agents_last_active_id_desc"));
        assert!(message.contains("GH#214"));
    }

    #[test]
    fn all_five_additional_corruption_detection_sources_record_live_metrics() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. OpenFailure: inspect_mailbox_integrity on a corrupt file that cannot open as SQLite
        let corrupt_db = dir.path().join("corrupt_open.sqlite3");
        std::fs::write(&corrupt_db, b"not a valid sqlite header at all!!").expect("write garbage");
        let open_before = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .open_failures_total;
        let verdict = inspect_mailbox_integrity(&corrupt_db, CheckKind::Quick);
        assert_eq!(verdict.status, MailboxIntegrityStatus::Broken);
        let open_after = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .open_failures_total;
        assert!(
            open_after > open_before,
            "inspect_mailbox_integrity on unopenable DB must increment open_failures_total ({open_before} -> {open_after})"
        );

        // 2. WalShmMismatch: truncated WAL sidecar classification
        let wal_db = dir.path().join("wal_drift.sqlite3");
        let conn = DbConn::open_file(wal_db.display().to_string()).expect("open wal_db");
        conn.execute_raw("PRAGMA journal_mode = WAL; CREATE TABLE t (id INTEGER PRIMARY KEY);")
            .expect("setup wal_db");
        drop(conn);
        let wal_sidecar = dir.path().join("wal_drift.sqlite3-wal");
        std::fs::write(&wal_sidecar, [0x11_u8; 8]).expect("write truncated 8-byte wal");
        let wal_before = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .wal_shm_mismatch_total;
        let classification = crate::wal_classify::classify_wal_sidecar(&wal_db);
        assert!(classification.state.is_damaged());
        let wal_after = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .wal_shm_mismatch_total;
        assert!(
            wal_after > wal_before,
            "damaged WAL sidecar classification must increment wal_shm_mismatch_total ({wal_before} -> {wal_after})"
        );

        // 3. SchemaSmoke: validate_startup_schema_gate on an empty DB missing required tables
        let empty_conn = DbConn::open_memory().expect("open empty memory db");
        let schema_before = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .schema_smoke_failures_total;
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        let cx = asupersync::Cx::for_testing();
        let gate_outcome = runtime.block_on(crate::schema::validate_startup_schema_gate(
            &cx,
            &empty_conn,
        ));
        assert!(matches!(gate_outcome, asupersync::Outcome::Err(_)));
        let schema_after = mcp_agent_mail_core::global_metrics()
            .corruption
            .snapshot()
            .schema_smoke_failures_total;
        assert!(
            schema_after > schema_before,
            "validate_startup_schema_gate failure must increment schema_smoke_failures_total ({schema_before} -> {schema_after})"
        );

        // 4 + 5. FtsCheck and FkCheck via evaluate_check_rows
        let fts_fk_before = mcp_agent_mail_core::global_metrics().corruption.snapshot();
        let fts_row = Row::new(
            vec!["integrity_check".to_string()],
            vec![sqlmodel_core::Value::Text(
                "malformed inverted index for FTS5 table fts_messages".to_string(),
            )],
        );
        let fk_row = Row::new(
            vec!["integrity_check".to_string()],
            vec![sqlmodel_core::Value::Text(
                "foreign_key_check reported orphaned recipient row".to_string(),
            )],
        );
        let _ = evaluate_check_rows(&[fts_row, fk_row], CheckKind::Full, 10);
        let fts_fk_after = mcp_agent_mail_core::global_metrics().corruption.snapshot();
        assert!(
            fts_fk_after.fts_check_failures_total > fts_fk_before.fts_check_failures_total,
            "FTS integrity failure must increment fts_check_failures_total"
        );
        assert!(
            fts_fk_after.fk_check_failures_total > fts_fk_before.fk_check_failures_total,
            "FK integrity failure must increment fk_check_failures_total"
        );
    }
}
