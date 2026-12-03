//! A moved directory is checked as a whole. In particular, ignored names
//! are not excluded: they would also move with the directory.
use super::*;
use crate::{
    Id, Node, Object,
    engine::{Limits, bytes_from_nibbles, visit_bindings},
    materialize,
};
use std::collections::BTreeSet;

// Preparation, staging and recovery must agree on this bound. The
// experimental schema is fenced from older builds with the smaller limit.
const MAX_BINDINGS: usize = if cfg!(feature = "experimental-large-blobs") {
    8192
} else {
    4096
};
const MAX_SIDE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct DeltaBudget {
    bindings: usize,
    // Default builds spend one shared byte budget. The experimental
    // profile separately bounds the incoming staging and displaced data.
    bytes: [usize; 2],
}

fn source_error(error: materialize::Error) -> Error {
    match error {
        materialize::Error::Source(error) => error.into(),
        error => refused("branch switch source", error),
    }
}

fn with_blob<T>(
    source: &impl RestoreSource,
    id: Id,
    use_blob: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<T> {
    source
        .with_blob(id, |bytes| Ok(use_blob(bytes)))
        .map_err(source_error)?
}

fn directory_bindings(
    source: &impl RestoreSource,
    id: Id,
    limit: usize,
) -> Result<Vec<(Vec<u8>, Entry)>> {
    let count = match source.metadata(id).map_err(source_error)? {
        Object::Map(Node::Leaf(entries)) => entries.len(),
        Object::Map(Node::Branch { count, .. }) => *count as usize,
        _ => return Err(refused("branch switch", "expected a source directory")),
    };
    if count > limit {
        return Err(crate::Error::Limit("directory bindings").into());
    }
    let mut children = Vec::with_capacity(count);
    visit_bindings(
        id,
        &[],
        |id| source.metadata(id).map_err(source_error),
        |key, entry| {
            children.push((bytes_from_nibbles(key)?, entry.clone()));
            Ok::<_, Error>(())
        },
    )?;
    Ok(children)
}

impl DeltaBudget {
    // Charge expanded occurrences, not unique CAS objects. The immutable
    // graph has already been verified with its own depth and closure bounds.
    pub(crate) fn check(
        &mut self,
        source: &impl RestoreSource,
        entry: &Entry,
        incoming: bool,
    ) -> Result<()> {
        if matches!(entry, Entry::Absent) {
            return Ok(());
        }
        if self.bindings == MAX_BINDINGS {
            return Err(crate::Error::Limit("expanded branch switch entries").into());
        }
        self.bindings += 1;
        self.visit(source, entry, incoming)
    }

    fn charge_bytes(&mut self, length: usize, incoming: bool) -> Result<()> {
        let side = usize::from(cfg!(feature = "experimental-large-blobs") && incoming);
        let remaining = MAX_SIDE_BYTES - self.bytes[side];
        if length > remaining {
            return Err(crate::Error::Limit("branch switch bytes").into());
        }
        self.bytes[side] += length;
        Ok(())
    }

    fn visit(&mut self, source: &impl RestoreSource, entry: &Entry, incoming: bool) -> Result<()> {
        match *entry {
            Entry::Directory(root) => {
                let children = directory_bindings(source, root, MAX_BINDINGS - self.bindings)?;
                // Charge siblings before descending to bound the number of
                // entries simultaneously held by the recursive walk.
                self.bindings += children.len();
                let mut spellings = BTreeSet::new();
                for (name, child) in &children {
                    if administrative(name) {
                        return Err(refused(
                            "branch switch",
                            "administrative name in moved directory",
                        ));
                    }
                    if incoming
                        && (!name.is_ascii() || !spellings.insert(name.to_ascii_lowercase()))
                    {
                        return Err(refused(
                            "branch switch",
                            "ambiguous name in incoming directory; use worktree add --branch",
                        ));
                    }
                    self.visit(source, child, incoming)?;
                }
            }
            Entry::File { blob: id, .. } | Entry::Symlink(id) => {
                let length = source.blob_len(id).map_err(source_error)?;
                self.charge_bytes(length, incoming)?;
                if incoming && matches!(entry, Entry::Symlink(_)) {
                    let supported = with_blob(source, id, |bytes| {
                        Ok(!bytes.is_empty()
                            && !bytes.contains(&0)
                            && bytes.len()
                                < if cfg!(target_os = "macos") {
                                    1024
                                } else {
                                    4096
                                })
                    })?;
                    if !supported {
                        return Err(refused("branch switch", "unsupported symlink target"));
                    }
                }
            }
            _ => return Err(refused("branch switch", "cannot move unresolved source")),
        }
        Ok(())
    }
}

impl Stage {
    pub(crate) fn write_entry(
        &self,
        name: &str,
        source: &impl RestoreSource,
        entry: &Entry,
        file_mode: u32,
    ) -> Result<Binding> {
        let context = "switch escrow";
        match *entry {
            Entry::File { blob: id, .. } => {
                return with_blob(source, id, |bytes| self.write(name, bytes, file_mode));
            }
            Entry::Symlink(id) => with_blob(source, id, |bytes| {
                checked(
                    context,
                    "create staged symlink",
                    fs::symlinkat(OsStr::from_bytes(bytes), &self.0.fd, name),
                )
            })?,
            Entry::Directory(id) => materialize::restore_checked_at(
                source,
                id,
                &self.0.fd,
                OsStr::new(name),
                Limits {
                    bindings: MAX_BINDINGS,
                    bytes: MAX_SIDE_BYTES,
                    ..Limits::default()
                },
            )
            .map_err(|e| refused(context, e))?,
            _ => return Err(refused(context, "expected a concrete source entry")),
        }
        self.binding(name)?
            .ok_or_else(|| refused(context, "staged entry disappeared"))
    }
}

pub(super) fn verify(
    parent: &Directory,
    name: &[u8],
    context: &str,
    observed: Binding,
    source: &impl RestoreSource,
    entry: &Entry,
) -> Result<()> {
    match *entry {
        Entry::File {
            blob: id,
            executable,
        } if (observed.mode & 0o100 != 0) == executable => with_blob(source, id, |bytes| {
            verify_leaf(parent, name, context, observed, bytes, false)
        }),
        Entry::Symlink(id) => with_blob(source, id, |bytes| {
            verify_leaf(parent, name, context, observed, bytes, true)
        }),
        Entry::Directory(root) => {
            let dir = open_directory(&parent.fd, name, context)?;
            if observed.id != dir.identity()
                || observed.mode != mode(&dir.opened)
                || !same_device(&dir.identity(), &parent.identity())
            {
                return Err(refused(context, "directory binding changed"));
            }
            let children = directory_bindings(source, root, MAX_BINDINGS)?;
            let actual = checked(
                context,
                "read moved directory names",
                fs::Dir::read_from(&dir.fd),
            )?;
            let mut seen = BTreeSet::new();
            for raw in actual {
                let raw = checked(context, "read moved directory entry", raw)?;
                let name = raw.file_name().to_bytes();
                if name == b"." || name == b".." {
                    continue;
                }
                if children
                    .binary_search_by(|(expected, _)| expected.as_slice().cmp(name))
                    .is_err()
                    || !seen.insert(name.to_vec())
                {
                    return Err(refused(
                        context,
                        format!(
                            "untracked or unexpected entry {} in moved directory; preserve your local edits",
                            name.escape_ascii()
                        ),
                    ));
                }
            }
            if seen.len() != children.len() {
                return Err(refused(
                    context,
                    "moved directory has missing entries; preserve your local edits",
                ));
            }
            for (child, value) in &children {
                let child_context = format!("{context}/{}", child.escape_ascii());
                let found = binding(&dir, child, &child_context, false)?
                    .ok_or_else(|| refused(&child_context, "directory entry disappeared"))?;
                verify(&dir, child, &child_context, found, source, value)?;
            }
            require_same(&dir.opened, &stat(&dir.fd, context)?, context)?;
            require_same(
                &dir.opened,
                &Stat::from(
                    lstat(&parent.fd, OsStr::from_bytes(name), context)?,
                    context,
                )?,
                context,
            )
        }
        _ => Err(refused(
            context,
            "file mode or type has local edits; preserve your edits before switching",
        )),
    }
}

fn mode(st: &Stat) -> u32 {
    u32::from_le_bytes(st.0[16..20].try_into().expect("fixed stat mode")) & 0o777
}

#[test]
fn expanded_byte_budget_counts_each_occurrence_and_fences_both_sides() {
    let mut engine = crate::engine::Engine::new();
    let blob = engine.blob(vec![0]).unwrap();
    let file = Entry::File {
        blob,
        executable: false,
    };
    let tree = Entry::Directory(
        engine
            .directory(vec![
                (b"a".to_vec(), file.clone()),
                (b"b".to_vec(), file.clone()),
            ])
            .unwrap(),
    );
    let exceeded = |result| {
        assert!(matches!(
            result,
            Err(Error::Source(crate::Error::Limit("branch switch bytes")))
        ));
    };
    let mut budget = DeltaBudget::default();
    budget.charge_bytes(MAX_SIDE_BYTES - 1, false).unwrap();
    exceeded(budget.check(&engine, &tree, false));
    if cfg!(feature = "experimental-large-blobs") {
        budget.charge_bytes(MAX_SIDE_BYTES - 2, true).unwrap();
        budget.check(&engine, &tree, true).unwrap();
        exceeded(budget.check(&engine, &file, true));
    }
    exceeded(budget.check(&engine, &file, false));
    exceeded(budget.check(&engine, &file, true));
}

#[test]
fn repeated_directory_maps_consume_the_shared_expanded_budget() {
    let mut engine = crate::engine::Engine::new();
    let mut tree = Entry::Directory(engine.empty().unwrap());
    for _ in 1..MAX_BINDINGS.ilog2() {
        tree = Entry::Directory(
            engine
                .directory(vec![(b"a".to_vec(), tree.clone()), (b"b".to_vec(), tree)])
                .unwrap(),
        );
    }
    let mut budget = DeltaBudget::default();
    budget.check(&engine, &tree, true).unwrap();
    assert_eq!(budget.bindings, MAX_BINDINGS - 1);
    let empty = Entry::Directory(engine.empty().unwrap());
    budget.check(&engine, &empty, false).unwrap();
    assert!(matches!(
        budget.check(&engine, &empty, true),
        Err(Error::Source(crate::Error::Limit(
            "expanded branch switch entries"
        )))
    ));
}
