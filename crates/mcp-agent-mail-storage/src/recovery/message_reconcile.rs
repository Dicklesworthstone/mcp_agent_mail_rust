//! Repair missing message artifacts from an authoritative message bundle.
//!
//! Unlike replaying `send_message`, reconciliation never delivers mail, emits
//! notifications, updates read receipts, or appends another thread digest entry.
//! Existing conflicting bytes are evidence, not an invitation to overwrite.
//! A successful result includes an independently checked Git HEAD, not merely
//! an enqueue into the best-effort commit queue.

mod attachments;
#[cfg(test)]
mod cancellable_tests;
pub mod database;
mod identity;

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use asupersync::Cx;
use git2::{ErrorCode, ObjectType, Oid, Repository};
use mcp_agent_mail_core::Config;
use serde::{Deserialize, Serialize};

use crate::{MessageBundleBatchEntry, ProjectArchive, StorageError};

/// Maximum serialized bytes for one canonical message artifact.
pub const MAX_MESSAGE_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
/// Bound fan-out as well as the size of an individual message.
const MAX_BUNDLE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECIPIENTS: usize = 1024;
/// Recovery must finish each identity scan before publishing. These limits
/// independently bound enumeration and actual reads for HEAD, the staged index
/// and the working tree, not elapsed filesystem time. A complete repair admits
/// at most three such scans. Sharing one counter across these distinct sources
/// would make the usable project size depend on how many copies are missing
/// (GH#390). Exhaustion is unavailable evidence, never an empty index or
/// permission to repair; no individual scan replenishes its allowance.
const MAX_CANONICAL_SCAN_ENTRIES: usize = 100_000;
const MAX_CANONICAL_SCAN_BYTES: u64 = 256 * 1024 * 1024;

/// A completed reconciliation, not a queued write or a new delivery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileResult {
    pub files_created: usize,
    pub git_commit_needed: bool,
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::InvalidPath(message.into())
}

#[derive(Clone, Copy)]
struct RepairControl<'a> {
    cx: &'a Cx,
    stop: &'a AtomicBool,
}

impl RepairControl<'_> {
    fn cancelled(self) -> bool {
        self.stop.load(Ordering::Acquire) || self.cx.checkpoint().is_err()
    }

    fn checkpoint(self) -> crate::Result<()> {
        if self.cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "message archive repair cancelled",
            )
            .into());
        }
        Ok(())
    }

    #[track_caller]
    fn begin_at(self, path: &Path) -> crate::Result<crate::ArchiveMutationGuard> {
        crate::ArchiveMutationGuard::begin_message_repair(path, || self.cancelled())
    }
}

fn checkpoint(control: Option<RepairControl<'_>>) -> crate::Result<()> {
    control.map_or(Ok(()), RepairControl::checkpoint)
}

/// Restore missing canonical/outbox/inbox copies without replacing any file.
///
/// The caller must supply authoritative frontmatter, including optional fields
/// such as `reply_to` when known. This function deliberately does not infer
/// those fields from a thread ID. Existing serializers, path validation,
/// project locks, BCC redaction and canonical-ID collision checks are reused.
/// Referenced file attachments and retained originals are restored from verified
/// Git blobs within the same bundle budget. Missing attachment authority defers
/// repair; no image conversion or external fetch is attempted. Thread digests
/// are not reconstructed here.
/// Project-mailbox addresses remain in the frontmatter, but do not name agent
/// inbox directories. A shared-only message therefore has two message copies:
/// canonical and sender outbox, regardless of the project's agent population.
///
/// # Errors
///
/// Refuses malformed identity/time/recipient metadata, excessive fan-out,
/// symlinks, conflicting artifacts, canonical-ID collisions, publication errors,
/// and unverified Git commits. Already-published files survive a later error;
/// retrying checks them again rather than duplicating or rolling them back.
pub fn reconcile_message_bundle(
    archive: &ProjectArchive,
    config: &Config,
    entry: MessageBundleBatchEntry<'_>,
) -> crate::Result<ReconcileResult> {
    reconcile_message_bundle_inner(archive, config, entry, None)
}

/// Restore a message bundle with cooperative cancellation and bounded lock admission.
///
/// Uses the same validation, no-clobber publication and exact Git verification
/// as [`reconcile_message_bundle`]. Immutable history is checked before the
/// bounded, cancellation-aware global publication-fence admission; project mutex/flock
/// contention also defers immediately instead of waiting with that fence held.
/// The worker stop flag and Cx are checked before and after lock admission,
/// during canonical identity scans and attachment preparation, between file publications,
/// and before committing. Completed
/// files survive cancellation and are revalidated on retry, never redelivered.
///
/// # Errors
///
/// Returns the original validation/I/O errors, lock contention/timeouts, or an
/// interrupted I/O error on cancellation. Filesystem calls, verification scans,
/// libgit2 operations and native guard cleanup do not have hard deadlines.
pub fn reconcile_message_bundle_cancellable(
    cx: &Cx,
    archive: &ProjectArchive,
    config: &Config,
    entry: MessageBundleBatchEntry<'_>,
    stop: &AtomicBool,
) -> crate::Result<ReconcileResult> {
    reconcile_message_bundle_inner(archive, config, entry, Some(RepairControl { cx, stop }))
}

