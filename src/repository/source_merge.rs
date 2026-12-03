//! Three-source composition over retained rows and already checked scratch.
use super::source_inventory::{source_inventory, verify_sources};
use super::*;
use crate::engine::{
    CheckedSources, DecodedObject, GraphRecord, MergeBudget, Merged, merge_graph_records,
};

impl Repository {
    /// Compose three exact retained sources and save the result at the pinned
    /// generation, without changing authored history or working files.
    pub fn merge_saved_source(
        &mut self,
        base: Id,
        left: Id,
        right: Id,
        generation: u64,
        key: &str,
    ) -> Result<(SelectionReceipt, bool)> {
        self.preparation_base(generation, key)?;
        let composed = compose_source(self, [base, left, right], source_limits())?;
        let mutation = Mutation::Source {
            root: composed.merged.root,
            empty_only: false,
        };
        let unresolved = composed.merged.unresolved;
        if let Some(prior) = self.selection_receipt(key)? {
            return Ok((self.reconcile(prior, generation, mutation)?, unresolved));
        }
        let mut objects = StagedObjects::default();
        composed.stage(&self.connection, &mut objects)?;
        let receipt =
            self.publish_with(generation, key, mutation, move |tx| objects.install(tx))?;
        Ok((receipt, unresolved))
    }
}

/// A source read borrows SQLite payloads in place. Scratch rows, when present,
/// have passed the same missing-only admission as rows destined for SQLite.
pub(super) struct SourceRows<'a> {
    statement: rusqlite::Statement<'a>,
    staged: Option<&'a mut StagedObjects>,
}

impl<'a> SourceRows<'a> {
    pub(super) fn new(repo: &'a Repository, staged: Option<&'a mut StagedObjects>) -> Result<Self> {
        repo.ensure_idle()?;
        Ok(Self {
            statement: repo
                .connection
                .prepare("SELECT length, payload FROM objects WHERE id = ?1")?,
            staged,
        })
    }

    fn read<T>(&mut self, id: Id, decode: impl FnOnce(Id, &[u8]) -> Result<T>) -> Result<T> {
        if let Some(staged) = &mut self.staged
            && let Some(bytes) = staged.read(id)?
        {
            return decode(id, &bytes);
        }
        query_payload(&mut self.statement, id, |raw| decode(id, raw))?
            .ok_or(Error::MissingObject(id))
    }

    pub(super) fn record(&mut self, id: Id) -> Result<GraphRecord<Object>> {
        self.read(id, decode_graph_record)
    }

    pub(super) fn decoded(&mut self, id: Id) -> Result<DecodedObject> {
        self.read(id, |id, raw| Ok(DecodedObject::decode(id, raw)?))
    }
}

pub(super) struct ComposedSource {
    pub merged: Merged,
    pub(super) before: Id,
    bounds: Limits,
    retained: BTreeMap<Id, GraphRecord<Object>>,
    generated: BTreeMap<Id, DecodedObject>,
}

pub(super) fn compose_source(
    repo: &Repository,
    roots: [Id; 3],
    bounds: Limits,
) -> Result<ComposedSource> {
    compose_sources(roots, bounds, &mut SourceRows::new(repo, None)?)
}

pub(super) fn compose_sources(
    roots: [Id; 3],
    bounds: Limits,
    rows: &mut SourceRows<'_>,
) -> Result<ComposedSource> {
    // No newly generated overlay is available while authenticating inputs.
    let retained = source_inventory(roots, bounds, |id| rows.record(id))?;
    let (merged, generated) = merge_graph_records(
        roots,
        &retained,
        bounds,
        MAX_BLOB_BYTES,
        MergeBudget::default(),
        |id| rows.decoded(id),
    )?;
    Ok(ComposedSource {
        merged,
        before: roots[1],
        bounds,
        retained,
        generated,
    })
}

impl ComposedSource {
    pub(super) fn qualify(&self) -> Result<CheckedSources<&Object, 2>> {
        let checked = verify_sources([self.before, self.merged.root], self.bounds, |id| {
            self.retained
                .get(&id)
                .map(GraphRecord::as_ref)
                .or_else(|| self.generated.get(&id).map(GraphRecord::from))
                .ok_or(Error::MissingObject(id))
        })?;
        if checked.unresolved[1] != self.merged.unresolved {
            return Err(invalid("unexpected conflicts in composed source"));
        }
        Ok(checked)
    }

    pub(super) fn new_records<'a>(
        &'a self,
        checked: &'a CheckedSources<&Object, 2>,
    ) -> impl Iterator<Item = (Id, &'a Object)> {
        self.generated.iter().filter_map(|(&id, row)| {
            checked
                .records()
                .contains_key(&id)
                .then_some((id, row.object()))
        })
    }

    pub(super) fn stage(&self, connection: &Connection, objects: &mut StagedObjects) -> Result<()> {
        let checked = self.qualify()?;
        for (id, object) in self.new_records(&checked) {
            objects.stage_object(connection, id, object)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_replay_source_is_a_checked_input_to_the_next_step() {
        let temp = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(temp.path()).unwrap();
        let mut engine = Engine::new();
        let kept = engine.blob(vec![1; 512]).unwrap();
        let mut source = |text: &[u8]| {
            let blob = engine.blob(text.to_vec()).unwrap();
            let file = |blob| Entry::File {
                blob,
                executable: false,
            };
            engine
                .directory(vec![
                    (b"f".to_vec(), file(blob)),
                    (b"kept".to_vec(), file(kept)),
                ])
                .unwrap()
        };
        let base = source(b"first\nsecond\nthird\n");
        let onto = source(b"FIRST\nsecond\nthird\n");
        let first = source(b"first\nsecond\nTHIRD\n");
        let second = source(b"first\nSECOND\nTHIRD\n");
        for (i, root) in [base, onto, first, second].into_iter().enumerate() {
            repo.commit_source(&engine, root, i as u64, &format!("fixture-{i}"))
                .unwrap();
        }
        let expected1 = engine
            .merge(base, onto, first, MergeBudget::default())
            .unwrap();
        let expected2 = engine
            .merge(first, expected1.root, second, MergeBudget::default())
            .unwrap();
        let bytes = 512 + 19 + engine.admitted_object(base).unwrap().encoded_len();
        let bounds = Limits { bytes, ..limits() };
        let mut staged = StagedObjects::default();
        let mut step = |roots| {
            let result = compose_sources(
                roots,
                bounds,
                &mut SourceRows::new(&repo, Some(&mut staged)).unwrap(),
            )
            .unwrap();
            result.stage(&repo.connection, &mut staged).unwrap();
            result.merged
        };
        assert_eq!(step([base, onto, first]), expected1);
        assert_eq!(step([first, expected1.root, second]), expected2);
        assert_eq!(staged.ids().count(), 4); // Two new roots and two new blobs.
        assert!(matches!(
            repo.load_root(expected2.root),
            Err(Error::MissingObject(_))
        ));
    }
}
