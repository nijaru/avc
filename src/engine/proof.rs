//! Shape-preserving proofs do not put partial objects in the complete Engine.
use super::{Engine, Entry, Error, Id, Node, Object, Result, invalid, nibbles, validate_nonempty};
use crate::{BLOB_KIND, CONFLICT_KIND, DecodeLimits, MAP_BRANCH_KIND, MAP_LEAF_KIND};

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
        self.root(root)?;
        let mut payloads = Vec::new();
        trace(root, path, |id| {
            let object = self.object(id)?;
            let Object::Map(node) = object else {
                return Err(invalid("file proof requires map nodes"));
            };
            payloads.push(object.encode()?);
            Ok(node.clone())
        })?;
        Ok(payloads)
    }
}

impl VerifiedFilePath {
    /// Match each proof node to its typed hash along the exact path, starting
    /// at an independently obtained base pin. This verifies the binding, not
    /// the referenced file bytes. There is no wire framing. Absent paths,
    /// conflicts and non-file targets are unsupported.
    pub fn verify(base: Id, path: &[Vec<u8>], payloads: &[Vec<u8>]) -> Result<Self> {
        let mut payloads = payloads.iter();
        let (entry, route) = trace(base, path, |id| {
            let bytes = payloads.next().ok_or(Error::NeedObjects(id))?;
            let limits = DecodeLimits {
                max_payload_bytes: MAX_MAP_PAYLOAD,
            };
            let Object::Map(node) = Object::decode_with_limits(id, bytes, limits)? else {
                return Err(invalid("file proof requires map nodes"));
            };
            Ok(node)
        })?;
        if payloads.next().is_some() {
            return Err(invalid("surplus map nodes in file proof"));
        }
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
        if expected != &self.entry {
            return Err(Error::Stale);
        }
        let mut value = Entry::File {
            blob: Id::hash(BLOB_KIND, bytes)?,
            executable,
        };
        for frame in self.route.iter().rev() {
            value = Entry::Directory(frame.replace(value)?);
        }
        let Entry::Directory(root) = value else {
            unreachable!("verified nonempty file route")
        };
        Ok(ConditionalFileRoot {
            base: self.base,
            root,
        })
    }
}

#[derive(Clone, Copy)]
enum Slot {
    Leaf(usize),
    Terminal,
    Child(u8),
}

struct Frame {
    node: Node,
    slot: Slot,
}

impl Frame {
    fn replace(&self, value: Entry) -> Result<Id> {
        let mut node = self.node.clone();
        match (&mut node, self.slot, value) {
            (Node::Leaf(entries), Slot::Leaf(index), value) => entries[index].1 = value,
            (Node::Branch { terminal, .. }, Slot::Terminal, value) => *terminal = Some(value),
            (Node::Branch { children, .. }, Slot::Child(slot), Entry::Directory(id)) => {
                children.insert(slot, id);
            }
            _ => unreachable!("route slots are derived from these nodes"),
        }
        Object::Map(node).id()
    }
}

fn trace(
    base: Id,
    path: &[Vec<u8>],
    mut load: impl FnMut(Id) -> Result<Node>,
) -> Result<(Entry, Vec<Frame>)> {
    validate_nonempty(path)?;
    let mut map = base;
    let mut route = Vec::new();
    for (index, name) in path.iter().enumerate() {
        let nibbles = nibbles(name);
        let mut key = nibbles.as_slice();
        // Every branch-to-child edge consumes at least one nibble. Together
        // with path bounds this bounds the proof independently of tree width.
        let entry = loop {
            match map.kind {
                MAP_LEAF_KIND | MAP_BRANCH_KIND => {}
                CONFLICT_KIND => return Err(Error::Conflict(map)),
                _ => return Err(invalid("file proof requires a map root")),
            }
            let node = load(map)?;
            let (slot, entry) = match &node {
                Node::Leaf(entries) => {
                    let index = entries
                        .binary_search_by(|(suffix, _)| suffix.as_slice().cmp(key))
                        .map_err(|_| missing_file())?;
                    (Slot::Leaf(index), entries[index].1.clone())
                }
                Node::Branch {
                    prefix,
                    terminal,
                    children,
                    ..
                } => {
                    let remaining = key
                        .strip_prefix(prefix.as_slice())
                        .ok_or_else(missing_file)?;
                    if let Some((&slot, suffix)) = remaining.split_first() {
                        map = *children.get(&slot).ok_or_else(missing_file)?;
                        key = suffix;
                        route.push(Frame {
                            node,
                            slot: Slot::Child(slot),
                        });
                        continue;
                    }
                    (Slot::Terminal, terminal.clone().ok_or_else(missing_file)?)
                }
            };
            route.push(Frame { node, slot });
            break entry;
        };
        match entry {
            Entry::File { .. } if index + 1 == path.len() => return Ok((entry, route)),
            Entry::Directory(id) if index + 1 < path.len() => map = id,
            Entry::Conflict(id) => return Err(Error::Conflict(id)),
            _ => return Err(missing_file()),
        }
    }
    unreachable!("nonempty path returns at final component")
}

fn missing_file() -> Error {
    invalid("file proof requires an existing file at the exact path")
}
