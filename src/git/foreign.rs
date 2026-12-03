//! Checkout-free access to a pinned SHA-1 commit. A missing Git object is not
//! absence of a name and never triggers hydration or native conversion.
use super::{Budget, GitOid, GitStore, GitTreeEntry, Kind, Mode, header_oid, invalid, parse_tree};
use crate::repository::{Error, MAX_CLOSURE_BYTES, MAX_OBJECT_BYTES, Result};
use std::{ffi::OsString, path::Path};

pub(super) mod edit;
pub(super) mod publish;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitUnavailable {
    /// Stock Git recognizes a promise for this missing child of a verified tree.
    Promised,
    /// No promise was established. This includes missing roots and unexpected
    /// absence; read errors and failed object verification are separate errors.
    Unclassified,
}

#[derive(Debug, Eq, PartialEq)]
pub struct GitTreeListing {
    pub tree: GitOid,
    /// Immediate directory entries in Git order. Child availability is unchecked.
    pub entries: Vec<GitTreeEntry>,
}

pub struct ForeignView {
    store: GitStore,
    commit: GitOid,
    tree: GitOid,
}

impl ForeignView {
    /// Open an exact local Git commit (not a symbolic ref). Parse only its
    /// verified Git tree pointer, not a projection of its author or message.
    pub fn open(git_dir: &Path, commit: GitOid) -> Result<Self> {
        let store = GitStore::open(git_dir)?;
        let raw = read_available(&store, commit, Kind::Commit, MAX_OBJECT_BYTES)?;
        let tree = commit_tree(&raw)?;
        Ok(Self {
            store,
            commit,
            tree,
        })
    }

    pub fn commit(&self) -> GitOid {
        self.commit
    }

    pub fn tree(&self) -> GitOid {
        self.tree
    }

    /// Check one directory by literal raw-name traversal. No descendants or
    /// blobs are read on a successful listing.
    pub fn list<P: AsRef<[u8]>>(&self, path: &[P]) -> Result<GitTreeListing> {
        crate::validate_path(path)?;
        self.directory(path, &mut Budget::default(), |_, _| {})
    }

    /// Verify and return raw bytes for exactly one file or symlink (its target
    /// bytes, not the target's contents). Directories and gitlinks refuse.
    pub fn show<P: AsRef<[u8]>>(&self, path: &[P]) -> Result<Vec<u8>> {
        crate::validate_path(path)?;
        let (last, parent) = path
            .split_last()
            .ok_or_else(|| invalid("Git foreign show requires a file or symlink path"))?;
        let mut budget = Budget::default();
        let parent = self.directory(parent, &mut budget, |_, _| {})?;
        let entry = &parent.entries[lookup(&parent, last.as_ref())?];
        match entry.mode {
            Mode::File | Mode::Executable | Mode::Symlink => self.read(
                entry.oid,
                Kind::Blob,
                Some((parent.tree, &entry.name)),
                &mut budget,
            ),
            Mode::Directory => Err(invalid(
                "Git foreign show cannot read a directory; use list",
            )),
            Mode::Gitlink => Err(invalid("Git foreign show does not follow gitlinks")),
        }
    }

    fn directory(
        &self,
        path: &[impl AsRef<[u8]>],
        budget: &mut Budget,
        mut on_parent: impl FnMut(GitTreeListing, usize),
    ) -> Result<GitTreeListing> {
        let mut result = self.read_tree(self.tree, None, budget)?;
        for part in path {
            let index = lookup(&result, part.as_ref())?;
            let entry = &result.entries[index];
            if entry.mode != Mode::Directory {
                return Err(invalid(
                    "Git path component is not a directory; symlinks and gitlinks are not followed",
                ));
            }
            let child = self.read_tree(entry.oid, Some((result.tree, &entry.name)), budget)?;
            on_parent(result, index);
            result = child;
        }
        Ok(result)
    }

    fn read_tree(
        &self,
        tree: GitOid,
        parent: Option<(GitOid, &[u8])>,
        budget: &mut Budget,
    ) -> Result<GitTreeListing> {
        let raw = self.read(tree, Kind::Tree, parent, budget)?;
        Ok(GitTreeListing {
            tree,
            entries: parse_tree(&raw)?,
        })
    }

    fn read(
        &self,
        oid: GitOid,
        kind: Kind,
        parent: Option<(GitOid, &[u8])>,
        budget: &mut Budget,
    ) -> Result<Vec<u8>> {
        if let Some(raw) =
            self.store
                .optional_object(oid, kind, MAX_CLOSURE_BYTES - budget.bytes)?
        {
            budget.add(raw.len(), kind.byte_limit())?;
            return Ok(raw);
        }
        let availability =
            if parent.is_some_and(|(tree, basename)| self.promised_child(tree, basename, oid)) {
                GitUnavailable::Promised
            } else {
                GitUnavailable::Unclassified
            };
        Err(Error::GitObjectUnavailable {
            oid,
            kind,
            availability,
        })
    }

    fn promised_child(&self, parent: GitOid, basename: &[u8], child: GitOid) -> bool {
        // An absent OID passed as a rev-list root is skipped even if it is
        // unpromised. Walk its binding from a present parent tree. Also prove
        // Git matched exactly this child: a nonmatching pathspec would pass
        // allow-promisor even in the absence of any promises.
        let Some(name) = raw_arg(basename) else {
            return false;
        };
        let mut pathspec = OsString::from(":(top,literal)");
        pathspec.push(name);
        let root = parent.hex();
        let query = |missing: &str, expected: &str| {
            let args = [
                "rev-list".as_ref(),
                "--objects".as_ref(),
                "--no-object-names".as_ref(),
                missing.as_ref(),
                root.as_ref(),
                "--".as_ref(),
                pathspec.as_os_str(),
            ];
            self.store
                .small(&args, &[], expected.len())
                .is_ok_and(|out| out == expected.as_bytes())
        };
        query("--missing=print", &format!("{root}\n?{}\n", child.hex()))
            && query("--missing=allow-promisor", &format!("{root}\n"))
    }
}

fn read_available(store: &GitStore, oid: GitOid, kind: Kind, remaining: usize) -> Result<Vec<u8>> {
    store
        .optional_object(oid, kind, remaining)?
        .ok_or(Error::GitObjectUnavailable {
            oid,
            kind,
            availability: GitUnavailable::Unclassified,
        })
}

fn commit_tree(raw: &[u8]) -> Result<GitOid> {
    let first = raw.split(|&b| b == b'\n').next().unwrap_or_default();
    header_oid(
        first
            .strip_prefix(b"tree ")
            .ok_or_else(|| invalid("missing Git tree header"))?,
    )
}

fn entry_index(tree: &GitTreeListing, basename: &[u8]) -> Option<usize> {
    tree.entries.iter().position(|entry| entry.name == basename)
}

fn lookup(tree: &GitTreeListing, basename: &[u8]) -> Result<usize> {
    entry_index(tree, basename).ok_or_else(|| Error::GitPathNotFound {
        tree: tree.tree,
        name: basename.to_vec(),
    })
}

fn raw_arg(raw: &[u8]) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(OsString::from_vec(raw.to_vec()))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(raw).ok().map(OsString::from)
    }
}
