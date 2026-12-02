use super::*;
use crate::engine::{
    DecodedObject, GraphRecord, Limits, MergeBudget, Merged, diff_verified_maps,
    merge_graph_records, verify_source_records,
};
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
    let changes = verified_diff(roots, |id| read_graph_record(&mut statement, id))?;
    // Recheck even these bytes when reloading. A metadata proof is not a
    // substitute for authenticating data handed to workspace materialization.
    materialize(changes, |id| read_decoded(&mut statement, id))
}

fn read_decoded(statement: &mut rusqlite::Statement<'_>, id: Id) -> Result<DecodedObject> {
    query_payload(statement, id, |raw| Ok(DecodedObject::decode(id, raw)?))?
        .ok_or(Error::MissingObject(id))
}

pub(super) struct ComposedShelf {
    pub merged: Merged,
    before: Id,
    bounds: Limits,
    retained: BTreeMap<Id, GraphRecord<Object>>,
    generated: BTreeMap<Id, DecodedObject>,
}

pub(super) fn compose_shelf(
    repo: &Repository,
    roots: [Id; 3],
    bounds: Limits,
) -> Result<ComposedShelf> {
    repo.ensure_idle()?;
    let mut statement = repo
        .connection
        .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let retained = workspace_inventory(roots, bounds, |id| read_graph_record(&mut statement, id))?;
    // No generated overlay is available while authenticating retained inputs.
    let (merged, generated) = merge_graph_records(
        roots,
        &retained,
        bounds,
        MAX_OBJECT_BYTES,
        MergeBudget::default(),
        |id| read_decoded(&mut statement, id),
    )?;
    Ok(ComposedShelf {
        merged,
        before: roots[1],
        bounds,
        retained,
        generated,
    })
}

pub(super) struct ShelfMove {
    pub basis: Id,
    pub root: Id,
    pub engine: Engine,
    pub changes: Vec<Difference>,
    pub records: Vec<(Id, Vec<u8>)>,
}

impl ComposedShelf {
    fn qualify(&self) -> Result<WorkspaceInventory<&Object, 2>> {
        let checked = verify_workspace_roots([self.before, self.merged.root], self.bounds, |id| {
            self.retained
                .get(&id)
                .map(GraphRecord::as_ref)
                .or_else(|| self.generated.get(&id).map(GraphRecord::from))
                .ok_or(Error::MissingObject(id))
        })?;
        if checked.unresolved != [false, self.merged.unresolved] {
            return Err(invalid("unexpected conflicts in shelf source"));
        }
        Ok(checked)
    }

    fn prepare_records(
        &self,
        repo: &Repository,
        checked: &WorkspaceInventory<&Object, 2>,
    ) -> Result<Vec<(Id, Vec<u8>)>> {
        let new_records = self
            .generated
            .iter()
            .filter(|(id, _)| checked.records.contains_key(id))
            .map(|(&id, row)| Ok((id, encode_bounded(row.object())?)))
            .collect::<Result<_>>()?;
        repo.prepare_objects(new_records)
    }

    pub(super) fn for_draft(self, repo: &Repository) -> Result<Vec<(Id, Vec<u8>)>> {
        let checked = self.qualify()?;
        self.prepare_records(repo, &checked)
    }

    pub(super) fn for_move(mut self, repo: &Repository) -> Result<ShelfMove> {
        let checked = self.qualify()?;
        if checked.unresolved[1] {
            return Err(invalid("shelf source contains unresolved conflicts"));
        }
        let (basis, root) = (self.before, self.merged.root);
        let changes = diff_inventory(basis, root, &checked.records)?;
        let records = self.prepare_records(repo, &checked)?;
        drop(checked);
        drop(self.retained);
        let mut statement = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let (engine, changes) = materialize(changes, |id| match self.generated.remove(&id) {
            Some(row) => Ok(row),
            None => read_decoded(&mut statement, id),
        })?;
        Ok(ShelfMove {
            basis,
            root,
            engine,
            changes,
            records,
        })
    }
}

