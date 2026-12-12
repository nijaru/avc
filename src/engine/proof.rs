//! Shape-preserving proofs do not put partial objects in the complete Engine.
use super::{
    Engine, Entry, Error, Id, Node, Object, Result, Structure, invalid, nibbles, validate_nonempty,
};
use crate::{BLOB_KIND, CONFLICT_KIND, DecodeLimits, MAP_BRANCH_KIND, MAP_LEAF_KIND};
use std::collections::{BTreeMap, btree_map::Entry as SlotEntry};

/// A replacement relative to a proven binding. The expected entry is
/// independent of the proof so a refreshed route cannot hide a stale edit.
pub struct VerifiedFileEdit<'a> {
    pub proof: &'a VerifiedFilePath,
    pub expected: &'a Entry,
    pub bytes: &'a [u8],
    pub executable: bool,
}

// A v1 map leaf bounds the size of either map kind: count plus at most 32
// packed 510-nibble suffixes (with lengths) and 35-byte entry descriptors.
const MAX_MAP_PAYLOAD: usize = 1 + 32 * (2 + 255 + 35);

/// A verified route to one regular/executable file. The proof authenticates
/// this binding relative to the supplied pin, not the pin or its full closure.
/// A caller relying on canonical candidate roots must pin a fully validated base.
pub struct VerifiedFilePath {
    base: Id,
    entry: Entry,
    route: Vec<Frame>,
}

/// Exact proposed root relative to a verified base pin, not proof that its
/// off-path dependencies are valid, available, or durably retained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConditionalFileRoot {
    base: Id,
    root: Id,
}

impl ConditionalFileRoot {
    pub fn base(self) -> Id {
        self.base
    }

    pub fn root(self) -> Id {
        self.root
    }
}

impl Engine {
    /// Collect only the canonical map payloads along the route to an existing
    /// file, in traversal order. Does not include either file or sibling blob
    /// bytes. Nodes can reveal sibling bindings; this is not an ACL boundary.
    pub fn prove_file_path(&self, root: Id, path: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let (entry, payloads) = self.path_witness(root, path)?;
        require_file(&entry)?;
        Ok(payloads)
    }

    /// Collect the canonical route to the first missing component. A
    /// conflict or a non-directory ancestor is not an absence witness.
    /// Map nodes may disclose sibling bindings.
    pub fn prove_absent_path(&self, root: Id, path: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
        let (entry, payloads) = self.path_witness(root, path)?;
        require_absence(&entry)?;
        Ok(payloads)
    }

    fn path_witness(&self, root: Id, path: &[Vec<u8>]) -> Result<(Entry, Vec<Vec<u8>>)> {
        self.root(root)?;
        let mut payloads = Vec::new();
        let entry = trace(
            root,
            path,
            |id| {
                let node = self.node(id)?;
                payloads.push(self.object(id)?.encode()?);
                Ok::<_, Error>(node.clone())
            },
            |_| {},
            PathRead::Proof,
        )?;
        Ok((entry, payloads))
    }
}

/// Verify that at least one component is absent against an independent source
/// pin. This does not attest the full map context or authorize an insertion.
/// A truncated or surplus route is not a proof.
pub fn verify_absent_path(base: Id, path: &[Vec<u8>], payloads: &[Vec<u8>]) -> Result<()> {
    let (entry, _) = verify_witness(base, path, payloads)?;
    require_absence(&entry)
}

impl VerifiedFilePath {
    /// Match each proof node to its typed hash along the exact path, starting
    /// at an independently obtained base pin. This verifies the binding, not
    /// the referenced file bytes. There is no wire framing. Absent paths,
    /// conflicts and non-file targets are unsupported.
    pub fn verify(base: Id, path: &[Vec<u8>], payloads: &[Vec<u8>]) -> Result<Self> {
        let (entry, route) = verify_witness(base, path, payloads)?;
        require_file(&entry)?;
        Ok(Self { base, entry, route })
    }

    pub fn entry(&self) -> &Entry {
        &self.entry
    }

