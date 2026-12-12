//! Canonical source observation with either retained payloads or identity facts.
use super::*;

/// Filesystem observation shares canonical tree operations across payload sinks.
/// The sink can report I/O or storage errors without weakening tree checks.
pub(crate) trait ObservationTree {
    type BlobError;
    const MAX_OBSERVED_BYTES: usize;

    fn read(&self, root: Id, path: &[Vec<u8>]) -> Result<Entry>;
    fn list(&self, root: Id) -> Result<Vec<(Vec<u8>, Entry)>>;
    fn put(&mut self, root: Id, path: &[Vec<u8>], expected: Entry, value: Entry) -> Result<Id>;
    fn empty(&mut self) -> Result<Id>;
    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id>;
    fn blob(&mut self, bytes: Vec<u8>) -> std::result::Result<Id, Self::BlobError>;
}

impl ObservationTree for Engine {
    type BlobError = Error;
    const MAX_OBSERVED_BYTES: usize = crate::repository::MAX_CLOSURE_BYTES;

    fn read(&self, root: Id, path: &[Vec<u8>]) -> Result<Entry> {
        Engine::read(self, root, path)
    }
    fn list(&self, root: Id) -> Result<Vec<(Vec<u8>, Entry)>> {
        Engine::list(self, root, &[])
    }
    fn put(&mut self, root: Id, path: &[Vec<u8>], expected: Entry, value: Entry) -> Result<Id> {
        self.edit(
            root,
            &[Edit {
                path: path.to_vec(),
                expected,
                value,
            }],
        )
    }
    fn empty(&mut self) -> Result<Id> {
        Engine::empty(self)
    }
    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        Engine::directory(self, entries)
    }
    fn blob(&mut self, bytes: Vec<u8>) -> Result<Id> {
        Engine::blob(self, bytes)
    }
}

/// Canonical source operations over a checked inventory with no retained
/// blob bodies. Edits produce a private candidate, not an admitted source.
pub(crate) struct ObservationView {
    retained: BTreeMap<Id, GraphRecord<Object>>,
    summaries: Summaries,
    observed: BTreeMap<Id, GraphRecord<Object>>,
    limits: Limits,
    max_object_bytes: usize,
    remaining_metadata: Option<usize>,
}

impl ObservationView {
    /// The retained inventory and summaries must come from the same proof.
    pub(super) fn new(
        mut retained: BTreeMap<Id, GraphRecord<Object>>,
        summaries: Summaries,
        limits: Limits,
        max_object_bytes: usize,
    ) -> Self {
        for (id, row) in &mut retained {
            if id.kind == crate::BLOB_KIND {
                row.object = None;
            }
        }
        Self {
            retained,
            summaries,
            observed: BTreeMap::new(),
            limits,
            max_object_bytes,
            remaining_metadata: Some(
                limits
                    .bytes
                    .min(crate::repository::MAX_SOURCE_METADATA_BYTES),
            ),
        }
    }

    /// Capture bounds the final owning graph, not the union with every
    /// intermediate path edit. Changing which payloads are held is not a
    /// change to that admission policy.
    pub(crate) fn for_capture(mut self) -> Self {
        self.remaining_metadata = None;
        self
    }

    fn record(&self, id: Id) -> Result<&GraphRecord<Object>> {
        self.retained
            .get(&id)
            .or_else(|| self.observed.get(&id))
            .ok_or(Error::NeedObjects(id))
    }

    fn store_record(&mut self, record: GraphRecord<Object>) -> Result<Id> {
        let id = record.id;
        if let Ok(prior) = self.record(id) {
            if prior.bytes != record.bytes || prior.object() != record.object() {
                return Err(invalid("object hash collision"));
            }
            return Ok(id);
        }
        if record.bytes > self.max_object_bytes {
            return Err(Error::Limit("object payload bytes"));
        }
        if let Some(remaining) = &mut self.remaining_metadata {
            if self.observed.len() == self.limits.objects {
                return Err(Error::Limit("observation objects"));
            }
            // Inspection also caps its intermediate private overlay.
            if record.object().is_some() {
                *remaining = remaining
                    .checked_sub(record.bytes)
                    .ok_or(Error::Limit("observation metadata bytes"))?;
            }
        }
        self.observed.insert(id, record);
        Ok(id)
    }

