use super::*;
use crate::engine::{DecodedObject, GraphRecord, Limits, diff_verified_maps, verify_graph_records};
use std::{borrow::Borrow, collections::btree_map::Entry as Slot};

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
    let changes = verified_diff(roots, |id| read_record(&mut statement, id))?;
    // Recheck even these bytes when reloading. A metadata proof is not a
    // substitute for authenticating data handed to workspace materialization.
    materialize(changes, |id| {
        query_payload(&mut statement, id, |raw| {
            Ok(DecodedObject::decode(id, raw)?)
        })?
        .ok_or(Error::MissingObject(id))
    })
}

/// A shelf save has a checked base and an observed candidate in memory, but
/// no durable rows for new objects yet. Use the same workspace bounds as
/// resume, transferring the checked affected records without another copy.
pub(super) fn captured_delta(
    engine: Engine,
    before: Id,
    after: Id,
) -> Result<(Engine, Vec<Difference>)> {
    let changes = verified_diff([before, after], |id| {
        engine
            .admitted_object(id)
            .map(GraphRecord::from)
            .ok_or(Error::MissingObject(id))
    })?;
    let mut objects = engine.into_decoded_objects();
    materialize(changes, |id| {
        objects.remove(&id).ok_or(Error::MissingObject(id))
    })
}

