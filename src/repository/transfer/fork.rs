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
    use rustix::fs::{RenameFlags, renameat_with};
    use std::path::Component;

    let Some(Component::Normal(name)) = destination.components().next_back() else {
        return Err(invalid("fork destination must name a fresh directory"));
    };
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    require_directory(&parent)?;
    if parent.starts_with(source.canonicalize()?) {
        return Err(invalid(
            "fork destination must be outside the source project",
        ));
    }
    let destination = parent.join(name);
    require_absent(&destination)?;
    let parent_fd = File::open(&parent)?;

    let bundle = match point {
        ForkPoint::Revision(id) => {
            let connection = open_read_only(source)?;
            require_live_format(&connection)?;
            let repo = Repository { connection };
            repo.prepare_export(repo.revision(id)?.root, Some(id))?
        }
        ForkPoint::Capture(key) => {
            // A captured point uses the existing acknowledged-receipt fence.
            let repo = Repository::open(source)?;
            let selected = repo.captured_source(key)?;
            repo.prepare_export(selected.root, selected.revision)?
        }
    };

    let staging = tempfile::Builder::new()
        .prefix(".avc-fork-")
        .tempdir_in(&parent)?;
    let stage = staging.path();
    let stage_fd = File::open(stage)?;
    let mut repo = Repository::init(stage)?;
    let saved = repo
        .admit_bundle(bundle, Format::History, "fork", None)?
        .after;
    let engine = repo.load_root(saved.root)?;
    let project = stage.join("project");
    crate::materialize::restore_with_limits(&engine, saved.root, &project, limits())
        .map_err(Error::Materialize)?;
    // A writable project reserves its top-level administration names. Also
    // check .git through the target filesystem for non-ASCII aliases; the
    // no-replace rename below already protects against any .avc alias.
    for entry in fs::read_dir(&project)? {
        if crate::capture::administrative(entry?.file_name().as_encoded_bytes()) {
            return Err(invalid(
                "fork source contains top-level .avc or .git administration content",
            ));
        }
    }
    require_absent(&project.join(".git"))?;

    durability_fence(&repo.connection)?;
    repo.connection.close().map_err(|(_, error)| error)?;
    let project_fd = File::open(&project)?;
    // Materialization treats .avc as ordinary content. Never replace it, even
    // if it was an empty directory or a filesystem alias for this basename.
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
    // SQLite is closed, and no other opener can see the staged database at
    // the final path yet. Sync through this descriptor before publishing.
    sync_file(&File::open(project.join(".avc/store.sqlite"))?)?;

    renameat_with(
        &stage_fd,
        "project",
        &parent_fd,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| rename_error(&destination, error))?;
    stage_fd.sync_all()?;
    staging.close()?;
    parent_fd.sync_all()?;
    Ok(saved)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_error(destination: &Path, error: rustix::io::Errno) -> Error {
    if matches!(
        error,
        rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY
    ) {
        Error::AlreadyExists(destination.to_owned())
    } else {
        Error::Io(error.into())
    }
}
