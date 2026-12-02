//! Local shelves pin a live source root without changing authored history.
use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShelfEntry {
    pub key: String,
    pub base: Id,
    pub root: Id,
    pub branch: BranchName,
    pub state: ShelfState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShelfState {
    Pending,
    Saved,
    Aborted,
}

pub(super) enum ShelfPlan {
    Save(Id),
    Apply { source: String, root: Id },
}

impl ShelfPlan {
    pub(super) fn decode(root: Option<[u8; 33]>, source: Option<String>) -> Result<Option<Self>> {
        let Some(root) = root else {
            return if source.is_none() {
                Ok(None)
            } else {
                Err(invalid("shelf application has no root"))
            };
        };
        let root = Id::from_bytes(&root)?;
        if !matches!(root.kind, crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND) {
            return Err(invalid("shelf root must be a source map"));
        }
        Ok(Some(match source {
            None => Self::Save(root),
            Some(source) => {
                check_key(&source)?;
                Self::Apply { source, root }
            }
        }))
    }

    pub(super) fn root(&self) -> Id {
        match self {
            Self::Save(root) | Self::Apply { root, .. } => *root,
        }
    }

    pub(super) fn source(&self) -> Option<&str> {
        match self {
            Self::Save(_) => None,
            Self::Apply { source, .. } => Some(source),
        }
    }

    pub(super) fn file_roots(&self, base: Id) -> [Id; 2] {
        match self {
            Self::Save(root) => [*root, base],
            Self::Apply { root, .. } => [base, *root],
        }
    }
}

pub(super) fn read_shelf(connection: &Connection, key: &str) -> Result<(ShelfEntry, Id)> {
    check_key(key)?;
    // Qualify the row as a save before following any plan references.
    let saved: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE request_key = ?1 AND shelf_root IS NOT NULL AND shelf_source IS NULL)",
        [key], |row| row.get(0),
    )?;
    if !saved {
        return Err(invalid("no such shelf save"));
    }
    let (plan, state) = Plan::read(connection, key)?;
    let Some(ShelfPlan::Save(root)) = plan.shelf else {
        return Err(invalid("invalid shelf save plan"));
    };
    Ok((
        ShelfEntry {
            key: plan.key,
            base: switch_revision(plan.from)?,
            root,
            branch: plan.target,
            state: match state {
                0 => ShelfState::Pending,
                1 => ShelfState::Saved,
                2 => ShelfState::Aborted,
                _ => return Err(invalid("invalid shelf state")),
            },
        },
        plan.from.root,
    ))
}

impl Repository {
    /// All retained local shelves, including interrupted saves. Listing does
    /// not read worktree files or presume an aborted save reset them.
    pub fn list_shelves(project: &Path) -> Result<Vec<ShelfEntry>> {
        let repo = Self::open_for_inspection(project)?;
        let mut query = repo.connection.prepare(
            "SELECT request_key FROM branch_switches WHERE shelf_root IS NOT NULL AND shelf_source IS NULL ORDER BY rowid DESC",
        )?;
        let keys = query.query_map([], |row| row.get::<_, String>(0))?;
        keys.map(|key| read_shelf(&repo.connection, &key?).map(|(entry, _)| entry))
            .collect()
    }

    /// Retain changed tracked bytes, then reset only those paths to the
    /// unchanged authored selection. Untracked paths are not shelved.
    pub fn save_shelf(project: &Path, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::run(project, key, None);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }

    /// Apply a retained shelf to an exact authored base without consuming it.
    pub fn apply_shelf(project: &Path, source: &str, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::run(project, key, Some(source));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, source, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }
}
