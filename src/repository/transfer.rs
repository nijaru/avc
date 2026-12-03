//! Explicit source-only and selected-history transfers. Canonical objects and
//! optional exact Git origins use checked owning closures and completion.
use super::references::{RefLease, RefUpdate};
use super::*;
use crate::{Revision, engine::Edit};

/// One existing regular file's exact old binding and its replacement bytes.
/// This is an in-process input, not a serialized request or an access grant.
pub struct FileReplacement<'a> {
    pub path: &'a [Vec<u8>],
    pub expected: &'a Entry,
    pub bytes: &'a [u8],
    pub executable: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Format {
    Source,
    History,
    LargeHistory,
}
impl Format {
    fn markers(self, origins: bool) -> (&'static [u8; 8], &'static [u8; 8]) {
        match self {
            Self::Source => (b"AVCEXP01", b"AVCEND01"),
            Self::History if origins => (b"AVCHIS03", b"AVCHEND3"),
            Self::History => (b"AVCHIS01", b"AVCHEND1"),
            Self::LargeHistory => (b"AVCHIS04", b"AVCHEND4"),
        }
    }

    fn require_supported(self) -> Result<()> {
        if self == Self::LargeHistory && !cfg!(feature = "experimental-large-blobs") {
            return Err(invalid(
                "large-blob history requires an experimental-large-blobs build",
            ));
        }
        Ok(())
    }

    fn blob_limit(self) -> usize {
        if self == Self::LargeHistory {
            MAX_BLOB_BYTES
        } else {
            MAX_OBJECT_BYTES
        }
    }

    fn check_record(self, id: Id, length: u64) -> Result<usize> {
        let maximum = if id.kind == crate::BLOB_KIND {
            self.blob_limit()
        } else {
            MAX_OBJECT_BYTES
        };
        check_object_length(length, maximum)
    }
}

mod fork;
pub use fork::ForkPoint;
mod history_stream;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod lifecycle;
mod origins;
mod peer;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod publication;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use peer::{
    NativeFetchTarget, NativePeerBinding, NativePublication, NativeRefPage, PullHistory, TlsPeer,
    serve_native,
};

struct Header {
    format: Format,
    root: Id,
    revision: Option<Id>,
    count: usize,
    has_origins: bool,
}

impl Header {
    fn read(reader: &mut impl Read, hash: &mut blake3::Hasher, format: Format) -> Result<Self> {
        format.require_supported()?;
        let magic = read_hashed::<8>(reader, hash)?;
        let mut has_origins = format == Format::History && magic == *b"AVCHIS03";
        if magic != *format.markers(has_origins).0 {
            return Err(invalid("export version/magic"));
        }
        if format == Format::LargeHistory {
            has_origins = match read_hashed::<1>(reader, hash)?[0] {
                0 => false,
                1 => true,
                _ => return Err(invalid("history origin tag")),
            };
        }
        let root = Id::from_bytes(&read_hashed::<33>(reader, hash)?)?;
        let revision = if format != Format::Source {
            match read_hashed::<1>(reader, hash)?[0] {
                0 => None,
                1 => Some(Id::from_bytes(&read_hashed::<33>(reader, hash)?)?),
                _ => return Err(invalid("history authored-head tag")),
            }
        } else {
            None
        };
        check_roots(root, revision)?;
        if has_origins && revision.is_none() {
            return Err(invalid("origin history requires authored head"));
        }
        let count = u64::from_le_bytes(read_hashed::<8>(reader, hash)?);
        if count == 0 || count > MAX_OBJECTS as u64 {
            return Err(Error::Limit("export object count"));
        }
        Ok(Self {
            format,
            root,
            revision,
            count: count as usize,
            has_origins,
        })
    }

    fn write(&self, writer: &mut impl Write, hash: &mut blake3::Hasher) -> Result<()> {
        write_hashed(writer, hash, self.format.markers(self.has_origins).0)?;
        if self.format == Format::LargeHistory {
            write_hashed(writer, hash, &[u8::from(self.has_origins)])?;
        }
        write_hashed(writer, hash, &self.root.to_bytes()?)?;
        if self.format != Format::Source {
            write_hashed(writer, hash, &[u8::from(self.revision.is_some())])?;
            if let Some(head) = self.revision {
                write_hashed(writer, hash, &head.to_bytes()?)?;
            }
        }
        write_hashed(writer, hash, &(self.count as u64).to_le_bytes())
    }
}