    pub(crate) fn has_conflicts(&self, root: Id) -> Result<bool> {
        Ok(self.root(root)?.unresolved)
    }

    pub(crate) fn diff(&self, before: Id, after: Id) -> Result<Vec<Difference>> {
        self.root(before)?;
        self.root(after)?;
        diff_verified_maps(before, after, self.limits.bindings, |id| self.node(id))
    }

    pub(crate) fn diff_at(
        &self,
        before: Id,
        after: Id,
        path: &[Vec<u8>],
    ) -> Result<Vec<Difference>> {
        self.diff_binding(before, after, path)
    }

    pub(crate) fn list_directory_with_limit(
        &self,
        id: Id,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Entry)>> {
        self.directory_bindings(id, limit)
    }

    pub(crate) fn is_retained(&self, id: Id) -> bool {
        self.retained.contains_key(&id)
    }

    pub(crate) fn retained_blob_len(&self, id: Id) -> Result<usize> {
        if id.kind != crate::BLOB_KIND {
            return Err(invalid("expected blob"));
        }
        Ok(self.retained.get(&id).ok_or(Error::NeedObjects(id))?.bytes)
    }

    pub(crate) fn verify_candidate(&self, root: Id) -> Result<BTreeSet<Id>> {
        // The candidate pays its own full limits, including untouched paths.
        let ids = verify_graph_records([root], self.limits, self.max_object_bytes, |id| {
            Ok::<_, Error>(self.record(id)?.as_ref())
        })?;
        if self.limits.bytes > crate::repository::MAX_SOURCE_METADATA_BYTES {
            let mut remaining = crate::repository::MAX_SOURCE_METADATA_BYTES;
            for &id in ids.iter().filter(|id| id.kind != crate::BLOB_KIND) {
                remaining = remaining
                    .checked_sub(self.record(id)?.bytes)
                    .ok_or(Error::Limit("verification metadata bytes"))?;
            }
        }
        Ok(ids)
    }

    pub(crate) fn relocate(
        &mut self,
        root: Id,
        source: &[Vec<u8>],
        destination: &[Vec<u8>],
        copy: bool,
        overwrite: bool,
    ) -> Result<Id> {
        let action = Relocate {
            expected_source: self.read_binding(root, source)?,
            expected_destination: self.read_binding(root, destination)?,
            source: source.to_vec(),
            destination: destination.to_vec(),
            copy,
            overwrite,
        };
        self.transform_bindings(root, &[action], &[])
    }

    pub(crate) fn resolve_positive(
        &mut self,
        root: Id,
        path: &[Vec<u8>],
        expected: Id,
        take: usize,
    ) -> Result<Id> {
        self.resolve_positive_binding(root, path, expected, take)
    }

    pub(crate) fn retained_record(&self, id: Id) -> Option<GraphRecord<&Object>> {
        self.retained.get(&id).map(GraphRecord::as_ref)
    }

    pub(crate) fn verify_child(&self, parent: VerifiedParent, child: &DecodedObject) -> Result<()> {
        parent.verify_child(child, |id| Ok(self.record(id)?.as_ref()))
    }

    pub(crate) fn observed_metadata(&self) -> impl Iterator<Item = (Id, &Object)> {
        self.observed
            .iter()
            .filter_map(|(&id, row)| row.object().map(|object| (id, object)))
    }

    pub(crate) fn record_blob(&mut self, bytes: &[u8]) -> Result<Id> {
        self.store_record(GraphRecord {
            id: Id::hash(crate::BLOB_KIND, bytes)?,
            bytes: bytes.len(),
            object: None,
        })
    }

    pub(crate) fn diff_observed(&self, before: Id, after: Id) -> Result<Vec<Difference>> {
        self.verify_candidate(after)?;
        self.diff(before, after)
    }

