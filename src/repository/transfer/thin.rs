//! Named, checkout-free file proofs and direct-child publication. An operation
//! owns one SQLite snapshot; no verification facts escape that snapshot.
use super::*;
use crate::engine::{
    DecodedObject, ObservationTree, decode_path_node, read_path_scoped, verify_parent_history,
    verify_tip_history,
};
use rusqlite::Transaction;

mod saved;
pub use saved::SavedFileProposal;

#[cfg(test)]
mod tests;

/// One existing regular file's exact old binding and its replacement bytes.
/// This is an in-process input, not a serialized request or an access grant.
pub struct FileReplacement<'a> {
    pub path: &'a [Vec<u8>],
    pub expected: &'a Entry,
    pub bytes: &'a [u8],
    pub executable: bool,
}

// Each validated path has at most 256 components and 4096 bytes.
const MAX_FILES: usize = 256;

fn validate_files<'a>(paths: impl ExactSizeIterator<Item = &'a [Vec<u8>]>) -> Result<()> {
    if paths.len() == 0 || paths.len() > MAX_FILES {
        return Err(Error::Limit("file batch count must be 1..=256"));
    }
    let mut sorted = BTreeSet::new();
    for path in paths {
        if path.is_empty() {
            return Err(invalid("file batch requires a nonempty path"));
        }
        crate::validate_path(path)?;
        if !sorted.insert(path) {
            return Err(invalid("duplicate file path"));
        }
    }
    for (before, after) in sorted.iter().zip(sorted.iter().skip(1)) {
        if after.starts_with(before) {
            return Err(invalid("overlapping file paths"));
        }
    }
    Ok(())
}

impl Repository {
    /// Verify the exact named revision and return one standalone file proof.
    pub fn prove_ref_file(
        &self,
        name: &RefName,
        expected: RefValue,
        path: &[Vec<u8>],
    ) -> Result<RefFileProof> {
        self.file_proofs(name, expected, std::iter::once(path))?
            .pop()
            .ok_or_else(|| invalid("missing requested proof"))
    }

    /// Return independent proofs in request order, sharing one complete
    /// history check. Maps disclose sibling bindings. Accepts 1..=256 distinct
    /// regular files; repeated evidence counts toward the 256 MiB response cap.
    pub fn prove_ref_files(
        &self,
        name: &RefName,
        expected: RefValue,
        paths: &[crate::engine::Path],
    ) -> Result<Vec<RefFileProof>> {
        self.file_proofs(name, expected, paths.iter().map(Vec::as_slice))
    }

