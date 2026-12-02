//! A selection lease spans filesystem effects, without keeping SQLite's write
//! lock held while talking to the filesystem. Only a checked completion moves
//! the branch; abort stops the operation without overwriting anything.
use super::*;

const FILE_WITNESS: usize = 56;
const MAX_FILES: usize = 512;

pub(super) fn require_no_pending(connection: &Connection, worktree: Option<i64>) -> Result<()> {
    let pending: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE state = 0 AND (?1 IS NULL OR worktree = ?1))",
        [worktree], |row| row.get(0),
    )?;
    if pending {
        return Err(Error::SwitchPending);
    }
    Ok(())
}

pub(super) fn require_available(connection: &Connection, branch: &BranchName) -> Result<()> {
    let reserved: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE state = 0 AND target = ?1)",
        [branch.as_str()],
        |row| row.get(0),
    )?;
    if reserved {
        return Err(invalid("branch is reserved by a pending switch"));
    }
    Ok(())
}

/// The original physical worktree, selection and branch of a pending pull.
/// A transfer can run without holding the workspace lock; applying its result
/// then requires this same basis, not whichever branch is attached later.
pub struct BranchAdvanceBasis {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    physical: [u8; 48],
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    worktree: i64,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    from: Selection,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    branch: BranchName,
}

impl Repository {
    /// Inspect the pending operation without accessing source files or escrow.
    pub fn pending_switch(project: &Path) -> Result<Option<(BranchName, String)>> {
        let repo = Self::open_for_inspection(project)?;
        repo.connection
            .query_row(
                "SELECT target, request_key FROM branch_switches WHERE worktree = ?1 AND state = 0",
                [repo.worktree],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(name, key)| {
                check_key(&key)?;
                Ok((name.parse()?, key))
            })
            .transpose()
    }

    /// Switch to a frozen branch in this physical worktree. Nothing is discarded:
    /// changed paths must match the authorized before-state, and displaced files
    /// remain in the private escrow, including writes through old editor FDs.
    pub fn switch_branch(
        project: &Path,
        target: &BranchName,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::start(project, target, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, target, key);
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }

    /// Fast-forward the attached branch to an exact, fully verified revision.
    /// An already-current revision has no file effects or new receipt.
    pub fn advance_branch_here(
        project: &Path,
        revision: Id,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(project, revision, key, None);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, key);
            Err(invalid(
                "same-directory branch advance requires Linux or macOS",
            ))
        }
    }

    /// Pin a clean attached worktree before fetching for a pull.
    pub fn pin_branch_advance(project: &Path) -> Result<BranchAdvanceBasis> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::pin_native(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("native pull requires Linux or macOS"))
        }
    }

    /// Apply a transfer only to the physical worktree and branch first pinned.
    /// If the branch already contains the incoming revision, do not move it.
    pub fn advance_pinned_branch(
        project: &Path,
        revision: Id,
        key: &str,
        basis: &BranchAdvanceBasis,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance_native(project, revision, key, Some(basis));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, revision, key, basis);
            Err(invalid("native pull requires Linux or macOS"))
        }
    }

    /// Merge divergent native history into the attached branch and this directory.
    /// An ancestor already included by the branch has no effects. Conflicts,
    /// incomplete ancestry and obstructing local edits refuse before file moves.
    pub fn merge_branch_here(
        project: &Path,
        parent: Id,
        author: &str,
        message: &str,
        key: &str,
    ) -> Result<Option<SelectionReceipt>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::merge_native(project, parent, author, message, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, parent, author, message, key);
            Err(invalid("same-directory merge requires Linux or macOS"))
        }
    }

    /// Advance the attached branch to the exact verified upstream snapshot in
    /// this physical directory, retaining every displaced entry in escrow.
    pub fn advance_git_here(
        project: &Path,
        upstream: &RefName,
        key: &str,
        https: &crate::git::GitHttpsOptions,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::advance(project, upstream, key, https);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, upstream, key, https);
            Err(invalid("same-directory Git update requires Linux or macOS"))
        }
    }

    /// Continue applying exactly the plan whose lease is still pending.
    pub fn resume_switch(project: &Path) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::resume(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }

    /// Release the lease and keep the old branch selected. Leave every live and
    /// escrow entry as it is, even if some of the file effects already happened.
    pub fn abort_switch(project: &Path) -> Result<String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::abort(project);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = project;
            Err(invalid("branch switch requires Linux or macOS"))
        }
    }
}

fn check_key(key: &str) -> Result<()> {
    if !key.strip_prefix("local-").is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(invalid(
            "invalid branch switch key (expected local- plus 32 lowercase hex digits)",
        ));
    }
    Ok(())
}

struct Plan {
    key: String,
    worktree: i64,
    target: BranchName,
    previous: Option<BranchName>,
    from: Selection,
    to: Selection,
    upstream: Option<(RefName, RefValue)>,
    merge_parent: Option<Id>,
    // Worktree root, .avc, physical database, private stage. None of these
    // authorize effects in a restored database or a copied working directory.
    physical: [u8; 64],
    files: Vec<u8>,
}