fn reconcile_message_bundle_inner(
    archive: &ProjectArchive,
    config: &Config,
    entry: MessageBundleBatchEntry<'_>,
    control: Option<RepairControl<'_>>,
) -> crate::Result<ReconcileResult> {
    checkpoint(control)?;
    let id = crate::positive_message_id(entry.message)
        .ok_or_else(|| invalid("archive reconciliation requires a positive message ID"))?;
    let created = entry
        .message
        .get("created")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("archive reconciliation requires the original created timestamp"))?;
    chrono::DateTime::parse_from_rfc3339(created)
        .map_err(|_| invalid("archive reconciliation refuses an invalid created timestamp"))?;
    if entry
        .message
        .get("from")
        .and_then(serde_json::Value::as_str)
        != Some(entry.sender)
        || entry
            .message
            .get("project_slug")
            .and_then(serde_json::Value::as_str)
            != Some(archive.slug.as_str())
    {
        return Err(invalid(
            "archive reconciliation identity does not match its project/sender",
        ));
    }
    if entry.body_md.len() > MAX_MESSAGE_ARTIFACT_BYTES {
        return Err(invalid(
            "archive reconciliation message byte budget exceeded",
        ));
    }
    let recipients = reconciliation_inboxes(archive, entry.message, entry.recipients)?;
    if !entry.extra_paths.is_empty() {
        return Err(invalid(
            "archive reconciliation does not authorize extra commit paths",
        ));
    }
    let full = crate::render_message_bundle_content(entry.message, entry.body_md)?;
    if full.len() > MAX_MESSAGE_ARTIFACT_BYTES {
        return Err(invalid(
            "archive reconciliation message byte budget exceeded",
        ));
    }
    let inbox = crate::render_message_bundle_content(
        &crate::redact_message_bcc_for_inbox(entry.message),
        entry.body_md,
    )?;
    let bytes = full
        .len()
        .checked_mul(2)
        .and_then(|size| {
            inbox
                .len()
                .checked_mul(recipients.len())
                .and_then(|n| size.checked_add(n))
        })
        .ok_or_else(|| invalid("archive reconciliation bundle size overflow"))?;
    if bytes > MAX_BUNDLE_BYTES {
        return Err(invalid(
            "archive reconciliation bundle byte budget exceeded",
        ));
    }
    let (paths, _, _) =
        crate::message_paths_for_bundle(archive, entry.message, entry.sender, &recipients)?;
    let mut targets = vec![
        (paths.canonical.clone(), full.as_bytes()),
        (paths.outbox, full.as_bytes()),
    ];
    targets.extend(paths.inbox.into_iter().map(|path| (path, inbox.as_bytes())));
    let message_target_count = targets.len();
    let repo_root = crate::archive_repo_root_checked(archive)?;
    let repo = Repository::open(repo_root)?;
    // Historical Git blobs are immutable and can be verified before entering
    // the global mutation window. Keep their bounded proof tied to the exact
    // canonical namespace, then revalidate it under the project lock below.
    // Mutable destinations are observed again there; this first observation
    // only decides whether a full historical identity scan is necessary.
    let mut initial_message_files_missing = false;
    for (path, expected) in &targets {
        initial_message_files_missing |= artifact_missing(path, expected, control)?;
    }
    let canonical = crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical)?;
    let expected = Oid::hash_object(ObjectType::Blob, full.as_bytes())?;
    let mut committed_budget = CanonicalScanBudget {
        control,
        ..Default::default()
    };
    let committed_identity = identity::prepare_committed(
        &repo,
        archive,
        id,
        &canonical,
        expected,
        initial_message_files_missing,
        &mut committed_budget,
    )?;
    // Reading and hashing up to a bundle's attachment budget confers no
    // publication authority. Do that work before taking the process-wide
    // fence, so a slow source cannot block unrelated messages/reservations.
    // The publish closure below still rechecks every committed object and
    // working-tree destination under the ordinary fence and project lock.
    let attachment_files = attachments::prepare(
        &repo,
        archive,
        entry.message,
        MAX_BUNDLE_BYTES - bytes,
        control,
    )?;
    targets.extend(
        attachment_files
            .iter()
            .map(|(path, bytes)| (path.clone(), bytes.as_slice())),
    );
    let rel_paths = targets
        .iter()
        .map(|(path, _)| crate::rel_path_cached(&archive.canonical_repo_root, path))
        .collect::<crate::Result<Vec<_>>>()?;
    let expected_oids = targets
        .iter()
        .map(|(_, bytes)| Oid::hash_object(ObjectType::Blob, bytes))
        .collect::<std::result::Result<Vec<_>, _>>()?;

    checkpoint(control)?;
    // Missing-file publication creates parent directories inside the project
    // lock. Enter their mutation fence first, matching ordinary bundle writes
    // and archive-verified retention, so repair cannot invert that lock order.
    let _mutation = match control {
        Some(control) => control.begin_at(repo_root)?,
        None => crate::ArchiveMutationGuard::begin_at(repo_root),
    };

    let publish = || {
        checkpoint(control)?;
        // Missing working-tree copies do not erase the Git ledger's authority.
        // Check every committed copy before publishing even the first repair;
        // otherwise a different reply parent or extension field could silently
        // replace history that SQLite cannot reconstruct independently.
        reject_committed_message_conflicts(&repo, &rel_paths, &expected_oids, control)?;
        // Inspect every destination before publishing any repair. In particular,
        // a conflicting inbox must not be silently overwritten after repairing
        // the canonical file. The publication primitive rechecks collisions.
        let missing = targets
            .iter()
            .map(|(path, expected)| artifact_missing(path, expected, control))
            .collect::<crate::Result<Vec<_>>>()?;
        let message_files_missing = missing
            .iter()
            .take(message_target_count)
            .any(|missing| *missing);
        // Disk loss does not erase a canonical ID recorded under another Git
        // path. Consume the immutable proof only if that exact namespace is
        // still current. Index and disk observations each need a complete,
        // independently bounded scan; earlier HEAD work cannot consume their
        // allowance. Drift defers instead of rescanning while holding the fence.
        let mut staged_budget = CanonicalScanBudget {
            control,
            ..Default::default()
        };
        let canonical_committed = identity::revalidate_prepared(
            &repo,
            archive,
            &committed_identity,
            message_files_missing,
            &mut staged_budget,
        )?;
        if message_files_missing || !canonical_committed {
            let mut working_tree_budget = CanonicalScanBudget {
                control,
                ..Default::default()
            };
            reject_recovery_canonical_id_collision(
                archive,
                id,
                &paths.canonical,
                &mut working_tree_budget,
            )?;
        }
        let mut created = 0;
        for ((path, expected), missing) in targets.iter().zip(missing) {
            checkpoint(control)?;
            if missing {
                publish_missing_file(path, expected)?;
                created += 1;
            }
        }
        Ok(created)
    };
    let files_created = match control {
        Some(control) => archive.with_repair_lock(|| control.cancelled(), publish),
        None => crate::with_project_lock(archive, publish),
    }?;

    checkpoint(control)?;
    let git_commit_needed = !head_contains(&repo, &rel_paths, &expected_oids, control)?;
    if git_commit_needed {
        checkpoint(control)?;
        let refs: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
        crate::commit_paths_with_retry(
            repo_root,
            config,
            &format!("repair: reconcile message {id} archive"),
            &refs,
        )?;
        // Open afresh: a queued/coalesced commit or an old cached HEAD cannot
        // substitute for evidence that these exact blobs reached Git.
        let verified = Repository::open(repo_root)?;
        if !head_contains(&verified, &rel_paths, &expected_oids, control)? {
            return Err(invalid(
                "archive reconciliation Git verification failed; files retained",
            ));
        }
    }
    Ok(ReconcileResult {
        files_created,
        git_commit_needed,
    })
}

/// Validate the complete routing envelope before any archive publication, but
/// return only physical agent inboxes. The live-source projection canonicalizes
/// shared delivery to `project:<slug>`; a different project, alias, BCC slot or
/// repeated shared address is not authority to manufacture another delivery.
fn reconciliation_inboxes(
    archive: &ProjectArchive,
    message: &serde_json::Value,
    supplied: &[String],
) -> crate::Result<Vec<String>> {
    if supplied.len() > MAX_RECIPIENTS {
        return Err(invalid("archive reconciliation recipient budget exceeded"));
    }
    let address = mcp_agent_mail_db::project_mailbox::project_mailbox_address(&archive.slug);
    let mut shared = false;
    let mut addressed = 0;
    let mut recipients = Vec::new();
    for kind in ["to", "cc", "bcc"] {
        let names = message
            .get(kind)
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                invalid(format!(
                    "archive reconciliation requires an explicit {kind} array"
                ))
            })?;
        if names.len() > MAX_RECIPIENTS - addressed {
            return Err(invalid("archive reconciliation recipient budget exceeded"));
        }
        addressed += names.len();
        for name in names {
            let name = name
                .as_str()
                .ok_or_else(|| invalid("recipient must be a string"))?;
            if mcp_agent_mail_db::project_mailbox::parse_project_mailbox_address(name).is_some() {
                if shared || kind == "bcc" || name != address {
                    return Err(invalid(
                        "archive reconciliation requires one canonical same-project mailbox address in to or cc",
                    ));
                }
                shared = true;
            } else {
                crate::validate_archive_component("recipient", name)?;
                recipients.push(name.to_string());
            }
        }
    }
    recipients.sort_unstable();
    recipients.dedup();
    let mut supplied = supplied.to_vec();
    supplied.sort_unstable();
    supplied.dedup();
    if recipients != supplied || addressed == 0 {
        return Err(invalid(
            "archive reconciliation recipient routing does not match frontmatter",
        ));
    }
    Ok(recipients)
}

