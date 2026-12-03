//! Publish a fresh independent project, never update an existing workspace.
use super::*;

#[derive(Clone, Copy, Debug)]
pub enum ForkPoint<'a> {
    Revision(Id),
    Capture(&'a str),
}

impl Repository {
    /// Verify and copy exact source and authored ancestry into a new store and
    /// materialize its files. No selections, refs or working files in the source
    /// change. The destination parent must already exist and be trusted.
    ///
    /// Linux/macOS only. A single no-replace rename publishes the complete
    /// project. Interruption before it may leave a private staging directory;
    /// after it, the complete project may exist without an acknowledgement. A
    /// retry never overwrites either an existing project or a different entry.
    pub fn fork_to(source: &Path, point: ForkPoint<'_>, destination: &Path) -> Result<Selection> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return publish(source, point, destination);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (source, point, destination);
            Err(invalid(
                "project fork requires Linux or macOS no-replace directory rename",
            ))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish(source: &Path, point: ForkPoint<'_>, destination: &Path) -> Result<Selection> {
    use crate::repository::fresh_project::FreshProject;

    let project = FreshProject::new(destination)?;
    if project.parent().starts_with(source.canonicalize()?) {
        return Err(invalid(
            "fork destination must be outside the source project",
        ));
    }
    let (source, selected) = match point {
        ForkPoint::Revision(id) => {
            let repo = Repository::open_for_inspection(source)?;
            let selected = Selection {
                root: repo.revision(id)?.root,
                revision: Some(id),
                generation: 0,
            };
            (repo, selected)
        }
        ForkPoint::Capture(key) => {
            // A captured point uses the existing acknowledged-receipt fence.
            let repo = Repository::open(source)?;
            let selected = repo.captured_source(key)?;
            (repo, selected)
        }
    };
    let checked = history_stream::check_history(&source, selected, MAX_BLOB_BYTES)?;
    let scope = OriginScope::from_claims(
        checked
            .claims
            .iter()
            .map(|(&id, &(commit, digest))| (id, commit, digest)),
    )?;
    project.publish(".avc-fork-", |repo| {
        let mutation = Mutation::ImportHistory {
            root: selected.root,
            revision: selected.revision,
            scope: &scope,
        };
        Ok(repo
            .publish_with(0, "fork", mutation, |tx| {
                copy_checked_history(&source.connection, tx, checked)
            })?
            .after)
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_checked_history(
    source: &Connection,
    destination: &Connection,
    checked: history_stream::CheckedHistory,
) -> Result<()> {
    // The destination is a private, freshly initialized store, not an
    // existing recipient. Reauthenticate the immutable source rows as we
    // copy them, and require exact equality for any preexisting row (the
    // empty map). No portable stream or whole-history payload buffer is used.
    let mut read = source.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let mut existing = destination.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let mut insert = destination.prepare("INSERT INTO objects VALUES (?1, ?2, ?3)")?;
    for id in checked.ids {
        query_payload(&mut read, id, |payload| {
            if Id::hash(id.kind, payload)? != id {
                return Err(invalid("object hash mismatch"));
            }
            if query_payload(&mut existing, id, |retained| {
                if payload != retained {
                    return Err(invalid("object collision"));
                }
                Ok(())
            })?
            .is_none()
            {
                insert.execute(params![
                    id.to_bytes()?.as_slice(),
                    payload.len() as i64,
                    payload
                ])?;
            }
            Ok(())
        })?
        .ok_or(Error::MissingObject(id))?;
    }
    for (id, (commit, digest)) in checked.claims {
        let revision = history::read_revision(source, id)?;
        let record = origins::decoded(source, id, &revision, None)?;
        if record.oid != commit || *blake3::hash(&record.raw).as_bytes() != digest {
            return Err(invalid("Git origin changed after verification"));
        }
        git_bridge::insert_origin(
            destination,
            &GitOrigin {
                revision: id,
                commit,
                tree: record.tree,
                parents: record.parents,
                raw_commit: record.raw,
            },
        )?;
    }
    Ok(())
}
