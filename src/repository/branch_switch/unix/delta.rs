use super::*;
use crate::engine::{CheckedSources, DecodedObject, GraphRecord, diff_verified_maps};
#[cfg(test)]
use crate::engine::{MergeBudget, merge_graph_records};
#[cfg(test)]
use crate::repository::source_inventory::source_inventory;
pub(super) use crate::repository::source_merge::{ComposedSource, compose_source};
use crate::repository::{retained_materialize::overlay_record, source_inventory::verify_sources};
use std::borrow::Borrow;

pub(super) enum MoveData {
    Owned(Engine),
    Checked(BTreeMap<Id, GraphRecord<Object>>),
}

pub(super) struct MoveView<'a> {
    data: &'a MoveData,
    connection: &'a Connection,
    staged: Option<&'a StagedObjects>,
}

impl MoveData {
    pub(super) fn view<'a>(&'a self, connection: &'a Connection) -> MoveView<'a> {
        self.preparation_view(connection, None)
    }

    pub(super) fn preparation_view<'a>(
        &'a self,
        connection: &'a Connection,
        staged: Option<&'a StagedObjects>,
    ) -> MoveView<'a> {
        MoveView {
            data: self,
            connection,
            staged,
        }
    }
}

impl RestoreSource for MoveView<'_> {
    fn metadata(&self, id: Id) -> crate::materialize::Result<&Object> {
        match self.data {
            MoveData::Owned(engine) => engine.metadata(id),
            MoveData::Checked(rows) => rows
                .get(&id)
                .and_then(GraphRecord::object)
                .ok_or_else(|| crate::Error::NeedObjects(id).into()),
        }
    }

    fn blob_len(&self, id: Id) -> crate::materialize::Result<usize> {
        match self.data {
            MoveData::Owned(engine) => engine.blob_len(id),
            MoveData::Checked(rows) if id.kind == crate::BLOB_KIND => rows
                .get(&id)
                .map(GraphRecord::encoded_len)
                .ok_or_else(|| crate::Error::NeedObjects(id).into()),
            _ => Err(crate::Error::Invalid("expected source blob".to_owned()).into()),
        }
    }

    fn with_blob<T>(
        &self,
        id: Id,
        use_blob: impl FnOnce(&[u8]) -> crate::materialize::Result<T>,
    ) -> crate::materialize::Result<T> {
        if let MoveData::Owned(engine) = self.data {
            return engine.with_blob(id, use_blob);
        }
        let len = self.blob_len(id)?;
        // Preparation, lease acquisition and completion are separate. Do not
        // rely on a read snapshot spanning them: authenticate the current row
        // before handing its borrowed bytes to the filesystem code.
        let read = || -> Result<_> {
            let mut row = self
                .connection
                .prepare_cached("SELECT length, payload FROM objects WHERE id = ?1")?;
            let staged = self
                .staged
                .map(|objects| objects.read_shared(id))
                .transpose()?
                .flatten();
            let mut use_blob = Some(use_blob);
            let mut supply = |raw: &[u8]| {
                if raw.len() != len {
                    return Err(invalid("unexpected length in verified move source"));
                }
                Ok(use_blob.take().expect("one payload per object")(raw))
            };
            if let Some(result) = query_payload(&mut row, id, |raw| {
                GraphRecord::<Object>::blob(id, raw)?;
                if staged.as_deref().is_some_and(|candidate| raw != candidate) {
                    return Err(invalid("object collision"));
                }
                supply(raw)
            })? {
                return Ok(result);
            }
            supply(staged.as_deref().ok_or(Error::MissingObject(id))?)
        };
        read().map_err(|err| crate::materialize::Error::SourceRead(Box::new(err)))?
    }
}

/// Verify both complete roots before trusting equal IDs; keep only affected
/// metadata and authenticated blob lengths for the filesystem move.
pub(super) fn checked_delta(
    repo: &Repository,
    [before, after]: [Id; 2],
    staged: Option<&StagedObjects>,
) -> Result<(MoveData, Vec<Difference>)> {
    let checked = verify_move_sources(repo, [before, after], limits(), staged)?;
    affected_delta(repo, [before, after], checked.into_records())
}

fn verify_move_sources<const N: usize>(
    repo: &Repository,
    roots: [Id; N],
    bounds: Limits,
    staged: Option<&StagedObjects>,
) -> Result<CheckedSources<Object, N>> {
    repo.ensure_idle()?;
    let tx = repo.connection.unchecked_transaction()?;
    let checked = {
        let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        verify_sources(roots, bounds, |id| match staged {
            Some(staged) => overlay_record(&tx, &mut row, staged, id),
            None => read_graph_record(&mut row, id),
        })?
    };
    tx.commit()?;
    Ok(checked)
}

fn affected_delta(
    repo: &Repository,
    [before, after]: [Id; 2],
    mut inventory: BTreeMap<Id, GraphRecord<Object>>,
) -> Result<(MoveData, Vec<Difference>)> {
    let mut changes = diff_inventory(before, after, &inventory)?;
    // The checked inventory does not buffer the affected blob union.
    // The default profile keeps its shared cap.
    let affected_limit = if cfg!(feature = "experimental-large-blobs") {
        2 * MAX_CLOSURE_BYTES
    } else {
        MAX_CLOSURE_BYTES
    };
    let mut affected = BTreeMap::new();
    walk_closure(
        affected_entries(&changes).filter_map(entry_ref),
        affected_limit,
        |id| {
            let row = inventory.remove(&id).ok_or(Error::MissingObject(id))?;
            let length = row.encoded_len();
            let refs = row.object().map_or_else(Vec::new, owning_refs);
            affected.insert(id, row);
            Ok((length, refs))
        },
    )?;
    let data = MoveData::Checked(affected);
    check_changes(&data.view(&repo.connection), &mut changes)?;
    Ok((data, changes))
}