struct CanonicalScanBudget<'a> {
    entries_left: usize,
    bytes_left: u64,
    control: Option<RepairControl<'a>>,
}

impl Default for CanonicalScanBudget<'_> {
    fn default() -> Self {
        Self {
            entries_left: MAX_CANONICAL_SCAN_ENTRIES,
            bytes_left: MAX_CANONICAL_SCAN_BYTES,
            control: None,
        }
    }
}

#[cfg(test)]
type ScanHook = Box<dyn FnMut(&'static str)>;

#[cfg(test)]
std::thread_local! {
    // Observe real scan boundaries; no filesystem/Git result is substituted.
    static SCAN_HOOK: std::cell::RefCell<Option<ScanHook>> =
        const { std::cell::RefCell::new(None) };
}

fn scan_checkpoint(control: Option<RepairControl<'_>>, stage: &'static str) -> crate::Result<()> {
    #[cfg(test)]
    if control.is_some() {
        SCAN_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(stage);
            }
        });
    }
    if control.is_some_and(RepairControl::cancelled) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            format!("message archive repair cancelled during {stage}"),
        )
        .into());
    }
    Ok(())
}

impl CanonicalScanBudget<'_> {
    fn checkpoint(&self, stage: &'static str) -> crate::Result<()> {
        scan_checkpoint(self.control, stage)
    }

    fn visit(&mut self) -> crate::Result<()> {
        self.checkpoint("entry")?;
        self.entries_left = self.entries_left.checked_sub(1).ok_or_else(|| {
            invalid("canonical recovery scan entry budget exceeded; repair refused")
        })?;
        Ok(())
    }

    /// Read only frontmatter. Charge actual buffered reads (including any
    /// read-ahead), not the decoded JSON size; a huge body is never materialized.
    fn read_id(&mut self, path: &Path) -> crate::Result<i64> {
        self.checkpoint("disk open")?;
        let limit = self.bytes_left.min(MAX_MESSAGE_ARTIFACT_BYTES as u64);
        if limit == 0 {
            return Err(invalid(
                "canonical recovery scan byte budget exhausted; repair refused",
            ));
        }
        let file = mcp_agent_mail_core::disk::open_regular_file_no_follow(path)?;
        // One extra byte distinguishes exhausted input from a complete header.
        let mut reader = BufReader::with_capacity(1024, file.take(limit + 1));
        let result = (|| -> crate::Result<i64> {
            let mut line = String::new();
            self.checkpoint("disk header")?;
            reader.read_line(&mut line)?;
            if line != "---json\n" {
                return Err(invalid("canonical recovery source has invalid frontmatter"));
            }
            let mut header = String::new();
            loop {
                self.checkpoint("disk header")?;
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    return Err(invalid(
                        "canonical recovery source has incomplete frontmatter",
                    ));
                }
                if line == "---\n" {
                    break;
                }
                header.push_str(&line);
            }
            self.checkpoint("disk decode")?;
            let message: serde_json::Value = serde_json::from_str(&header)?;
            self.checkpoint("disk result")?;
            crate::positive_message_id(&message)
                .ok_or_else(|| invalid("canonical recovery source has no positive message ID"))
        })();
        let consumed = limit + 1 - reader.get_ref().limit();
        self.bytes_left = self.bytes_left.saturating_sub(consumed);
        if consumed > limit {
            return Err(invalid(
                "canonical recovery frontmatter or scan byte budget exceeded; repair refused",
            ));
        }
        result
    }
}

fn canonical_date_directories(
    root: &Path,
    width: usize,
    budget: &mut CanonicalScanBudget<'_>,
) -> crate::Result<Vec<PathBuf>> {
    budget.checkpoint("disk directory")?;
    if !std::fs::symlink_metadata(root)?.file_type().is_dir() {
        return Err(invalid(
            "canonical recovery directory is not a real directory",
        ));
    }
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        budget.visit()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.len() != width || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            return Err(invalid(format!(
                "canonical recovery date directory {} is a symlink or non-directory; repair refused",
                entry.path().display()
            )));
        }
        directories.push(entry.path());
    }
    budget.checkpoint("disk directory result")?;
    Ok(directories)
}

