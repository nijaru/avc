//! Install a private, complete project into an unused directory.
use super::{
    retained_materialize::restore_retained_at,
    worktree::{check_administration_names, rename_error},
    *,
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
