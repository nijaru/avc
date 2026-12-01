//! Explicit source-only and selected-history transfers. Canonical objects and
//! optional exact Git origins use checked owning closures and completion.
use super::references::{RefLease, RefUpdate};
use super::*;
use crate::{
    Revision,
    engine::Edit,
    git::{GitCommit, GitOid, GitTreeHasher},
};

/// One existing regular file's exact old binding and its replacement bytes.
/// This is an in-process input, not a serialized request or an access grant.
pub struct FileReplacement<'a> {
    pub path: &'a [Vec<u8>],
    pub expected: &'a Entry,
    pub bytes: &'a [u8],
    pub executable: bool,
}

type RawOrigin = (Id, GitOid, Vec<u8>);

#[derive(Clone, Copy)]
enum Format {
    Source,
    History,
}
impl Format {
    fn markers(self, origins: bool) -> (&'static [u8; 8], &'static [u8; 8]) {
        match self {
            Self::Source => (b"AVCEXP01", b"AVCEND01"),
            Self::History if origins => (b"AVCHIS03", b"AVCHEND3"),
            Self::History => (b"AVCHIS01", b"AVCHEND1"),
        }
    }
}

mod fork;
pub use fork::ForkPoint;
mod native;

struct Header {
    root: Id,
    revision: Option<Id>,
    count: usize,
    has_origins: bool,
}

impl Header {
    fn read(reader: &mut impl Read, hash: &mut blake3::Hasher, format: Format) -> Result<Self> {
        let magic = read_hashed::<8>(reader, hash)?;
        let has_origins = matches!(format, Format::History) && magic == *b"AVCHIS03";
        if magic != *format.markers(has_origins).0 {
            return Err(invalid("export version/magic"));
        }
        let root = Id::from_bytes(&read_hashed::<33>(reader, hash)?)?;
        let revision = if matches!(format, Format::History) {
            match read_hashed::<1>(reader, hash)?[0] {
                0 => None,
                1 => Some(Id::from_bytes(&read_hashed::<33>(reader, hash)?)?),
                _ => return Err(invalid("history authored-head tag")),
            }
        } else {
            None
        };
        check_roots(root, revision)?;
        let count = u64::from_le_bytes(read_hashed::<8>(reader, hash)?);
        if count == 0 || count > MAX_OBJECTS as u64 {
            return Err(Error::Limit("export object count"));
        }
        Ok(Self {
            root,
            revision,
            count: count as usize,
            has_origins,
        })
    }

    fn write(
        &self,
        writer: &mut impl Write,
        hash: &mut blake3::Hasher,
        format: Format,
    ) -> Result<()> {
        write_hashed(writer, hash, format.markers(self.has_origins).0)?;
        write_hashed(writer, hash, &self.root.to_bytes()?)?;
        if matches!(format, Format::History) {
            write_hashed(writer, hash, &[u8::from(self.revision.is_some())])?;
            if let Some(head) = self.revision {
                write_hashed(writer, hash, &head.to_bytes()?)?;
            }
        }
        write_hashed(writer, hash, &(self.count as u64).to_le_bytes())
    }
}

struct Bundle {
    root: Id,
    revision: Option<Id>,
    records: BTreeMap<Id, Vec<u8>>,
    origins: Vec<GitOrigin>,
    scope: OriginScope,
}
impl Bundle {
    fn checked(
        root: Id,
        revision: Option<Id>,
        records: BTreeMap<Id, Vec<u8>>,
        read_origins: impl FnOnce(&Engine, &BTreeMap<Id, Vec<u8>>) -> Result<Vec<RawOrigin>>,
    ) -> Result<Self> {
        check_roots(root, revision)?;
        let count = records.len();
        let mut engine = Engine::new();
        engine.import_roots(records, std::iter::once(root).chain(revision), limits())?;
        let exact = collect_closure(std::iter::once(root).chain(revision), |id| {
            encode_bounded(engine.object(id)?)
        })?;
        if exact.len() != count {
            return Err(invalid("export contains non-owning objects"));
        }
        let origins = check_origins(&engine, revision, &exact, read_origins(&engine, &exact)?)?;
        let scope = OriginScope::new(&origins)?;
        Ok(Self {
            root,
            revision,
            records: exact,
            origins,
            scope,
        })
    }

