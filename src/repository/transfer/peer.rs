//! Explicit, complete-history exchange between trusted local native stores.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Seek;

/// A complete verified history can be selected from an exact ref pin. A peer
/// never exports the receiver's selection, receipts or uncommitted files.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn archive(source: &Repository, revision: Id) -> Result<File> {
    let selection = Selection {
        root: source.revision(revision)?.root,
        revision: Some(revision),
        generation: 0,
    };
    let export = history_stream::Export::prepare(source, selection)?;
    let mut file = tempfile::tempfile()?;
    export.write(source, &mut file)?;
    file.rewind()?;
    Ok(file)
}

impl Repository {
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
            let revision = named_tip(&source, name, expected)?;
            let history = archive(&source, revision)?;
            drop(source);
            project.publish(".avc-clone-", |repo| {
                let imported = repo.import_history(history, "clone")?.after;
                Ok(repo
                    .change_branch(
                        BranchAction::New,
                        &name.as_str().parse()?,
                        imported.generation,
                        "clone-branch",
                    )?
                    .after)
            })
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
        revision: Id,
        expected: Option<RefValue>,
        request_key: &str,
    ) -> Result<RefReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let endpoints = Endpoints::resolve(local, peer)?;
            let sender = Self::open_for_inspection(&endpoints.peer)?;
            let revision = named_tip(&sender, from, Some(revision))?;
            let history = archive(&sender, revision)?;
            drop(sender);
            endpoints.check()?;
            let mut destination = Self::open(&endpoints.local)?;
            endpoints.check()?;
            destination.receive_peer_history(history, into, revision, expected, request_key)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (local, peer, from, into, revision, expected, request_key);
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
            let history = archive(&sender, revision)?;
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
fn named_tip(repo: &Repository, name: &RefName, expected: Option<Id>) -> Result<Id> {
    let tip = repo
        .reference(name)?
        .ok_or_else(|| invalid("no such native reference on the peer"))?;
    if expected.is_some_and(|id| id != tip.revision) {
        return Err(invalid("peer reference does not match the pinned revision"));
    }
    Ok(tip.revision)
}