/// Recovery needs a complete identity proof, not the best-effort inventory used
/// by ordinary archive writes. A skipped unreadable/malformed canonical file
/// might be precisely the conflicting generation. Never read entire message
/// bodies just to identify candidates, or authorize publication on a partial
/// scan. Existing destination bytes were independently checked above.
fn reject_recovery_canonical_id_collision(
    archive: &ProjectArchive,
    message_id: i64,
    target: &Path,
    budget: &mut CanonicalScanBudget<'_>,
) -> crate::Result<()> {
    budget.checkpoint("disk root")?;
    let root = crate::archive_project_root_checked(archive)?.join("messages");
    if crate::path_existing_prefix_has_symlink(&root)? {
        return Err(invalid("canonical recovery root has a symlinked authority"));
    }
    match std::fs::symlink_metadata(&root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    for year in canonical_date_directories(&root, 4, budget)? {
        for month in canonical_date_directories(&year, 2, budget)? {
            budget.checkpoint("disk month")?;
            // Revalidate at descent rather than intentionally following a
            // directory replaced by a symlink since enumeration.
            if !std::fs::symlink_metadata(&month)?.file_type().is_dir() {
                return Err(invalid(
                    "canonical recovery month changed type; repair refused",
                ));
            }
            for entry in std::fs::read_dir(&month)? {
                let entry = entry?;
                budget.visit()?;
                let path = entry.path();
                if path.extension().is_none_or(|extension| extension != "md") {
                    continue;
                }
                if !entry.file_type()?.is_file() {
                    return Err(invalid(format!(
                        "canonical recovery source {} is a symlink or non-file; repair refused",
                        path.display()
                    )));
                }
                let existing_id = budget.read_id(&path)?;
                if existing_id == message_id && path != target {
                    return Err(invalid(format!(
                        "canonical message id {message_id} already exists at {}; repair refused",
                        path.display()
                    )));
                }
            }
        }
    }
    budget.checkpoint("disk scan result")
}

/// A repair may fill a missing Git path or restore an object whose expected
/// identity is already recorded. It must not replace a different committed
/// payload, even when every working-tree copy is missing or agrees with the
/// proposed replacement. This inspects only the bundle's paths, not the whole
/// archive, and pins one tree for all copies in this preflight.
fn reject_committed_message_conflicts(
    repo: &Repository,
    paths: &[String],
    oids: &[Oid],
    control: Option<RepairControl<'_>>,
) -> crate::Result<()> {
    if paths.len() != oids.len() {
        return Err(invalid("archive verification path/object count mismatch"));
    }
    let head = match repo.head() {
        Ok(head) => head,
        Err(error) if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let tree = head.peel_to_tree()?;
    let budget = CanonicalScanBudget {
        control,
        ..Default::default()
    };
    for (path, expected) in paths.iter().zip(oids) {
        // NotFound from Tree::get_path also covers a non-directory ancestor.
        // Such committed evidence must survive: a repair may create an absent
        // leaf, but cannot turn a blob, symlink or gitlink back into a directory.
        let Some(entry) = identity::committed_path_entry(repo, Some(&tree), path, &budget)? else {
            continue;
        };
        if entry.kind() != Some(ObjectType::Blob)
            || !matches!(entry.filemode(), 0o100644 | 0o100755)
            || entry.id() != *expected
        {
            return Err(invalid(format!(
                "committed archive artifact {path} conflicts with authoritative message; preserved"
            )));
        }
    }
    Ok(())
}

fn head_contains(
    repo: &Repository,
    paths: &[String],
    oids: &[Oid],
    control: Option<RepairControl<'_>>,
) -> crate::Result<bool> {
    if paths.len() != oids.len() {
        return Err(invalid("archive verification path/object count mismatch"));
    }
    let head = match repo.head() {
        Ok(head) => head,
        Err(error) if matches!(error.code(), ErrorCode::UnbornBranch | ErrorCode::NotFound) => {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    let tree = head.peel_to_tree()?;
    let odb = repo.odb()?;
    let mut checked = HashSet::new();
    for (path, expected) in paths.iter().zip(oids) {
        scan_checkpoint(control, "committed artifact verification")?;
        match tree.get_path(Path::new(path)) {
            Ok(entry)
                if entry.kind() == Some(ObjectType::Blob)
                    && matches!(entry.filemode(), 0o100644 | 0o100755)
                    && entry.id() == *expected => {}
            Ok(_) => return Ok(false),
            Err(error) if error.code() == ErrorCode::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        if checked.insert(*expected) {
            // A tree can name a missing/corrupt blob. Verify actual object
            // contents, bounded before loading, not just its advertised ID.
            let (size, kind) = match odb.read_header(*expected) {
                Ok(header) => header,
                Err(error) if error.code() == ErrorCode::NotFound => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            // Message inputs have their own 16 MiB bound. Attachments share
            // the checked aggregate bundle bound rather than the message cap.
            if kind != ObjectType::Blob || size > MAX_BUNDLE_BYTES {
                return Ok(false);
            }
            let blob = repo.find_blob(*expected)?;
            if Oid::hash_object(ObjectType::Blob, blob.content())? != *expected {
                return Ok(false);
            }
        }
    }
    checkpoint(control)?;
    Ok(true)
}

const ARTIFACT_COMPARE_CHUNK: usize = 64 * 1024;

fn artifact_missing(
    path: &Path,
    mut expected: &[u8],
    control: Option<RepairControl<'_>>,
) -> crate::Result<bool> {
    checkpoint(control)?;
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid(
            "archive reconciliation refuses a symlinked artifact authority",
        ));
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid("archive artifact is not a regular file"));
        }
        Ok(metadata) if metadata.len() != expected.len() as u64 => {
            return Err(invalid(
                "archive artifact conflicts with authoritative message; preserved",
            ));
        }
        Ok(_) => {}
    }
    let file = mcp_agent_mail_core::disk::open_regular_file_no_follow(path)?;
    // This comparison also runs with publication excluded. Compare through EOF
    // on the opened handle without allocating a second bundle-sized payload.
    // A concurrent truncate or append after the length check is a conflict.
    let mut reader =
        BufReader::with_capacity(expected.len().clamp(1, ARTIFACT_COMPARE_CHUNK), file);
    loop {
        scan_checkpoint(control, "artifact comparison")?;
        let observed = match reader.fill_buf() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if observed.is_empty() && expected.is_empty() {
            return Ok(false);
        }
        if observed.is_empty() || !expected.starts_with(observed) {
            return Err(invalid(
                "archive artifact conflicts with authoritative message; preserved",
            ));
        }
        let consumed = observed.len();
        expected = &expected[consumed..];
        reader.consume(consumed);
    }
}

fn publish_missing_file(path: &Path, bytes: &[u8]) -> crate::Result<()> {
    crate::ensure_parent_dir(path)?;
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid(
            "archive reconciliation authority changed before publication",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("archive artifact has no parent"))?;
    let mut staged = tempfile::Builder::new()
        .prefix(".message-reconcile-")
        .tempfile_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(path) {
        Ok(file) => {
            file.sync_all()?;
            #[cfg(unix)]
            std::fs::File::open(parent)?.sync_all()?;
            Ok(())
        }
        Err(error) => {
            // Preserve the candidate too: a raced-in destination is never
            // replaced, and the error does not erase either piece of evidence.
            let kept = error.file.keep().map_err(|error| error.error)?;
            drop(kept.0);
            Err(crate::recovery::contextual_io_error(
                format!(
                    "archive publication refused; candidate retained at {}",
                    kept.1.display(),
                ),
                error.error,
            )
            .into())
        }
    }
}

/// Read a surviving canonical/outbox artifact with a bounded no-follow open.
/// Used by the DB reconciler to retain archive-only metadata such as `reply_to`.
pub fn read_surviving_message(path: &Path) -> crate::Result<Option<(serde_json::Value, String)>> {
    let mut remaining = MAX_MESSAGE_ARTIFACT_BYTES;
    read_surviving_message_bounded(path, &mut remaining)
}

fn read_surviving_message_bounded(
    path: &Path,
    remaining: &mut usize,
) -> crate::Result<Option<(serde_json::Value, String)>> {
    let limit = MAX_MESSAGE_ARTIFACT_BYTES.min(*remaining);
    if crate::path_existing_prefix_has_symlink(path)? {
        return Err(invalid("archive recovery source has a symlinked authority"));
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_file() || metadata.len() > limit as u64 => {
            return Err(invalid(
                "archive recovery source is nonregular or exceeds its byte bound",
            ));
        }
        Ok(_) => {}
    }
    let file = mcp_agent_mail_core::disk::open_regular_file_no_follow(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("archive recovery source grew past its byte bound"));
    }
    *remaining -= bytes.len();
    let text =
        std::str::from_utf8(&bytes).map_err(|_| invalid("archive recovery source is not UTF-8"))?;
    let (frontmatter, body) = text
        .strip_prefix("---json\n")
        .and_then(|text| text.split_once("\n---\n\n"))
        .ok_or_else(|| invalid("archive recovery source has invalid canonical frontmatter"))?;
    let message = serde_json::from_str(frontmatter)?;
    Ok(Some((message, body.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    pub(super) fn fixture() -> (
        tempfile::TempDir,
        Config,
        ProjectArchive,
        serde_json::Value,
        Vec<String>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            storage_root: dir.path().to_path_buf(),
            ..Config::default()
        };
        let archive = crate::ensure_archive(&config, "reconcile-project").unwrap();
        let message = json!({
            "id": 42, "from": "BlueLake", "to": ["GreenStone"], "cc": [], "bcc": ["RedFox"],
            "subject": "Durable handoff", "created": "2026-09-17T01:02:03.123456Z",
            "project": "/test/reconcile", "project_slug": "reconcile-project", "thread_id": "thread-1",
            "reply_to": 7, "topic": "work", "importance": "high", "ack_required": true, "attachments": [],
        });
        (
            dir,
            config,
            archive,
            message,
            vec!["GreenStone".into(), "RedFox".into()],
        )
    }

    pub(super) fn entry<'a>(
        message: &'a serde_json::Value,
        recipients: &'a [String],
    ) -> MessageBundleBatchEntry<'a> {
        MessageBundleBatchEntry {
            message,
            body_md: "Keep Unicode: λ\n\n",
            sender: "BlueLake",
            recipients,
            extra_paths: &[],
        }
    }

    #[test]
    fn repair_materializes_and_commits_exact_copies_without_redelivery() {
        let (_dir, config, archive, message, recipients) = fixture();
        let first =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(first.files_created, 4);
        assert!(first.git_commit_needed);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical = read_surviving_message(&paths.canonical).unwrap().unwrap();
        assert_eq!(canonical.0, message);
        assert_eq!(canonical.1, "Keep Unicode: λ\n\n");
        assert_eq!(
            read_surviving_message(&paths.outbox).unwrap().unwrap(),
            canonical
        );
        for inbox in paths.inbox {
            let (redacted, body) = read_surviving_message(&inbox).unwrap().unwrap();
            assert_eq!(redacted["bcc"], json!([]));
            assert_eq!(redacted["reply_to"], 7);
            assert_eq!(body, canonical.1);
        }
        let repo = Repository::open(&archive.repo_root).unwrap();
        let before = repo.head().unwrap().target().unwrap();
        let second =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(second, ReconcileResult::default());
        assert_eq!(repo.head().unwrap().target().unwrap(), before);
    }

    #[test]
    fn repair_rejects_any_conflicting_copy_before_creating_missing_files() {
        let (_dir, config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        crate::ensure_parent_dir(&paths.outbox).unwrap();
        std::fs::write(&paths.outbox, b"preserve conflicting evidence").unwrap();
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err());
        assert!(!paths.canonical.exists());
        assert!(paths.inbox.iter().all(|path| !path.exists()));
        assert_eq!(
            std::fs::read(&paths.outbox).unwrap(),
            b"preserve conflicting evidence"
        );
    }

    #[test]
    fn repair_existing_uncommitted_files_verifies_git_instead_of_skipping() {
        let (_dir, config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let full =
            crate::render_message_bundle_content(&message, entry(&message, &recipients).body_md)
                .unwrap();
        crate::ensure_parent_dir(&paths.canonical).unwrap();
        std::fs::write(&paths.canonical, full.as_bytes()).unwrap();
        let repaired =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(repaired.files_created, 3);
        assert!(repaired.git_commit_needed);
        assert_eq!(std::fs::read(&paths.canonical).unwrap(), full.as_bytes());
    }

    #[test]
    fn repair_rejects_committed_conflicts_before_publishing_any_missing_copy() {
        for copy in ["canonical", "outbox", "inbox"] {
            let (_dir, config, archive, message, recipients) = fixture();
            let paths =
                crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
                    .unwrap()
                    .0;
            let target = match copy {
                "canonical" => &paths.canonical,
                "outbox" => &paths.outbox,
                _ => &paths.inbox[0],
            };
            let mut original = message.clone();
            original["reply_to"] = json!(9);
            if copy == "inbox" {
                original = crate::redact_message_bcc_for_inbox(&original);
            }
            let bytes = crate::render_message_bundle_content(
                &original,
                entry(&message, &recipients).body_md,
            )
            .unwrap();
            crate::ensure_parent_dir(target).unwrap();
            std::fs::write(target, &bytes).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, target).unwrap();
            crate::commit_paths_with_retry(
                &archive.repo_root,
                &config,
                "fixture: retain original reply metadata",
                &[relative.as_str()],
            )
            .unwrap();
            // Preserve the on-disk evidence outside the bundle rather than
            // deleting it. Every expected destination is now missing.
            let evidence = config.storage_root.join("original-message-evidence.md");
            std::fs::rename(target, &evidence).unwrap();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let before = repo.head().unwrap().target().unwrap();

            let error = reconcile_message_bundle(&archive, &config, entry(&message, &recipients))
                .unwrap_err();
            assert!(
                error.to_string().contains("committed archive artifact"),
                "{copy}: {error}"
            );
            assert!(!paths.canonical.exists(), "{copy}");
            assert!(!paths.outbox.exists(), "{copy}");
            assert!(paths.inbox.iter().all(|path| !path.exists()), "{copy}");
            assert_eq!(std::fs::read(&evidence).unwrap(), bytes.as_bytes());
            assert_eq!(repo.head().unwrap().target().unwrap(), before);
        }
    }

    #[test]
    fn repair_rejects_working_tree_consensus_that_disagrees_with_git() {
        let (_dir, config, archive, mut message, recipients) = fixture();
        reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let before = repo.head().unwrap().target().unwrap();
        // SQLite has no immediate reply-parent column. All working copies can
        // agree with a proposed payload while contradicting the durable one.
        message["reply_to"] = json!(9);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let full =
            crate::render_message_bundle_content(&message, entry(&message, &recipients).body_md)
                .unwrap();
        let inbox = crate::render_message_bundle_content(
            &crate::redact_message_bcc_for_inbox(&message),
            entry(&message, &recipients).body_md,
        )
        .unwrap();
        std::fs::write(&paths.canonical, &full).unwrap();
        std::fs::write(&paths.outbox, &full).unwrap();
        for path in &paths.inbox {
            std::fs::write(path, &inbox).unwrap();
        }

        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(error.to_string().contains("committed archive artifact"));
        assert_eq!(repo.head().unwrap().target().unwrap(), before);
        assert_eq!(std::fs::read(&paths.canonical).unwrap(), full.as_bytes());
        assert_eq!(std::fs::read(&paths.outbox).unwrap(), full.as_bytes());
        for path in &paths.inbox {
            assert_eq!(std::fs::read(path).unwrap(), inbox.as_bytes());
        }
    }

    #[test]
    fn repair_restores_missing_working_copies_from_matching_committed_identity() {
        let (_dir, config, archive, message, recipients) = fixture();
        reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let repo = Repository::open(&archive.repo_root).unwrap();
        let before = repo.head().unwrap().target().unwrap();
        let mut copies = vec![paths.canonical, paths.outbox];
        copies.extend(paths.inbox);
        let mut saved = Vec::new();
        for (index, path) in copies.iter().enumerate() {
            saved.push(std::fs::read(path).unwrap());
            std::fs::rename(
                path,
                config.storage_root.join(format!("evidence-{index}.md")),
            )
            .unwrap();
        }

        let result =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(result.files_created, copies.len());
        assert!(!result.git_commit_needed);
        assert_eq!(repo.head().unwrap().target().unwrap(), before);
        for (path, expected) in copies.iter().zip(saved) {
            assert_eq!(std::fs::read(path).unwrap(), expected);
        }
    }

    #[test]
    fn repair_large_project_keeps_each_identity_source_within_its_own_budget() {
        // GH#390: each of HEAD, the index and the working tree fits the
        // 100,000-entry limit, but charging all three against one counter
        // refuses every missing-message repair in this ordinary project.
        const OTHER_MESSAGES: usize = 36_000;
        let (_dir, config, archive, message, recipients) = fixture();
        reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let mut index = repo.index().unwrap();
        index.read_tree(&parent.tree().unwrap()).unwrap();
        let shard = archive.root.join("messages/2025/01");
        std::fs::create_dir_all(&shard).unwrap();
        let mut retained = message.clone();
        retained["created"] = json!("2025-01-02T03:04:05Z");
        retained["subject"] = json!("retained");
        for ordinal in 0..OTHER_MESSAGES {
            let id = i64::try_from(ordinal).unwrap() + 1000;
            retained["id"] = json!(id);
            let source = shard.join(format!("2025-01-02T03-04-05Z__retained__{id}.md"));
            let bytes = crate::render_message_bundle_content(&retained, "retained body").unwrap();
            std::fs::write(&source, bytes).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
            index.add_path(Path::new(&relative)).unwrap();
        }
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("recovery", "recovery@example.invalid").unwrap();
        let before = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "fixture: large canonical namespace",
                &tree,
                &[&parent],
            )
            .unwrap();
        let index_before = std::fs::read(repo.path().join("index")).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let mut copies = vec![paths.canonical, paths.outbox];
        copies.extend(paths.inbox);
        let mut saved = Vec::new();
        for (ordinal, path) in copies.iter().enumerate() {
            saved.push(std::fs::read(path).unwrap());
            std::fs::rename(
                path,
                config
                    .storage_root
                    .join(format!("large-project-evidence-{ordinal}.md")),
            )
            .unwrap();
        }

        let result =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(result.files_created, copies.len());
        assert!(!result.git_commit_needed);
        assert_eq!(repo.head().unwrap().target().unwrap(), before);
        assert_eq!(
            std::fs::read(repo.path().join("index")).unwrap(),
            index_before
        );
        for (path, expected) in copies.iter().zip(saved) {
            assert_eq!(std::fs::read(path).unwrap(), expected);
        }
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), OTHER_MESSAGES);
    }

    #[test]
    fn canonical_scan_reads_headers_without_loading_large_bodies() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let source = archive.root.join("messages/2025/01/large__99.md");
        crate::ensure_parent_dir(&source).unwrap();
        let mut file = std::fs::File::create(&source).unwrap();
        file.write_all(b"---json\n{\"id\": 99}\n---\n\n").unwrap();
        // A sparse body larger than either budget must not be loaded just to
        // prove that this unrelated canonical file belongs to another ID.
        file.set_len(1024 * 1024 * 1024).unwrap();
        let mut budget = CanonicalScanBudget {
            entries_left: 10,
            bytes_left: 2048,
            ..Default::default()
        };
        reject_recovery_canonical_id_collision(&archive, 42, &paths.canonical, &mut budget)
            .unwrap();
        assert_eq!(budget.entries_left, 7);
        assert!(budget.bytes_left >= 1024);
        assert_eq!(file.metadata().unwrap().len(), 1024 * 1024 * 1024);
    }

    #[test]
    fn canonical_scan_budgets_refuse_incomplete_identity_proofs() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let source = archive.root.join("messages/2025/01/source.md");
        crate::ensure_parent_dir(&source).unwrap();
        let bytes = b"---json\n{\"id\": 99}\n---\n\nkeep evidence";
        std::fs::write(&source, bytes).unwrap();
        for mut budget in [
            CanonicalScanBudget {
                entries_left: 2,
                bytes_left: 2048,
                ..Default::default()
            },
            CanonicalScanBudget {
                entries_left: 10,
                bytes_left: 16,
                ..Default::default()
            },
        ] {
            let error =
                reject_recovery_canonical_id_collision(&archive, 42, &paths.canonical, &mut budget)
                    .unwrap_err();
            assert!(error.to_string().contains("budget"), "{error}");
            assert_eq!(std::fs::read(&source).unwrap(), bytes);
            assert!(!paths.canonical.exists());
        }
    }

    #[test]
    fn repair_refuses_malformed_canonical_evidence_before_creating_copies() {
        let malformed: &[&[u8]] = &[
            b"not canonical frontmatter",
            b"---json\n{broken json}\n---\n\n",
            b"---json\n{\"id\": 0}\n---\n\n",
            b"---json\n{\"subject\": \"identity missing\"}\n---\n\n",
            b"---json\n{\"id\": 99}\n",
        ];
        for bytes in malformed {
            let (_dir, config, archive, message, recipients) = fixture();
            let paths =
                crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
                    .unwrap()
                    .0;
            let source = archive.root.join("messages/2025/01/uncertain.md");
            crate::ensure_parent_dir(&source).unwrap();
            std::fs::write(&source, bytes).unwrap();

            assert!(
                reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err()
            );
            assert!(!paths.canonical.exists());
            assert!(!paths.outbox.exists());
            assert!(paths.inbox.iter().all(|path| !path.exists()));
            assert_eq!(std::fs::read(&source).unwrap(), *bytes);
        }
    }

    #[test]
    fn repair_rejects_duplicate_identity_in_another_date_shard() {
        let (_dir, config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let mut prior = message.clone();
        prior["created"] = json!("2025-01-02T03:04:05Z");
        let previous = crate::message_paths_for_bundle(&archive, &prior, "BlueLake", &recipients)
            .unwrap()
            .0;
        let bytes = crate::render_message_bundle_content(&prior, "prior generation").unwrap();
        crate::ensure_parent_dir(&previous.canonical).unwrap();
        std::fs::write(&previous.canonical, &bytes).unwrap();

        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(error.to_string().contains("canonical message id 42"));
        assert!(!paths.canonical.exists());
        assert!(!paths.outbox.exists());
        assert!(paths.inbox.iter().all(|path| !path.exists()));
        assert_eq!(
            std::fs::read(&previous.canonical).unwrap(),
            bytes.as_bytes()
        );
    }

    #[cfg(unix)]
    #[test]
    fn repair_refuses_symlinked_canonical_evidence_in_other_shards() {
        for source_is_directory in [false, true] {
            let (_dir, config, archive, message, recipients) = fixture();
            let paths =
                crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
                    .unwrap()
                    .0;
            let source = if source_is_directory {
                archive.root.join("messages/2025")
            } else {
                archive.root.join("messages/2025/01/uncertain.md")
            };
            crate::ensure_parent_dir(&source).unwrap();
            let outside = config.storage_root.join("outside-missing");
            std::os::unix::fs::symlink(&outside, &source).unwrap();

            assert!(
                reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err()
            );
            assert!(!paths.canonical.exists());
            assert!(!paths.outbox.exists());
            assert!(paths.inbox.iter().all(|path| !path.exists()));
            assert_eq!(std::fs::read_link(&source).unwrap(), outside);
            assert!(!outside.exists());
        }
    }

    #[test]
    fn publication_collision_preserves_both_generations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("occupied.md");
        std::fs::write(&path, b"sentinel").unwrap();
        let error = publish_missing_file(&path, b"candidate").unwrap_err();
        let crate::StorageError::Io(error) = error else {
            panic!("publication collision must retain its I/O cause");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        let cause = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("native publication failure remains available through context");
        assert_eq!(cause.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(cause.raw_os_error().is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"sentinel");
        let candidates: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".message-reconcile-")
            })
            .collect();
        assert_eq!(candidates.len(), 1);
        assert_eq!(std::fs::read(&candidates[0]).unwrap(), b"candidate");
    }

    #[cfg(unix)]
    #[test]
    fn repair_refuses_dangling_symlink_without_touching_destination() {
        let (_dir, config, archive, message, recipients) = fixture();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        crate::ensure_parent_dir(&paths.canonical).unwrap();
        let outside = config.storage_root.join("outside-missing");
        std::os::unix::fs::symlink(&outside, &paths.canonical).unwrap();
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err());
        assert!(!outside.exists());
        assert_eq!(std::fs::read_link(&paths.canonical).unwrap(), outside);
    }

    #[test]
    fn repair_requires_original_identity_and_timestamp() {
        let (_dir, config, archive, message, recipients) = fixture();
        for (key, bad) in [
            ("id", json!(0)),
            ("created", json!("bad")),
            ("from", json!("RedFox")),
            ("project_slug", json!("other")),
            ("bcc", json!(null)),
        ] {
            let mut invalid = message.clone();
            invalid[key] = bad;
            assert!(
                reconcile_message_bundle(&archive, &config, entry(&invalid, &recipients)).is_err(),
                "{key}"
            );
        }
        assert!(
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients[..1])).is_err()
        );
    }

    #[test]
    fn head_verification_rejects_a_tree_that_names_a_missing_blob() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let bytes = b"authoritative but not stored yet";
        let oid = Oid::hash_object(ObjectType::Blob, bytes).unwrap();
        // A raw tree object can refer to an absent blob; creating it does not
        // require deleting or corrupting any previously valid evidence.
        let mut tree_bytes = b"100644 message.md\0".to_vec();
        tree_bytes.extend_from_slice(oid.as_bytes());
        let tree_id = repo
            .odb()
            .unwrap()
            .write(ObjectType::Tree, &tree_bytes)
            .unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("reconcile-test", "reconcile@local").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "incomplete object graph",
            &tree,
            &[],
        )
        .unwrap();
        let paths = vec!["message.md".to_string()];
        reject_committed_message_conflicts(&repo, &paths, &[oid], None).unwrap();
        assert!(!head_contains(&repo, &paths, &[oid], None).unwrap());
        assert_eq!(repo.blob(bytes).unwrap(), oid);
        assert!(head_contains(&repo, &paths, &[oid], None).unwrap());
    }

    #[test]
    fn shared_only_repair_commits_two_copies_without_fanout() {
        if cancellable_tests::isolated() {
            return;
        }
        for kind in ["to", "cc"] {
            let (_dir, config, archive, mut message, _) = fixture();
            message["to"] = json!([]);
            message["cc"] = json!([]);
            message["bcc"] = json!([]);
            message[kind] = json!(["project:reconcile-project"]);
            let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &[])
                .unwrap()
                .0;
            let cx = Cx::for_testing();
            let result = reconcile_message_bundle_cancellable(
                &cx,
                &archive,
                &config,
                entry(&message, &[]),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(result.files_created, 2);
            assert!(result.git_commit_needed);
            assert!(paths.inbox.is_empty());
            let repo = Repository::open(&archive.repo_root).unwrap();
            let head = repo.head().unwrap().peel_to_tree().unwrap();
            let bytes =
                crate::render_message_bundle_content(&message, entry(&message, &[]).body_md)
                    .unwrap();
            for path in [&paths.canonical, &paths.outbox] {
                assert_eq!(std::fs::read(path).unwrap(), bytes.as_bytes());
                let relative = crate::rel_path_cached(&archive.canonical_repo_root, path).unwrap();
                let object = head.get_path(Path::new(&relative)).unwrap();
                assert_eq!(
                    repo.find_blob(object.id()).unwrap().content(),
                    bytes.as_bytes()
                );
            }
            assert!(
                !archive
                    .root
                    .join("agents/project:reconcile-project")
                    .exists()
            );
            assert!(!archive.root.join("agents/GreenStone/inbox").exists());
            let before = repo.head().unwrap().target().unwrap();
            assert_eq!(
                reconcile_message_bundle(&archive, &config, entry(&message, &[])).unwrap(),
                ReconcileResult::default()
            );
            assert_eq!(repo.head().unwrap().target().unwrap(), before);
        }
    }

    #[test]
    fn mixed_shared_repair_keeps_direct_copies_and_bcc_redaction() {
        let (_dir, config, archive, mut message, recipients) = fixture();
        message["cc"] = json!(["project:reconcile-project"]);
        let result =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(result.files_created, 4);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        assert_eq!(paths.inbox.len(), 2);
        assert_eq!(
            read_surviving_message(&paths.canonical).unwrap().unwrap().0,
            message
        );
        for path in &paths.inbox {
            let (observed, body) = read_surviving_message(path).unwrap().unwrap();
            assert_eq!(observed, crate::redact_message_bcc_for_inbox(&message));
            assert_eq!(observed["cc"], json!(["project:reconcile-project"]));
            assert_eq!(observed["bcc"], json!([]));
            assert_eq!(body, entry(&message, &recipients).body_md);
        }
        assert!(
            !archive
                .root
                .join("agents/project:reconcile-project")
                .exists()
        );
    }

    #[test]
    fn shared_routing_refuses_foreign_duplicate_private_and_phantom_inboxes() {
        let (_dir, config, archive, mut message, _) = fixture();
        message["to"] = json!([]);
        message["cc"] = json!([]);
        message["bcc"] = json!([]);
        let repo = Repository::open(&archive.repo_root).unwrap();
        let before = repo.head().ok().and_then(|head| head.target());
        for address in [
            "project:other",
            "project:",
            "project:../outside",
            " project:reconcile-project ",
        ] {
            message["to"] = json!([address]);
            assert!(reconcile_message_bundle(&archive, &config, entry(&message, &[])).is_err());
        }
        message["to"] = json!([]);
        message["bcc"] = json!(["project:reconcile-project"]);
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &[])).is_err());
        message["bcc"] = json!([]);
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &[])).is_err());
        message["to"] = json!(["project:reconcile-project"]);
        message["cc"] = message["to"].clone();
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &[])).is_err());
        message["cc"] = json!([]);
        for phantom in ["project:reconcile-project", "GreenStone"] {
            assert!(
                reconcile_message_bundle(
                    &archive,
                    &config,
                    entry(&message, &[phantom.to_string()])
                )
                .is_err()
            );
        }
        assert_eq!(repo.head().ok().and_then(|head| head.target()), before);
        assert!(!archive.root.join("agents/BlueLake/outbox").exists());
        assert!(!archive.root.join("agents/GreenStone/inbox").exists());
    }

    #[test]
    fn shared_address_consumes_the_same_routing_budget_as_direct_recipients() {
        let (_dir, _config, archive, mut message, _) = fixture();
        let supplied = vec!["GreenStone".to_string()];
        message["to"] = json!(vec!["GreenStone"; MAX_RECIPIENTS - 1]);
        message["cc"] = json!(["project:reconcile-project"]);
        message["bcc"] = json!([]);
        assert_eq!(
            reconciliation_inboxes(&archive, &message, &supplied).unwrap(),
            supplied
        );
        message["to"]
            .as_array_mut()
            .unwrap()
            .push(json!("GreenStone"));
        assert!(reconciliation_inboxes(&archive, &message, &supplied).is_err());
        message["to"] = json!(vec!["project:reconcile-project"; MAX_RECIPIENTS + 1]);
        message["cc"] = json!([]);
        assert!(reconciliation_inboxes(&archive, &message, &[]).is_err());
    }

    #[test]
    fn shared_repair_preserves_conflicting_evidence_and_honors_cancellation() {
        let (_dir, config, archive, mut message, _) = fixture();
        message["to"] = json!(["project:reconcile-project"]);
        message["cc"] = json!([]);
        message["bcc"] = json!([]);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &[])
            .unwrap()
            .0;
        assert!(
            reconcile_message_bundle_cancellable(
                &Cx::for_testing(),
                &archive,
                &config,
                entry(&message, &[]),
                &AtomicBool::new(true)
            )
            .is_err()
        );
        assert!(!paths.canonical.exists());
        assert!(!paths.outbox.exists());
        crate::ensure_parent_dir(&paths.canonical).unwrap();
        std::fs::write(&paths.canonical, b"keep conflicting source").unwrap();
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &[])).is_err());
        assert_eq!(
            std::fs::read(&paths.canonical).unwrap(),
            b"keep conflicting source"
        );
        assert!(!paths.outbox.exists());
    }

    #[test]
    fn shared_repair_restores_committed_disk_loss_without_another_commit() {
        let (_dir, config, archive, mut message, _) = fixture();
        message["to"] = json!(["project:reconcile-project"]);
        message["cc"] = json!([]);
        message["bcc"] = json!([]);
        reconcile_message_bundle(&archive, &config, entry(&message, &[])).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &[])
            .unwrap()
            .0;
        let repo = Repository::open(&archive.repo_root).unwrap();
        let head = repo.head().unwrap().target().unwrap();
        let bytes = std::fs::read(&paths.canonical).unwrap();
        std::fs::rename(
            &paths.canonical,
            config.storage_root.join("shared-canonical-evidence.md"),
        )
        .unwrap();
        std::fs::rename(
            &paths.outbox,
            config.storage_root.join("shared-outbox-evidence.md"),
        )
        .unwrap();
        let result = reconcile_message_bundle(&archive, &config, entry(&message, &[])).unwrap();
        assert_eq!(result.files_created, 2);
        assert!(!result.git_commit_needed);
        assert_eq!(repo.head().unwrap().target().unwrap(), head);
        assert_eq!(std::fs::read(&paths.canonical).unwrap(), bytes);
        assert_eq!(std::fs::read(&paths.outbox).unwrap(), bytes);
        assert!(paths.inbox.is_empty());
    }

    #[test]
    fn live_shared_source_reconciles_without_touching_delivery_or_receipt_state() {
        if cancellable_tests::isolated() {
            return;
        }
        mcp_agent_mail_core::config::with_isolated_default_storage_root_for_test(|_| {
            let temp = tempfile::tempdir().unwrap();
            let config = Config {
                database_url: mcp_agent_mail_core::disk::sqlite_url_from_path(
                    &temp.path().join("mail.sqlite3"),
                ),
                storage_root: temp.path().join("archive"),
                ..Config::default()
            };
            std::fs::create_dir_all(&config.storage_root).unwrap();
            let pool = mcp_agent_mail_db::create_pool(&mcp_agent_mail_db::DbPoolConfig {
                database_url: config.database_url.clone(),
                storage_root: Some(config.storage_root.clone()),
                min_connections: 1,
                max_connections: 1,
                ..Default::default()
            })
            .unwrap();
            let cx = Cx::for_testing();
            let conn = fastmcp_core::block_on(pool.acquire(&cx))
                .into_result()
                .unwrap();
            for sql in [
                "INSERT INTO projects(id, slug, human_key, created_at) VALUES(101, 'reconcile-project', '/test/reconcile', 1)",
                "INSERT INTO agents(id, project_id, name, program, model, inception_ts, last_active_ts) VALUES(101, 101, 'BlueLake', 'test', 'test', 1, 1), (102, 101, 'GreenStone', 'test', 'test', 1, 1), (103, 101, 'RedFox', 'test', 'test', 1, 1)",
                "INSERT INTO messages(id, project_id, sender_id, subject, body_md, importance, ack_required, created_ts, recipients_json, attachments, archive_metadata_json) VALUES(901, 101, 101, 'shared recovery', 'body', 'normal', 1, 1000000, '{\"to\":[\"project:reconcile-project\"],\"cc\":[],\"bcc\":[]}', '[]', '{}')",
                "INSERT INTO project_mailbox_deliveries(message_id, project_id, kind, delivered_ts) VALUES(901, 101, 'to', 1000000)",
                "INSERT INTO project_mailbox_receipts(message_id, agent_id, read_ts, ack_ts) VALUES(901, 102, 15, 17)",
            ] {
                conn.execute_raw(sql).unwrap();
            }
            drop(conn);
            let mut cursor = database::ReconcileCursor::default();
            let report = database::reconcile_message_batch(
                &cx,
                &pool,
                &config,
                &mut cursor,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(
                (report.repaired, report.files_created, report.deferred),
                (1, 2, 0)
            );
            let archive = crate::open_archive(&config, "reconcile-project")
                .unwrap()
                .unwrap();
            let message = json!({
                "id": 901, "from": "BlueLake", "to": ["project:reconcile-project"],
                "cc": [], "bcc": [], "subject": "shared recovery", "thread_id": null,
                "topic": null, "created": mcp_agent_mail_db::micros_to_iso(1_000_000),
                "project": "/test/reconcile", "project_slug": "reconcile-project",
                "sender_project": "/test/reconcile", "sender_project_slug": "reconcile-project",
                "importance": "normal", "ack_required": true, "attachments": [],
            });
            let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &[])
                .unwrap()
                .0;
            for path in [&paths.canonical, &paths.outbox] {
                assert_eq!(
                    read_surviving_message(path).unwrap().unwrap(),
                    (message.clone(), "body".to_string())
                );
            }
            let conn = fastmcp_core::block_on(pool.acquire(&cx))
                .into_result()
                .unwrap();
            for (table, expected) in [
                ("messages", 1),
                ("message_recipients", 0),
                ("project_mailbox_deliveries", 1),
                ("project_mailbox_receipts", 1),
            ] {
                assert_eq!(
                    conn.query_sync(&format!("SELECT COUNT(*) AS n FROM {table}"), &[])
                        .unwrap()[0]
                        .get_named::<i64>("n")
                        .unwrap(),
                    expected
                );
            }
            let rows = conn
                .query_sync(
                    "SELECT agent_id, read_ts, ack_ts FROM project_mailbox_receipts",
                    &[],
                )
                .unwrap();
            assert_eq!(rows[0].get_named::<i64>("agent_id").unwrap(), 102);
            assert_eq!(rows[0].get_named::<i64>("read_ts").unwrap(), 15);
            assert_eq!(rows[0].get_named::<i64>("ack_ts").unwrap(), 17);
            assert!(!archive.root.join("agents/GreenStone/inbox").exists());
            assert!(!archive.root.join("agents/RedFox/inbox").exists());
            assert!(paths.inbox.is_empty());
        });
    }
}