pub(super) fn finish_shelf(
    repo: &Repository,
    [basis, root]: [Id; 2],
    [base, shelf, draft]: [Id; 3],
    bounds: Limits,
) -> Result<ShelfMove> {
    repo.ensure_idle()?;
    let mut statement = repo
        .connection
        .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    // The resolution may no longer reference the conflict or any of its
    // alternatives. Prove all retained inputs anyway, without an overlay.
    let checked = verify_workspace_roots([basis, root, base, shelf, draft], bounds, |id| {
        read_graph_record(&mut statement, id)
    })?;
    if checked.unresolved[0] || checked.unresolved[1] {
        return Err(invalid(
            "resolve all saved shelf conflicts before finishing",
        ));
    }
    let changes = diff_inventory(basis, root, &checked.records)?;
    drop(checked);
    let (engine, changes) = materialize(changes, |id| read_decoded(&mut statement, id))?;
    Ok(ShelfMove {
        basis,
        root,
        engine,
        changes,
        records: Vec::new(),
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
    let checked = verify_workspace_roots([before, after], limits(), read)?;
    diff_inventory(before, after, &checked.records)
}

fn diff_inventory<T: Borrow<Object>>(
    before: Id,
    after: Id,
    records: &BTreeMap<Id, GraphRecord<T>>,
) -> Result<Vec<Difference>> {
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

#[derive(Debug)]
struct WorkspaceInventory<T, const N: usize> {
    records: BTreeMap<Id, GraphRecord<T>>,
    unresolved: [bool; N],
}

fn verify_workspace_roots<T: Borrow<Object>, const N: usize>(
    roots: [Id; N],
    bounds: Limits,
    read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<WorkspaceInventory<T, N>> {
    let records = workspace_inventory(roots, bounds, read)?;
    // Contextual verification charges one aggregate binding and object budget.
    // Per-root accounting already bounded the distinct bytes by their sum.
    let union_bounds = Limits {
        bytes: bounds
            .bytes
            .checked_mul(N)
            .ok_or(Error::Limit("closure bytes"))?,
        ..bounds
    };
    let (reached, unresolved) =
        verify_source_records(roots, union_bounds, MAX_OBJECT_BYTES, |id| {
            records
                .get(&id)
                .map(GraphRecord::as_ref)
                .ok_or(Error::MissingObject(id))
        })?;
    if reached.len() != records.len() {
        return Err(invalid("surplus objects in decoded closure"));
    }
    Ok(WorkspaceInventory {
        records,
        unresolved,
    })
}

fn workspace_inventory<T: Borrow<Object>, const N: usize>(
    roots: [Id; N],
    bounds: Limits,
    mut read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<BTreeMap<Id, GraphRecord<T>>> {
    let mut records = BTreeMap::<Id, GraphRecord<T>>::new();
    let mut metadata_remaining = bounds.bytes;
    // Each root pays for every owning record it reaches. Sharing saves row
    // reads and hashing, not either root's budget. The union can exceed one
    // root's byte cap because we retain no blob payloads in this inventory.
    for (i, &root) in roots.iter().enumerate() {
        if roots[..i].contains(&root) {
            continue;
        }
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
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(engine: &mut Engine, values: &[(&[u8], Id)]) -> Id {
        engine
            .directory(
                values
                    .iter()
                    .map(|&(name, blob)| {
                        (
                            name.to_vec(),
                            Entry::File {
                                blob,
                                executable: false,
                            },
                        )
                    })
                    .collect(),
            )
            .unwrap()
    }

    #[test]
    fn descendant_shelf_charges_each_input_and_candidate_separately() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut engine = Engine::new();
        let kept = engine.blob(vec![1; 512]).unwrap();
        let a = engine.blob(vec![2; 256]).unwrap();
        let b = engine.blob(vec![3; 256]).unwrap();
        let new_a = engine.blob(vec![4; 384]).unwrap();
        let new_b = engine.blob(vec![5; 384]).unwrap();
        let base = files(&mut engine, &[(b"kept", kept), (b"a", a), (b"b", b)]);
        let left = files(&mut engine, &[(b"kept", kept), (b"a", a), (b"b", new_b)]);
        let shelf = files(&mut engine, &[(b"kept", kept), (b"a", new_a), (b"b", b)]);
        let expected = engine
            .merge(base, left, shelf, MergeBudget::default())
            .unwrap();
        let size = |id| engine.admitted_object(id).unwrap().encoded_len();
        let inputs_bytes = 512 + 256 + 384 + size(left);
        let candidate_bytes = 512 + 384 + 384 + size(expected.root);
        let union_bytes = 512 + 256 + 256 + 384 + 384 + size(base) + size(left) + size(shelf);
        assert!(inputs_bytes < candidate_bytes && candidate_bytes < union_bytes);
        let mut generation = 0;
        for root in [base, left, shelf] {
            generation = repo
                .commit_source(&engine, root, generation, &format!("fixture-{generation}"))
                .unwrap()
                .after
                .generation;
        }
        let bounds = Limits {
            bytes: inputs_bytes,
            ..limits()
        };
        let roots = [base, left, shelf];
        let smaller = compose_shelf(&repo, roots, bounds).unwrap();
        assert_eq!(smaller.merged, expected);
        assert!(matches!(
            smaller.for_move(&repo),
            Err(Error::Limit("closure bytes"))
        ));
        assert!(matches!(
            compose_shelf(
                &repo,
                roots,
                Limits {
                    bytes: inputs_bytes - 1,
                    ..bounds
                }
            ),
            Err(Error::Limit("closure bytes"))
        ));
        let composed = compose_shelf(
            &repo,
            roots,
            Limits {
                bytes: candidate_bytes,
                ..bounds
            },
        )
        .unwrap();
        let prepared = composed.for_move(&repo).unwrap();
        assert_eq!(prepared.root, expected.root);
        assert_eq!(prepared.changes, engine.diff(left, expected.root).unwrap());
        assert_eq!(prepared.engine.object_count(), 2);
        assert_eq!(prepared.records.len(), 1);
        assert_eq!(prepared.records[0].0, expected.root);
    }

    #[test]
    fn shelf_draft_and_finish_bound_roots_including_discarded_alternatives() {
        let dir = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(dir.path()).unwrap();
        let mut engine = Engine::new();
        let kept = engine.blob(vec![1; 512]).unwrap();
        let old = engine.blob(vec![5; 512]).unwrap();
        let authored = engine.blob(vec![0, 2]).unwrap();
        let shelved = engine.blob(vec![0, 3]).unwrap();
        let resolved = engine.blob(vec![0, 4]).unwrap();
        let [base, basis, shelf, root] = [old, authored, shelved, resolved]
            .map(|change| files(&mut engine, &[(b"kept", kept), (b"change", change)]));
        let merged = engine
            .merge(base, basis, shelf, MergeBudget::default())
            .unwrap();
        assert!(merged.unresolved);
        let mut generation = 0;
        for root in [base, basis, shelf, root] {
            generation = repo
                .commit_source(&engine, root, generation, &format!("fixture-{generation}"))
                .unwrap()
                .after
                .generation;
        }
        let size = |ids: BTreeSet<_>| {
            ids.into_iter()
                .map(|id| engine.admitted_object(id).unwrap().encoded_len())
                .sum::<usize>()
        };
        let draft_bytes = size(
            engine
                .verify_bounded_closure(merged.root, limits(), MAX_OBJECT_BYTES)
                .unwrap(),
        );
        let input_union = size(
            engine
                .verify_bounded_roots([base, basis, shelf], limits(), MAX_OBJECT_BYTES)
                .unwrap(),
        );
        assert!(input_union > draft_bytes);
        let bounds = Limits {
            bytes: draft_bytes,
            ..limits()
        };
        let prepared = compose_shelf(&repo, [base, basis, shelf], bounds).unwrap();
        assert_eq!(prepared.merged, merged);
        let records = prepared.for_draft(&repo).unwrap();
        let expected: BTreeSet<_> = engine
            .verify_bounded_closure(merged.root, limits(), MAX_OBJECT_BYTES)
            .unwrap()
            .into_iter()
            .filter(|id| {
                read_object_optional(&repo.connection, *id)
                    .unwrap()
                    .is_none()
            })
            .collect();
        assert_eq!(
            records.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>(),
            expected
        );
        insert_objects(&repo.connection, records).unwrap();

        let proof = [base, shelf, merged.root];
        let finish = |root, bounds| finish_shelf(&repo, [basis, root], proof, bounds);
        assert!(matches!(
            finish(
                root,
                Limits {
                    bytes: draft_bytes - 1,
                    ..bounds
                }
            ),
            Err(Error::Limit("closure bytes"))
        ));
        assert!(
            finish(merged.root, bounds)
                .err()
                .unwrap()
                .to_string()
                .contains("resolve all saved shelf conflicts")
        );
        let files = finish(root, bounds).unwrap();
        assert_eq!(files.basis, basis);
        assert_eq!(files.root, root);
        assert_eq!(files.changes, engine.diff(basis, root).unwrap());
        assert_eq!(files.engine.object_count(), 2);
        assert!(files.records.is_empty());

        // Only the original and unresolved roots own these bytes. A clean
        // resolution must not stand in for their exact retained payload.
        repo.connection
            .execute_batch("DROP TRIGGER objects_no_update")
            .unwrap();
        repo.connection
            .execute(
                "UPDATE objects SET payload = zeroblob(length) WHERE id = ?1",
                [old.to_bytes().unwrap()],
            )
            .unwrap();
        assert!(
            finish(root, bounds)
                .err()
                .unwrap()
                .to_string()
                .contains("hash mismatch")
        );
    }

    #[test]
    fn metadata_merge_reloads_only_overlapping_blob_inputs_and_matches_eager_merge() {
        let mut engine = Engine::new();
        let kept = engine.blob(vec![0; 512]).unwrap();
        let a = engine.blob(b"first\nsecond\nthird\n".to_vec()).unwrap();
        let l = engine.blob(b"FIRST\nsecond\nthird\n".to_vec()).unwrap();
        let right_clean = engine.blob(b"first\nsecond\nTHIRD\n".to_vec()).unwrap();
        let right_conflict = engine.blob(b"First\nsecond\nthird\n".to_vec()).unwrap();
        let base = files(&mut engine, &[(b"kept", kept), (b"a", a)]);
        let left = files(&mut engine, &[(b"kept", kept), (b"a", l)]);
        for (r, conflict) in [(right_clean, false), (right_conflict, true)] {
            let right = files(&mut engine, &[(b"kept", kept), (b"a", r)]);
            let roots = [base, left, right];
            let expected = engine
                .merge(base, left, right, MergeBudget::default())
                .unwrap();
            let retained = workspace_inventory(roots, limits(), |id| match engine.object(id)? {
                Object::Blob(bytes) => Ok(GraphRecord::blob(id, bytes)?),
                _ => Ok(engine.admitted_object(id).unwrap().into()),
            })
            .unwrap();
            let mut reads = Vec::new();
            let (merged, staged) = merge_graph_records(
                roots,
                &retained,
                limits(),
                MAX_OBJECT_BYTES,
                MergeBudget::default(),
                |id| {
                    reads.push(id);
                    Ok::<_, Error>(DecodedObject::decode(id, &engine.object(id)?.encode()?)?)
                },
            )
            .unwrap();
            assert_eq!(reads, [a, l, r]);
            assert_eq!(merged, expected);
            assert_eq!(merged.unresolved, conflict);
            assert!(
                staged
                    .iter()
                    .all(|(&id, row)| row.object() == engine.object(id).unwrap())
            );
            let error = merge_graph_records(
                roots,
                &retained,
                limits(),
                MAX_OBJECT_BYTES,
                MergeBudget::default(),
                |_| {
                    Ok::<_, Error>(DecodedObject::decode(
                        kept,
                        &engine.object(kept)?.encode()?,
                    )?)
                },
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("merge blob does not match"),
                "{error}"
            );
        }
    }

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
            verify_workspace_roots(roots, bounds, |id| read_graph_record(&mut statement, id))
        };
        let rows = verify([before, after], bounds).unwrap().records;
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
        assert!(admitted.records.keys().eq(rows.keys()));
        let (captured, save) = captured_delta(engine, after, before).unwrap();
        let (retained, resumed) = retained_delta(&repo, after, before).unwrap();
        assert_eq!(save, resumed);
        assert_eq!(captured.object_count(), 2);
        assert!(captured.objects().eq(retained.objects()));
    }
}
