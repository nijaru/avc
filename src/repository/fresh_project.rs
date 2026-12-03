//! Install a private, complete project into an unused directory.
use super::{
    worktree::{check_administration_names, rename_error},
    *,
};
use crate::{
    engine::CheckedSources,
    materialize::{self, RestoreSource},
};
use rustix::fs::{RenameFlags, renameat_with};
use std::{
    ffi::{OsStr, OsString},
    path::Component,
};

pub(super) struct FreshProject {
    parent: PathBuf,
    parent_fd: File,
    name: OsString,
}

impl FreshProject {
    pub(super) fn new(destination: &Path) -> Result<Self> {
        let Some(Component::Normal(name)) = destination.components().next_back() else {
            return Err(invalid("destination must name a fresh project directory"));
        };
        let parent = parent(destination).canonicalize()?;
        require_directory(&parent)?;
        require_absent(&parent.join(name))?;
        let parent_fd = File::open(&parent)?;
        Ok(Self {
            parent,
            parent_fd,
            name: name.to_owned(),
        })
    }

    pub(super) fn parent(&self) -> &Path {
        &self.parent
    }

    /// The caller initializes an isolated native store and chooses the exact
    /// source to materialize. Only the final no-replace rename exposes it.
    pub(super) fn publish(
        self,
        staging_prefix: &'static str,
        initialize: impl FnOnce(&mut Repository) -> Result<Selection>,
    ) -> Result<Selection> {
        let stage = tempfile::Builder::new()
            .prefix(staging_prefix)
            .tempdir_in(&self.parent)?;
        let stage_fd = File::open(stage.path())?;
        let mut repo = Repository::init(stage.path())?;
        let saved = initialize(&mut repo)?;
        restore_retained_at(&repo, saved.root, &stage_fd, OsStr::new("project"))?;
        let project = stage.path().join("project");
        check_administration_names(&project)?;

        durability_fence(&repo.connection)?;
        repo.connection.close().map_err(|(_, error)| error)?;
        let project_fd = File::open(&project)?;
        // Materialization treats .avc as ordinary content. Never replace it,
        // including a case alias on the target filesystem.
        renameat_with(
            &stage_fd,
            ".avc",
            &project_fd,
            ".avc",
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| rename_error(&project.join(".avc"), error))?;
        sync_directory(&project.join(".avc"))?;
        project_fd.sync_all()?;
        stage_fd.sync_all()?;
        sync_file(&File::open(project.join(".avc/store.sqlite"))?)?;

        renameat_with(
            &stage_fd,
            "project",
            &self.parent_fd,
            &self.name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| rename_error(&self.parent.join(&self.name), error))?;
        stage_fd.sync_all()?;
        stage.close()?;
        self.parent_fd.sync_all()?;
        Ok(saved)
    }
}

/// Prove all retained bytes before creating the source directory, then use
/// the same read snapshot to supply file bodies without retaining them all.
/// Release it before registration or publication starts.
pub(super) fn restore_retained_at(
    repo: &Repository,
    root: Id,
    parent: &File,
    name: &OsStr,
) -> Result<()> {
    repo.ensure_idle()?;
    let tx = repo.connection.unchecked_transaction()?;
    {
        let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let checked = source_inventory::verify_sources([root], limits(), |id| {
            read_graph_record(&mut row, id)
        })?;
        let source = RetainedSource {
            checked,
            connection: &tx,
        };
        materialize::restore_checked_at(&source, root, parent, name, limits())
            .map_err(Error::Materialize)?;
    }
    tx.commit()?;
    Ok(())
}

struct RetainedSource<'a> {
    checked: CheckedSources<Object, 1>,
    connection: &'a Connection,
}

impl RestoreSource for RetainedSource<'_> {
    fn metadata(&self, id: Id) -> materialize::Result<&Object> {
        self.checked
            .records()
            .get(&id)
            .and_then(|record| record.object())
            .ok_or_else(|| crate::Error::NeedObjects(id).into())
    }

    fn blob_len(&self, id: Id) -> materialize::Result<usize> {
        if id.kind != crate::BLOB_KIND {
            return Err(crate::Error::Invalid("expected source blob".to_owned()).into());
        }
        self.checked
            .records()
            .get(&id)
            .map(|record| record.encoded_len())
            .ok_or_else(|| crate::Error::NeedObjects(id).into())
    }

    fn with_blob<T>(
        &self,
        id: Id,
        use_blob: impl FnOnce(&[u8]) -> materialize::Result<T>,
    ) -> materialize::Result<T> {
        let len = self.blob_len(id)?;
        // The snapshot already authenticated this exact object. Borrow its
        // bytes from the checked row rather than copying or rehashing them.
        let load = || -> Result<_> {
            let mut row = self
                .connection
                .prepare_cached("SELECT length, payload FROM objects WHERE id = ?1")?;
            query_payload(&mut row, id, |payload| {
                if payload.len() != len {
                    return Err(invalid("unexpected length in verified source snapshot"));
                }
                Ok(use_blob(payload))
            })?
            .ok_or(Error::MissingObject(id))
        };
        load().map_err(|error| materialize::Error::SourceRead(Box::new(error)))?
    }
}