    fn file_proofs<'a>(
        &self,
        name: &RefName,
        expected: RefValue,
        paths: impl ExactSizeIterator<Item = &'a [Vec<u8>]> + Clone,
    ) -> Result<Vec<RefFileProof>> {
        validate_files(paths.clone())?;
        self.with_proof_snapshot(name, expected, |row, revision| {
            let mut total = 0;
            let revision_bytes = Object::Revision(revision.clone()).encode()?.len();
            paths
                .map(|path| {
                    budget(&mut total, revision_bytes)?;
                    let (entry, map_payloads) = proof_route(row, revision.root, path, &mut total)?;
                    let Entry::File { blob, .. } = entry else {
                        return Err(invalid(
                            "file proof requires an existing file at the exact path",
                        ));
                    };
                    // The same snapshot's full walk already authenticated this blob.
                    let bytes = query_payload(row, blob, |raw| {
                        bounded_length(raw.len() as u64)?;
                        budget(&mut total, raw.len())?;
                        Ok(raw.to_vec())
                    })?
                    .ok_or(Error::MissingObject(blob))?;
                    Ok(RefFileProof {
                        revision: revision.clone(),
                        map_payloads,
                        bytes,
                    })
                })
                .collect()
        })
    }

    /// Prove a missing component. Conflicts and non-directory ancestors
    /// never establish absence. This uses the same custody check as a file.
    pub fn prove_ref_absence(
        &self,
        name: &RefName,
        expected: RefValue,
        path: &[Vec<u8>],
    ) -> Result<RefAbsenceProof> {
        validate_files(std::iter::once(path))?;
        self.with_proof_snapshot(name, expected, |row, revision| {
            let mut total = Object::Revision(revision.clone()).encode()?.len();
            let (entry, map_payloads) = proof_route(row, revision.root, path, &mut total)?;
            if entry != Entry::Absent {
                return Err(invalid("absence proof requires a missing path component"));
            }
            Ok(RefAbsenceProof {
                revision,
                map_payloads,
            })
        })
    }

    fn with_proof_snapshot<T>(
        &self,
        name: &RefName,
        expected: RefValue,
        read: impl FnOnce(&mut rusqlite::Statement<'_>, Revision) -> Result<T>,
    ) -> Result<T> {
        self.ensure_idle()?;
        let tx = self.connection.unchecked_transaction()?;
        RefLease::Exact(expected).check(
            name,
            RefState::from_current(references::current(&tx, name)?),
        )?;
        let revision = history::read_revision(&tx, expected.revision)?;
        let result = {
            let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
            verify_tip_history(
                expected.revision,
                revision.root,
                limits(),
                MAX_BLOB_BYTES,
                |id| read_graph_record(&mut row, id),
            )?;
            read(&mut row, revision)?
        };
        tx.commit()?;
        Ok(result)
    }

    /// Receive a single witnessed replacement without moving the workspace.
    pub fn receive_file_replacement(
        &mut self,
        name: &RefName,
        base: RefValue,
        child: Revision,
        file: FileReplacement<'_>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.receive_file_replacements(name, base, child, &[file], request_key)
    }

    /// Reconstruct and publish exactly one direct child. All 1..=256 files
    /// must be distinct existing regular files witnessed at the same base.
    /// Retry with identical inputs; even replay requires a readable base.
    pub fn receive_file_replacements(
        &mut self,
        name: &RefName,
        base: RefValue,
        child: Revision,
        files: &[FileReplacement<'_>],
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        let request = FileRequest::new(name, base, child, files, request_key)?;
        self.publish_files(&request, || {})
    }

    fn publish_files(
        &mut self,
        request: &FileRequest<'_>,
        mut before_write: impl FnMut(),
    ) -> Result<RefReceipt> {
        // Only restart a rolled-back, pre-commit busy failure. A new snapshot
        // must recheck the original lease, request identity and retained bytes.
        let mut retried = false;
        loop {
            self.ensure_idle()?;
            let tx = self.connection.transaction()?;
            match request.apply(&tx, &mut before_write) {
                Ok(Outcome::Published(receipt)) => {
                    tx.commit()?;
                    return Ok(receipt);
                }
                Ok(Outcome::Replay(receipt)) => {
                    tx.rollback()?;
                    durability_fence(&self.connection)?;
                    return Ok(receipt);
                }
                Err(Error::Sqlite(rusqlite::Error::SqliteFailure(err, _)))
                    if err.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    tx.rollback()?;
                    self.ensure_idle()?;
                    if retried {
                        return Err(Error::PublicationBusy);
                    }
                    retried = true;
                    // A WAL reader cannot wait to upgrade while a writer owns
                    // the slot. Drain that writer *without* a read snapshot so
                    // we see its receipt or stale lease on our fresh attempt.
                    // Release the slot before doing any graph work.
                    match self
                        .connection
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                    {
                        Ok(turn) => turn.rollback()?,
                        Err(e)
                            if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
                        {
                            return Err(Error::PublicationBusy);
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(error) => {
                    tx.rollback()?;
                    return Err(error);
                }
            }
        }
    }
}

fn proof_route(
    row: &mut rusqlite::Statement<'_>,
    root: Id,
    path: &[Vec<u8>],
    total: &mut usize,
) -> Result<(Entry, Vec<Vec<u8>>)> {
    let mut payloads = Vec::new();
    let entry = read_path_scoped(root, path, |id| {
        query_payload(row, id, |raw| {
            budget(total, raw.len())?;
            let node = decode_path_node(id, raw)?;
            payloads.push(raw.to_vec());
            Ok(node)
        })?
        .ok_or(Error::MissingObject(id))
    })?;
    Ok((entry, payloads))
}

enum Outcome {
    Published(RefReceipt),
    Replay(RefReceipt),
}

struct PreparedFiles<'a> {
    view: crate::engine::ObservationView,
    owning: BTreeSet<Id>,
    roots: BTreeSet<Id>,
    supplied: BTreeMap<Id, &'a [u8]>,
}

struct FileRequest<'a> {
    name: &'a RefName,
    base: RefValue,
    revision: Id,
    child: DecodedObject,
    claimed_root: Id,
    files: &'a [FileReplacement<'a>],
    request_key: &'a str,
}

