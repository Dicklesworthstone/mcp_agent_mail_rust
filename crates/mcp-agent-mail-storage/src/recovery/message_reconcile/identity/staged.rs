//! Include uncommitted canonical identities in the publication proof.
//!
//! HEAD and the working tree can both lack a message that survives in Git's
//! index after a failed commit. Inspect a private index snapshot, never refresh
//! or write the real index. Unchanged HEAD entries need no second blob read;
//! changed/staged entries must not hide a different path or payload for this ID.

mod decoded;

use std::path::Path;

use git2::{ErrorCode, ObjectType, Oid, Repository, Tree};

use decoded::ObservedIndex;

use super::{CanonicalScanBudget, invalid};
use crate::ProjectArchive;

const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

/// Versions 2/3 pad each SHA-1 entry to at least 64 bytes. Version 4
/// needs the 62-byte fixed fields, a prefix varint and a terminating NUL.
/// SHA-256 entries are longer. Bound native decoding by the bytes actually
/// admitted, independently of this project's canonical enumeration budget.
/// Even a tiny forged header cannot request an arbitrarily large index.
fn decoded_entry_limit(bytes: usize) -> usize {
    bytes.saturating_sub(12) / 64
}

fn reject_ancestor_entries(
    index: &ObservedIndex,
    canonical: &str,
    budget: &CanonicalScanBudget<'_>,
) -> crate::Result<()> {
    // A prefix seek cannot see an entry replacing one of the directories
    // above it. Inspect every ancestor explicitly, including merge stages
    // and sparse-directory spellings, before accepting an empty namespace.
    for (end, _) in canonical.match_indices('/') {
        budget.checkpoint("staged canonical ancestor")?;
        for name in [&canonical[..end], &canonical[..=end]] {
            let Some(position) = index.find_prefix(name)? else {
                continue;
            };
            let entry = index
                .get(position)
                .ok_or_else(|| invalid("staged canonical ancestor lost its index entry"))?;
            // Prefix lookup lands on some stage of an exact name before
            // any descendants. Compare raw bytes so sparse trailing slashes
            // are not normalized away by platform Path conversion.
            if &entry.path[..] == name.as_bytes() {
                return Err(invalid(
                    "staged entry obstructs the canonical namespace; repair refused",
                ));
            }
        }
    }
    Ok(())
}

/// Keep only the current immutable date shard. Reopening a large month tree
/// for every indexed entry repeatedly decodes all of its siblings. The index
/// remains freshly observed and every entry still receives its normal checks.
fn committed_entry<'repo>(
    repo: &'repo Repository,
    head: &Tree<'_>,
    path: &str,
    shard: &mut Option<(Oid, String, Tree<'repo>)>,
) -> Result<git2::TreeEntry<'static>, git2::Error> {
    // Retain the original platform/path validation for unusual spellings.
    // Canonical date components have already been checked by the caller.
    let Some((parent, name)) = path.rsplit_once('/') else {
        return head.get_path(Path::new(path));
    };
    if path.contains(['\\', '\0']) {
        return head.get_path(Path::new(path));
    }
    if !shard
        .as_ref()
        .is_some_and(|(tree_id, known_parent, _)| *tree_id == head.id() && known_parent == parent)
    {
        // Release the previous shard before opening another one. Keep at
        // most one native tree even when the scan spans many dates.
        *shard = None;
        // This is an optional lookup acceleration, not another authority.
        // Missing, malformed or unavailable parents use the original full
        // lookup and retain its exact error/refusal behavior below.
        *shard = head
            .get_path(Path::new(parent))
            .ok()
            .filter(|entry| entry.kind() == Some(ObjectType::Tree) && entry.filemode() == 0o040000)
            .and_then(|entry| repo.find_tree(entry.id()).ok())
            .map(|tree| (head.id(), parent.to_owned(), tree));
    }
    if let Some((_, _, tree)) = shard.as_ref()
        && let Some(entry) = tree.get_name(name)
    {
        return Ok(entry.to_owned());
    }
    head.get_path(Path::new(path))
}

/// Whether an index holding exactly the files of `synced` stages nothing
/// against this message: the canonical file and the required ones are absent or
/// as expected, and every canonical file of the project is the one in HEAD.
/// `false` and errors prove nothing; the index has to be read then.
fn synced_index_stages_nothing(
    repo: &Repository,
    archive: &ProjectArchive,
    synced: &Tree<'_>,
    head: Option<&Tree<'_>>,
    canonical_entry: (&str, Oid),
    required_entries: &[(String, Oid)],
    budget: &CanonicalScanBudget<'_>,
) -> crate::Result<bool> {
    let required = required_entries
        .iter()
        .map(|(path, expected)| (path.as_str(), *expected));
    for (path, expected) in required.chain([canonical_entry]) {
        if let Some(entry) = super::committed_path_entry(repo, Some(synced), path, budget)?
            && (entry.id() != expected
                || entry.kind() != ObjectType::Blob
                || !matches!(entry.filemode(), 0o100644 | 0o100755))
        {
            return Ok(false);
        }
    }
    let root = crate::archive_project_root_checked(archive)?.join("messages");
    let relative = crate::rel_path_cached(&archive.canonical_repo_root, &root)?;
    let Some(staged) = super::namespace_tree(repo, Some(synced), &relative, budget)? else {
        return Ok(true);
    };
    let Some(committed) = super::namespace_tree(repo, head, &relative, budget)? else {
        return Ok(false);
    };
    let compare = || holds_every_file(repo, committed, staged, budget);
    budget
        .directories
        .map_or_else(compare, |kept| kept.compared((committed, staged), compare))
}

