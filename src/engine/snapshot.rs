use super::*;
use crate::{
    BLOB_KIND, Revision,
    repository::{MAX_OBJECTS, MAX_SOURCE_BYTES, MAX_SOURCE_METADATA_BYTES, object_byte_limit},
};

/// Canonical assembly for one new native source. The importer holds the blob
/// bytes separately until publication; this builder keeps only verified facts.
#[derive(Default)]
pub(crate) struct SnapshotAssembly {
    records: BTreeMap<Id, GraphRecord<Object>>,
    summaries: Summaries,
    bytes: usize,
    metadata_bytes: usize,
}

impl SnapshotAssembly {
    pub(crate) fn blob(&mut self, id: Id, bytes: &[u8]) -> Result<()> {
        let record = GraphRecord::blob(id, bytes)?;
        self.insert(id, record)
    }

    pub(crate) fn directory(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        self.build_directory(entries)
    }

    pub(crate) fn anchor(&mut self, revision: Revision) -> Result<Id> {
        if !revision.parents.is_empty() {
            return Err(invalid("snapshot anchor must be parentless"));
        }
        self.root(revision.root)?;
        self.store(Object::Revision(revision))
    }

    /// Proof for this source or anchor, not the union of all staged snapshots.
    pub(crate) fn finish(
        self,
        root: Id,
        limits: Limits,
        max_object_bytes: usize,
    ) -> Result<(u64, impl Iterator<Item = (Id, Object)>)> {
        let reached = verify_graph_records([root], limits, max_object_bytes, |id| {
            self.records
                .get(&id)
                .map(GraphRecord::as_ref)
                .ok_or(Error::NeedObjects(id))
        })?;
        if reached.len() != self.records.len() {
            return Err(invalid("Git snapshot contains non-owning objects"));
        }
        Ok((
            self.bytes as u64,
            self.records
                .into_iter()
                .filter_map(|(id, row)| row.object.map(|object| (id, object))),
        ))
    }

    fn insert(&mut self, id: Id, record: GraphRecord<Object>) -> Result<()> {
        if let Some(previous) = self.records.get(&id) {
            // The payload owner checks exact equality for repeated blobs.
            if previous.bytes != record.bytes || previous.object != record.object {
                return Err(invalid("object hash collision"));
            }
        } else {
            let length = record.encoded_len();
            if length > object_byte_limit(id.kind) {
                return Err(Error::Limit("object payload bytes"));
            }
            if self.records.len() == MAX_OBJECTS {
                return Err(Error::Limit("Git snapshot objects"));
            }
            if length > MAX_SOURCE_BYTES - self.bytes {
                return Err(Error::Limit("Git snapshot native bytes"));
            }
            if id.kind != BLOB_KIND {
                if length > MAX_SOURCE_METADATA_BYTES - self.metadata_bytes {
                    return Err(Error::Limit("Git snapshot native metadata bytes"));
                }
                self.metadata_bytes += length;
            }
            self.bytes += length;
            self.records.insert(id, record);
        }
        Ok(())
    }
}

impl Structure for SnapshotAssembly {
    fn object(&self, id: Id) -> Result<&Object> {
        self.records
            .get(&id)
            .and_then(GraphRecord::object)
            .ok_or(Error::NeedObjects(id))
    }

    fn require_blob(&self, id: Id) -> Result<()> {
        if id.kind != BLOB_KIND {
            return Err(invalid("expected Blob ID"));
        }
        self.records
            .get(&id)
            .map(|_| ())
            .ok_or(Error::NeedObjects(id))
    }

    fn store(&mut self, object: Object) -> Result<Id> {
        let record = DecodedObject::constructed(object)?;
        let id = record.id;
        self.insert(id, record.into())?;
        Ok(id)
    }

    fn summaries(&self) -> &Summaries {
        &self.summaries
    }

    fn summaries_mut(&mut self) -> &mut Summaries {
        &mut self.summaries
    }
}