    fn read_body(
        mut reader: impl Read,
        mut hash: blake3::Hasher,
        header: Header,
        format: Format,
    ) -> Result<Self> {
        let Header {
            root,
            revision,
            count,
            has_origins,
        } = header;
        let mut records = BTreeMap::new();
        let mut previous = None;
        let mut total = 0;
        for _ in 0..count {
            let (id, payload) =
                read_record(&mut reader, &mut hash, &mut previous, Some(&mut total))?;
            Object::decode(id, &payload)?;
            records.insert(id, payload);
        }
        let mut origins = Vec::new();
        if has_origins {
            if revision.is_none() {
                return Err(invalid("origin history requires authored head"));
            }
            let count = u64::from_le_bytes(read_hashed::<8>(&mut reader, &mut hash)?);
            if count == 0 || count > MAX_OBJECTS as u64 {
                return Err(Error::Limit("history origin count"));
            }
            let mut previous = None;
            for _ in 0..count {
                let revision = Id::from_bytes(&read_hashed::<33>(&mut reader, &mut hash)?)?;
                if revision.kind != crate::REVISION_KIND
                    || previous.is_some_and(|id| id >= revision)
                {
                    return Err(invalid("history origins must be sorted unique revisions"));
                }
                previous = Some(revision);
                let commit = GitOid::from_bytes(&read_hashed::<21>(&mut reader, &mut hash)?)?;
                let length = bounded_length(u64::from_le_bytes(read_hashed::<8>(
                    &mut reader,
                    &mut hash,
                )?))?;
                budget(&mut total, length)?;
                let mut raw = vec![0; length];
                reader.read_exact(&mut raw)?;
                hash.update(&raw);
                origins.push((revision, commit, raw));
            }
        }
        read_completion(reader, hash, format.markers(has_origins).1)?;
        Self::checked(root, revision, records, |_, _| Ok(origins))
    }

    fn write(self, mut writer: impl Write, format: Format) -> Result<()> {
        let header = Header {
            root: self.root,
            revision: self.revision,
            count: self.records.len(),
            has_origins: !self.origins.is_empty(),
        };
        let mut hash = blake3::Hasher::new();
        header.write(&mut writer, &mut hash, format)?;
        for (id, payload) in self.records {
            write_record(&mut writer, &mut hash, id, &payload)?;
        }
        if !self.origins.is_empty() {
            write_hashed(
                &mut writer,
                &mut hash,
                &(self.origins.len() as u64).to_le_bytes(),
            )?;
            for origin in self.origins {
                write_hashed(&mut writer, &mut hash, &origin.revision.to_bytes()?)?;
                write_hashed(&mut writer, &mut hash, &origin.commit.to_bytes())?;
                write_hashed(
                    &mut writer,
                    &mut hash,
                    &(origin.raw_commit.len() as u64).to_le_bytes(),
                )?;
                write_hashed(&mut writer, &mut hash, &origin.raw_commit)?;
            }
        }
        write_completion(writer, hash, format.markers(header.has_origins).1)
    }
}