    /// Replace only the exact witnessed file (including its mode). The change
    /// preserves every key, radix count and prefix, and all source path bounds.
    /// A complete holder still needs to verify the resulting owning closure.
    pub fn replace(
        &self,
        expected: &Entry,
        bytes: &[u8],
        executable: bool,
    ) -> Result<ConditionalFileRoot> {
        Self::replace_batch(&[VerifiedFileEdit {
            proof: self,
            expected,
            bytes,
            executable,
        }])
    }

    /// Combine distinct existing files from one pinned source, without
    /// needing any sibling payloads. No partial result is returned on failure.
    pub fn replace_batch(edits: &[VerifiedFileEdit<'_>]) -> Result<ConditionalFileRoot> {
        let first = edits.first().ok_or_else(|| invalid("empty file batch"))?;
        let base = first.proof.base;
        // Index occurrences by parent and slot, never by map ID: two directories
        // can share their entire immutable subtree and receive different edits.
        let mut nodes = vec![Pending::new(&first.proof.route[0].node)];
        for edit in edits {
            if edit.proof.base != base || edit.expected != edit.proof.entry() {
                return Err(Error::Stale);
            }
            let (last, ancestors) = edit.proof.route.split_last().expect("verified file route");
            let mut index = 0;
            for (frame, next) in ancestors.iter().zip(&edit.proof.route[1..]) {
                let fresh = nodes.len();
                match nodes[index].changes.entry(frame.slot) {
                    SlotEntry::Occupied(slot) => {
                        let Change::Child(child) = slot.get() else {
                            return Err(invalid("overlapping file replacements"));
                        };
                        index = *child;
                    }
                    SlotEntry::Vacant(slot) => {
                        slot.insert(Change::Child(fresh));
                        nodes.push(Pending::new(&next.node));
                        index = fresh;
                    }
                }
            }
            let value = Entry::File {
                blob: Id::hash(BLOB_KIND, edit.bytes)?,
                executable: edit.executable,
            };
            if nodes[index]
                .changes
                .insert(last.slot, Change::File(value))
                .is_some()
            {
                return Err(invalid("duplicate file replacement"));
            }
        }
        // Children were allocated after parents. Rebuild each touched map
        // exactly once, without recursion on long directory/radix paths.
        let mut ids = vec![base; nodes.len()];
        for (index, pending) in nodes.into_iter().enumerate().rev() {
            let mut node = pending.original.clone();
            for (slot, change) in pending.changes {
                let value = match change {
                    Change::Child(child) => Entry::Directory(ids[child]),
                    Change::File(value) => value,
                };
                match (&mut node, slot, value) {
                    (Node::Leaf(entries), Slot::Leaf(i), value) => entries[i].1 = value,
                    (Node::Branch { terminal, .. }, Slot::Terminal, value) => {
                        *terminal = Some(value)
                    }
                    (Node::Branch { children, .. }, Slot::Child(i), Entry::Directory(id)) => {
                        children.insert(i, id);
                    }
                    _ => return Err(invalid("inconsistent file routes")),
                }
            }
            ids[index] = Object::Map(node).id()?;
        }
        Ok(ConditionalFileRoot { base, root: ids[0] })
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Slot {
    Leaf(usize),
    Terminal,
    Child(u8),
}

struct Frame {
    node: Node,
    slot: Slot,
}

enum Change {
    Child(usize),
    File(Entry),
}

struct Pending<'a> {
    original: &'a Node,
    changes: BTreeMap<Slot, Change>,
}

impl<'a> Pending<'a> {
    fn new(original: &'a Node) -> Self {
        Self {
            original,
            changes: BTreeMap::new(),
        }
    }
}

fn verify_witness(base: Id, path: &[Vec<u8>], payloads: &[Vec<u8>]) -> Result<(Entry, Vec<Frame>)> {
    let mut payloads = payloads.iter();
    let mut route = Vec::new();
    let entry = trace(
        base,
        path,
        |id| {
            let bytes = payloads.next().ok_or(Error::NeedObjects(id))?;
            decode_path_node(id, bytes)
        },
        |frame| route.push(frame),
        PathRead::Proof,
    )?;
    if payloads.next().is_some() {
        return Err(invalid("surplus map nodes in path proof"));
    }
    Ok((entry, route))
}

pub(crate) fn decode_path_node(id: Id, bytes: &[u8]) -> Result<Node> {
    let limits = DecodeLimits {
        max_payload_bytes: MAX_MAP_PAYLOAD,
    };
    let Object::Map(node) = Object::decode_with_limits(id, bytes, limits)? else {
        return Err(invalid("path proof requires map nodes"));
    };
    Ok(node)
}

/// Read one binding relative to an admitted root. The loader must verify each
/// requested node by exact ID; this does not establish full root custody.
pub(crate) fn read_path_scoped<E: From<Error>>(
    base: Id,
    path: &[Vec<u8>],
    load: impl FnMut(Id) -> std::result::Result<Node, E>,
) -> std::result::Result<Entry, E> {
    trace(base, path, load, |_| {}, PathRead::Proof)
}

/// Compare authored path bindings, not file bytes. An ordinary non-map
/// ancestor cannot contain descendants; a conflict leaves them unknown.
pub(crate) fn read_history_binding<E: From<Error>>(
    base: Id,
    path: &[Vec<u8>],
    load: impl FnMut(Id) -> std::result::Result<Node, E>,
) -> std::result::Result<Entry, E> {
    trace(base, path, load, |_| {}, PathRead::History)
}

#[derive(Clone, Copy)]
enum PathRead {
    Proof,
    History,
}

fn trace<E: From<Error>>(
    base: Id,
    path: &[Vec<u8>],
    mut load: impl FnMut(Id) -> std::result::Result<Node, E>,
    mut observe: impl FnMut(Frame),
    read: PathRead,
) -> std::result::Result<Entry, E> {
    validate_nonempty(path)?;
    let mut map = base;
    for (index, name) in path.iter().enumerate() {
        let nibbles = nibbles(name);
        let mut key = nibbles.as_slice();
        // Every branch-to-child edge consumes at least one nibble. Together
        // with path bounds this bounds the proof independently of tree width.
        let entry = loop {
            match map.kind {
                MAP_LEAF_KIND | MAP_BRANCH_KIND => {}
                CONFLICT_KIND => return Err(Error::Conflict(map).into()),
                _ => return Err(invalid("path proof requires a map root").into()),
            }
            let node = load(map)?;
            let (slot, entry) = match &node {
                Node::Leaf(entries) => {
                    let Ok(index) =
                        entries.binary_search_by(|(suffix, _)| suffix.as_slice().cmp(key))
                    else {
                        return Ok(Entry::Absent);
                    };
                    (Slot::Leaf(index), entries[index].1.clone())
                }
                Node::Branch {
                    prefix,
                    terminal,
                    children,
                    ..
                } => {
                    let Some(remaining) = key.strip_prefix(prefix.as_slice()) else {
                        return Ok(Entry::Absent);
                    };
                    if let Some((&slot, suffix)) = remaining.split_first() {
                        let Some(&child) = children.get(&slot) else {
                            return Ok(Entry::Absent);
                        };
                        map = child;
                        key = suffix;
                        observe(Frame {
                            node,
                            slot: Slot::Child(slot),
                        });
                        continue;
                    }
                    let Some(entry) = terminal.clone() else {
                        return Ok(Entry::Absent);
                    };
                    (Slot::Terminal, entry)
                }
            };
            observe(Frame { node, slot });
            break entry;
        };
        let at_target = index + 1 == path.len();
        match entry {
            Entry::Conflict(id) if !at_target || matches!(read, PathRead::Proof) => {
                return Err(Error::Conflict(id).into());
            }
            _ if at_target => return Ok(entry),
            Entry::Directory(id) => map = id,
            _ if matches!(read, PathRead::History) => return Ok(Entry::Absent),
            _ => return Err(invalid("non-directory ancestor").into()),
        }
    }
    unreachable!("nonempty path returns at final component")
}

fn require_file(entry: &Entry) -> Result<()> {
    if matches!(entry, Entry::File { .. }) {
        Ok(())
    } else {
        Err(invalid(
            "file proof requires an existing file at the exact path",
        ))
    }
}

fn require_absence(entry: &Entry) -> Result<()> {
    if *entry == Entry::Absent {
        Ok(())
    } else {
        Err(invalid("absence proof requires a missing path component"))
    }
}
