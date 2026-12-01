//! The exact Git evidence section of an AVCHIS03 history.
use super::*;
use crate::git::{GitCommit, GitOid, GitTreeHasher};
use std::io::BufWriter;

type Claims = BTreeMap<Id, (GitOid, [u8; 32])>;

pub(super) fn decoded(
    connection: &Connection,
    id: Id,
    native: &Revision,
    scope: Option<&OriginScope>,
) -> Result<GitCommit> {
    let origin = git_bridge::read_origin(connection, id, native, scope)?
        .ok_or_else(|| invalid("missing required Git origin"))?;
    let decoded = GitCommit::decode(origin.commit, origin.raw_commit)?;
    if decoded.tree != origin.tree || decoded.parents != origin.parents {
        return Err(invalid(
            "retained Git origin fields do not match original commit",
        ));
    }
    Ok(decoded)
}

pub(super) fn qualify(
    ids: &BTreeSet<Id>,
    mut load: impl FnMut(Id) -> Result<Object>,
    mut read_origin: impl FnMut(Id, &Revision) -> Result<GitCommit>,
) -> Result<Claims> {
    let mut claims = BTreeMap::new();
    let mut continuations = Vec::new();
    let mut hasher = GitTreeHasher::history();
    for &id in ids {
        let Object::Revision(native) = load(id)? else {
            return Err(invalid("origin revision kind"));
        };
        let original = read_origin(id, &native)?;
        git_bridge::verify_imported_revision(id, &native, &original)?;
        if hasher.history_tree(&mut load, native.root, false)? != original.tree {
            return Err(invalid("Git origin does not match original source tree"));
        }
        if !native.parents.is_empty() {
            continuations.push((id, original.parents));
        }
        claims.insert(id, (original.oid, *blake3::hash(&original.raw).as_bytes()));
    }
    // Wire order is by ID, not ancestry. All exact imported projections are
    // known before checking any continuation's owning parent.
    let mut projected = claims
        .iter()
        .map(|(&id, &(commit, _))| (id, commit))
        .collect();
    for (id, parents) in continuations {
        let Object::Revision(native) = load(id)? else {
            return Err(invalid("Git import requires a revision"));
        };
        let [parent] = native.parents.as_slice() else {
            return Err(invalid(
                "Git continuation requires the exact projected sole parent",
            ));
        };
        let oid = project_parent(&mut load, *parent, &mut projected, &mut hasher)?;
        git_bridge::verify_projected_parents(&native, &parents, &[oid])?;
    }
    Ok(claims)
}

fn project_parent(
    load: &mut impl FnMut(Id) -> Result<Object>,
    tip: Id,
    projected: &mut BTreeMap<Id, GitOid>,
    hasher: &mut GitTreeHasher,
) -> Result<GitOid> {
    let mut pending = vec![(tip, false)];
    while let Some((id, finish)) = pending.pop() {
        if projected.contains_key(&id) {
            continue;
        }
        let Object::Revision(native) = load(id)? else {
            return Err(invalid("Git projection requires revisions"));
        };
        if !finish {
            pending.push((id, true));
            pending.extend(native.parents.iter().map(|&id| (id, false)));
            continue;
        }
        let parents = native
            .parents
            .iter()
            .map(|id| projected[id])
            .collect::<Vec<_>>();
        let tree = hasher.history_tree(&mut *load, native.root, true)?;
        projected.insert(
            id,
            crate::git::project_native_commit(id, &native, tree, &parents)?,
        );
    }
    Ok(projected[&tip])
}

pub(super) fn write(
    writer: &mut impl Write,
    hash: &mut blake3::Hasher,
    claims: Claims,
    connection: &Connection,
) -> Result<()> {
    if claims.is_empty() {
        return Ok(());
    }
    write_hashed(writer, hash, &(claims.len() as u64).to_le_bytes())?;
    for (id, (commit, digest)) in claims {
        let native = history::read_revision(connection, id)?;
        let record = decoded(connection, id, &native, None)?;
        if record.oid != commit || *blake3::hash(&record.raw).as_bytes() != digest {
            return Err(invalid("Git origin changed after verification"));
        }
        write_hashed(writer, hash, &id.to_bytes()?)?;
        write_hashed(writer, hash, &commit.to_bytes())?;
        write_hashed(writer, hash, &(record.raw.len() as u64).to_le_bytes())?;
        write_hashed(writer, hash, &record.raw)?;
    }
    Ok(())
}