impl<'a> FileRequest<'a> {
    fn new(
        name: &'a RefName,
        base: RefValue,
        child: Revision,
        files: &'a [FileReplacement<'a>],
        request_key: &'a str,
    ) -> Result<Self> {
        check_request_key(request_key)?;
        if base.generation == 0
            || child.git_origin.is_some()
            || child.parents.as_slice() != [base.revision]
        {
            return Err(invalid(
                "file receive requires one parent at the leased revision",
            ));
        }
        validate_files(files.iter().map(|file| file.path))?;
        let mut bytes = 0;
        for file in files {
            if !matches!(file.expected, Entry::File { .. }) {
                return Err(invalid(
                    "file receive requires an existing regular file witness",
                ));
            }
            budget(&mut bytes, bounded_length(file.bytes.len() as u64)?)?;
        }
        let claimed_root = child.root;
        let child = DecodedObject::constructed(Object::Revision(child))?;
        let revision = child.id();
        Ok(Self {
            name,
            base,
            revision,
            child,
            claimed_root,
            files,
            request_key,
        })
    }

    fn apply(&self, tx: &Transaction<'_>, before_write: &mut impl FnMut()) -> Result<Outcome> {
        let update = RefUpdate {
            name: self.name,
            lease: RefLease::Exact(self.base),
            key: self.request_key,
            operation: RefOperation::ReceiveHistory {
                revision: self.revision,
            },
        };
        let prior = update.recover(tx)?;
        if prior.is_none() {
            update.check_before(tx)?;
        }
        let prepared = self.reconstruct(tx)?;
        if let Some(receipt) = prior {
            return Ok(Outcome::Replay(receipt));
        }
        let (mut staged, roots) = self.stage(tx, prepared)?;
        before_write();
        let receipt = Repository::insert_reference(tx, update, |tx| {
            require_shared_native_roots(tx, roots)?;
            staged.install(tx)?;
            Ok(self.revision)
        })?;
        Ok(Outcome::Published(receipt))
    }

    // Publication and private export must compare the same reachable bytes
    // against any existing rows, without admitting intermediate map versions.
    fn stage(
        &self,
        tx: &Transaction<'_>,
        prepared: PreparedFiles<'_>,
    ) -> Result<(StagedObjects, BTreeSet<Id>)> {
        let PreparedFiles {
            view,
            owning,
            roots,
            supplied,
        } = prepared;
        let mut staged = StagedObjects::default();
        for (id, bytes) in supplied {
            staged.stage(tx, id, bytes)?;
        }
        for (id, object) in view
            .observed_metadata()
            .filter(|(id, _)| owning.contains(id))
        {
            staged.stage_object(tx, id, object)?;
        }
        staged.stage_object(tx, self.revision, self.child.object())?;
        Ok((staged, roots))
    }

    // Validate the immutable proposal independently of any publication lease.
    fn reconstruct(&self, tx: &Transaction<'_>) -> Result<PreparedFiles<'a>> {
        let (prepared, parent, root) = prepare_files(tx, self.base, self.files)?;
        if root != self.claimed_root {
            return Err(invalid(
                "file replacement does not match a changed authored root",
            ));
        }
        prepared.view.verify_child(parent, &self.child)?;
        Ok(prepared)
    }
}

// A recovered proposal can also use this walk to derive a new root, but
// only after the caller explicitly supplies a fresh lease and request key.
fn prepare_files<'a>(
    tx: &Transaction<'_>,
    base: RefValue,
    files: &[FileReplacement<'a>],
) -> Result<(PreparedFiles<'a>, crate::engine::VerifiedParent, Id)> {
    let base_root = history::read_revision(tx, base.revision)?.root;
    let mut row = tx.prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    // Load the bounded source first. Its authenticated records can serve
    // the parent walk; no proposed bytes enter either check.
    let mut view = source_inventory::verify_sources([base_root], limits(), |id| {
        read_graph_record(&mut row, id)
    })?
    .into_observation(limits(), MAX_OBJECT_BYTES);
    let mut roots = BTreeSet::new();
    let parent = verify_parent_history(
        base.revision,
        Limits {
            bytes: usize::MAX,
            ..limits()
        },
        MAX_BLOB_BYTES,
        |id| -> Result<_> {
            if let Some(record) = view.retained_record(id) {
                return Ok(record.into_overlay());
            }
            let record = read_graph_record(&mut row, id)?;
            if let Some(Object::Revision(revision)) = record.object()
                && revision.parents.is_empty()
            {
                roots.insert(id);
            }
            Ok(record.into_overlay())
        },
    )?;
    let mut root = base_root;
    let mut supplied = BTreeMap::new();
    for file in files {
        let blob = view.record_blob(file.bytes)?;
        if let Some(prior) = supplied.insert(blob, file.bytes)
            && prior != file.bytes
        {
            return Err(invalid("object collision"));
        }
        let value = Entry::File {
            blob,
            executable: file.executable,
        };
        // Distinct existing leaves cannot change another witness.
        let next = view.put(root, file.path, file.expected.clone(), value)?;
        if next == root {
            return Err(invalid("file replacement requires a changed authored root"));
        }
        root = next;
    }
    if root == base_root {
        return Err(invalid("file replacement requires a changed authored root"));
    }
    let owning = view.verify_candidate(root)?;
    Ok((
        PreparedFiles {
            view,
            owning,
            roots,
            supplied,
        },
        parent,
        root,
    ))
}
