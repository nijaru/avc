//! A branch-local default routes ordinary Git commands to an immutable
//! upstream binding. It neither authorizes a write nor refreshes its tip.
use super::{references::read_upstream, *};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitBranchUpstream {
    pub branch: BranchName,
    pub selection: Selection,
    pub name: RefName,
    pub tracked: TrackedGit,
}

impl Repository {
    /// Read the current attachment, authored revision, route, and tracked
    /// observation together. A later route change cannot redirect this value.
    pub fn default_git_upstream(&self) -> Result<Option<GitBranchUpstream>> {
        self.ensure_idle()?;
        let tx = self.connection.unchecked_transaction()?;
        let Some(branch) = branch::attached(&tx, self.worktree)? else {
            return Ok(None);
        };
        let observed = tx
            .query_row(
                "SELECT birth.kind, birth.ref_name FROM git_branch_upstream route
             JOIN operations birth ON birth.request_key = route.binding
             WHERE route.local_branch = ?1",
                [branch.as_str()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((kind, name)) = observed else {
            return Ok(None);
        };
        if kind != "track-git" {
            return Err(invalid("invalid Git branch default binding"));
        }
        let name: RefName = name.parse()?;
        let tracked =
            read_upstream(&tx, &name)?.ok_or_else(|| Error::NotGitUpstream(name.clone()))?;
        let selection = selection(&tx, self.worktree)?;
        if selection.revision.is_none() {
            return Err(invalid("attached branch has no authored revision"));
        }
        tx.commit()?;
        Ok(Some(GitBranchUpstream {
            branch,
            selection,
            name,
            tracked,
        }))
    }

    /// Choose a previously bound upstream for the attached branch, or clear
    /// its default. This is local configuration, not a new ref observation.
    pub fn configure_git_upstream(&mut self, name: Option<&RefName>) -> Result<BranchName> {
        self.ensure_idle()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let branch = branch::attached(&tx, self.worktree)?
            .ok_or_else(|| invalid("attach a branch before configuring its Git upstream"))?;
        if let Some(name) = name {
            let binding: String = tx
                .query_row(
                    "SELECT request_key FROM operations WHERE ref_name = ?1
                 AND after_ref_generation = 1 AND kind = 'track-git'",
                    [name.as_str()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| Error::NotGitUpstream(name.clone()))?;
            tx.execute(
                "INSERT INTO git_branch_upstream VALUES (?1, ?2)
                 ON CONFLICT(local_branch) DO UPDATE SET binding = excluded.binding",
                params![branch.as_str(), binding],
            )?;
        } else {
            tx.execute(
                "DELETE FROM git_branch_upstream WHERE local_branch = ?1",
                [branch.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(branch)
    }
}