struct Slot {
    commit: GitOid,
    offset: u64,
    length: usize,
    digest: [u8; 32],
}

pub(super) struct Staged {
    file: File,
    slots: BTreeMap<Id, Slot>,
}

impl Staged {
    pub(super) fn read(reader: &mut impl Read, hash: &mut blake3::Hasher) -> Result<Self> {
        let count = u64::from_le_bytes(read_hashed::<8>(reader, hash)?);
        if count == 0 || count > MAX_OBJECTS as u64 {
            return Err(Error::Limit("history origin count"));
        }
        let mut file = BufWriter::new(tempfile::tempfile()?);
        let mut slots = BTreeMap::new();
        let mut previous = None;
        let mut offset = 0;
        for _ in 0..count {
            let id = Id::from_bytes(&read_hashed::<33>(reader, hash)?)?;
            if id.kind != crate::REVISION_KIND || previous.is_some_and(|p| p >= id) {
                return Err(invalid("history origins must be sorted unique revisions"));
            }
            previous = Some(id);
            let commit = GitOid::from_bytes(&read_hashed::<21>(reader, hash)?)?;
            let length = bounded_length(u64::from_le_bytes(read_hashed::<8>(reader, hash)?))?;
            let mut raw = vec![0; length];
            reader.read_exact(&mut raw)?;
            hash.update(&raw);
            let digest = *blake3::hash(&raw).as_bytes();
            file.write_all(&raw)?;
            slots.insert(
                id,
                Slot {
                    commit,
                    offset,
                    length,
                    digest,
                },
            );
            offset += length as u64;
        }
        Ok(Self {
            file: file.into_inner().map_err(|e| e.into_error())?,
            slots,
        })
    }

    pub(super) fn require_exact(&self, ids: &BTreeSet<Id>) -> Result<()> {
        if self.slots.keys().any(|id| !ids.contains(id)) {
            return Err(invalid("unexpected origin or noncanonical origin order"));
        }
        if self.slots.len() != ids.len() {
            return Err(invalid("missing required Git origin"));
        }
        Ok(())
    }

    pub(super) fn commit(&mut self, id: Id) -> Result<GitCommit> {
        let slot = self
            .slots
            .get(&id)
            .ok_or_else(|| invalid("missing required Git origin"))?;
        let raw = history_stream::read_at(&mut self.file, slot.offset, slot.length)?;
        if *blake3::hash(&raw).as_bytes() != slot.digest {
            return Err(invalid("staged Git origin changed after reading"));
        }
        GitCommit::decode(slot.commit, raw)
    }

    pub(super) fn scope(&self) -> Result<OriginScope> {
        OriginScope::from_claims(
            self.slots
                .iter()
                .map(|(&id, slot)| (id, slot.commit, slot.digest)),
        )
    }

    fn origin(&mut self, id: Id) -> Result<GitOrigin> {
        let commit = self.commit(id)?;
        Ok(GitOrigin {
            revision: id,
            commit: commit.oid,
            tree: commit.tree,
            parents: commit.parents,
            raw_commit: commit.raw,
        })
    }

    // Run before inserting any new objects, under the same writer lock.
    pub(super) fn missing(&mut self, connection: &Connection) -> Result<Vec<Id>> {
        let ids = self.slots.keys().copied().collect::<Vec<_>>();
        let mut missing = Vec::new();
        for id in ids {
            if git_bridge::origin_missing(connection, &self.origin(id)?)? {
                missing.push(id);
            }
        }
        Ok(missing)
    }

    pub(super) fn install(&mut self, connection: &Connection, missing: Vec<Id>) -> Result<()> {
        for id in missing {
            git_bridge::insert_origin(connection, &self.origin(id)?)?;
        }
        Ok(())
    }
}
