//! The exact Git evidence section of an AVCHIS03 history.
use super::*;
use crate::git::{GitCommit, GitOid, GitTreeHasher};
use git_bridge::{OriginSpool, StagedOrigins};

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
        if hasher.verified_tree(&mut load, native.root, false)? != original.tree {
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
        let tree = hasher.verified_tree(&mut *load, native.root, true)?;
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

pub(super) fn read(reader: &mut impl Read, hash: &mut blake3::Hasher) -> Result<StagedOrigins> {
    let count = u64::from_le_bytes(read_hashed::<8>(reader, hash)?);
    if count == 0 || count > MAX_OBJECTS as u64 {
        return Err(Error::Limit("history origin count"));
    }
    let mut spool = OriginSpool::default();
    let mut previous = None;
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
        spool.add(id, commit, &raw)?;
    }
    spool
        .finish()?
        .ok_or_else(|| invalid("missing required Git origin"))
}
