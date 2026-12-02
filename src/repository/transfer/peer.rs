//! Explicit, complete-history exchange between trusted local native stores.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Seek;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tls;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tls::{
    NativeFetchTarget, NativePeerBinding, NativePublication, PullHistory, TlsPeer, serve_native,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn spool(write: impl FnOnce(&mut File) -> Result<()>) -> Result<File> {
    let mut file = tempfile::tempfile()?;
    write(&mut file)?;
    file.rewind()?;
    Ok(file)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn clone_pinned(
    project: fresh_project::FreshProject,
    name: &RefName,
    pin: RefValue,
    mut reader: impl Read,
) -> Result<Selection> {
    let mut hash = blake3::Hasher::new();
    let header = Header::read(&mut reader, &mut hash, Format::History)?;
    let staged = history_stream::Import::read(reader, &header, hash)?;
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
        history_stream::Export::authored(self, revision).map(drop)
    }

    /// Write only the exact authored history, never the current saved selection.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_authored_history(&self, revision: Id, writer: impl Write) -> Result<()> {
        history_stream::Export::authored(self, revision)?.write(self, writer)
    }

    /// The generation is checked at admission, including same-revision moves.
    /// Later ref changes do not affect the immutable graph being written.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn write_named_history(&self, name: &RefName, pin: RefValue, writer: impl Write) -> Result<()> {
        self.prepare_named_history(name, pin)?.write(self, writer)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn prepare_named_history(
        &self,
        name: &RefName,
        pin: RefValue,
    ) -> Result<history_stream::Export> {
        if self.reference(name)? != Some(pin) {
            return Err(invalid("peer reference changed after it was pinned"));
        }
        history_stream::Export::authored(self, pin.revision)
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
            clone_pinned(project, name, tip, history)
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let endpoints = Endpoints::resolve(local, peer)?;
            let sender = Self::open_for_inspection(&endpoints.peer)?;
            let history = spool(|file| sender.write_named_history(from, pin, file))?;
            drop(sender);
            endpoints.check()?;
            let mut destination = Self::open(&endpoints.local)?;
            endpoints.check()?;
            destination.receive_peer_history(history, into, pin.revision, expected, request_key)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (local, peer, from, into, pin, expected, request_key);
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
            let history = spool(|file| sender.write_authored_history(revision, file))?;
            drop(sender);
            endpoints.check()?;
            let mut destination = Self::open(&endpoints.peer)?;
            endpoints.check()?;
            destination.receive_peer_history(history, into, revision, expected, request_key)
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
                bytes,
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
        repo.write_authored_history(b.revision.unwrap(), &mut bytes)
            .unwrap();
        let error = clone(&bytes).unwrap_err();
        assert!(error.to_string().contains("pinned authored revision"));
        assert!(!destination.exists());
    }
}
