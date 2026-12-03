//! Verified history exchange between independent native stores.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Seek;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tls;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tls::{
    NativeFetchTarget, NativePeerBinding, NativePublication, NativeRefPage, PullHistory, TlsPeer,
    serve_native,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spool(write: impl FnOnce(&mut File) -> Result<()>) -> Result<File> {
    let mut file = tempfile::tempfile()?;
    write(&mut file)?;
    file.rewind()?;
    Ok(file)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum HistoryBody {
    Archive(File, Format),
    Delta(File, Id, Format),
    Verified(blake3::Hash, Format),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl HistoryBody {
    fn stage_local(
        sender: &Repository,
        history: history_stream::Export,
        revision: Id,
        offered: Option<Id>,
    ) -> Result<Self> {
        if let Some(offered) = offered {
            if offered == revision {
                return Ok(Self::Verified(history.descriptor()?, Format::History));
            }
            if let Some(base) = history.delta_base(sender, offered)? {
                let file = spool(|file| history.write_delta(sender, file, base))?;
                return Ok(Self::Delta(file, offered, Format::History));
            }
        }
        Ok(Self::Archive(
            spool(|file| history.write(sender, file))?,
            Format::History,
        ))
    }

    fn receive(
        self,
        repo: &mut Repository,
        tip_and_offer: (Id, Option<Id>),
        name: &RefName,
        expected: Option<RefValue>,
        key: &str,
        check_endpoint: impl FnOnce() -> Result<()>,
    ) -> Result<RefReceipt> {
        let (revision, offered) = tip_and_offer;
        if expected
            .is_some_and(|tip| tip.generation == 0 || tip.revision.kind != crate::REVISION_KIND)
        {
            return Err(invalid("native exchange requires a valid reference lease"));
        }
        match self {
            Self::Archive(file, format) => {
                if expected.is_none()
                    && let Some(base) = offered
                {
                    // The full importer can check a prior incoming tip, but
                    // not an authored basis offered on the first pull.
                    history_stream::Export::authored_as(repo, base, format)?;
                }
                repo.require_peer_receive(revision, expected, key)?;
                let (header, staged) = history_stream::Import::read_staged(file, format)?;
                check_endpoint()?;
                staged.receive_peer(repo, header, name, revision, expected, key)
            }
            Self::Delta(file, base, format) => {
                let delta = history_stream::delta::Delta::read(file, base, revision, format)?;
                check_endpoint()?;
                delta.receive(repo, name, expected, key)
            }
            Self::Verified(digest, format) => {
                check_request_key(key)?;
                if expected.is_some_and(|tip| tip.revision != revision) {
                    return Err(invalid("verified peer history does not own the leased tip"));
                }
                let local =
                    history_stream::Export::authored_as(repo, revision, format)?.descriptor()?;
                if local != digest {
                    return Err(invalid("peer history custody differs from local custody"));
                }
                check_endpoint()?;
                repo.publish_reference(
                    RefUpdate {
                        name,
                        lease: expected.map_or(RefLease::Generation(0), RefLease::Exact),
                        operation: RefOperation::SyncHistory { revision },
                        key,
                    },
                    |_| Ok(revision),
                )
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clone_pinned(
    project: fresh_project::FreshProject,
    name: &RefName,
    pin: RefValue,
    archive: File,
    format: Format,
) -> Result<Selection> {
    let staged = history_stream::Import::read_staged(archive, format)?;
    clone_prepared(project, name, pin, staged)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clone_prepared(
    project: fresh_project::FreshProject,
    name: &RefName,
    pin: RefValue,
    (header, staged): (Header, history_stream::Import),
) -> Result<Selection> {
    staged.require_pin(&header, pin.revision)?;
    let branch = name.as_str().parse()?;
    project.publish(".avc-clone-", |repo| {
        let imported = staged.publish(repo, header, "clone", None)?.after;
        Ok(repo
            .change_branch(
                BranchAction::New,
                &branch,
                imported.generation,
                "clone-branch",
            )?
            .after)
    })
}

impl Repository {
    pub(in crate::repository) fn verify_authored_history(&self, revision: Id) -> Result<()> {
        history_stream::check_history(
            self,
            history_stream::authored_selection(self, revision)?,
            MAX_BLOB_BYTES,
        )
        .map(drop)
    }

    /// Write only the exact authored history, never the current saved selection.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_authored_history(
        &self,
        revision: Id,
        writer: impl Write,
        format: Format,
    ) -> Result<()> {
        history_stream::Export::authored_as(self, revision, format)?.write(self, writer)
    }

    /// The generation is checked at admission, including same-revision moves.
    /// Later ref changes do not affect the immutable graph being written.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_named_history(&self, name: &RefName, pin: RefValue, writer: impl Write) -> Result<()> {
        self.prepare_named_history(name, pin, Format::History)?
            .write(self, writer)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn prepare_named_history(
        &self,
        name: &RefName,
        pin: RefValue,
        format: Format,
    ) -> Result<history_stream::Export> {
        if self.reference(name)? != Some(pin) {
            return Err(invalid("peer reference changed after it was pinned"));
        }
        history_stream::Export::authored_as(self, pin.revision, format)
    }

    /// Observe an exact named tip without opening the peer for writes.
    pub fn observe_native_ref(peer: &Path, name: &RefName) -> Result<Option<RefValue>> {
        Self::open_for_inspection(peer)?.reference(name)
    }

    /// Clone a named tip from a trusted local peer into a fresh independent
    /// project. A supplied pin must equal the observed tip; subsequent ref
    /// changes cannot affect the already selected immutable graph.
    pub fn clone_native(
        peer: &Path,
        name: &RefName,
        expected: Option<Id>,
        destination: &Path,
    ) -> Result<Selection> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let peer = peer.canonicalize()?;
            let project = fresh_project::FreshProject::new(destination)?;
            let target = OpenTarget::resolve(&peer)?;
            if project.parent().starts_with(&peer) || project.parent().starts_with(&target.primary)
            {
                return Err(invalid(
                    "clone destination must be outside the source project",
                ));
            }
            let source = Self::open_for_inspection(&peer)?;
            let tip = named_tip(&source, name, expected)?;
            let history = spool(|file| source.write_named_history(name, tip, file))?;
            drop(source);
            clone_pinned(project, name, tip, history, Format::History)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (peer, name, expected, destination);
            Err(invalid("native clone requires Linux or macOS"))
        }
    }
}

// Open by the usual repository rules, but do not exchange with a different
// worktree or filesystem alias of the same store. Endpoints are explicit,
// trusted paths, not a sandbox against an administrator replacing a store.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Endpoints {
    local: PathBuf,
    peer: PathBuf,
    local_database: [u8; 16],
    peer_database: [u8; 16],
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Endpoints {
    fn resolve(local: &Path, peer: &Path) -> Result<Self> {
        let local = local.canonicalize()?;
        let peer = peer.canonicalize()?;
        let this = Self::identity(&local)?;
        let other = Self::identity(&peer)?;
        if this == other {
            return Err(invalid(
                "native exchange requires independent stores, not linked worktrees or aliases",
            ));
        }
        Ok(Self {
            local,
            peer,
            local_database: this,
            peer_database: other,
        })
    }

    fn identity(project: &Path) -> Result<[u8; 16]> {
        worktree::database_identity(&OpenTarget::resolve(project)?.primary)
    }

    fn check(&self) -> Result<()> {
        if Self::identity(&self.local)? != self.local_database
            || Self::identity(&self.peer)? != self.peer_database
        {
            return Err(invalid(
                "a native exchange endpoint changed during transfer",
            ));
        }
        Ok(())
    }
}

impl Repository {
    /// Copy a peer's pinned named history into a local reference. Both the
    /// source pin and destination lease are checked; neither checkout moves.
    pub fn fetch_native(
        local: &Path,
        peer: &Path,
        from: &RefName,
        into: &RefName,
        pin: RefValue,
        expected: Option<RefValue>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        Self::fetch_native_with_basis(local, peer, (from, pin), into, expected, None, request_key)
    }

    /// Like `fetch_native`, with an exact authored basis for an initial pull.
    /// An existing incoming lease always takes precedence over the basis.
    pub fn fetch_native_with_basis(
        local: &Path,
        peer: &Path,
        source: (&RefName, RefValue),
        into: &RefName,
        expected: Option<RefValue>,
        authored_basis: Option<Id>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let (from, pin) = source;
            let offered = expected.map(|tip| tip.revision).or(authored_basis);
            let endpoints = Endpoints::resolve(local, peer)?;
            let sender = Self::open_for_inspection(&endpoints.peer)?;
            let history = HistoryBody::stage_local(
                &sender,
                sender.prepare_named_history(from, pin, Format::History)?,
                pin.revision,
                offered,
            )?;
            drop(sender);
            endpoints.check()?;
            let mut destination = Self::open(&endpoints.local)?;
            history.receive(
                &mut destination,
                (pin.revision, offered),
                into,
                expected,
                request_key,
                || endpoints.check(),
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (
                local,
                peer,
                source,
                into,
                expected,
                authored_basis,
                request_key,
            );
            Err(invalid("local native fetch requires Linux or macOS"))
        }
    }

    /// Publish one local authored revision to a peer's named reference. The
    /// peer never reads or writes its live files or advances its selection.
    pub fn push_native(
        local: &Path,
        peer: &Path,
        into: &RefName,
        revision: Id,
        expected: Option<RefValue>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let endpoints = Endpoints::resolve(local, peer)?;
            let sender = Self::open_for_inspection(&endpoints.local)?;
            let offered = expected.map(|tip| tip.revision);
            let history = HistoryBody::stage_local(
                &sender,
                history_stream::Export::authored(&sender, revision)?,
                revision,
                offered,
            )?;
            drop(sender);
            endpoints.check()?;
            let mut destination = Self::open(&endpoints.peer)?;
            history.receive(
                &mut destination,
                (revision, offered),
                into,
                expected,
                request_key,
                || endpoints.check(),
            )
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (local, peer, into, revision, expected, request_key);
            Err(invalid("local native push requires Linux or macOS"))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn named_tip(repo: &Repository, name: &RefName, expected: Option<Id>) -> Result<RefValue> {
    let tip = repo
        .reference(name)?
        .ok_or_else(|| invalid("no such native reference on the peer"))?;
    if expected.is_some_and(|id| id != tip.revision) {
        return Err(invalid("peer reference does not match the pinned revision"));
    }
    Ok(tip)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn named_export_rejects_a_same_revision_generation_change_before_output() {
        let source = tempfile::tempdir().unwrap();
        let mut repo = Repository::init(source.path()).unwrap();
        let rev = repo
            .commit("Ada", "empty", 0, "commit")
            .unwrap()
            .after
            .revision
            .unwrap();
        let name = "main".parse().unwrap();
        let before = repo
            .set_reference(&name, rev, 0, "set-first")
            .unwrap()
            .after;
        let after = repo
            .set_reference(&name, rev, before.generation, "set-again")
            .unwrap()
            .after;
        assert_ne!(before.generation, after.generation);
        assert_eq!(before.revision, after.revision);
        let mut bytes = Vec::new();
        assert!(repo.write_named_history(&name, before, &mut bytes).is_err());
        assert!(bytes.is_empty());
        repo.write_named_history(&name, after, &mut bytes).unwrap();
        assert!(!bytes.is_empty());
    }

    #[test]
    fn local_exchange_stages_only_missing_records_and_refuses_damaged_custody() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("sender");
        let destination = root.path().join("receiver");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        let mut sender = Repository::init(&source).unwrap();
        let receiver = Repository::init(&destination).unwrap();
        let name = "main".parse().unwrap();
        let asset = vec![b'x'; 256 * 1024];
        fs::write(source.join("asset"), &asset).unwrap();
        let scope = CaptureScope::recursive(&source, vec![vec![b"asset".to_vec()]]).unwrap();
        let generation = sender.status().unwrap().generation;
        let captured = sender.capture(&scope, generation, "capture").unwrap();
        let first = sender
            .commit("Ada", "first", captured.after.generation, "first")
            .unwrap()
            .after;
        let base = first.revision.unwrap();
        let seeded =
            Repository::push_native(&source, &destination, &name, base, None, "seed").unwrap();
        let stage = |revision, offer| {
            HistoryBody::stage_local(
                &sender,
                history_stream::Export::authored(&sender, revision).unwrap(),
                revision,
                offer,
            )
            .unwrap()
        };
        assert!(matches!(
            stage(base, Some(base)),
            HistoryBody::Verified(_, Format::History)
        ));
        assert!(
            matches!(stage(base, None), HistoryBody::Archive(file, Format::History) if file.metadata().unwrap().len() > asset.len() as u64)
        );
        let tip = sender
            .commit("Ada", "second", first.generation, "second")
            .unwrap()
            .after
            .revision
            .unwrap();
        let delta = HistoryBody::stage_local(
            &sender,
            history_stream::Export::authored(&sender, tip).unwrap(),
            tip,
            Some(base),
        )
        .unwrap();
        assert!(
            matches!(delta, HistoryBody::Delta(file, id, Format::History) if id == base && file.metadata().unwrap().len() < 2048)
        );
        let push = |id, key| {
            Repository::push_native(&source, &destination, &name, id, Some(seeded.after), key)
        };
        let same = push(base, "same").unwrap();
        assert_eq!(same.after.generation, seeded.after.generation + 1);
        assert_eq!(push(base, "same").unwrap(), same);
        assert!(matches!(
            push(tip, "stale"),
            Err(Error::StaleReference { .. })
        ));
        assert!(receiver.revision(tip).is_err());
        assert!(receiver.receipt("stale").unwrap().is_none());

        let blob = Id::hash(crate::BLOB_KIND, &asset).unwrap();
        // Model a damaged store out of band; normal AVC never deletes object rows.
        receiver
            .connection
            .execute_batch("DROP TRIGGER objects_no_delete")
            .unwrap();
        receiver
            .connection
            .execute(
                "DELETE FROM objects WHERE id = ?1",
                [blob.to_bytes().unwrap().as_slice()],
            )
            .unwrap();
        assert!(matches!(push(base, "same"), Err(Error::MissingObject(id)) if id == blob));
        assert!(
            matches!(Repository::push_native(&source, &destination, &name, tip, Some(same.after), "damaged"), Err(Error::MissingObject(id)) if id == blob)
        );
        assert_eq!(receiver.reference(&name).unwrap(), Some(same.after));
        assert!(receiver.receipt("damaged").unwrap().is_none());
        assert!(receiver.revision(tip).is_err());
    }

    #[test]
    fn clone_requires_the_exact_clean_authored_archive_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let mut repo = Repository::init(&path).unwrap();
        let a = repo.commit("Ada", "empty", 0, "commit").unwrap().after;
        let name = "main".parse().unwrap();
        let pin = repo
            .set_reference(&name, a.revision.unwrap(), 0, "set")
            .unwrap()
            .after;
        fs::write(path.join("draft"), b"saved but not authored").unwrap();
        let capture = CaptureScope::recursive(&path, vec![vec![b"draft".to_vec()]]).unwrap();
        let dirty = repo
            .capture(&capture, a.generation, "capture")
            .unwrap()
            .after;
        let mut bytes = Vec::new();
        repo.export_history(&mut bytes).unwrap();
        let destination = path.join("verify-first");
        let clone = |bytes: &[u8]| {
            clone_pinned(
                fresh_project::FreshProject::new(&destination).unwrap(),
                &name,
                pin,
                spool(|file| Ok(file.write_all(bytes)?)).unwrap(),
                Format::History,
            )
        };
        let error = clone(&bytes).unwrap_err();
        assert!(error.to_string().contains("clean authored source"));
        assert!(!destination.exists());
        let b = repo
            .commit("Ada", "different tip", dirty.generation, "authored")
            .unwrap()
            .after;
        bytes.clear();
        repo.write_authored_history(b.revision.unwrap(), &mut bytes, Format::History)
            .unwrap();
        let error = clone(&bytes).unwrap_err();
        assert!(error.to_string().contains("pinned authored revision"));
        assert!(!destination.exists());
    }
}