/// Whether everything in `staged` is in `committed`, unchanged. HEAD is usually
/// some commits ahead of the index. Only directories changed since the sync
/// differ, and they normally gained files without losing any.
fn holds_every_file(
    repo: &Repository,
    committed: Oid,
    staged: Oid,
    budget: &CanonicalScanBudget<'_>,
) -> crate::Result<bool> {
    let mut changed = vec![(staged, committed)];
    while let Some((staged, committed)) = changed.pop() {
        if staged == committed {
            continue;
        }
        let (staged, committed) = (repo.find_tree(staged)?, repo.find_tree(committed)?);
        for entry in &staged {
            budget.checkpoint("staged canonical entry")?;
            let Some(kept) = committed.get_name_bytes(entry.name_bytes()) else {
                return Ok(false);
            };
            if kept.filemode() != entry.filemode() {
                return Ok(false);
            }
            if kept.id() != entry.id() {
                if entry.kind() != Some(ObjectType::Tree) {
                    return Ok(false);
                }
                changed.push((entry.id(), kept.id()));
            }
        }
    }
    Ok(true)
}

pub(super) fn preflight_bundle(
    repo: &Repository,
    archive: &ProjectArchive,
    message_id: i64,
    canonical_entry: (&str, Oid),
    required_entries: &[(String, Oid)],
    head: Option<&Tree<'_>>,
    budget: &mut CanonicalScanBudget<'_>,
) -> crate::Result<()> {
    let (canonical, expected) = canonical_entry;
    budget.checkpoint("staged index open")?;
    let path = repo.path().join("index");
    if crate::path_existing_prefix_has_symlink(&path)? {
        return Err(invalid("staged canonical index has a symlinked authority"));
    }
    if let Some(synced) = crate::synced_archive_index_tree(repo)
        && synced_index_stages_nothing(
            repo,
            archive,
            &synced,
            head,
            canonical_entry,
            required_entries,
            budget,
        )
        .unwrap_or(false)
    {
        return budget.checkpoint("staged canonical result");
    }
    let bytes = match mcp_agent_mail_core::disk::read_regular_file_no_follow_bounded(
        &path,
        MAX_INDEX_BYTES.min(budget.bytes_left),
    ) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(crate::recovery::contextual_io_error(
                format!("staged canonical index read or byte budget failed: {error}"),
                error,
            )
            .into());
        }
    };
    budget.bytes_left = budget
        .bytes_left
        .checked_sub(bytes.len() as u64)
        .ok_or_else(|| invalid("staged canonical index byte budget exceeded"))?;
    let header = bytes
        .get(..12)
        .ok_or_else(|| invalid("staged canonical index has an incomplete header"))?;
    if &header[..4] != b"DIRC" {
        return Err(invalid("staged canonical index has an invalid signature"));
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if !matches!(version, 2..=4) {
        return Err(invalid("staged canonical index has an unsupported version"));
    }
    let count = usize::try_from(u32::from_be_bytes([
        header[8], header[9], header[10], header[11],
    ]))
    .map_err(|_| invalid("staged canonical index entry count overflow"))?;
    if count > decoded_entry_limit(bytes.len()) {
        return Err(invalid(
            "staged canonical index decode entry budget exceeded",
        ));
    }
    // Reuse only the interpretation of byte-identical, freshly read input.
    // Every budget, ancestor, HEAD, object and message check below still runs.
    let index = decoded::open(repo, bytes, count, budget)?;
    check_required_entries(&index, required_entries, budget)?;
    let root = crate::archive_project_root_checked(archive)?.join("messages");
    let relative = crate::rel_path_cached(&archive.canonical_repo_root, &root)?;
    let prefix = format!("{relative}/");
    if !canonical.starts_with(&prefix) {
        return Err(invalid(
            "staged canonical target is outside its project namespace",
        ));
    }
    reject_ancestor_entries(&index, canonical, budget)?;
    // This bare private index has no repository's ignore-case configuration.
    // Git's sorted path range allows one seek instead of enumerating every
    // inbox, attachment and foreign project. Charge every visited namespace
    // entry, even non-message paths; raw index bytes were charged in full.
    let Some(start) = index.find_prefix(prefix.as_str())? else {
        return budget.checkpoint("staged canonical result");
    };
    let mut committed_shard = None;
    for position in start..index.len() {
        budget.checkpoint("staged canonical entry")?;
        let entry = index
            .get(position)
            .ok_or_else(|| invalid("staged canonical index lost a decoded entry"))?;
        let Some(suffix) = entry.path.strip_prefix(prefix.as_bytes()) else {
            break;
        };
        budget.visit()?;
        if entry.mode == 0o040000 {
            return Err(invalid(
                "staged canonical namespace contains an unexpanded sparse directory",
            ));
        }
        if !canonical_artifact(suffix)? {
            continue;
        }
        let path = std::str::from_utf8(&entry.path)
            .map_err(|_| invalid("staged canonical source path is not UTF-8"))?;
        if entry.flags & 0x3000 != 0 {
            return Err(invalid(
                "staged canonical source has unresolved merge stages; preserved",
            ));
        }
        if !matches!(entry.mode, 0o100644 | 0o100755) {
            return Err(invalid(
                "staged canonical source is not a regular-file entry; preserved",
            ));
        }
        if path == canonical {
            if entry.id != expected {
                return Err(invalid(
                    "staged canonical payload conflicts with authoritative message; preserved",
                ));
            }
            // The caller owns these exact bytes and may recreate their blob.
            continue;
        }
        if let Some(head) = head {
            match committed_entry(repo, head, path, &mut committed_shard) {
                Ok(committed)
                    if committed.kind() == Some(ObjectType::Blob)
                        && matches!(committed.filemode(), 0o100644 | 0o100755)
                        && committed.id() == entry.id =>
                {
                    continue;
                }
                Ok(_) => {}
                Err(error) if error.code() == ErrorCode::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        budget.checkpoint("staged canonical blob")?;
        // Share the caller's actual object-byte budget and object-ID validation
        // with the committed scan; filenames alone never establish identity.
        if super::read_id(repo, entry.id, budget)? == message_id {
            return Err(invalid(format!(
                "canonical message id {message_id} already staged at {path}; repair refused",
            )));
        }
    }
    budget.checkpoint("staged canonical result")?;
    Ok(())
}

/// Index-independent commits may legitimately leave a path absent from the
/// index. A staged replacement, merge or directory obstruction is positive
/// conflicting evidence even when HEAD and the worktree still match.
fn check_required_entries(
    index: &ObservedIndex,
    required: &[(String, Oid)],
    budget: &mut CanonicalScanBudget<'_>,
) -> crate::Result<()> {
    for (path, expected) in required {
        budget.checkpoint("staged retention path")?;
        reject_ancestor_entries(index, path, budget)?;
        if index.find_prefix(&format!("{path}/"))?.is_some() {
            return Err(invalid(format!(
                "staged directory obstructs archive file {path}"
            )));
        }
        if let Some(start) = index.find_prefix(path)? {
            for position in start..index.len() {
                let entry = index
                    .get(position)
                    .ok_or_else(|| invalid("staged retention path lost its index entry"))?;
                if entry.path.as_ref() != path.as_bytes() {
                    break;
                }
                budget.visit()?;
                if entry.flags & 0x3000 != 0
                    || !matches!(entry.mode, 0o100644 | 0o100755)
                    || entry.id != *expected
                {
                    return Err(invalid(format!(
                        "conflicting staged archive file {path}; preserved"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn canonical_artifact(suffix: &[u8]) -> crate::Result<bool> {
    let mut parts = suffix.split(|byte| *byte == b'/');
    let Some(year) = parts.next() else {
        return Ok(false);
    };
    if year.len() != 4 || !year.iter().all(u8::is_ascii_digit) {
        return Ok(false);
    }
    let Some(month) = parts.next() else {
        return Err(invalid("staged canonical year shard is not a directory"));
    };
    if month.len() != 2 || !month.iter().all(u8::is_ascii_digit) {
        return Ok(false);
    }
    let Some(name) = parts.next() else {
        return Err(invalid("staged canonical month shard is not a directory"));
    };
    Ok(parts.next().is_none() && name.ends_with(b".md"))
}

#[cfg(test)]
mod tests {
    use super::super::super::tests::{entry, fixture};
    use super::super::super::{ReconcileResult, reconcile_message_bundle};
    use super::*;
    use serde_json::json;

    fn preflight(
        repo: &Repository,
        archive: &ProjectArchive,
        message_id: i64,
        canonical: &str,
        expected: Oid,
        head: Option<&Tree<'_>>,
        budget: &mut CanonicalScanBudget<'_>,
    ) -> crate::Result<()> {
        preflight_bundle(
            repo,
            archive,
            message_id,
            (canonical, expected),
            &[],
            head,
            budget,
        )
    }

    fn stage(repo: &Repository, archive: &ProjectArchive, path: &Path, bytes: &[u8]) -> Oid {
        crate::ensure_parent_dir(path).unwrap();
        std::fs::write(path, bytes).unwrap();
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, path).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(&relative)).unwrap();
        index.write().unwrap();
        index.get_path(Path::new(&relative), 0).unwrap().id
    }

    #[test]
    fn an_index_the_sync_wrote_is_read_only_for_what_head_lacks() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let commit = |id: i64| {
            let path = archive.root.join(format!("messages/2025/01/{id}.md"));
            crate::ensure_parent_dir(&path).unwrap();
            std::fs::write(&path, format!("---json\n{{\"id\":{id}}}\n---\n\nretained")).unwrap();
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &path).unwrap();
            crate::commit_paths_with_retry(&archive.repo_root, &config, "fixture", &[&relative])
                .unwrap();
            let head = repo.head().unwrap();
            let tree = head.peel_to_tree().unwrap();
            let blob = tree.get_path(Path::new(&relative)).unwrap().id();
            (head.target().unwrap(), relative, blob)
        };
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let directories = crate::recovery::CommittedDirectories::default();
        let check = |id: i64, required: &[(String, Oid)]| {
            let head = repo.head().unwrap().peel_to_tree().unwrap();
            let [fresh, kept] = [None, Some(&directories)].map(|directories| {
                preflight_bundle(
                    &repo,
                    &archive,
                    id,
                    (&canonical, expected),
                    required,
                    Some(&head),
                    &mut CanonicalScanBudget {
                        directories,
                        ..Default::default()
                    },
                )
            });
            // The directories kept through this whole test change no answer.
            assert_eq!(
                fresh.as_ref().map_err(ToString::to_string),
                kept.as_ref().map_err(ToString::to_string)
            );
            fresh
        };

        let (before, first, first_blob) = commit(98);
        commit(99);
        let index_path = repo.path().join("index");
        crate::sync_archive_index_to_head(repo.path()).unwrap();
        let index = std::fs::read(&index_path).unwrap();
        crate::spoil_synced_index(&repo);
        check(42, &[(first.clone(), first_blob)]).unwrap();
        // Commits since the sync only added files.
        crate::ARCHIVE_INDEX_SYNC_INLINE.with(|inline| inline.set(false));
        let (_, third, third_blob) = commit(100);
        check(42, &[(first.clone(), first_blob), (third, third_blob)]).unwrap();

        let unreadable = |result: crate::Result<()>| {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("invalid signature"), "{error}");
        };
        // Another version of a required file, or a directory in its place.
        unreadable(check(42, &[(first, expected)]));
        let directory = canonical.rsplit_once("/messages/").unwrap().0.to_string();
        unreadable(check(42, &[(directory, expected)]));
        // HEAD lost a message that the index still holds.
        repo.head()
            .unwrap()
            .set_target(before, "lose a message")
            .unwrap();
        unreadable(check(42, &[]));

        // Reading the index finds that message.
        std::fs::write(&index_path, index).unwrap();
        check(42, &[]).unwrap();
        let error = check(99, &[]).unwrap_err();
        assert!(error.to_string().contains("already staged"), "{error}");
    }

    #[test]
    fn date_shard_lookup_matches_full_head_across_parents_and_tree_changes() {
        let (_dir, _config, archive, _message, _recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let first = archive.root.join("messages/2025/01/first.md");
        let second = archive.root.join("messages/2025/02/second.md");
        let obstruction = archive.root.join("messages/2025/03");
        let original = stage(&repo, &archive, &first, b"first committed bytes");
        stage(&repo, &archive, &second, b"second committed bytes");
        stage(&repo, &archive, &obstruction, b"not a directory");
        let mut index = repo.index().unwrap();
        let first_relative = crate::rel_path_cached(&archive.canonical_repo_root, &first).unwrap();
        let mut executable = index.get_path(Path::new(&first_relative), 0).unwrap();
        executable.mode = 0o100755;
        index.add(&executable).unwrap();
        index.write().unwrap();
        let head = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let mut shard = None;
        let namespace = first_relative.strip_suffix("/2025/01/first.md").unwrap();
        // These are immutable Git paths, including a deliberately obstructed
        // parent that a filesystem canonicalizer must reject before lookup.
        for relative in [
            first_relative.clone(),
            format!("{namespace}/2025/02/second.md"),
            first_relative.clone(),
            format!("{namespace}/2025/01/missing.md"),
            format!("{namespace}/2025/04/missing.md"),
            format!("{namespace}/2025/03/child.md"),
        ] {
            match (
                head.get_path(Path::new(&relative)),
                committed_entry(&repo, &head, &relative, &mut shard),
            ) {
                (Ok(expected), Ok(observed)) => {
                    assert_eq!(observed.id(), expected.id());
                    assert_eq!(observed.filemode(), expected.filemode());
                    assert_eq!(observed.kind(), expected.kind());
                }
                (Err(expected), Err(observed)) => {
                    assert_eq!(observed.code(), expected.code());
                    assert_eq!(observed.class(), expected.class());
                    assert_eq!(observed.message(), expected.message());
                }
                (expected, observed) => panic!(
                    "different lookup outcomes: native ok={}, shard ok={}",
                    expected.is_ok(),
                    observed.is_ok()
                ),
            }
        }
        assert_eq!(
            committed_entry(&repo, &head, &first_relative, &mut shard)
                .unwrap()
                .id(),
            original
        );
        let replacement = stage(&repo, &archive, &first, b"new tree, same canonical path");
        let mut index = repo.index().unwrap();
        let changed = repo.find_tree(index.write_tree().unwrap()).unwrap();
        assert_ne!(changed.id(), head.id());
        assert_ne!(replacement, original);
        assert_eq!(
            committed_entry(&repo, &changed, &first_relative, &mut shard)
                .unwrap()
                .id(),
            replacement
        );
        assert_eq!(
            committed_entry(&repo, &head, &first_relative, &mut shard)
                .unwrap()
                .id(),
            original
        );
    }

    #[test]
    fn decoded_reuse_never_reuses_a_message_verdict_or_budget() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/other.md");
        let bytes = b"---json\n{\"id\":99}\n---\n\nretained";
        stage(&repo, &archive, &source, bytes);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        for _ in 0..2 {
            preflight(
                &repo,
                &archive,
                42,
                &canonical,
                expected,
                None,
                &mut CanonicalScanBudget::default(),
            )
            .unwrap();
            // Exactly the same encoded index, but now a different requested
            // message ID. A previous successful observation grants nothing.
            let error = preflight(
                &repo,
                &archive,
                99,
                &canonical,
                expected,
                None,
                &mut CanonicalScanBudget::default(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("already staged"), "{error}");
            for mut budget in [
                CanonicalScanBudget {
                    entries_left: 0,
                    ..Default::default()
                },
                CanonicalScanBudget {
                    bytes_left: 1,
                    ..Default::default()
                },
            ] {
                let error = preflight(&repo, &archive, 42, &canonical, expected, None, &mut budget)
                    .unwrap_err();
                assert!(error.to_string().contains("budget"), "{error}");
            }
        }
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        assert_eq!(std::fs::read(source).unwrap(), bytes);
        assert!(!paths.canonical.exists());
        assert!(!paths.outbox.exists());
        assert!(paths.inbox.iter().all(|path| !path.exists()));
        assert!(config.storage_root.exists());
    }

    #[test]
    fn identical_index_in_another_repository_does_not_supply_missing_object_bytes() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/other.md");
        let oid = stage(
            &repo,
            &archive,
            &source,
            b"---json\n{\"id\":99}\n---\n\nunique retained content",
        );
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        preflight(
            &repo,
            &archive,
            42,
            &canonical,
            expected,
            None,
            &mut CanonicalScanBudget::default(),
        )
        .unwrap();
        let bytes = std::fs::read(repo.path().join("index")).unwrap();

        let (_other_dir, other_config, other_archive, _, _) = fixture();
        let other = Repository::open(&other_archive.repo_root).unwrap();
        assert!(!other.odb().unwrap().exists(oid));
        let other_index = other.path().join("index");
        if other_index.exists() {
            std::fs::rename(
                &other_index,
                other_config.storage_root.join("retained-original-index"),
            )
            .unwrap();
        }
        std::fs::write(&other_index, &bytes).unwrap();
        assert!(
            preflight(
                &other,
                &other_archive,
                42,
                &canonical,
                expected,
                None,
                &mut CanonicalScanBudget::default()
            )
            .is_err()
        );
        assert!(!other.odb().unwrap().exists(oid));
        assert_eq!(std::fs::read(other_index).unwrap(), bytes);
    }

    #[test]
    fn large_recipient_index_does_not_disable_small_canonical_repair() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let full =
            crate::render_message_bundle_content(&message, entry(&message, &recipients).body_md)
                .unwrap();
        let expected = stage(&repo, &archive, &paths.canonical, full.as_bytes());
        std::fs::rename(
            &paths.canonical,
            config.storage_root.join("retained-large-index-message.md"),
        )
        .unwrap();
        let relative =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let mut index = repo.index().unwrap();
        let mut copy = index.get_path(Path::new(&relative), 0).unwrap();
        // Real native index entries, but no 100,001-file filesystem fixture.
        // These are recipient copies, not canonical identities to enumerate.
        for number in 0..100_001 {
            copy.path =
                format!("projects/other/agents/BlueLake/inbox/2026/10/{number:06}.md").into_bytes();
            index.add(&copy).unwrap();
        }
        index.write().unwrap();
        assert!(index.len() > CanonicalScanBudget::default().entries_left);
        drop(index);
        let before = std::fs::read(repo.path().join("index")).unwrap();
        assert!(before.len() as u64 <= MAX_INDEX_BYTES);
        let head = repo.head().ok().and_then(|head| head.target());
        let mut budget = CanonicalScanBudget {
            entries_left: 1,
            ..Default::default()
        };
        let available = budget.bytes_left;
        preflight(&repo, &archive, 42, &relative, expected, None, &mut budget).unwrap();
        assert_eq!(budget.entries_left, 0);
        assert_eq!(budget.bytes_left, available - before.len() as u64);
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        assert_eq!(repo.head().ok().and_then(|head| head.target()), head);
        assert!(!paths.canonical.exists());
        let repaired =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(repaired.files_created, 4);
        assert!(repaired.git_commit_needed);
        let committed = Repository::open(&archive.repo_root).unwrap();
        let tree = committed.head().unwrap().peel_to_tree().unwrap();
        for path in [&paths.canonical, &paths.outbox]
            .into_iter()
            .chain(&paths.inbox)
        {
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, path).unwrap();
            let object = tree.get_path(Path::new(&relative)).unwrap();
            assert_eq!(
                committed.find_blob(object.id()).unwrap().content(),
                std::fs::read(path).unwrap(),
            );
        }
        for path in &paths.inbox {
            let (copy, _) = super::super::super::read_surviving_message(path)
                .unwrap()
                .unwrap();
            assert_eq!(copy["bcc"], json!([]));
        }
    }

    #[test]
    fn prefix_seek_checks_every_ancestor_even_when_no_descendant_exists() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/source.md");
        let expected = stage(&repo, &archive, &source, b"---json\n{\"id\":99}\n---\n\n");
        let source_relative =
            crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let mut index = repo.index().unwrap();
        let mut obstruction = index.get_path(Path::new(&source_relative), 0).unwrap();
        for (end, _) in canonical.match_indices('/') {
            for merge_stage in 0..=3_u16 {
                index.clear().unwrap();
                obstruction.path = canonical.as_bytes()[..end].to_vec();
                obstruction.flags = (obstruction.flags & !0x3000) | (merge_stage << 12);
                index.add(&obstruction).unwrap();
                index.write().unwrap();
                let before = std::fs::read(repo.path().join("index")).unwrap();
                let mut budget = CanonicalScanBudget {
                    entries_left: 0,
                    ..Default::default()
                };
                let error = preflight(&repo, &archive, 42, &canonical, expected, None, &mut budget)
                    .unwrap_err();
                assert!(
                    error.to_string().contains("obstructs"),
                    "{canonical} {end}: {error}"
                );
                assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
                assert!(!paths.canonical.exists());
            }
        }
    }

    #[test]
    fn neighbouring_prefixes_cannot_hide_a_staged_duplicate() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/duplicate.md");
        stage(
            &repo,
            &archive,
            &source,
            b"---json\n{\"id\":42}\n---\n\nprior",
        );
        for suffix in ["messages-old", "messages2", "messagesX", "MESSAGES"] {
            stage(
                &repo,
                &archive,
                &archive.root.join(suffix).join("opaque.md"),
                b"unrelated",
            );
        }
        repo.config()
            .unwrap()
            .set_bool("core.ignorecase", true)
            .unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let mut budget = CanonicalScanBudget {
            entries_left: 1,
            ..Default::default()
        };
        let error =
            preflight(&repo, &archive, 42, &canonical, expected, None, &mut budget).unwrap_err();
        assert!(error.to_string().contains("already staged"), "{error}");
        assert_eq!(budget.entries_left, 0);
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
    }

    #[test]
    fn canonical_range_still_exhausts_its_own_entry_budget() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        for (name, bytes) in [
            ("one.md", b"---json\n{\"id\":99}\n---\n\n".as_slice()),
            ("two.md", b"---json\n{\"id\":100}\n---\n\n".as_slice()),
        ] {
            stage(
                &repo,
                &archive,
                &archive.root.join("messages/2025/01").join(name),
                bytes,
            );
        }
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let mut budget = CanonicalScanBudget {
            entries_left: 1,
            ..Default::default()
        };
        let error =
            preflight(&repo, &archive, 42, &canonical, expected, None, &mut budget).unwrap_err();
        assert!(error.to_string().contains("entry budget"), "{error}");
        assert_eq!(budget.entries_left, 0);
        assert!(!paths.canonical.exists());
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
    }

    #[test]
    fn compact_index_versions_and_empty_namespace_keep_bounded_decode() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("agents/BlueLake/profile.json");
        stage(&repo, &archive, &source, b"{}");
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        for version in [2, 3, 4] {
            let mut index = repo.index().unwrap();
            index.set_version(version).unwrap();
            index.write().unwrap();
            let before = std::fs::read(repo.path().join("index")).unwrap();
            assert!(index.len() <= decoded_entry_limit(before.len()));
            let mut budget = CanonicalScanBudget {
                entries_left: 0,
                ..Default::default()
            };
            let available = budget.bytes_left;
            preflight(&repo, &archive, 42, &canonical, expected, None, &mut budget).unwrap();
            assert_eq!(budget.entries_left, 0);
            assert_eq!(budget.bytes_left, available - before.len() as u64);
            assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        }
    }

    #[test]
    fn tiny_forged_index_cannot_request_unbounded_native_allocation() {
        assert_eq!(decoded_entry_limit(0), 0);
        assert_eq!(decoded_entry_limit(12), 0);
        assert_eq!(decoded_entry_limit(75), 0);
        assert_eq!(decoded_entry_limit(76), 1);
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let canonical =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let mut bytes = b"DIRC\0\0\0\x04".to_vec();
        bytes.extend(u32::MAX.to_be_bytes());
        bytes.extend([0_u8; 20]);
        std::fs::write(repo.path().join("index"), &bytes).unwrap();
        let error = preflight(
            &repo,
            &archive,
            42,
            &canonical,
            expected,
            None,
            &mut CanonicalScanBudget::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("decode entry budget"), "{error}");
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), bytes);
    }

    #[test]
    fn staged_duplicate_blocks_fresh_and_interrupted_publication_without_writes() {
        for interrupted in [false, true] {
            let (_dir, config, archive, message, recipients) = fixture();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let source = archive.root.join("messages/2025/01/prior.md");
            let bytes = b"---json\n{\"id\":42}\n---\n\nretained staged message";
            let oid = stage(&repo, &archive, &source, bytes);
            let evidence = config.storage_root.join("retained-staged-message.md");
            std::fs::rename(&source, &evidence).unwrap();
            let paths =
                crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
                    .unwrap()
                    .0;
            if interrupted {
                let full = crate::render_message_bundle_content(
                    &message,
                    entry(&message, &recipients).body_md,
                )
                .unwrap();
                crate::ensure_parent_dir(&paths.canonical).unwrap();
                std::fs::write(&paths.canonical, &full).unwrap();
            }
            let head = repo.head().ok().and_then(|head| head.target());
            let index_before = std::fs::read(repo.path().join("index")).unwrap();
            let error = reconcile_message_bundle(&archive, &config, entry(&message, &recipients))
                .unwrap_err();
            assert!(error.to_string().contains("already staged"), "{error}");
            assert_eq!(repo.head().ok().and_then(|head| head.target()), head);
            assert_eq!(
                std::fs::read(repo.path().join("index")).unwrap(),
                index_before
            );
            assert_eq!(std::fs::read(evidence).unwrap(), bytes);
            assert_eq!(repo.find_blob(oid).unwrap().content(), bytes);
            assert_eq!(paths.canonical.exists(), interrupted);
            assert!(!paths.outbox.exists());
            assert!(paths.inbox.iter().all(|path| !path.exists()));
        }
    }

    #[test]
    fn conflicting_staged_target_cannot_be_overwritten_by_authoritative_payload() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let mut conflicting = message.clone();
        conflicting["reply_to"] = json!(19);
        let bytes = crate::render_message_bundle_content(
            &conflicting,
            entry(&message, &recipients).body_md,
        )
        .unwrap();
        let oid = stage(&repo, &archive, &paths.canonical, bytes.as_bytes());
        let evidence = config.storage_root.join("retained-conflicting-parent.md");
        std::fs::rename(&paths.canonical, &evidence).unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("staged canonical payload conflicts"),
            "{error}"
        );
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        assert_eq!(repo.find_blob(oid).unwrap().content(), bytes.as_bytes());
        assert_eq!(std::fs::read(evidence).unwrap(), bytes.as_bytes());
        assert!(!paths.canonical.exists());
        assert!(!paths.outbox.exists());
    }

    #[test]
    fn exact_staged_target_is_repaired_and_committed_once() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let bytes =
            crate::render_message_bundle_content(&message, entry(&message, &recipients).body_md)
                .unwrap();
        stage(&repo, &archive, &paths.canonical, bytes.as_bytes());
        let evidence = config.storage_root.join("retained-exact-message.md");
        std::fs::rename(&paths.canonical, &evidence).unwrap();
        let result =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        assert_eq!(result.files_created, 4);
        assert!(result.git_commit_needed);
        assert_eq!(std::fs::read(&paths.canonical).unwrap(), bytes.as_bytes());
        assert_eq!(std::fs::read(evidence).unwrap(), bytes.as_bytes());
        assert_eq!(
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap(),
            ReconcileResult::default()
        );
    }

    #[test]
    fn staged_duplicate_is_checked_even_for_an_already_committed_complete_bundle() {
        let (_dir, config, archive, message, recipients) = fixture();
        reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/prior.md");
        stage(
            &repo,
            &archive,
            &source,
            b"---json\n{\"id\":42}\n---\n\nprior",
        );
        std::fs::rename(&source, config.storage_root.join("prior-evidence.md")).unwrap();
        let head = repo.head().unwrap().target();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(error.to_string().contains("already staged"), "{error}");
        assert_eq!(repo.head().unwrap().target(), head);
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
    }

    #[test]
    fn unrelated_staged_message_and_foreign_project_do_not_block_repair() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/unrelated.md");
        let bytes = b"---json\n{\"id\":99}\n---\n\nunrelated";
        let oid = stage(&repo, &archive, &source, bytes);
        std::fs::rename(&source, config.storage_root.join("unrelated-evidence.md")).unwrap();
        let foreign = archive
            .repo_root
            .join("projects/other/messages/2025/01/unknown.md");
        stage(
            &repo,
            &archive,
            &foreign,
            b"foreign evidence without frontmatter",
        );
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let relative =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"not-yet-published").unwrap();
        let mut budget = CanonicalScanBudget::default();
        preflight(&repo, &archive, 42, &relative, expected, None, &mut budget).unwrap();
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        assert_eq!(repo.find_blob(oid).unwrap().content(), bytes);
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_ok());
    }

    #[test]
    fn malformed_staged_evidence_and_unmerged_entries_never_prove_absence() {
        for bytes in [
            b"broken".as_slice(),
            b"---json\n{\"id\":0}\n---\n\n".as_slice(),
        ] {
            let (_dir, config, archive, message, recipients) = fixture();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let source = archive.root.join("messages/2025/01/uncertain.md");
            stage(&repo, &archive, &source, bytes);
            std::fs::rename(&source, config.storage_root.join("uncertain-evidence.md")).unwrap();
            let before = std::fs::read(repo.path().join("index")).unwrap();
            assert!(
                reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err()
            );
            assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        }
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/conflicted.md");
        stage(&repo, &archive, &source, b"---json\n{\"id\":99}\n---\n\n");
        let relative = crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
        let mut index = repo.index().unwrap();
        let mut unresolved = index.get_path(Path::new(&relative), 0).unwrap();
        index.remove_path(Path::new(&relative)).unwrap();
        unresolved.flags = (unresolved.flags & !0x3000) | 0x2000;
        index.add(&unresolved).unwrap();
        index.write().unwrap();
        std::fs::rename(&source, config.storage_root.join("merge-evidence.md")).unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(error.to_string().contains("merge stages"), "{error}");
        assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
    }

    #[test]
    fn index_bytes_and_entries_share_the_identity_scan_budget() {
        let (_dir, _config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/unrelated.md");
        let bytes = b"---json\n{\"id\":99}\n---\n\nretained";
        stage(&repo, &archive, &source, bytes);
        let paths = crate::message_paths_for_bundle(&archive, &message, "BlueLake", &recipients)
            .unwrap()
            .0;
        let relative =
            crate::rel_path_cached(&archive.canonical_repo_root, &paths.canonical).unwrap();
        let expected = Oid::hash_object(ObjectType::Blob, b"new").unwrap();
        let before = std::fs::read(repo.path().join("index")).unwrap();
        // Only the one canonical source is enumerated, not bootstrap files
        // or recipient copies elsewhere in the repository-wide index.
        let count = 1;
        for mut budget in [
            CanonicalScanBudget {
                entries_left: 0,
                ..Default::default()
            },
            CanonicalScanBudget {
                bytes_left: 1,
                ..Default::default()
            },
            CanonicalScanBudget {
                bytes_left: before.len() as u64,
                ..Default::default()
            },
        ] {
            let error =
                preflight(&repo, &archive, 42, &relative, expected, None, &mut budget).unwrap_err();
            assert!(error.to_string().contains("budget"), "{error}");
            assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        }
        let mut budget = CanonicalScanBudget::default();
        let entries = budget.entries_left;
        let available = budget.bytes_left;
        preflight(&repo, &archive, 42, &relative, expected, None, &mut budget).unwrap();
        assert_eq!(budget.entries_left, entries - count);
        assert_eq!(
            budget.bytes_left,
            available - before.len() as u64 - bytes.len() as u64
        );
    }

    #[test]
    fn corrupt_index_is_preserved_instead_of_treated_as_empty() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let index_path = repo.path().join("index");
        if index_path.exists() {
            std::fs::rename(
                &index_path,
                config.storage_root.join("retained-original-index"),
            )
            .unwrap();
        }
        std::fs::write(&index_path, b"DIRC\0\0\0\x02\0\0\0\0broken checksum").unwrap();
        let before = std::fs::read(&index_path).unwrap();
        assert!(reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).is_err());
        assert_eq!(std::fs::read(index_path).unwrap(), before);
    }

    #[test]
    fn nonregular_entries_and_staged_namespace_obstructions_are_preserved() {
        for obstruction in [false, true] {
            let (_dir, config, archive, message, recipients) = fixture();
            let repo = Repository::open(&archive.repo_root).unwrap();
            let source = archive.root.join("messages/2025/01/unrelated.md");
            stage(&repo, &archive, &source, b"---json\n{\"id\":99}\n---\n\n");
            let relative = crate::rel_path_cached(&archive.canonical_repo_root, &source).unwrap();
            let mut index = repo.index().unwrap();
            let mut uncertain = index.get_path(Path::new(&relative), 0).unwrap();
            index.remove_path(Path::new(&relative)).unwrap();
            if obstruction {
                let root = archive.root.join("messages");
                uncertain.path = crate::rel_path_cached(&archive.canonical_repo_root, &root)
                    .unwrap()
                    .into_bytes();
            } else {
                uncertain.mode = 0o120000;
            }
            index.add(&uncertain).unwrap();
            index.write().unwrap();
            std::fs::rename(&source, config.storage_root.join("retained-uncertain.md")).unwrap();
            let before = std::fs::read(repo.path().join("index")).unwrap();
            let error = reconcile_message_bundle(&archive, &config, entry(&message, &recipients))
                .unwrap_err();
            let expected = if obstruction {
                "obstructs"
            } else {
                "regular-file"
            };
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(std::fs::read(repo.path().join("index")).unwrap(), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_index_authority_is_not_followed_or_replaced() {
        let (_dir, config, archive, message, recipients) = fixture();
        let repo = Repository::open(&archive.repo_root).unwrap();
        let source = archive.root.join("messages/2025/01/unrelated.md");
        stage(&repo, &archive, &source, b"---json\n{\"id\":99}\n---\n\n");
        let index = repo.path().join("index");
        let evidence = config.storage_root.join("retained-index-authority");
        std::fs::rename(&index, &evidence).unwrap();
        std::os::unix::fs::symlink(&evidence, &index).unwrap();
        let before = std::fs::read(&evidence).unwrap();
        let error =
            reconcile_message_bundle(&archive, &config, entry(&message, &recipients)).unwrap_err();
        assert!(error.to_string().contains("symlinked authority"), "{error}");
        assert_eq!(std::fs::read_link(index).unwrap(), evidence);
        assert_eq!(std::fs::read(evidence).unwrap(), before);
    }
}
