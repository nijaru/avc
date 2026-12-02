//! Start a native project from one verified Git branch snapshot.
use super::*;
use crate::repository::fresh_project::FreshProject;

impl Repository {
    /// Clone only the current source and its Git ancestry boundary. The new
    /// project owns native storage, an attached branch and a pinned upstream.
    /// No file, ref or database at the source endpoint is modified.
    pub fn clone_git(
        upstream: &GitUpstream,
        expected: Option<GitOid>,
        https: &GitHttpsOptions,
        destination: &Path,
    ) -> Result<(Selection, GitOid)> {
        let name = upstream
            .branch()
            .strip_prefix("refs/heads/")
            .ok_or_else(|| invalid("clone requires a Git branch"))?;
        let branch = name.parse()?;
        let tracked = format!("origin/{name}").parse()?;
        let project = FreshProject::new(destination)?;
        if !upstream.is_https()
            && project
                .parent()
                .starts_with(Path::new(upstream.remote()).canonicalize()?)
        {
            return Err(invalid(
                "clone destination must be outside the source Git repository",
            ));
        }
        for ancestor in project.parent().ancestors() {
            match fs::symlink_metadata(ancestor.join(".avc")) {
                Ok(_) => {
                    return Err(invalid(
                        "clone destination must be outside existing AVC projects",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (staged, commit) = StagedGit::fetch_snapshot(upstream, https, false)?;
        if let Some(expected) = expected
            && expected != commit
        {
            return Err(Error::StaleGitTip {
                expected,
                actual: commit,
            });
        }
        let saved = project.publish(".avc-clone-", |repo| {
            let prepared = repo.prepare_git_anchor(&staged.store, commit)?;
            let anchor = prepared.origin.revision;
            let imported = repo.publish(
                0,
                "clone:import",
                prepared.objects,
                Mutation::ImportGit {
                    root: prepared.root,
                    origin: &prepared.origin,
                },
            )?;
            repo.publish_reference(
                RefUpdate {
                    name: &tracked,
                    lease: RefLease::Generation(0),
                    key: "clone:upstream",
                    operation: RefOperation::TrackGit {
                        commit,
                        upstream: upstream.clone(),
                    },
                },
                |_tx| Ok(anchor),
            )?;
            let attached = repo.change_branch(
                BranchAction::New,
                &branch,
                imported.after.generation,
                "clone:branch",
            )?;
            repo.configure_git_upstream(Some(&tracked))?;
            Ok(attached.after)
        })?;
        Ok((saved, commit))
    }
}