fn read_record(
    reader: &mut impl Read,
    hash: &mut blake3::Hasher,
    previous: &mut Option<Id>,
    total: Option<&mut usize>,
) -> Result<(Id, Vec<u8>)> {
    let id = Id::from_bytes(&read_hashed::<33>(reader, hash)?)?;
    if previous.is_some_and(|p| p >= id) {
        return Err(invalid("export records must be unique and sorted"));
    }
    *previous = Some(id);
    let length = bounded_length(u64::from_le_bytes(read_hashed::<8>(reader, hash)?))?;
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

fn check_origins(
    engine: &Engine,
    head: Option<Id>,
    records: &BTreeMap<Id, Vec<u8>>,
    raw: Vec<RawOrigin>,
) -> Result<Vec<GitOrigin>> {
    if raw.len() > MAX_OBJECTS {
        return Err(Error::Limit("history origin count"));
    }
    let mut total = 0;
    for payload in records.values() {
        budget(&mut total, payload.len())?;
    }
    if !raw.is_empty() && head.is_none() {
        return Err(invalid("origin history requires authored head"));
    }
    // The verified exact owning closure contains revisions only through the
    // selected head, never through the source selection.
    let mut required = BTreeSet::new();
    for &id in records.keys().filter(|id| id.kind == crate::REVISION_KIND) {
        let Object::Revision(native) = engine.object(id)? else {
            return Err(invalid("history ancestry requires revisions"));
        };
        if native.git_origin.is_some() {
            required.insert(id);
        }
    }
    let mut hasher = GitTreeHasher::new();
    let mut origins = Vec::new();
    let mut previous = None;
    for (revision, commit, raw) in raw {
        bounded_length(raw.len() as u64)?;
        budget(&mut total, raw.len())?;
        if previous.is_some_and(|id| id >= revision) || !required.remove(&revision) {
            return Err(invalid("unexpected origin or noncanonical origin order"));
        }
        previous = Some(revision);
        let Object::Revision(native) = engine.object(revision)? else {
            return Err(invalid("origin revision kind"));
        };
        let original = GitCommit::decode(commit, raw)?;
        git_bridge::verify_imported_revision(revision, native, &original)?;
        if hasher.tree(engine, native.root)? != original.tree {
            return Err(invalid("Git origin does not match original source tree"));
        }
        origins.push(GitOrigin {
            revision,
            commit,
            tree: original.tree,
            parents: original.parents,
            raw_commit: original.raw,
        });
    }
    if !required.is_empty() {
        return Err(invalid("missing required Git origin"));
    }
    // All imported projections are known exactly. Independently check every
    // owning continuation edge; the verified native graph is already acyclic.
    let mut projected = origins.iter().map(|o| (o.revision, o.commit)).collect();
    for origin in &origins {
        let Object::Revision(native) = engine.object(origin.revision)? else {
            return Err(invalid("Git import requires a revision"));
        };
        if let [parent] = native.parents.as_slice() {
            let oid = project_parent(engine, *parent, &mut projected, &mut hasher)?;
            git_bridge::verify_projected_parents(native, &origin.parents, &[oid])?;
        }
    }
    Ok(origins)
}

fn project_parent(
    engine: &Engine,
    tip: Id,
    projected: &mut BTreeMap<Id, GitOid>,
    hasher: &mut GitTreeHasher,
) -> Result<GitOid> {
    let mut pending = vec![(tip, false)];
    while let Some((id, finish)) = pending.pop() {
        if projected.contains_key(&id) {
            continue;
        }
        let Object::Revision(native) = engine.object(id)? else {
            return Err(invalid("Git projection requires revisions"));
        };
        if !finish {
            pending.push((id, true));
            pending.extend(native.parents.iter().map(|id| (*id, false)));
            continue;
        }
        let parents = native
            .parents
            .iter()
            .map(|id| projected[id])
            .collect::<Vec<_>>();
        let tree = hasher.candidate_tree(engine, native.root)?;
        projected.insert(
            id,
            crate::git::project_native_commit(id, native, tree, &parents)?,
        );
    }
    Ok(projected[&tip])
}

impl Repository {
    fn prepare_export(&self, root: Id, revision: Option<Id>) -> Result<Bundle> {
        self.ensure_idle()?;
        check_roots(root, revision)?;
        let records = collect_closure(std::iter::once(root).chain(revision), |id| {
            self.read_object(id)
        })?;
        Bundle::checked(root, revision, records, |engine, exact| {
            // All queried revisions exist before custody lookup. Immutable rows
            // remain valid if selection advances. Reuse the decoded objects.
            let scope = if revision.is_some() {
                OriginScope::load(&self.connection)?
            } else {
                None
            };
            let mut total = 0;
            for payload in exact.values() {
                budget(&mut total, payload.len())?;
            }
            let mut origins = Vec::new();
            for &id in exact.keys().filter(|id| id.kind == crate::REVISION_KIND) {
                let Object::Revision(native) = engine.object(id)? else {
                    return Err(invalid("history ancestry requires revisions"));
                };
                if let Some(origin) =
                    git_bridge::read_origin(&self.connection, id, native, scope.as_ref())?
                {
                    budget(&mut total, origin.raw_commit.len())?;
                    origins.push((id, origin.commit, origin.raw_commit));
                }
            }
            Ok(origins)
        })
    }

    /// Export exact source only, preserving the AVCEXP01 framing. No authored
    /// history, local selections, private receipts or orphan objects are included.
    /// Caller owns output flush/sync/publication; failure may leave partial bytes.
    pub fn export(&self, root: Id, writer: impl Write) -> Result<()> {
        self.prepare_export(root, None)?
            .write(writer, Format::Source)
    }

    /// Exclusively create and durably finish a source-only export. Preflight
    /// precedes creation; later I/O failure leaves incomplete output for inspection.
    pub fn export_file(&self, root: Id, path: &Path) -> Result<()> {
        let bundle = self.prepare_export(root, None)?;
        complete_file(path, |output| bundle.write(output, Format::Source))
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
        self.prepare_history_export(selected)?.write(self, writer)?;
        Ok(selected)
    }

    /// Durably publish a selected-history file by exclusive creation and checked
    /// file/parent syncs. Existing output is never overwritten or automatically removed.
    pub fn export_history_file(&self, path: &Path) -> Result<Selection> {
        self.write_history_file(self.status()?, path)
    }

    /// Export the source and authored ancestry selected by a committed capture.
    /// Current selection, live files and local receipts are not part of the
    /// transfer. Uses the same verification and exclusive output as history export.
    pub fn export_capture_history_file(&self, key: &str, path: &Path) -> Result<Selection> {
        self.write_history_file(self.captured_source(key)?, path)
    }

    fn write_history_file(&self, selected: Selection, path: &Path) -> Result<Selection> {
        let bundle = self.prepare_history_export(selected)?;
        complete_file(path, |output| bundle.write(self, output))?;
        Ok(selected)
    }

    fn prepare_history_export(&self, selected: Selection) -> Result<HistoryExport> {
        if let Some(native) = native::Export::prepare(self, selected)? {
            if selected.revision.is_some() {
                // As on the origin path, don't treat damaged import scope
                // metadata as absence of claims.
                OriginScope::load(&self.connection)?;
            }
            return Ok(HistoryExport::Native(native));
        }
        Ok(HistoryExport::WithOrigins(
            self.prepare_export(selected.root, selected.revision)?,
        ))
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

    /// Admit one complete, clean authored native history at an exact pin into
    /// an explicit untracked name. All parentless revisions must already be
    /// known native roots here. Selection and files are never changed.
    pub fn receive_history(
        &mut self,
        mut reader: impl Read,
        name: &RefName,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        if revision.kind != crate::REVISION_KIND {
            return Err(invalid("history receive requires an exact Revision ID"));
        }
        let mut hash = blake3::Hasher::new();
        let header = Header::read(&mut reader, &mut hash, Format::History)?;
        if header.has_origins {
            return Err(invalid("history receive does not admit Git origins"));
        }
        let staged = native::Import::read(reader, &header, hash)?;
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

        // The client supplies neither reusable objects nor proof nodes. Read
        // the complete retained base, including historical/off-path bytes, and
        // recover the exact candidate independently from the witnessed intent.
        let mut engine = self.load_root(base.revision)?;
        let Object::Revision(parent) = engine.object(base.revision)? else {
            return Err(invalid("file receive requires a Revision lease"));
        };
        let base_root = parent.root;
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
        engine.store(child)?;
        let records = engine
            .verify_bounded_closure(revision, limits(), MAX_OBJECT_BYTES)?
            .into_iter()
            .map(|id| Ok((id, encode_bounded(engine.object(id)?)?)))
            .collect::<Result<_>>()?;
        self.admit_verified_native_history(update, revision, records)
    }

    // Both receive forms commit the same effect: the exact pinned native graph
    // and one scoped ref receipt. Call only after verifying the whole input.
    fn admit_verified_native_history(
        &mut self,
        update: RefUpdate<'_>,
        revision: Id,
        records: BTreeMap<Id, Vec<u8>>,
    ) -> Result<RefReceipt> {
        if let Some(prior) = update.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        let prepared = (|| -> Result<_> {
            update.check_before(&self.connection)?;
            let mut roots = Vec::new();
            for &id in records.keys().filter(|id| id.kind == crate::REVISION_KIND) {
                if bundle_revision(&records, id)?.parents.is_empty() {
                    roots.push(id);
                }
            }
            Ok((self.prepare_objects(records)?, roots))
        })();
        let (objects, roots) = match prepared {
            Ok(value) => value,
            Err(error) => {
                // Preflight may race an identical request that commits first.
                return update.recover_committed(&self.connection)?.ok_or(error);
            }
        };
        self.publish_reference(update, |tx| {
            // Check against the receiver under the same lock as publication,
            // before installing anything. Concurrent Git admission can add an
            // origin claim even for a revision whose bytes were already here.
            require_shared_native_roots(tx, &roots)?;
            insert_objects(tx, objects)?;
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
        if matches!(format, Format::History) && !header.has_origins {
            let staged = native::Import::read(reader, &header, hash)?;
            return staged.publish(self, header, request_key, prior);
        }
        let bundle = Bundle::read_body(reader, hash, header, format)?;
        self.admit_bundle(bundle, format, request_key, prior)
    }

    fn admit_bundle(
        &mut self,
        bundle: Bundle,
        format: Format,
        request_key: &str,
        prior: Option<SelectionReceipt>,
    ) -> Result<SelectionReceipt> {
        let mutation = match format {
            Format::Source => Mutation::Source {
                root: bundle.root,
                empty_only: true,
            },
            Format::History => Mutation::ImportHistory {
                root: bundle.root,
                revision: bundle.revision,
                origins: &bundle.origins,
                scope: &bundle.scope,
            },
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
        // Check retained rows before inserting anything: absent dependencies in
        // an old row are corruption, never silently repaired by imported payloads.
        let prepared = self.prepare_objects(bundle.records)?;
        self.publish(0, request_key, prepared, mutation)
    }
}

enum HistoryExport {
    Native(native::Export),
    WithOrigins(Bundle),
}

impl HistoryExport {
    fn write(self, repo: &Repository, writer: impl Write) -> Result<()> {
        match self {
            Self::Native(native) => native.write(repo, writer),
            Self::WithOrigins(bundle) => bundle.write(writer, Format::History),
        }
    }
}

fn bundle_revision(records: &BTreeMap<Id, Vec<u8>>, id: Id) -> Result<crate::Revision> {
    let payload = records.get(&id).ok_or(Error::MissingObject(id))?;
    let Object::Revision(revision) = Object::decode(id, payload)? else {
        return Err(invalid("history ancestry requires revisions"));
    };
    Ok(revision)
}

fn require_shared_native_roots(connection: &Connection, roots: &[Id]) -> Result<()> {
    let scope = OriginScope::load(connection)?;
    for &id in roots {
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
