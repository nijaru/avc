use super::*;
use crate::engine::{DecodedObject, GraphRecord, diff_verified_maps, verify_graph_records};

/// Check the full retained union before trusting an equal tree or blob ID.
/// Then load owning bytes only for the entries that will move. This engine
/// contains complete affected subtrees, not either full workspace root.
pub(super) fn retained_delta(
    repo: &Repository,
    before: Id,
    after: Id,
) -> Result<(Engine, Vec<Difference>)> {
    repo.ensure_idle()?;
    let roots = [before, after];
    let mut statement = repo
        .connection
        .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let records = gather_closure(
        roots,
        |id| {
            query_payload(&mut statement, id, |raw| {
                let checked: GraphRecord<Object> = if id.kind == crate::BLOB_KIND {
                    GraphRecord::blob(id, raw)?
                } else {
                    DecodedObject::decode(id, raw)?.into()
                };
                Ok((raw.len(), checked))
            })?
            .ok_or(Error::MissingObject(id))
        },
        |_, row| Ok(row.object().map_or_else(Vec::new, owning_refs)),
    )?;
    let reached = verify_graph_records(roots, limits(), MAX_OBJECT_BYTES, |id| {
        records
            .get(&id)
            .map(GraphRecord::as_ref)
            .ok_or(Error::MissingObject(id))
    })?;
    if reached.len() != records.len() {
        return Err(invalid("surplus objects in decoded closure"));
    }
    let mut changes = diff_verified_maps(before, after, MAX_FILES, |id| {
        match records
            .get(&id)
            .ok_or(crate::Error::NeedObjects(id))?
            .object()
        {
            Some(Object::Map(node)) => Ok(node),
            _ => Err(crate::Error::Invalid("expected directory map".to_owned())),
        }
    })?;
    drop(reached);
    drop(records);

    let entries = || {
        changes
            .iter()
            .flat_map(|change| [&change.before, &change.after])
    };
    if entries().any(|entry| matches!(entry, Entry::Conflict(_))) {
        return Err(invalid("branch switch cannot move unresolved source"));
    }
    // Recheck even these bytes when reloading. A metadata proof is not a
    // substitute for authenticating data handed to workspace materialization.
    let affected = gather_closure(
        entries().filter_map(entry_ref),
        |id| {
            query_payload(&mut statement, id, |raw| {
                Ok((raw.len(), DecodedObject::decode(id, raw)?))
            })?
            .ok_or(Error::MissingObject(id))
        },
        |_, row| Ok(owning_refs(row.object())),
    )?;
    let engine = Engine::from_decoded_entries(affected, entries(), limits())?;
    check_changes(&engine, &mut changes)?;
    Ok((engine, changes))
}
