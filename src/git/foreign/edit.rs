//! Plan a path-local edit in Git's own object graph. Sibling edges are
//! commitments, not a claim that the referenced objects are present.
use super::{ForeignView, entry_index};
use crate::{
    git::{
        Budget, GitOid, GitTreeEntry, GitTreeMode, Kind, Mode, PlannedObjects, encode_tree,
        invalid, sort_key, validate_identity, validate_message,
    },
    repository::{Error, Result},
};
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitBinding {
    Absent,
    Present { mode: GitTreeMode, oid: GitOid },
}

impl FromStr for GitBinding {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if value == "absent" {
            return Ok(Self::Absent);
        }
        let (mode, oid) = value
            .split_once(':')
            .ok_or_else(|| invalid("expected absent or a Git mode:OID binding"))?;
        let mode = Mode::from_bytes(if mode == "040000" {
            b"40000"
        } else {
            mode.as_bytes()
        })?;
        Ok(Self::Present {
            mode,
            oid: oid.parse()?,
        })
    }
}

impl fmt::Display for GitBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("absent"),
            Self::Present { mode, oid } => write!(f, "{}:{oid}", mode.as_str()),
        }
    }
}

pub enum ForeignChange<'a> {
    Put { bytes: &'a [u8], executable: bool },
    Remove,
}

pub struct ForeignCommitMetadata<'a> {
    pub author: &'a str,
    pub message: &'a str,
    pub time_seconds: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForeignCandidate {
    pub parent: GitOid,
    pub tree: GitOid,
    pub commit: GitOid,
}

impl ForeignView {
    /// Create an unreferenced foreign Git commit for one witnessed leaf edit.
    /// Update only existing directory paths. Unchanged children may be
    /// unavailable offline. Identical inputs yield identical candidate OIDs.
    pub fn edit<P: AsRef<[u8]>>(
        &self,
        path: &[P],
        expected: GitBinding,
        change: ForeignChange<'_>,
        metadata: ForeignCommitMetadata<'_>,
    ) -> Result<ForeignCandidate> {
        crate::validate_path(path)?;
        validate_identity(metadata.author)?;
        validate_message(metadata.message)?;
        let time = i64::try_from(metadata.time_seconds)
            .map_err(|_| invalid("Git timestamp outside supported range"))?;
        let (basename, path) = path
            .split_last()
            .ok_or_else(|| invalid("Git foreign edit requires a leaf path"))?;
        let name = basename.as_ref();
        let mut ancestors = Vec::with_capacity(path.len());
        let mut leaf = self.directory(path, &mut Budget::default(), |parent, index| {
            ancestors.push((parent, index))
        })?;
        let previous_index = entry_index(&leaf, name);
        let actual = previous_index.map_or(GitBinding::Absent, |index| {
            let entry = &leaf.entries[index];
            GitBinding::Present {
                mode: entry.mode,
                oid: entry.oid,
            }
        });
        if actual != expected {
            return Err(Error::StaleGitBinding { expected, actual });
        }
        if matches!(
            actual,
            GitBinding::Present {
                mode: Mode::Directory | Mode::Gitlink,
                ..
            }
        ) {
            return Err(invalid(
                "Git foreign edit cannot replace or remove directories or gitlinks",
            ));
        }
        let mut plan = PlannedObjects::default();
        match change {
            ForeignChange::Remove => {
                let index =
                    previous_index.ok_or_else(|| invalid("cannot remove an absent Git path"))?;
                leaf.entries.remove(index);
            }
            ForeignChange::Put { bytes, executable } => {
                let mode = if executable {
                    Mode::Executable
                } else {
                    Mode::File
                };
                let oid = plan.add(Kind::Blob, bytes)?;
                if actual == (GitBinding::Present { mode, oid }) {
                    return Err(invalid("Git foreign edit does not change the binding"));
                }
                let entry = GitTreeEntry {
                    name: name.to_vec(),
                    mode,
                    oid,
                };
                if let Some(index) = previous_index {
                    // Files, executable files and symlinks use the same sort key.
                    leaf.entries[index] = entry;
                } else {
                    let key = sort_key(name, mode);
                    let index = leaf
                        .entries
                        .partition_point(|entry| sort_key(&entry.name, entry.mode) < key);
                    leaf.entries.insert(index, entry);
                }
            }
        }
        let mut tree = plan.add(Kind::Tree, &encode_tree(&leaf.entries)?)?;
        for (mut parent, child) in ancestors.into_iter().rev() {
            parent.entries[child].oid = tree;
            tree = plan.add(Kind::Tree, &encode_tree(&parent.entries)?)?;
        }
        let parent = self.commit();
        let identity = format!("{} {time} +0000", metadata.author);
        let raw = format!(
            "tree {}\nparent {}\nauthor {identity}\ncommitter {identity}\n\n{}",
            tree.hex(),
            parent.hex(),
            metadata.message
        );
        let commit = plan.add(Kind::Commit, raw.as_bytes())?;
        plan.write(&self.store)?;
        Ok(ForeignCandidate {
            parent,
            tree,
            commit,
        })
    }
}
