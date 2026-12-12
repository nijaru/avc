//! Private retry inputs, not a repository pin or a portable history archive.
use super::*;

const START: &[u8; 8] = b"AVCFPR01";
const END: &[u8; 8] = b"AVCFEND1";

struct SavedEdit {
    path: crate::engine::Path,
    expected: Entry,
    bytes: Vec<u8>,
    executable: bool,
}

/// An immutable request recovered from a trusted private file. The checksum
/// detects damage, not malicious substitution. Publishing rechecks custody.
pub struct SavedFileProposal {
    instance: [u8; 16],
    name: RefName,
    base: RefValue,
    child: Revision,
    files: Vec<SavedEdit>,
    key: String,
}

fn instance(connection: &Connection) -> Result<[u8; 16]> {
    Ok(connection.query_row(
        "SELECT instance FROM repository WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

impl Repository {
    /// Verify a batch at its immutable base, then durably create a private
    /// request file in a trusted directory. Even a stale proposal can be saved.
    /// This neither reserves the name or key nor pins history in the store.
    pub fn save_file_proposal(
        &self,
        output: &Path,
        name: &RefName,
        base: RefValue,
        child: Revision,
        files: &[FileReplacement<'_>],
        request_key: &str,
    ) -> Result<Id> {
        self.ensure_idle()?;
        let request = FileRequest::new(name, base, child, files, request_key)?;
        let tx = self.connection.unchecked_transaction()?;
        let store = instance(&tx)?;
        request.reconstruct(&tx)?;
        tx.commit()?;
        request.save(output, store)
    }
}

impl FileRequest<'_> {
    fn save(&self, output: &Path, store: [u8; 16]) -> Result<Id> {
        bounded_length(self.child.encoded_len() as u64)?;
        // Never expose a partial request at the chosen path or replace a
        // previous recovery file. Do not keep the WAL snapshot during fsync.
        let directory = parent(output);
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        self.write_saved(staged.as_file_mut(), store)?;
        install_standalone(staged.into_temp_path(), output)?;
        Ok(self.revision)
    }

    fn write_saved(&self, file: &mut File, store: [u8; 16]) -> Result<()> {
        let mut hash = blake3::Hasher::new();
        write_hashed(file, &mut hash, START)?;
        write_hashed(file, &mut hash, &store)?;
        write_field(file, &mut hash, self.name.as_str().as_bytes())?;
        write_field(file, &mut hash, self.request_key.as_bytes())?;
        write_hashed(file, &mut hash, &self.base.generation.to_le_bytes())?;
        // The sole parent already binds the base revision.
        write_record(
            file,
            &mut hash,
            self.revision,
            &self.child.object().encode()?,
        )?;
        write_hashed(file, &mut hash, &(self.files.len() as u32).to_le_bytes())?;
        for edit in self.files {
            write_field(file, &mut hash, &edit.path.join(&b'/'))?;
            write_field(file, &mut hash, &edit.expected.encode()?)?;
            write_hashed(file, &mut hash, &[u8::from(edit.executable)])?;
            write_field(file, &mut hash, edit.bytes)?;
        }
        write_completion(file, hash, END)
    }
}

impl SavedFileProposal {
    /// Read and check the complete request without opening a repository.
    /// No file or repository state changes, even on successful recovery.
    pub fn open(path: &Path) -> Result<Self> {
        require_file(path)?;
        let mut file = std::io::BufReader::new(File::open(path)?);
        let mut hash = blake3::Hasher::new();
        if &read_hashed::<8>(&mut file, &mut hash)? != START {
            return Err(invalid("expected a saved file proposal"));
        }
        let instance = read_hashed(&mut file, &mut hash)?;
        let mut string = |limit| {
            String::from_utf8(read_field(&mut file, &mut hash, limit)?)
                .map_err(|_| invalid("invalid proposal text"))
        };
        let name = string(1024)?.parse()?;
        let key = string(MAX_REQUEST_BYTES)?;
        check_request_key(&key)?;
        let generation = u64::from_le_bytes(read_hashed(&mut file, &mut hash)?);
        let (id, payload) = read_record(&mut file, &mut hash, &mut None, Format::History, None)?;
        let Object::Revision(child) = Object::decode_owned(id, payload)? else {
            return Err(invalid("expected a proposal revision"));
        };
        let [revision] = child.parents.as_slice() else {
            return Err(invalid("proposal requires a single parent"));
        };
        if child.git_origin.is_some() || generation == 0 {
            return Err(invalid("expected a leased native proposal"));
        }
        let base = RefValue {
            revision: *revision,
            generation,
        };
        let count = u32::from_le_bytes(read_hashed(&mut file, &mut hash)?) as usize;
        if !(1..=MAX_FILES).contains(&count) {
            return Err(Error::Limit("file batch count must be 1..=256"));
        }
        let mut files = Vec::with_capacity(count);
        let mut remaining = MAX_CLOSURE_BYTES;
        for _ in 0..count {
            let raw = read_field(&mut file, &mut hash, 4096)?;
            let path: crate::engine::Path = raw.split(|b| *b == b'/').map(<[u8]>::to_vec).collect();
            crate::validate_path(&path)?;
            let expected = Entry::decode(&read_field(&mut file, &mut hash, 64)?)?;
            if !matches!(expected, Entry::File { .. }) {
                return Err(invalid("expected a file witness"));
            }
            let executable = match read_hashed(&mut file, &mut hash)? {
                [0] => false,
                [1] => true,
                _ => return Err(invalid("invalid proposal mode")),
            };
            let bytes = read_field(&mut file, &mut hash, remaining.min(MAX_OBJECT_BYTES))?;
            remaining -= bytes.len();
            files.push(SavedEdit {
                path,
                expected,
                bytes,
                executable,
            });
        }
        read_completion(file, hash, END)?;
        validate_files(files.iter().map(|f| f.path.as_slice()))?;
        Ok(Self {
            instance,
            name,
            base,
            child,
            files,
            key,
        })
    }

    pub fn name(&self) -> &RefName {
        &self.name
    }
    pub fn base(&self) -> RefValue {
        self.base
    }
    pub fn child(&self) -> &Revision {
        &self.child
    }
    pub fn request_key(&self) -> &str {
        &self.key
    }
    pub fn replacements(&self) -> impl ExactSizeIterator<Item = FileReplacement<'_>> {
        self.files.iter().map(|edit| FileReplacement {
            path: &edit.path,
            expected: &edit.expected,
            bytes: &edit.bytes,
            executable: edit.executable,
        })
    }

    fn check_store(&self, connection: &Connection) -> Result<()> {
        if instance(connection)? != self.instance {
            return Err(invalid("proposal belongs to a different repository"));
        }
        Ok(())
    }

    /// Save a separate proposal on an explicitly chosen newer lease of the
    /// same name. Recheck every original binding, keeping the author's change
    /// identity and edits. Neither publishes nor overwrites the original.
    pub fn save_rebased(
        &self,
        repo: &Repository,
        output: &Path,
        fresh: RefValue,
        new_key: &str,
    ) -> Result<Id> {
        repo.ensure_idle()?;
        check_request_key(new_key)?;
        if fresh.generation <= self.base.generation || new_key == self.key {
            return Err(invalid(
                "rebasing requires a newer lease and a new request key",
            ));
        }
        let tx = repo.connection.unchecked_transaction()?;
        self.check_store(&tx)?;
        RefLease::Exact(fresh).check(
            &self.name,
            RefState::from_current(references::current(&tx, &self.name)?),
        )?;
        // Once this higher generation is visible, the old request cannot
        // win a later CAS. Refuse to duplicate a previously accepted change.
        if receipt(&tx, &self.key, None)?.is_some() {
            return Err(invalid("original request already has a receipt"));
        }
        if receipt(&tx, new_key, None)?.is_some() {
            return Err(Error::RequestKeyReuse(new_key.to_owned()));
        }
        let files: Vec<_> = self.replacements().collect();
        let (prepared, parent, root) = prepare_files(&tx, fresh, &files)?;
        let mut child = self.child.clone();
        child.parents = vec![fresh.revision];
        child.root = root;
        let request = FileRequest::new(&self.name, fresh, child, &files, new_key)?;
        prepared.view.verify_child(parent, &request.child)?;
        drop(prepared);
        tx.commit()?;
        request.save(output, self.instance)
    }

    /// Export the unpublished child and all its owning history for offline
    /// import into a fresh repository. Includes ancestor contents and Git
    /// origins, not the publication lease, request key, or unrelated selection.
    /// The output must be a new path in a trusted private directory.
    pub fn export_history_file(&self, repo: &Repository, output: &Path) -> Result<Id> {
        repo.ensure_idle()?;
        let files: Vec<_> = self.replacements().collect();
        let request =
            FileRequest::new(&self.name, self.base, self.child.clone(), &files, &self.key)?;
        let tx = repo.connection.unchecked_transaction()?;
        self.check_store(&tx)?;
        let prepared = request.reconstruct(&tx)?;
        let (staged, _) = request.stage(&tx, prepared)?;
        tx.commit()?;

        // Only private scratch and immutable retained rows are needed from
        // here. No worktree, journal entry or name is created in the holder.
        let mut archive = tempfile::NamedTempFile::new_in(parent(output))?;
        history_stream::Export::write_proposal(
            repo,
            self.child.root,
            request.revision,
            staged,
            archive.as_file_mut(),
        )?;
        install_standalone(archive.into_temp_path(), output)?;
        Ok(request.revision)
    }

    /// Publish exactly the saved request or recover its receipt. Does not
    /// consume the file, refresh the lease or choose a different request key.
    pub fn publish(&self, repo: &mut Repository) -> Result<RefReceipt> {
        repo.ensure_idle()?;
        self.check_store(&repo.connection)?;
        repo.receive_file_replacements(
            &self.name,
            self.base,
            self.child.clone(),
            &self.replacements().collect::<Vec<_>>(),
            &self.key,
        )
    }
}

fn write_field(file: &mut File, hash: &mut blake3::Hasher, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| Error::Limit("proposal field"))?;
    write_hashed(file, hash, &len.to_le_bytes())?;
    write_hashed(file, hash, bytes)
}

fn read_field(reader: &mut impl Read, hash: &mut blake3::Hasher, max: usize) -> Result<Vec<u8>> {
    let len = u32::from_le_bytes(read_hashed(reader, hash)?) as usize;
    if len > max {
        return Err(Error::Limit("proposal field"));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    hash.update(&bytes);
    Ok(bytes)
}
