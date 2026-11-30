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
    let bundle = match point {
        ForkPoint::Revision(id) => {
            let repo = Repository::open_for_inspection(source)?;
            repo.prepare_export(repo.revision(id)?.root, Some(id))?
        }
        ForkPoint::Capture(key) => {
            // A captured point uses the existing acknowledged-receipt fence.
            let repo = Repository::open(source)?;
            let selected = repo.captured_source(key)?;
            repo.prepare_export(selected.root, selected.revision)?
        }
    };

    project.publish(".avc-fork-", |repo| {
        Ok(repo
            .admit_bundle(bundle, Format::History, "fork", None)?
            .after)
    })
}