fn verified_diff<T: Borrow<Object>>(
    [before, after]: [Id; 2],
    read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<Vec<Difference>> {
    let records = verify_workspace_roots([before, after], limits(), read)?;
    Ok(diff_verified_maps(
        before,
        after,
        MAX_FILES,
        |id| match records
            .get(&id)
            .ok_or(crate::Error::NeedObjects(id))?
            .object()
        {
            Some(Object::Map(node)) => Ok(node),
            _ => Err(crate::Error::Invalid("expected directory map".to_owned())),
        },
    )?)
}

fn materialize(
    mut changes: Vec<Difference>,
    mut read: impl FnMut(Id) -> Result<DecodedObject>,
) -> Result<(Engine, Vec<Difference>)> {
    let entries = || {
        changes
            .iter()
            .flat_map(|change| [&change.before, &change.after])
    };
    if entries().any(|entry| matches!(entry, Entry::Conflict(_))) {
        return Err(invalid("branch switch cannot move unresolved source"));
    }
    let affected = gather_closure(
        entries().filter_map(entry_ref),
        |id| {
            let row = read(id)?;
            Ok((row.encoded_len(), row))
        },
        |_, row| Ok(owning_refs(row.object())),
    )?;
    let engine = Engine::from_decoded_entries(affected, entries(), limits())?;
    check_changes(&engine, &mut changes)?;
    Ok((engine, changes))
}

fn read_record(statement: &mut rusqlite::Statement<'_>, id: Id) -> Result<GraphRecord<Object>> {
    query_payload(statement, id, |raw| {
        if id.kind == crate::BLOB_KIND {
            Ok(GraphRecord::blob(id, raw)?)
        } else {
            Ok(DecodedObject::decode(id, raw)?.into())
        }
    })?
    .ok_or(Error::MissingObject(id))
}

fn verify_workspace_roots<T: Borrow<Object>>(
    [before, after]: [Id; 2],
    bounds: Limits,
    mut read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<BTreeMap<Id, GraphRecord<T>>> {
    let mut records = BTreeMap::<Id, GraphRecord<T>>::new();
    let mut metadata_remaining = bounds.bytes;
    // Each root pays for every owning record it reaches. Sharing saves row
    // reads and hashing, not either root's budget. The union can exceed one
    // root's byte cap because we retain no blob payloads in this inventory.
    for root in std::iter::once(before).chain((before != after).then_some(after)) {
        walk_closure([root], bounds.bytes, |id| {
            let full = records.len() == bounds.objects;
            let row = match records.entry(id) {
                Slot::Occupied(slot) => slot.into_mut(),
                Slot::Vacant(_) if full => return Err(Error::Limit("closure objects")),
                Slot::Vacant(slot) => {
                    let row = read(id)?;
                    if id.kind != crate::BLOB_KIND {
                        metadata_remaining = metadata_remaining
                            .checked_sub(row.encoded_len())
                            .ok_or(Error::Limit("closure metadata bytes"))?;
                    }
                    slot.insert(row)
                }
            };
            Ok((
                row.encoded_len(),
                row.object().map_or_else(Vec::new, owning_refs),
            ))
        })?;
    }
    // Contextual verification still charges one aggregate binding and object
    // budget. Per-root accounting already bounded the distinct bytes by sum.
    let union_bounds = Limits {
        bytes: bounds
            .bytes
            .checked_mul(2)
            .ok_or(Error::Limit("closure bytes"))?,
        ..bounds
    };
    let reached = verify_graph_records([before, after], union_bounds, MAX_OBJECT_BYTES, |id| {
        records
            .get(&id)
            .map(GraphRecord::as_ref)
            .ok_or(Error::MissingObject(id))
    })?;
    if reached.len() != records.len() {
        return Err(invalid("surplus objects in decoded closure"));
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_inventory_limits_each_root_and_keeps_shared_work_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(temp.path()).unwrap();
        let mut engine = Engine::new();
        let shared = engine.blob(vec![1; 512]).unwrap();
        let old = engine.blob(vec![2; 256]).unwrap();
        let new = engine.blob(vec![3; 512]).unwrap();
        let source = |engine: &mut Engine, changed| {
            engine
                .directory(
                    [(b"kept", shared), (b"edit", changed)]
                        .map(|(name, blob)| {
                            (
                                name.to_vec(),
                                Entry::File {
                                    blob,
                                    executable: false,
                                },
                            )
                        })
                        .to_vec(),
                )
                .unwrap()
        };
        let before = source(&mut engine, old);
        let after = source(&mut engine, new);
        let selected = repo
            .commit_source(&engine, before, 0, "before")
            .unwrap()
            .after;
        repo.commit_source(&engine, after, selected.generation, "after")
            .unwrap();
        let size = |id| engine.object(id).unwrap().encode().unwrap().len();
        let before_bytes = size(before) + size(shared) + size(old);
        let after_bytes = size(after) + size(shared) + size(new);
        let union_bytes = before_bytes + after_bytes - size(shared);
        let mut statement = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")
            .unwrap();
        let bounds = Limits {
            bytes: after_bytes,
            objects: 5,
            bindings: 4,
        };
        let mut verify = |roots, bounds| {
            verify_workspace_roots(roots, bounds, |id| read_record(&mut statement, id))
        };
        let rows = verify([before, after], bounds).unwrap();
        assert!(union_bytes > bounds.bytes);
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows.values().map(GraphRecord::encoded_len).sum::<usize>(),
            union_bytes
        );
        assert!(rows[&shared].object().is_none());
        assert!(
            verify(
                [before, before],
                Limits {
                    bytes: before_bytes,
                    ..bounds
                }
            )
            .is_ok()
        );
        // The union is still under two root budgets. Cached shared bytes
        // must nevertheless count against whichever root is too big.
        assert!(union_bytes <= 2 * before_bytes);
        for roots in [[before, after], [after, before]] {
            assert!(matches!(
                verify(
                    roots,
                    Limits {
                        bytes: before_bytes,
                        ..bounds
                    }
                ),
                Err(Error::Limit("closure bytes"))
            ));
        }
        assert!(matches!(
            verify(
                [before, after],
                Limits {
                    objects: 4,
                    ..bounds
                }
            ),
            Err(Error::Limit("closure objects"))
        ));
        let err = verify(
            [before, after],
            Limits {
                bindings: 3,
                ..bounds
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("verification bindings"), "{err}");

        // Admission sees captured records not yet in the store. The same
        // owning budgets apply to that view as to recovery's stored rows.
        let admitted = verify_workspace_roots([after, before], bounds, |id| {
            engine
                .admitted_object(id)
                .map(GraphRecord::from)
                .ok_or(Error::MissingObject(id))
        })
        .unwrap();
        assert!(admitted.keys().eq(rows.keys()));
        let (captured, save) = captured_delta(engine, after, before).unwrap();
        let (retained, resumed) = retained_delta(&repo, after, before).unwrap();
        assert_eq!(save, resumed);
        assert_eq!(captured.object_count(), 2);
        assert!(captured.objects().eq(retained.objects()));
    }
}
