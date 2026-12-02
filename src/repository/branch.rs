//! A local branch either follows one worktree's authored head or holds a frozen tip.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchName(RefName);

impl std::str::FromStr for BranchName {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self> {
        Ok(Self(name.parse()?))
    }
}

impl BranchName {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchAction {
    New,
    Attach,
    Detach,
}

impl BranchAction {
    pub(super) fn journal_kind(self) -> &'static str {
        match self {
            Self::New => "branch-new",
            Self::Attach => "branch-attach",
            Self::Detach => "branch-detach",
        }
    }

    pub(super) fn from_journal(kind: &str) -> Option<Self> {
        match kind {
            "branch-new" => Some(Self::New),
            "branch-attach" => Some(Self::Attach),
            "branch-detach" => Some(Self::Detach),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchInfo {
    pub name: BranchName,
    pub revision: Id,
    pub location: BranchLocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchLocation {
    Here,
    OtherWorktree,
    Detached,
}

impl Repository {
    /// Return the selection and its attached branch from the same read snapshot.
    pub fn branch_context(&self) -> Result<(Selection, Option<BranchName>)> {
        self.ensure_idle()?;
        let tx = self.connection.unchecked_transaction()?;
        let selected = selection(&tx, self.worktree)?;
        let name = attached(&tx, self.worktree)?;
        if name.is_some() && selected.revision.is_none() {
            return Err(invalid("attached branch has no authored revision"));
        }
        tx.commit()?;
        Ok((selected, name))
    }

    /// Pin a detached branch for materialization. A later attach must still
    /// check its tip and ownership after the new directory is published.
    pub(super) fn frozen_branch_tip(&self, name: &BranchName) -> Result<Id> {
        self.ensure_idle()?;
        branch_switch::require_available(&self.connection, name)?;
        let (owner, tip) =
            stored(&self.connection, name)?.ok_or_else(|| invalid("unknown branch"))?;
        if owner.is_some() {
            return Err(invalid("branch is already attached to a worktree"));
        }
        let id = Id::from_bytes(
            tip.as_deref()
                .ok_or_else(|| invalid("detached branch has no tip"))?,
        )?;
        if id.kind != crate::REVISION_KIND {
            return Err(invalid("branch tip is not a revision ID"));
        }
        Ok(id)
    }

    /// Read one bounded page of local branches without scanning any worktree.
    pub fn branches(
        project: &Path,
        after: Option<&BranchName>,
        limit: usize,
    ) -> Result<Vec<BranchInfo>> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::Limit("branch list (1..=1000 records)"));
        }
        let repo = Self::open_for_inspection(project)?;
        let mut statement = repo.connection.prepare(
            "SELECT b.name, b.worktree, coalesce(s.revision, b.detached_revision)
             FROM branches b LEFT JOIN selection s ON s.worktree = b.worktree
             WHERE b.name > ?1 ORDER BY b.name LIMIT ?2",
        )?;
        let mut rows =
            statement.query(params![after.map_or("", BranchName::as_str), limit as i64])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let owner: Option<i64> = row.get(1)?;
            let tip: Option<Vec<u8>> = row.get(2)?;
            let revision = Id::from_bytes(
                tip.as_deref()
                    .ok_or_else(|| invalid("branch has no authored revision"))?,
            )?;
            if revision.kind != crate::REVISION_KIND {
                return Err(invalid("branch tip is not a revision ID"));
            }
            result.push(BranchInfo {
                name: name.parse()?,
                revision,
                location: match owner {
                    None => BranchLocation::Detached,
                    Some(owner) if owner == repo.worktree => BranchLocation::Here,
                    Some(_) => BranchLocation::OtherWorktree,
                },
            });
        }
        Ok(result)
    }

    /// Change attachment without changing saved or live source. The generation
    /// fence prevents commands prepared before the change from moving the branch.
    pub fn change_branch(
        &mut self,
        action: BranchAction,
        name: &BranchName,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        self.publish(
            expected_generation,
            request_key,
            Vec::new(),
            Mutation::Branch {
                action,
                name,
                lost: false,
            },
        )
    }
}

pub(super) fn attached(connection: &Connection, worktree: i64) -> Result<Option<BranchName>> {
    connection
        .query_row(
            "SELECT name FROM branches WHERE worktree = ?1",
            [worktree],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|name| name.parse())
        .transpose()
}

type StoredBranch = (Option<i64>, Option<Vec<u8>>);

fn stored(connection: &Connection, name: &BranchName) -> Result<Option<StoredBranch>> {
    Ok(connection
        .query_row(
            "SELECT worktree, detached_revision FROM branches WHERE name = ?1",
            [name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub(super) fn apply(
    connection: &Connection,
    worktree: i64,
    before: Selection,
    action: BranchAction,
    name: &BranchName,
) -> Result<()> {
    let revision = before
        .revision
        .ok_or_else(|| invalid("commit before attaching a branch"))?;
    let head = revision.to_bytes()?;
    history::read_revision(connection, revision)?;
    let current = attached(connection, worktree)?;
    if action == BranchAction::Detach {
        if current.as_ref() != Some(name) {
            return Err(invalid("this worktree is not attached to that branch"));
        }
        return freeze(connection, worktree, &head, name);
    }
    branch_switch::require_available(connection, name)?;
    let stored = stored(connection, name)?;
    let n = if action == BranchAction::New {
        if stored.is_some() {
            return Err(invalid("branch already exists"));
        }
        if let Some(previous) = &current {
            freeze(connection, worktree, &head, previous)?;
        }
        connection.execute(
            "INSERT INTO branches (name, worktree) VALUES (?1, ?2)",
            params![name.as_str(), worktree],
        )?
    } else {
        if current.is_some() {
            return Err(invalid("detach the current branch first"));
        }
        match stored {
            None => return Err(invalid("unknown branch")),
            Some((Some(_), _)) => {
                return Err(invalid("branch is already attached to another worktree"));
            }
            Some((None, tip)) if tip.as_deref() == Some(head.as_slice()) => {}
            Some((None, _)) => {
                return Err(invalid(
                    "branch tip differs from this worktree's authored revision; open a worktree at that revision instead",
                ));
            }
        }
        connection.execute(
            "UPDATE branches SET worktree = ?1, detached_revision = NULL WHERE name = ?2 AND detached_revision = ?3 AND worktree IS NULL",
            params![worktree, name.as_str(), head.as_slice()],
        )?
    };
    if n != 1 {
        return Err(invalid("branch attach invariant"));
    }
    Ok(())
}

fn freeze(connection: &Connection, worktree: i64, tip: &[u8], name: &BranchName) -> Result<()> {
    if connection.execute(
        "UPDATE branches SET worktree = NULL, detached_revision = ?1 WHERE worktree = ?2 AND name = ?3",
        params![tip, worktree, name.as_str()],
    )? != 1 {
        return Err(invalid("branch detach invariant"));
    }
    Ok(())
}