fn check_source(root: Id, records: BTreeMap<Id, Vec<u8>>) -> Result<BTreeMap<Id, Vec<u8>>> {
    let count = records.len();
    let mut engine = Engine::new();
    engine.import(records, root, limits())?;
    let exact = collect_closure([root], |id| encode_bounded(engine.object(id)?))?;
    if exact.len() != count {
        return Err(invalid("export contains non-owning objects"));
    }
    Ok(exact)
}

fn read_source(
    mut reader: impl Read,
    mut hash: blake3::Hasher,
    header: Header,
) -> Result<BTreeMap<Id, Vec<u8>>> {
    let mut records = BTreeMap::new();
    let mut previous = None;
    let mut total = 0;
    for _ in 0..header.count {
        let (id, payload) = read_record(
            &mut reader,
            &mut hash,
            &mut previous,
            Format::Source,
            Some(&mut total),
        )?;
        Object::decode(id, &payload)?;
        records.insert(id, payload);
    }
    read_completion(reader, hash, Format::Source.markers(false).1)?;
    check_source(header.root, records)
}

fn write_source(mut writer: impl Write, root: Id, records: BTreeMap<Id, Vec<u8>>) -> Result<()> {
    let mut hash = blake3::Hasher::new();
    Header {
        format: Format::Source,
        root,
        revision: None,
        count: records.len(),
        has_origins: false,
    }
    .write(&mut writer, &mut hash)?;
    for (id, payload) in records {
        write_record(&mut writer, &mut hash, id, &payload)?;
    }
    write_completion(writer, hash, Format::Source.markers(false).1)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const RECORD_HEADER_BYTES: u64 = 33 + 8;

fn read_record(
    reader: &mut impl Read,
    hash: &mut blake3::Hasher,
    previous: &mut Option<Id>,
    format: Format,
    total: Option<&mut usize>,
) -> Result<(Id, Vec<u8>)> {
    let id = Id::from_bytes(&read_hashed::<33>(reader, hash)?)?;
    if previous.is_some_and(|p| p >= id) {
        return Err(invalid("export records must be unique and sorted"));
    }
    *previous = Some(id);
    let length = format.check_record(id, u64::from_le_bytes(read_hashed::<8>(reader, hash)?))?;
    if let Some(total) = total {
        budget(total, length)?;
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    hash.update(&payload);
    Ok((id, payload))
}

fn write_record(
    writer: &mut impl Write,
    hash: &mut blake3::Hasher,
    id: Id,
    payload: &[u8],
) -> Result<()> {
    write_hashed(writer, hash, &id.to_bytes()?)?;
    write_hashed(writer, hash, &(payload.len() as u64).to_le_bytes())?;
    write_hashed(writer, hash, payload)
}

fn read_completion(mut reader: impl Read, mut hash: blake3::Hasher, end: &[u8; 8]) -> Result<()> {
    if read_hashed::<8>(&mut reader, &mut hash)? != *end {
        return Err(invalid("incomplete export"));
    }
    let mut digest = [0; 32];
    reader.read_exact(&mut digest)?;
    if digest != *hash.finalize().as_bytes() {
        return Err(invalid("export checksum"));
    }
    require_eof(&mut reader)
}

fn write_completion(mut writer: impl Write, mut hash: blake3::Hasher, end: &[u8; 8]) -> Result<()> {
    write_hashed(&mut writer, &mut hash, end)?;
    writer.write_all(hash.finalize().as_bytes())?;
    Ok(())
}

impl Repository {
    fn prepare_source_export(&self, root: Id) -> Result<BTreeMap<Id, Vec<u8>>> {
        self.ensure_idle()?;
        check_roots(root, None)?;
        check_source(
            root,
            collect_closure([root], |id| {
                let payload = self.read_object(id)?;
                bounded_length(payload.len() as u64)?;
                Ok(payload)
            })?,
        )
    }

    /// Export exact source only, preserving the AVCEXP01 framing. No authored
    /// history, local selections, private receipts or orphan objects are included.
    /// Caller owns output flush/sync/publication; failure may leave partial bytes.
    pub fn export(&self, root: Id, writer: impl Write) -> Result<()> {
        write_source(writer, root, self.prepare_source_export(root)?)
    }

    /// Exclusively create and durably finish a source-only export. Preflight
    /// precedes creation; later I/O failure leaves incomplete output for inspection.
    pub fn export_file(&self, root: Id, path: &Path) -> Result<()> {
        let records = self.prepare_source_export(root)?;
        complete_file(path, |output| write_source(output, root, records))
    }

    /// Export the selected source and optional authored head with their exact
    /// combined owning closure, including ancestor revisions and historical source.
    /// Captures both selections in one SQL read. Immutable rows are never deleted,
    /// so later selection advances cannot invalidate this captured closure.
    /// Returned generation is diagnostic only and is NOT encoded into the stream.
    /// Caller owns flush/sync/publication. Exact Git origins accompany reachable
    /// anchors; receipts, instance, workspace and derived Git maps do not.
    /// This is selected history, not all repository state or foreign Git ancestry.
    pub fn export_history(&self, writer: impl Write) -> Result<Selection> {
        let selected = self.status()?;
        history_stream::Export::prepare(self, selected)?.write(self, writer)?;
        Ok(selected)
    }

    /// Durably publish a selected-history file by exclusive creation and checked
    /// file/parent syncs. Existing output is never overwritten or automatically removed.
    pub fn export_history_file(&self, path: &Path) -> Result<Selection> {
        self.write_history_file(self.status()?, path, Format::History)
    }

    /// Export the source and authored ancestry selected by a committed capture.
    /// Current selection, live files and local receipts are not part of the
    /// transfer. Uses the same verification and exclusive output as history export.
    pub fn export_capture_history_file(&self, key: &str, path: &Path) -> Result<Selection> {
        self.write_history_file(self.captured_source(key)?, path, Format::History)
    }

    /// Explicit AVCHIS04 export for the large-blob experiment. Legacy bundles
    /// and network transfers cannot use this profile.
    pub fn export_large_blob_history_file(
        &self,
        path: &Path,
        capture: Option<&str>,
    ) -> Result<Selection> {
        Format::LargeHistory.require_supported()?;
        let selected = match capture {
            Some(key) => self.captured_source(key)?,
            None => self.status()?,
        };
        self.write_history_file(selected, path, Format::LargeHistory)
    }

    fn write_history_file(
        &self,
        selected: Selection,
        path: &Path,
        format: Format,
    ) -> Result<Selection> {
        let export = history_stream::Export::prepare_as(self, selected, format)?;
        complete_file(path, |output| export.write(self, output))?;
        Ok(selected)
    }

    /// Verify a complete source-only stream before admission into an untouched
    /// initialized store. Exact retry returns its original receipt; EOF is required.
    pub fn import(&mut self, reader: impl Read, request_key: &str) -> Result<SelectionReceipt> {
        self.import_transfer(reader, request_key, Format::Source)
    }

    /// Restore exact selected source/head, not original generations, request keys
    /// or store identity. All input verification precedes any admission. Payloads,
    /// selected source/head and a new typed receipt publish in one SQLite transaction.
    /// An identical retry may recover the original result after later local edits.
    pub fn import_history(
        &mut self,
        reader: impl Read,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.import_transfer(reader, request_key, Format::History)
    }

    /// Explicitly import an AVCHIS04 bundle into a fresh large-blob test store.
    /// Applies the same atomic admission and retry semantics as legacy history.
    pub fn import_large_blob_history(
        &mut self,
        reader: impl Read,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        self.import_transfer(reader, request_key, Format::LargeHistory)
    }

    /// Admit one complete, clean authored native history at an exact pin into
    /// an explicit untracked name. All parentless revisions must already be
    /// known native roots here. Selection and files are never changed.
    pub fn receive_history(
        &mut self,
        reader: impl Read,
        name: &RefName,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.receive_history_as(
            reader,
            name,
            revision,
            expected_generation,
            request_key,
            Format::History,
        )
    }

    /// Apply the same named receive checks to an explicit, native-only
    /// AVCHIS04 bundle. Available only in the large-blob test build.
    pub fn receive_large_blob_history(
        &mut self,
        reader: impl Read,
        name: &RefName,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.receive_history_as(
            reader,
            name,
            revision,
            expected_generation,
            request_key,
            Format::LargeHistory,
        )
    }

    fn receive_history_as(
        &mut self,
        mut reader: impl Read,
        name: &RefName,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
        format: Format,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if revision.kind != crate::REVISION_KIND {
            return Err(invalid("history receive requires an exact Revision ID"));
        }
        let mut hash = blake3::Hasher::new();
        let header = Header::read(&mut reader, &mut hash, format)?;
        if header.has_origins {
            return Err(invalid("history receive does not admit Git origins"));
        }
        let staged = history_stream::Import::read(reader, &header, hash)?;
        // A verified clean native bundle has exactly the owning graph of the
        // pinned revision and no extra metadata to bind into the request key.
        let update = RefUpdate {
            name,
            lease: RefLease::Generation(expected_generation),
            key: request_key,
            operation: RefOperation::ReceiveHistory { revision },
        };
        staged.receive(self, header, update, revision)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn require_peer_receive(
        &self,
        revision: Id,
        expected: Option<RefValue>,
        key: &str,
    ) -> Result<()> {
        self.ensure_idle()?;
        check_request_key(key)?;
        if revision.kind != crate::REVISION_KIND
            || expected
                .is_some_and(|tip| tip.generation == 0 || tip.revision.kind != crate::REVISION_KIND)
        {
            return Err(invalid(
                "native exchange requires revision IDs and a valid reference lease",
            ));
        }
        Ok(())
    }

    /// Verify the complete peer stream before acknowledging a receipt or
    /// acquiring a write transaction. New names may start a new lineage;
    /// existing names require the exact old revision and generation.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn receive_peer_history(
        &mut self,
        mut reader: impl Read,
        name: &RefName,
        revision: Id,
        expected: Option<RefValue>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.require_peer_receive(revision, expected, request_key)?;
        let mut hash = blake3::Hasher::new();
        let header = Header::read(&mut reader, &mut hash, Format::History)?;
        let staged = history_stream::Import::read(reader, &header, hash)?;
        staged.receive_peer(self, header, name, revision, expected, request_key)
    }

    /// Reconstruct and receive an exact authored direct child of a named native
    /// tip, from one changed file instead of a full history stream. Both the
    /// tip revision and generation are leased; selection and files are untouched.
    /// Author metadata comes from `child`, not from a holder identity or clock.
    /// Even on retry, reconstruction needs the fully readable retained base.
    pub fn receive_file_replacement(
        &mut self,
        name: &RefName,
        base: RefValue,
        child: Revision,
        file: FileReplacement<'_>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if base.generation == 0
            || child.git_origin.is_some()
            || child.parents.as_slice() != [base.revision]
        {
            return Err(invalid(
                "file receive requires one parent at the leased revision",
            ));
        }
        if !matches!(file.expected, Entry::File { .. }) {
            return Err(invalid(
                "file receive requires an existing regular file witness",
            ));
        }
        if file.path.is_empty() {
            return Err(invalid("file receive requires a nonempty path"));
        }
        crate::validate_path(file.path)?;
        bounded_length(file.bytes.len() as u64)?;
        let claimed_root = child.root;
        let child = Object::Revision(child);
        let revision = child.id()?;
        let update = RefUpdate {
            name,
            lease: RefLease::Exact(base),
            key: request_key,
            operation: RefOperation::ReceiveHistory { revision },
        };
        if let Err(error) = update.check_before(&self.connection)
            && update.recover(&self.connection)?.is_none()
        {
            return Err(error);
        }

        // Check the original retained closure without an overlay: the new
        // file might reproduce a missing historical object, which must still
        // cause refusal. The client supplies no reusable objects or proofs.
        let base_root = self.revision(base.revision)?.root;
        self.verify(base.revision)?;
        let mut engine = self.load_root(base_root)?;
        let blob = engine.blob(file.bytes.to_vec())?;
        let root = engine.edit(
            base_root,
            &[Edit {
                path: file.path.to_vec(),
                expected: file.expected.clone(),
                value: Entry::File {
                    blob,
                    executable: file.executable,
                },
            }],
        )?;
        if root == base_root || root != claimed_root {
            return Err(invalid(
                "file replacement does not match a changed authored root",
            ));
        }
        let ids = engine.verify_bounded_closure(root, limits(), MAX_OBJECT_BYTES)?;
        engine.store(child)?;
        let mut roots = BTreeSet::new();
        self.verify_graph_visiting(
            [revision],
            Limits {
                bytes: usize::MAX,
                ..limits()
            },
            |id| match engine.object(id) {
                Ok(object) => Ok(Some(Cow::Borrowed(object))),
                Err(crate::Error::NeedObjects(_)) => Ok(None),
                Err(error) => Err(error.into()),
            },
            |id, revision| {
                if revision.parents.is_empty() {
                    roots.insert(id);
                }
            },
        )?;
        if let Some(prior) = update.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        let prepared = (|| -> Result<_> {
            update.check_before(&self.connection)?;
            let mut objects = StagedObjects::default();
            for id in ids.into_iter().chain([revision]) {
                objects.stage(&self.connection, id, &encode_bounded(engine.object(id)?)?)?;
            }
            Ok(objects)
        })();
        let mut objects = match prepared {
            Ok(objects) => objects,
            Err(error) => {
                // Preflight may race an identical request that commits first.
                return update.recover_committed(&self.connection)?.ok_or(error);
            }
        };
        self.publish_reference(update, |tx| {
            // Admission and the native ancestry fence share the name lease.
            require_shared_native_roots(tx, roots)?;
            objects.install(tx)?;
            Ok(revision)
        })
    }

    fn import_transfer(
        &mut self,
        mut reader: impl Read,
        request_key: &str,
        format: Format,
    ) -> Result<SelectionReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let prior = self.selection_receipt(request_key)?;
        let mut hash = blake3::Hasher::new();
        let header = Header::read(&mut reader, &mut hash, format)?;
        if header.format != Format::Source {
            let staged = history_stream::Import::read(reader, &header, hash)?;
            return staged.publish(self, header, request_key, prior);
        }
        let root = header.root;
        let records = read_source(reader, hash, header)?;
        let mutation = Mutation::Source {
            root,
            empty_only: true,
        };
        if let Some(prior) = prior {
            return self.reconcile(prior, 0, mutation);
        }
        if self.status()?.generation != 0 {
            if let Some(prior) = self.selection_receipt(request_key)? {
                return self.reconcile(prior, 0, mutation);
            }
            return Err(Error::NotEmpty);
        }
        let prepared = self.prepare_objects(records)?;
        self.publish(0, request_key, prepared, mutation)
    }
}

fn require_shared_native_roots(
    connection: &Connection,
    roots: impl IntoIterator<Item = Id>,
) -> Result<()> {
    let scope = OriginScope::load(connection)?;
    for id in roots {
        // Existing object slots have already been verified. A missing root
        // in the store is a new ancestry boundary, not shared history.
        let present: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE id = ?1)",
            [id.to_bytes()?.as_slice()],
            |row| row.get(0),
        )?;
        if !present
            || git_bridge::read_origin(
                connection,
                id,
                &history::read_revision(connection, id)?,
                scope.as_ref(),
            )?
            .is_some()
        {
            return Err(invalid(
                "history receive requires shared native ancestry roots",
            ));
        }
    }
    Ok(())
}

fn check_roots(root: Id, revision: Option<Id>) -> Result<()> {
    require_source_root(root)?;
    if revision.is_some_and(|id| id.kind != crate::REVISION_KIND) {
        return Err(invalid("history authored head requires a Revision ID"));
    }
    Ok(())
}

fn complete_file<T>(path: &Path, write: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let result = write(&mut output)?;
    sync_file(&output)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    sync_directory(parent)?;
    sync_file(&output)?;
    Ok(result)
}
fn write_hashed(writer: &mut impl Write, hash: &mut blake3::Hasher, bytes: &[u8]) -> Result<()> {
    writer.write_all(bytes)?;
    hash.update(bytes);
    Ok(())
}
fn read_hashed<const N: usize>(
    reader: &mut impl Read,
    hash: &mut blake3::Hasher,
) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    hash.update(&bytes);
    Ok(bytes)
}
fn require_eof(reader: &mut impl Read) -> Result<()> {
    let mut extra = [0];
    loop {
        match reader.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(invalid("trailing bytes")),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}
