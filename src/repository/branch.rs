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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchNameChange {
    Create(Id),
    Rename(BranchName),
    DeleteMerged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchNameReceipt {
    pub key: String,
    pub name: BranchName,
    pub tip: Id,
    pub change: BranchNameChange,
    pub merged_into: Option<Id>,
}

impl BranchNameReceipt {
    fn require_intent(self, name: &BranchName, change: &BranchNameChange) -> Result<Self> {
        if self.name != *name || self.change != *change {
            return Err(Error::RequestKeyReuse(self.key));
        }
        Ok(self)
    }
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

    /// Pin a local branch's authored revision, regardless of where it is open.
    /// Read the name and head in one statement; do not inspect working files.
    pub fn branch_tip(&self, name: &BranchName) -> Result<Option<Id>> {
        self.ensure_idle()?;
        let raw: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT coalesce(s.revision, b.detached_revision)
                 FROM branches b LEFT JOIN selection s ON s.worktree = b.worktree
                 WHERE b.name = ?1",
                [name.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|raw| {
            let id = Id::from_bytes(&raw)?;
            if id.kind != crate::REVISION_KIND {
                return Err(invalid("branch tip is not a revision ID"));
            }
            Ok(id)
        })
        .transpose()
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

    /// Look up a durable branch-name outcome independently of the current names.
    pub fn branch_name_receipt(&self, key: &str) -> Result<Option<BranchNameReceipt>> {
        self.ensure_idle()?;
        let prior = name_receipt(&self.connection, key)?;
        if prior.is_some() {
            durability_fence(&self.connection)?;
        }
        Ok(prior)
    }

    /// Create a detached branch at an exact revision, rename a detached branch,
    /// or remove it if its tip is in the attached branch's authored history.
    /// These operations never change the selection, attachment or live files.
    pub fn change_detached_branch_name(
        &mut self,
        name: &BranchName,
        change: BranchNameChange,
        key: &str,
    ) -> Result<BranchNameReceipt> {
        self.ensure_idle()?;
        if let Some(prior) = self.branch_name_receipt(key)? {
            return prior.require_intent(name, &change);
        }
        if let BranchNameChange::Create(tip) = change {
            // No mutable ref or current saved root participates in this proof.
            // Ordinary repository writers never replace or remove these records.
            self.verify_authored_history(tip)?;
        }
        let proof = if change == BranchNameChange::DeleteMerged {
            let (basis, active) = self.branch_context()?;
            let active = active.ok_or_else(|| {
                invalid("attach the branch that contains the merged history first")
            })?;
            let head = basis
                .revision
                .ok_or_else(|| invalid("attached branch has no authored revision"))?;
            let mut budget = limits();
            budget.bytes = usize::MAX;
            Some((
                basis,
                active,
                head,
                self.verify_graph([head], budget, |_| Ok(None))?,
            ))
        } else {
            None
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = name_receipt(&tx, key)? {
            let prior = prior.require_intent(name, &change)?;
            tx.commit()?;
            durability_fence(&self.connection)?;
            return Ok(prior);
        }
        branch_switch::require_available(&tx, name)?;
        let current = stored(&tx, name)?;
        let tip = if let BranchNameChange::Create(tip) = change {
            if current.is_some() {
                return Err(invalid("branch already exists"));
            }
            tip
        } else {
            let (owner, tip) = current.ok_or_else(|| invalid("unknown branch"))?;
            if owner.is_some() {
                return Err(invalid(
                    "branch is attached; switch away or detach it first",
                ));
            }
            Id::from_bytes(
                tip.as_deref()
                    .ok_or_else(|| invalid("detached branch has no tip"))?,
            )?
        };
        let tip_bytes = tip.to_bytes()?;
        let (renamed_to, merged_into, created) = match (&change, proof) {
            (BranchNameChange::Create(_), None) => {
                tx.execute(
                    "INSERT INTO branches (name, detached_revision) VALUES (?1, ?2)",
                    params![name.as_str(), tip_bytes.as_slice()],
                )?;
                (None, None, true)
            }
            (BranchNameChange::Rename(target), None) => {
                branch_switch::require_available(&tx, target)?;
                if stored(&tx, target)?.is_some() {
                    return Err(invalid("destination branch already exists"));
                }
                tx.execute(
                    "UPDATE branches SET name = ?1 WHERE name = ?2",
                    params![target.as_str(), name.as_str()],
                )?;
                (Some(target.as_str()), None, false)
            }
            (BranchNameChange::DeleteMerged, Some((basis, active, head, graph))) => {
                if selection(&tx, self.worktree)? != basis
                    || attached(&tx, self.worktree)?.as_ref() != Some(&active)
                {
                    return Err(invalid(
                        "the current branch changed during merge verification",
                    ));
                }
                if !graph.contains(&tip) {
                    return Err(invalid(
                        "branch tip is not in the current branch's authored history",
                    ));
                }
                tx.execute("DELETE FROM branches WHERE name = ?1", [name.as_str()])?;
                (None, Some(head), false)
            }
            _ => unreachable!("branch name action and verification disagree"),
        };
        let merged_bytes = merged_into.map(Id::to_bytes).transpose()?;
        tx.execute(
            "INSERT INTO branch_name_changes(request_key, name, tip, renamed_to, merged_into, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key, name.as_str(), tip_bytes.as_slice(), renamed_to, merged_bytes.as_ref().map(<[u8; 33]>::as_slice), created],
        )?;
        tx.commit()?;
        Ok(BranchNameReceipt {
            key: key.into(),
            name: name.clone(),
            tip,
            change,
            merged_into,
        })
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

fn name_receipt(connection: &Connection, key: &str) -> Result<Option<BranchNameReceipt>> {
    check_request_key(key)?;
    let raw = connection.query_row(
        "SELECT name, tip, renamed_to, merged_into, created FROM branch_name_changes WHERE request_key = ?1",
        [key],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, [u8; 33]>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<[u8; 33]>>(3)?, row.get::<_, i64>(4)?)),
    ).optional()?;
    raw.map(|(name, tip, renamed_to, merged_into, created)| {
        let tip = Id::from_bytes(&tip)?;
        let (change, merged_into) = match (renamed_to, merged_into, created) {
            (None, None, 1) => (BranchNameChange::Create(tip), None),
            (Some(name), None, 0) => (BranchNameChange::Rename(name.parse()?), None),
            (None, Some(head), 0) => (BranchNameChange::DeleteMerged, Some(Id::from_bytes(&head)?)),
            _ => return Err(invalid("invalid branch name receipt")),
        };
        Ok(BranchNameReceipt {
            key: key.into(),
            name: name.parse()?,
            tip,
            change,
            merged_into,
        })
    })
    .transpose()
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