impl Plan {
    fn checksum(&self) -> Result<blake3::Hash> {
        let mut h = blake3::Hasher::new();
        h.update(b"AVCSWITCH05");
        h.update(self.key.as_bytes());
        h.update(&self.worktree.to_le_bytes());
        for name in [Some(&self.target), self.previous.as_ref()] {
            let raw = name.map_or("", BranchName::as_str).as_bytes();
            h.update(&(raw.len() as u64).to_le_bytes());
            h.update(raw);
        }
        for selected in [self.from, self.to] {
            h.update(&selected.generation.to_le_bytes());
            h.update(&selected.root.to_bytes()?);
            h.update(&switch_revision(selected)?.to_bytes()?);
        }
        if let Some((name, pin)) = &self.upstream {
            h.update(&[1]);
            h.update(&(name.as_str().len() as u64).to_le_bytes());
            h.update(name.as_str().as_bytes());
            h.update(&pin.generation.to_le_bytes());
            h.update(&pin.revision.to_bytes()?);
        } else {
            h.update(&[0]);
        }
        if let Some(parent) = self.merge_parent {
            h.update(&[1]);
            h.update(&parent.to_bytes()?);
        } else {
            h.update(&[0]);
        }
        h.update(&self.physical);
        h.update(&self.files);
        Ok(h.finalize())
    }

    fn read(connection: &Connection, key: &str) -> Result<(Self, i64)> {
        check_key(key)?;
        let (worktree, target, previous, generation, before, after, physical, files, checksum, state, upstream, upstream_generation, upstream_revision, merge_parent) = connection.query_row(
            "SELECT worktree, target, previous, generation, before_revision, after_revision, physical, files, checksum, state, upstream, upstream_generation, upstream_revision, merge_parent FROM branch_switches WHERE request_key = ?1",
            [key], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?, row.get::<_, [u8; 33]>(4)?, row.get::<_, [u8; 33]>(5)?, row.get::<_, [u8; 64]>(6)?, row.get::<_, Vec<u8>>(7)?, row.get::<_, [u8; 32]>(8)?, row.get::<_, i64>(9)?, row.get::<_, Option<String>>(10)?, row.get::<_, Option<i64>>(11)?, row.get::<_, Option<[u8; 33]>>(12)?, row.get::<_, Option<[u8; 33]>>(13)?)),
        )?;
        let upstream = match (upstream, upstream_generation, upstream_revision) {
            (None, None, None) if previous.as_ref() != Some(&target) || before != after => None,
            (Some(name), Some(n), Some(pin))
                if n > 0 && previous.as_ref() == Some(&target) && before != after =>
            {
                let matches_origin: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM operations WHERE ref_name = ?1 AND after_ref_generation = ?2 AND after_ref_revision = ?3 AND kind IN ('track-git', 'refresh-git'))",
                    params![name, n, pin.as_slice()],
                    |row| row.get(0),
                )?;
                if !matches_origin {
                    return Err(invalid("workspace update lost its pinned Git observation"));
                }
                Some((
                    name.parse()?,
                    RefValue {
                        generation: n as u64,
                        revision: Id::from_bytes(&pin)?,
                    },
                ))
            }
            _ => return Err(invalid("invalid workspace move kind")),
        };
        if files.len() > MAX_FILES * FILE_WITNESS || files.len() % FILE_WITNESS != 0 {
            return Err(invalid("invalid switch witness length"));
        }
        let generation =
            u64::try_from(generation).map_err(|_| invalid("negative branch switch generation"))?;
        let before = Id::from_bytes(&before)?;
        let after = Id::from_bytes(&after)?;
        let merge_parent = merge_parent
            .as_ref()
            .map(|raw| Id::from_bytes(raw))
            .transpose()?;
        let after_revision = history::read_revision(connection, after)?;
        if let Some(parent) = merge_parent
            && (upstream.is_some()
                || previous.as_ref() != Some(&target)
                || before == parent
                || before == after
                || after_revision.parents != [before, parent]
                || after_revision.git_origin.is_some())
        {
            return Err(invalid(
                "workspace merge does not match its ordered parents",
            ));
        }
        let plan = Self {
            key: key.to_owned(),
            worktree,
            target: target.parse()?,
            previous: previous.map(|name| name.parse()).transpose()?,
            from: Selection {
                generation,
                revision: Some(before),
                root: history::read_revision(connection, before)?.root,
            },
            to: Selection {
                generation: generation
                    .checked_add(1)
                    .ok_or(Error::Limit("generation"))?,
                revision: Some(after),
                root: after_revision.root,
            },
            upstream,
            merge_parent,
            physical,
            files,
        };
        if plan.checksum()?.as_bytes() != &checksum {
            return Err(invalid("branch switch plan checksum mismatch"));
        }
        Ok((plan, state))
    }

    fn switches_attachment(&self) -> bool {
        self.previous.as_ref() != Some(&self.target)
    }

    fn operation(&self) -> Operation {
        match &self.upstream {
            Some((name, pin)) => Operation::GitAdvanceHere {
                branch: self.target.clone(),
                upstream: name.clone(),
                generation: pin.generation,
            },
            None if self.switches_attachment() => Operation::BranchSwitch {
                name: self.target.clone(),
            },
            None if let Some(parent) = self.merge_parent => Operation::BranchMerge {
                name: self.target.clone(),
                parent,
            },
            None => Operation::BranchAdvance {
                name: self.target.clone(),
            },
        }
    }
}

fn switch_revision(selected: Selection) -> Result<Id> {
    selected
        .revision
        .ok_or_else(|| invalid("commit before switching branches"))
}

pub(super) fn read_receipt(
    connection: &Connection,
    key: &str,
    owner: Option<i64>,
    name: &BranchName,
    before: Selection,
    after: Selection,
) -> Result<Operation> {
    let (plan, state) = Plan::read(connection, key)?;
    if state != 1
        || Some(plan.worktree) != owner
        || plan.from != before
        || plan.to != after
        || &plan.target != name
    {
        return Err(invalid("branch switch receipt does not match its plan"));
    }
    Ok(plan.operation())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