    /// Edit one retained file and return only its new bytes and reachable new
    /// maps. No file observed previously by the scanner may enter this edit.
    /// The caller must compare the supplied objects with any retained copies.
    pub(crate) fn replace_retained_file(
        mut self,
        base: Id,
        path: &[Vec<u8>],
        before: Entry,
        bytes: Vec<u8>,
    ) -> Result<(Id, BTreeMap<Id, Object>)> {
        if !self.observed.is_empty() {
            return Err(invalid("file edit requires a retained-only view"));
        }
        let Entry::File { executable, .. } = before else {
            return Err(invalid("expected an existing regular file"));
        };
        let blob = self.record_blob(&bytes)?;
        let root = self.put(base, path, before, Entry::File { blob, executable })?;
        let reached = self.verify_candidate(root)?;
        if reached.iter().any(|id| id.kind == crate::CONFLICT_KIND) {
            return Err(invalid("unresolved conflicts in the proposed source"));
        }
        let mut records: BTreeMap<_, _> = self
            .observed
            .into_iter()
            .filter(|(id, _)| reached.contains(id))
            .filter_map(|(id, row)| row.object.map(|object| (id, object)))
            .collect();
        // Even when the blob ID already exists, storage must compare exact
        // bytes; a retained blob fact doesn't prove byte-for-byte equality.
        records.insert(blob, Object::Blob(bytes));
        Ok((root, records))
    }
}

impl Structure for ObservationView {
    fn object(&self, id: Id) -> Result<&Object> {
        self.record(id)?
            .object()
            .ok_or_else(|| invalid("expected source metadata"))
    }
    fn require_blob(&self, id: Id) -> Result<()> {
        if id.kind != crate::BLOB_KIND {
            return Err(invalid("expected blob"));
        }
        self.record(id)?;
        Ok(())
    }
    fn store(&mut self, object: Object) -> Result<Id> {
        if matches!(object, Object::Blob(_)) {
            return Err(invalid("observation only stores blob identities"));
        }
        self.store_record(DecodedObject::constructed(object)?.into())
    }
    fn summaries(&self) -> &Summaries {
        &self.summaries
    }
    fn summaries_mut(&mut self) -> &mut Summaries {
        &mut self.summaries
    }
}

impl ObservationTree for ObservationView {
    type BlobError = Error;
    const MAX_OBSERVED_BYTES: usize = crate::capture::MAX_OBSERVED_BYTES;

