//! Publish a one-leaf foreign candidate without filling in its source view.
use super::{commit_tree, read_available};
use crate::git::{
    BarePush, Budget, GitOid, GitStore, GitTreeEntry, GitUpstream, Kind, Mode, PlannedObjects,
    StagedGit, header_oid, invalid, parse_tree,
};
use crate::repository::{MAX_CLOSURE_BYTES, Result};
use std::path::Path;

/// Publish the exact candidate to a separate, trusted local bare SHA-1 store.
/// Its sole parent must be the expected branch tip, and its only tree change
/// must be a supported leaf edit through existing directories. The receiver
/// supplies unchanged objects; no source ref, index or object is written.
/// An error after installation can leave loose objects, and a lost commit
/// acknowledgement does not prove that the branch stayed unchanged.
pub fn push_foreign(
    source_dir: &Path,
    candidate: GitOid,
    upstream: &GitUpstream,
    expected: GitOid,
) -> Result<()> {
    let receiver = BarePush::open(upstream)?;
    let source = GitStore::open(source_dir)?;
    source.require_local_objects()?;
    require_separate(&source, &receiver.store)?;
    receiver.require_tip(expected)?;

    let mut budget = Budget::default();
    let raw = read(&source, candidate, Kind::Commit, &mut budget)?;
    require_parent(&raw, expected)?;
    let new = commit_tree(&raw)?;
    let old = commit_tree(&read(&receiver.store, expected, Kind::Commit, &mut budget)?)?;
    let mut plan = PlannedObjects::default();
    plan.add(Kind::Commit, &raw)?;
    plan_edit(&source, &receiver.store, new, old, &mut budget, &mut plan)?;

    // Write only to private storage before borrowing the receiver's ODB.
    let staged = StagedGit::init()?;
    plan.write(&staged.store)?;
    receiver.verify_staged_fast_forward(staged, expected, candidate)?;
    receiver.publish_objects(&plan, expected, candidate)
}

fn require_separate(source: &GitStore, receiver: &GitStore) -> Result<()> {
    let same_error = || invalid("Git foreign push requires separate source and receiver stores");
    if source.git_dir.starts_with(&receiver.git_dir)
        || receiver.git_dir.starts_with(&source.git_dir)
    {
        return Err(same_error());
    }
    #[cfg(unix)]
    {
        use std::{fs, os::unix::fs::MetadataExt};
        // Also catch distinct spellings on case-insensitive filesystems.
        let left = fs::metadata(source.git_dir.join("objects"))?;
        let right = fs::metadata(receiver.git_dir.join("objects"))?;
        if (left.dev(), left.ino()) == (right.dev(), right.ino()) {
            return Err(same_error());
        }
    }
    Ok(())
}

fn require_parent(raw: &[u8], expected: GitOid) -> Result<()> {
    // Git already checked the commit grammar when verifying the raw bytes.
    // Do not project Git metadata into the more restrictive native grammar.
    let mut headers = raw.split(|&b| b == b'\n').skip(1);
    let parent = headers
        .next()
        .and_then(|line| line.strip_prefix(b"parent "));
    if parent.map(header_oid).transpose()? != Some(expected)
        || headers
            .take_while(|line| !line.is_empty())
            .any(|line| line.starts_with(b"parent "))
    {
        return Err(invalid(
            "Git foreign push requires exactly one parent equal to the expected tip",
        ));
    }
    Ok(())
}

fn read(store: &GitStore, oid: GitOid, kind: Kind, budget: &mut Budget) -> Result<Vec<u8>> {
    let raw = read_available(store, oid, kind, MAX_CLOSURE_BYTES - budget.bytes)?;
    budget.add(raw.len(), kind.byte_limit())?;
    Ok(raw)
}

fn plan_edit(
    source: &GitStore,
    receiver: &GitStore,
    mut new: GitOid,
    mut old: GitOid,
    budget: &mut Budget,
    plan: &mut PlannedObjects,
) -> Result<()> {
    let mut path = Vec::new();
    loop {
        if old == new {
            return Err(invalid("Git foreign push requires a changed leaf"));
        }
        let before = parse_tree(&read(receiver, old, Kind::Tree, budget)?)?;
        let raw = read(source, new, Kind::Tree, budget)?;
        let after = parse_tree(&raw)?;
        plan.add(Kind::Tree, &raw)?;
        let (previous, next) = changed_entry(&before, &after)?;
        // changed_entry has already proved that at least one binding differs.
        path.push(previous.or(next).unwrap().name.as_slice().to_vec());
        crate::validate_path(&path)?;

        let old_mode = previous.map(|entry| entry.mode);
        let new_mode = next.map(|entry| entry.mode);
        match (old_mode, new_mode) {
            (Some(Mode::Directory), Some(Mode::Directory)) => {
                old = previous.unwrap().oid;
                new = next.unwrap().oid;
            }
            (Some(Mode::Directory | Mode::Gitlink), _)
            | (_, Some(Mode::Directory | Mode::Gitlink)) => {
                return Err(invalid(
                    "Git foreign push cannot add, replace or remove a directory or gitlink",
                ));
            }
            (_, Some(Mode::Symlink)) => {
                return Err(invalid(
                    "Git foreign push cannot create or modify a symlink",
                ));
            }
            (_, Some(Mode::File | Mode::Executable)) => {
                let blob = next.unwrap().oid;
                if previous.map(|entry| entry.oid) != Some(blob) {
                    plan.add(Kind::Blob, &read(source, blob, Kind::Blob, budget)?)?;
                }
                return Ok(());
            }
            (_, None) => return Ok(()),
        }
    }
}

fn changed_entry<'a>(
    mut before: &'a [GitTreeEntry],
    mut after: &'a [GitTreeEntry],
) -> Result<(Option<&'a GitTreeEntry>, Option<&'a GitTreeEntry>)> {
    while let (Some((a, rest_a)), Some((b, rest_b))) = (before.split_first(), after.split_first()) {
        if a != b {
            break;
        }
        (before, after) = (rest_a, rest_b);
    }
    while let (Some((a, rest_a)), Some((b, rest_b))) = (before.split_last(), after.split_last()) {
        if a != b {
            break;
        }
        (before, after) = (rest_a, rest_b);
    }
    match (before, after) {
        ([a], [b]) if a.name == b.name => Ok((Some(a), Some(b))),
        ([a], []) => Ok((Some(a), None)),
        ([], [b]) => Ok((None, Some(b))),
        _ => Err(invalid(
            "Git foreign push requires exactly one changed leaf path",
        )),
    }
}
