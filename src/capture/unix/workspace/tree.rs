//! A moved directory is checked as a whole. In particular, ignored names
//! are not excluded: they would also move with the directory.
use super::*;
use crate::{Id, Object, engine::Limits};
use std::collections::BTreeSet;

// Preparation, staging and recovery must agree on this bound. The
// experimental schema is fenced from older builds with the smaller limit.
const MAX_BINDINGS: usize = if cfg!(feature = "experimental-large-blobs") {
    8192
} else {
    4096
};
const MAX_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct DeltaBudget {
    bindings: usize,
    bytes: usize,
}

fn blob(engine: &Engine, id: Id) -> Result<&[u8]> {
    match engine.object(id)? {
        Object::Blob(bytes) => Ok(bytes),
        _ => Err(refused("branch switch", "expected a source blob")),
    }
}

impl DeltaBudget {
    // Charge expanded occurrences, not unique CAS objects. The immutable
    // graph has already been verified with its own depth and closure bounds.
    pub(crate) fn check(&mut self, engine: &Engine, entry: &Entry, incoming: bool) -> Result<()> {
        if matches!(entry, Entry::Absent) {
            return Ok(());
        }
        if self.bindings == MAX_BINDINGS {
            return Err(crate::Error::Limit("expanded branch switch entries").into());
        }
        self.bindings += 1;
        self.visit(engine, entry, incoming)
    }

    fn visit(&mut self, engine: &Engine, entry: &Entry, incoming: bool) -> Result<()> {
        match *entry {
            Entry::Directory(root) => {
                let children =
                    engine.list_directory_with_limit(root, MAX_BINDINGS - self.bindings)?;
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
                    self.visit(engine, child, incoming)?;
                }
            }
            Entry::File { blob: id, .. } | Entry::Symlink(id) => {
                let bytes = blob(engine, id)?;
                self.bytes = self
                    .bytes
                    .checked_add(bytes.len())
                    .ok_or(crate::Error::Limit("branch switch bytes"))?;
                if self.bytes > MAX_BYTES {
                    return Err(crate::Error::Limit("branch switch bytes").into());
                }
                if incoming
                    && matches!(entry, Entry::Symlink(_))
                    && (bytes.is_empty()
                        || bytes.contains(&0)
                        || bytes.len()
                            >= if cfg!(target_os = "macos") {
                                1024
                            } else {
                                4096
                            })
                {
                    return Err(refused("branch switch", "unsupported symlink target"));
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
        engine: &Engine,
        entry: &Entry,
        file_mode: u32,
    ) -> Result<Binding> {
        let context = "switch escrow";
        match *entry {
            Entry::File { blob: id, .. } => return self.write(name, blob(engine, id)?, file_mode),
            Entry::Symlink(id) => checked(
                context,
                "create staged symlink",
                fs::symlinkat(OsStr::from_bytes(blob(engine, id)?), &self.0.fd, name),
            )?,
            Entry::Directory(id) => crate::materialize::restore_at(
                engine,
                id,
                &self.0.fd,
                OsStr::new(name),
                Limits {
                    bindings: MAX_BINDINGS,
                    bytes: MAX_BYTES,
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
    engine: &Engine,
    entry: &Entry,
) -> Result<()> {
    match *entry {
        Entry::File {
            blob: id,
            executable,
        } if (observed.mode & 0o100 != 0) == executable => {
            verify_leaf(parent, name, context, observed, blob(engine, id)?, false)
        }
        Entry::Symlink(id) => verify_leaf(parent, name, context, observed, blob(engine, id)?, true),
        Entry::Directory(root) => {
            let dir = open_directory(&parent.fd, name, context)?;
            if observed.id != dir.identity()
                || observed.mode != mode(&dir.opened)
                || !same_device(&dir.identity(), &parent.identity())
            {
                return Err(refused(context, "directory binding changed"));
            }
            let children = engine.list_directory_with_limit(root, MAX_BINDINGS)?;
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
                verify(&dir, child, &child_context, found, engine, value)?;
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

#[cfg(test)]
#[test]
fn repeated_directory_maps_consume_the_shared_expanded_budget() {
    let mut engine = Engine::new();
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
