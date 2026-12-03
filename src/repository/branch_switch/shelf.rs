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
    Save { root: Id, scope: [u8; 32] },
    Apply { source: String, root: Id },
}

impl ShelfPlan {
    pub(super) fn decode(
        root: Option<[u8; 33]>,
        source: Option<String>,
        scope: Option<[u8; 32]>,
    ) -> Result<Option<Self>> {
        let Some(root) = root else {
            return if source.is_none() && scope.is_none() {
                Ok(None)
            } else {
                Err(invalid("shelf request has no root"))
            };
        };
        let root = Id::from_bytes(&root)?;
        if !matches!(root.kind, crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND) {
            return Err(invalid("shelf root must be a source map"));
        }
        Ok(Some(match (source, scope) {
            (None, Some(scope)) => Self::Save { root, scope },
            (Some(source), None) => {
                check_key(&source)?;
                Self::Apply { source, root }
            }
            _ => return Err(invalid("invalid shelf request shape")),
        }))
    }

    pub(super) fn root(&self) -> Id {
        match self {
            Self::Save { root, .. } | Self::Apply { root, .. } => *root,
        }
    }

    pub(super) fn source(&self) -> Option<&str> {
        match self {
            Self::Save { .. } => None,
            Self::Apply { source, .. } => Some(source),
        }
    }

    pub(super) fn scope(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Save { scope, .. } => Some(scope),
            Self::Apply { .. } => None,
        }
    }

    pub(super) fn file_roots(&self, base: Id) -> [Id; 2] {
        match self {
            Self::Save { root, .. } => [*root, base],
            Self::Apply { root, .. } => [base, *root],
        }
    }
}

pub(super) fn read_shelf(connection: &Connection, key: &str) -> Result<(ShelfEntry, Id)> {
    check_key(key)?;
    // Qualify the row as a save before following any plan references.
    let saved: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM branch_switches WHERE request_key = ?1 AND shelf_root IS NOT NULL AND shelf_source IS NULL AND preparation IS NULL)",
        [key], |row| row.get(0),
    )?;
    if !saved {
        return Err(invalid("no such shelf save"));
    }
    let (plan, state) = Plan::read(connection, key)?;
    let Some(ShelfPlan::Save { root, .. }) = plan.shelf else {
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

/// Qualify the retained save at a strictly later owning revision. An equal
/// tree at an unrelated revision is not a valid base for conflict preparation.
pub(in crate::repository) fn require_shelf_descendant(
    connection: &Connection,
    key: &str,
    current: Selection,
) -> Result<(ShelfEntry, Id)> {
    let (entry, root) = read_shelf(connection, key)?;
    if entry.state == ShelfState::Pending {
        return Err(invalid("finish or abort the pending shelf save first"));
    }
    let head = switch_revision(current)?;
    if entry.base == head || !history::owns_revision(connection, head, entry.base)? {
        return Err(invalid(
            "shelf preparation requires an exact descendant of the shelf's authored base",
        ));
    }
    Ok((entry, root))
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

    /// Verify both sources of a retained save for review, without opening
    /// worktree files or asking whether the shelf could be applied here.
    pub fn preview_shelf(project: &Path, key: &str) -> Result<(Engine, [Id; 2])> {
        let repo = Self::open_for_inspection(project)?;
        let [base, saved] = repo.shelf_review_roots(key)?;
        Ok((repo.load_review_sources(base, saved)?, [base, saved]))
    }

    pub(in crate::repository) fn shelf_review_roots(&self, key: &str) -> Result<[Id; 2]> {
        let tx = self.connection.unchecked_transaction()?;
        let (saved, base) = read_shelf(&tx, key)?;
        tx.commit()?;
        Ok([base, saved.root])
    }

    /// Retain changed tracked bytes, then reset only those paths to the
    /// unchanged authored selection. Untracked paths are not shelved.
    pub fn save_shelf(project: &Path, key: &str) -> Result<SelectionReceipt> {
        Self::save_shelf_scope(CaptureScope::tracked(project)?, key)
    }

    /// Save tracked changes and non-ignored new paths from the whole project.
    /// A move that would also displace excluded files is refused.
    pub fn save_shelf_including_untracked(project: &Path, key: &str) -> Result<SelectionReceipt> {
        Self::save_shelf_scope(CaptureScope::including_untracked(project)?, key)
    }

    /// Shelve only the named project-relative paths, including new files and
    /// descendants of explicitly selected directories. The root is not a path
    /// selection. Omitted paths remain live and are not in the shelf.
    pub fn save_shelf_paths(
        project: &Path,
        paths: Vec<Vec<Vec<u8>>>,
        key: &str,
    ) -> Result<SelectionReceipt> {
        if paths.iter().any(Vec::is_empty) {
            return Err(invalid("name paths below the project root to shelve"));
        }
        Self::save_shelf_scope(
            CaptureScope::recursive_removing_missing(project, paths)?,
            key,
        )
    }

    fn save_shelf_scope(scope: CaptureScope, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::run(scope.directory(), key, unix::shelf::Request::Save(&scope));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (scope, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }

    /// Prepare a conflicting shelf on a descendant without changing live files.
    pub fn prepare_shelf_apply(
        project: &Path,
        source: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::draft(project, source, key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, source, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }

    /// Apply the resolved source using the authored live before-image; keep the
    /// same revision, restore the authored selection, and retain the shelf.
    pub fn finish_shelf_apply(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::run(project, key, unix::shelf::Request::Finish(preparation));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, preparation, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }

    /// End a pending shelf resolution without touching files or dropping the save.
    pub fn cancel_shelf_apply(
        project: &Path,
        preparation: &str,
        key: &str,
    ) -> Result<SelectionReceipt> {
        Self::cancel_draft(project, preparation, key, DraftKind::Shelf)
    }

    /// Apply at the shelf's base or a descendant without consuming it.
    pub fn apply_shelf(project: &Path, source: &str, key: &str) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::shelf::run(project, key, unix::shelf::Request::Apply(source));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (project, source, key);
            Err(invalid("worktree shelves require Linux or macOS"))
        }
    }
}