pub(super) struct CheckedMove {
    pub basis: Id,
    pub root: Id,
    pub data: MoveData,
    pub changes: Vec<Difference>,
    pub objects: StagedObjects,
}

impl ComposedSource {
    fn prepare_records(
        &self,
        repo: &Repository,
        checked: &CheckedSources<&Object, 2>,
    ) -> Result<Vec<(Id, Vec<u8>)>> {
        let new_records = self
            .new_records(checked)
            .map(|(id, object)| Ok((id, encode_bounded(object)?)))
            .collect::<Result<_>>()?;
        repo.prepare_objects(new_records)
    }

    pub(super) fn for_draft(self, repo: &Repository) -> Result<Vec<(Id, Vec<u8>)>> {
        let checked = self.qualify()?;
        if checked.unresolved[0] {
            return Err(invalid("unexpected conflicts in the authored source"));
        }
        self.prepare_records(repo, &checked)
    }

    pub(super) fn for_move(self, repo: &Repository) -> Result<CheckedMove> {
        let checked = self.qualify()?;
        if checked.unresolved.into_iter().any(|conflict| conflict) {
            return Err(invalid("composed source contains unresolved conflicts"));
        }
        let (basis, root) = (self.before, self.merged.root);
        let mut objects = StagedObjects::default();
        for (id, object) in self.new_records(&checked) {
            objects.stage_object(&repo.connection, id, object)?;
        }
        drop(checked);
        drop(self);
        // Check the union of SQLite and authenticated scratch, including any
        // preexisting rows that won deduplication during staging.
        let (data, changes) = checked_delta(repo, [basis, root], Some(&objects))?;
        Ok(CheckedMove {
            basis,
            root,
            data,
            changes,
            objects,
        })
    }
}

/// First two roots are the authored live basis and saved resolution. Verify
/// the remaining inputs even if the resolution discarded their alternatives.
pub(super) fn finish_retained_move<const N: usize>(
    repo: &Repository,
    roots: [Id; N],
    bounds: Limits,
    conflict: &'static str,
) -> Result<CheckedMove> {
    let &[basis, root] = roots.first_chunk().expect("live basis and resolution");
    let checked = verify_move_sources(repo, roots, bounds, None)?;
    if checked.unresolved[0] || checked.unresolved[1] {
        return Err(invalid(conflict));
    }
    let (data, changes) = affected_delta(repo, [basis, root], checked.into_records())?;
    Ok(CheckedMove {
        basis,
        root,
        data,
        changes,
        objects: StagedObjects::default(),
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
    let checked = verify_sources([before, after], limits(), read)?;
    diff_inventory(before, after, checked.records())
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

fn affected_entries(changes: &[Difference]) -> impl Iterator<Item = &Entry> {
    changes
        .iter()
        .flat_map(|change| [&change.before, &change.after])
}

fn materialize(
    mut changes: Vec<Difference>,
    mut read: impl FnMut(Id) -> Result<DecodedObject>,
) -> Result<(Engine, Vec<Difference>)> {
    let entries = || affected_entries(&changes);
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
        let smaller = compose_source(&repo, roots, bounds).unwrap();
        assert_eq!(smaller.merged, expected);
        assert!(matches!(
            smaller.for_move(&repo),
            Err(Error::Limit("closure bytes"))
        ));
        assert!(matches!(
            compose_source(
                &repo,
                roots,
                Limits {
                    bytes: inputs_bytes - 1,
                    ..bounds
                }
            ),
            Err(Error::Limit("closure bytes"))
        ));
        let composed = compose_source(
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
        let MoveData::Checked(affected) = prepared.data else {
            panic!("composed move buffered payloads");
        };
        assert_eq!(
            affected.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([a, new_a])
        );
        assert_eq!(
            prepared.objects.ids().copied().collect::<Vec<_>>(),
            [expected.root]
        );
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
        let prepared = compose_source(&repo, [base, basis, shelf], bounds).unwrap();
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
        let [base, shelf, draft] = proof;
        let finish = |root, bounds| {
            finish_retained_move(
                &repo,
                [basis, root, base, shelf, draft],
                bounds,
                "resolve all saved shelf conflicts before finishing",
            )
        };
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
        let MoveData::Checked(affected) = files.data else {
            panic!("resolution move buffered payloads");
        };
        assert_eq!(
            affected.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([authored, resolved])
        );
        assert_eq!(files.objects.ids().count(), 0);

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
            let retained = source_inventory(roots, limits(), |id| match engine.object(id)? {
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
            verify_sources(roots, bounds, |id| read_graph_record(&mut statement, id))
        };
        let checked = verify([before, after], bounds).unwrap();
        let rows = checked.records();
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
        let admitted = verify_sources([after, before], bounds, |id| {
            engine
                .admitted_object(id)
                .map(GraphRecord::from)
                .ok_or(Error::MissingObject(id))
        })
        .unwrap();
        assert!(admitted.records().keys().eq(rows.keys()));
        let (captured, save) = captured_delta(engine, after, before).unwrap();
        let (retained, resumed) = checked_delta(&repo, [after, before], None).unwrap();
        assert_eq!(save, resumed);
        assert_eq!(captured.object_count(), 2);
        let view = retained.view(&repo.connection);
        for (id, object) in captured.objects() {
            let Object::Blob(expected) = object else {
                panic!("fixture should move only files");
            };
            view.with_blob(id, |bytes| {
                assert_eq!(bytes, expected);
                Ok(())
            })
            .unwrap();
        }
    }
}