    fn read(&self, root: Id, path: &[Vec<u8>]) -> Result<Entry> {
        self.read_binding(root, path)
    }
    fn list(&self, root: Id) -> Result<Vec<(Vec<u8>, Entry)>> {
        self.list_bindings(root, &[])
    }
    fn put(&mut self, root: Id, path: &[Vec<u8>], expected: Entry, value: Entry) -> Result<Id> {
        self.root(root)?;
        if root.kind == crate::CONFLICT_KIND {
            return Err(Error::Conflict(root));
        }
        validate_nonempty(path)?;
        if self.read_binding(root, path)? != expected {
            return Err(Error::Stale);
        }
        self.check_entry(&value, path)?;
        self.update_path(root, path, value)
    }
    fn empty(&mut self) -> Result<Id> {
        self.empty_map()
    }
    fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        self.build_directory(entries)
    }
    fn blob(&mut self, bytes: Vec<u8>) -> Result<Id> {
        self.record_blob(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_review_qualifies_both_sources_without_a_union_limit() {
        let mut engine = Engine::new();
        let file = |blob| Entry::File {
            blob,
            executable: false,
        };
        let old = engine.blob(vec![1; 200]).unwrap();
        let new = engine.blob(vec![2; 200]).unwrap();
        let before = engine.directory(vec![(b"f".to_vec(), file(old))]).unwrap();
        let after = engine.directory(vec![(b"f".to_vec(), file(new))]).unwrap();
        let records = || -> BTreeMap<Id, GraphRecord<Object>> {
            [before, after, old, new]
                .into_iter()
                .map(|id| {
                    let object = engine.object(id).unwrap();
                    let row = match object {
                        Object::Blob(bytes) => GraphRecord::blob(id, bytes).unwrap(),
                        _ => DecodedObject::constructed(object.clone()).unwrap().into(),
                    };
                    (id, row)
                })
                .collect()
        };
        let limits = Limits {
            objects: 2,
            bindings: 1,
            bytes: records()[&before].encoded_len() + 200,
        };
        let checked =
            |limits| CheckedSources::verify_independently([before, after], records(), limits, 256);
        let view = checked(limits).unwrap().into_observation(limits, 256);
        for path in [vec![], vec![b"f".to_vec()], vec![b"absent".to_vec()]] {
            assert_eq!(
                view.diff_at(before, after, &path).unwrap(),
                engine.diff_at(before, after, &path).unwrap()
            );
        }
        assert_eq!(
            view.list_directory_with_limit(before, 1).unwrap(),
            vec![(b"f".to_vec(), file(old))]
        );
        assert!(matches!(
            view.list_directory_with_limit(before, 0),
            Err(Error::Limit("directory bindings"))
        ));
        assert!(
            checked(Limits {
                objects: 1,
                ..limits
            })
            .is_err()
        );
        assert!(
            checked(Limits {
                bindings: 0,
                ..limits
            })
            .is_err()
        );
        assert!(
            checked(Limits {
                bytes: limits.bytes - 1,
                ..limits
            })
            .is_err()
        );
    }

    #[test]
    fn observed_blob_facts_preserve_exact_ids_and_candidate_bounds() {
        let mut engine = Engine::new();
        let file = |blob| Entry::File {
            blob,
            executable: false,
        };
        let kept = engine.blob(vec![1; 1024]).unwrap();
        let small = engine.blob(vec![2; 512]).unwrap();
        let before = engine
            .directory(vec![
                (b"kept".to_vec(), file(kept)),
                (b"edit".to_vec(), file(small)),
            ])
            .unwrap();
        let limits = Limits {
            bytes: engine.admitted_object(before).unwrap().encoded_len() + 1024 + 512,
            bindings: 16,
            objects: 16,
        };
        let view = |engine: &Engine, limits| {
            let records = [before, kept, small]
                .into_iter()
                .map(|id| {
                    (
                        id,
                        DecodedObject::constructed(engine.object(id).unwrap().clone())
                            .unwrap()
                            .into(),
                    )
                })
                .collect();
            CheckedSources::verify([before], records, limits, 2048)
                .unwrap()
                .into_observation(limits, 2048)
        };
        let mut limited = view(&engine, limits);
        let mut roomy = view(
            &engine,
            Limits {
                bytes: limits.bytes + 512,
                ..limits
            },
        );
        assert!(limited.record(kept).unwrap().object().is_none());
        let path = vec![b"edit".to_vec()];
        let new_bytes = vec![3; 1024];
        let expected_blob = engine.blob(new_bytes.clone()).unwrap();
        let expected =
            ObservationTree::put(&mut engine, before, &path, file(small), file(expected_blob))
                .unwrap();
        for view in [&mut limited, &mut roomy] {
            let observed_blob = view.blob(new_bytes.clone()).unwrap();
            assert_eq!(observed_blob, expected_blob);
            assert!(view.record(observed_blob).unwrap().object().is_none());
            let after = view
                .put(before, &path, file(small), file(observed_blob))
                .unwrap();
            assert_eq!(after, expected);
        }
        assert!(matches!(
            limited.diff_observed(before, expected),
            Err(Error::Limit("verification bytes"))
        ));
        assert_eq!(
            roomy.diff_observed(before, expected).unwrap(),
            engine.diff(before, expected).unwrap()
        );
        assert!(matches!(
            view(&engine, limits).replace_retained_file(
                before,
                &path,
                file(small),
                new_bytes.clone()
            ),
            Err(Error::Limit("verification bytes"))
        ));
        let (root, records) = view(&engine, roomy.limits)
            .replace_retained_file(before, &path, file(small), new_bytes)
            .unwrap();
        assert_eq!(root, expected);
        assert_eq!(
            records,
            BTreeMap::from([
                (root, engine.object(root).unwrap().clone()),
                (expected_blob, engine.object(expected_blob).unwrap().clone()),
            ])
        );
    }
}
