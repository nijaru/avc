//! Native revision references are independent chains in the immutable journal.
use super::*;
use crate::{
    BLOB_KIND, Revision,
    engine::{VerifiedFilePath, verify_absent_path},
    git::{GitOid, GitUpstream},
};
use std::str::FromStr;

/// Exact UTF-8 bytes; slash segments have no filesystem interpretation.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct RefName(String);

impl FromStr for RefName {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self> {
        if name.is_empty()
            || name.len() > 1024
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
            || name.split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(invalid(
                "reference name must be 1..=1024 UTF-8 bytes, with nonempty slash segments other than . or .. and no whitespace or control characters",
            ));
        }
        Ok(Self(name.to_owned()))
    }
}

impl RefName {
    /// Names under `tags/` are create-only labels for verified revisions.
    pub fn is_tag(&self) -> bool {
        self.0.starts_with("tags/")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RefValue {
    pub revision: Id,
    pub generation: u64,
}

/// In-process proof response, not a wire format or path-authorization boundary.
/// Map nodes may expose sibling bindings. Only the requested file's blob is sent.
pub struct RefFileProof {
    pub revision: Revision,
    pub map_payloads: Vec<Vec<u8>>,
    pub bytes: Vec<u8>,
}

impl RefFileProof {
    /// Verify the binding and file bytes against an independently pinned
    /// revision. A content ID does not authenticate the ref name, generation,
    /// author, or availability of any off-path objects.
    pub fn verify(self, revision: Id, path: &[Vec<u8>]) -> Result<(VerifiedFilePath, Vec<u8>)> {
        let root = verified_proof_root(self.revision, revision)?;
        bounded_length(self.bytes.len() as u64)?;
        let path = VerifiedFilePath::verify(root, path, &self.map_payloads)?;
        let actual = Id::hash(BLOB_KIND, &self.bytes)?;
        if !matches!(path.entry(), Entry::File { blob, .. } if *blob == actual) {
            return Err(invalid("file proof blob hash mismatch"));
        }
        Ok((path, self.bytes))
    }
}

/// Read-only evidence of a missing path component. Canonical map nodes may
/// reveal sibling bindings. This is not a wire format or write capability.
pub struct RefAbsenceProof {
    pub revision: Revision,
    pub map_payloads: Vec<Vec<u8>>,
}

impl RefAbsenceProof {
    /// Check absence at an independently pinned revision, not at the live
    /// name. No conclusion is drawn if necessary proof nodes are missing.
    pub fn verify(self, revision: Id, path: &[Vec<u8>]) -> Result<()> {
        let root = verified_proof_root(self.revision, revision)?;
        verify_absent_path(root, path, &self.map_payloads).map_err(Error::from)
    }
}

fn verified_proof_root(revision: Revision, pin: Id) -> Result<Id> {
    let root = revision.root;
    if Object::Revision(revision).id()? != pin {
        return Err(invalid("path proof does not match the pinned revision"));
    }
    Ok(root)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedRef {
    pub name: RefName,
    pub value: RefValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackedGit {
    pub upstream: GitUpstream,
    pub tip: RefValue,
    pub commit: GitOid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RefOperation {
    CreateTag {
        revision: Id,
    },
    ImportGitTag {
        commit: GitOid,
    },
    Set {
        revision: Id,
    },
    Retire {
        revision: Id,
    },
    Reopen {
        revision: Id,
    },
    ReceiveHistory {
        revision: Id,
    },
    SyncHistory {
        revision: Id,
    },
    FetchGit {
        commit: GitOid,
    },
    TrackGit {
        commit: GitOid,
        upstream: GitUpstream,
    },
    RefreshGit {
        commit: GitOid,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RefClass {
    Native,
    Git,
    Retired,
}

fn classify(kind: &str) -> Result<RefClass> {
    match kind {
        "track-git" | "refresh-git" => Ok(RefClass::Git),
        "ref-retire" => Ok(RefClass::Retired),
        "tag-create" | "import-git-tag" | "ref-set" | "receive-history" | "sync-history"
        | "fetch-git" | "ref-reopen" => Ok(RefClass::Native),
        _ => Err(invalid("reference journal kind")),
    }
}

/// The most recent logical state. An absent name has no journal entries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefState {
    Absent,
    Live(RefValue),
    /// The last revision is retained, but this name cannot be used for exchange.
    Retired(RefValue),
}

impl RefState {
    pub(super) fn from_current(current: Option<(RefValue, RefClass)>) -> Self {
        match current {
            None => Self::Absent,
            Some((value, RefClass::Retired)) => Self::Retired(value),
            Some((value, _)) => Self::Live(value),
        }
    }

    pub(super) fn value(self) -> Option<RefValue> {
        match self {
            Self::Absent => None,
            Self::Live(value) | Self::Retired(value) => Some(value),
        }
    }
}

/// Distance between the selected authored head and one exact local observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RefComparison {
    pub head: Option<Id>,
    pub observed: RefValue,
    pub ahead: usize,
    pub behind: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RefReceipt {
    pub request_key: String,
    pub name: RefName,
    pub before: Option<RefValue>,
    /// The next generation and retained revision. For a retirement, not a live tip.
    pub after: RefValue,
    pub operation: RefOperation,
}

pub(super) enum RefLease {
    Generation(u64),
    Exact(RefValue),
    Retired(RefValue),
}

impl RefLease {
    fn generation(&self) -> u64 {
        match self {
            Self::Generation(generation) => *generation,
            Self::Exact(value) | Self::Retired(value) => value.generation,
        }
    }

    pub(super) fn matches(&self, before: RefState) -> bool {
        match self {
            Self::Generation(expected) => match before {
                RefState::Absent => *expected == 0,
                RefState::Live(value) => *expected == value.generation,
                RefState::Retired(_) => false,
            },
            Self::Exact(expected) => before == RefState::Live(*expected),
            Self::Retired(expected) => before == RefState::Retired(*expected),
        }
    }

    fn check(&self, name: &RefName, before: RefState) -> Result<u64> {
        if matches!(before, RefState::Retired(_)) && !matches!(self, Self::Retired(_)) {
            return Err(Error::ReferenceRetired(name.clone()));
        }
        let actual = before.value().map_or(0, |value| value.generation);
        let expected = self.generation();
        if actual != expected {
            return Err(Error::StaleReference {
                name: name.clone(),
                expected,
                actual,
            });
        }
        if matches!(self, Self::Retired(_)) && !matches!(before, RefState::Retired(_)) {
            return Err(invalid("reference is live; reopen requires a retirement"));
        }
        if !self.matches(before) {
            return Err(invalid("named reference revision does not match the lease"));
        }
        Ok(actual)
    }
}

pub(super) struct RefUpdate<'a> {
    pub name: &'a RefName,
    pub lease: RefLease,
    pub key: &'a str,
    pub operation: RefOperation,
}

impl RefUpdate<'_> {
    pub(super) fn recover(&self, connection: &Connection) -> Result<Option<RefReceipt>> {
        match receipt(connection, self.key, None)? {
            None => Ok(None),
            Some(Receipt::Ref(prior))
                if prior.name == *self.name
                    && prior.operation == self.operation
                    && self.lease.matches(match prior.before {
                        None => RefState::Absent,
                        Some(value) if matches!(prior.operation, RefOperation::Reopen { .. }) => {
                            RefState::Retired(value)
                        }
                        Some(value) => RefState::Live(value),
                    }) =>
            {
                Ok(Some(prior))
            }
            Some(_) => Err(Error::RequestKeyReuse(self.key.to_owned())),
        }
    }

    pub(super) fn recover_committed(&self, connection: &Connection) -> Result<Option<RefReceipt>> {
        let prior = self.recover(connection)?;
        if prior.is_some() {
            durability_fence(connection)?;
        }
        Ok(prior)
    }

    pub(super) fn check_before(&self, connection: &Connection) -> Result<(Option<RefValue>, i64)> {
        let current = current(connection, self.name)?;
        let state = RefState::from_current(current);
        let actual = self.lease.check(self.name, state)?;
        let before = state.value();
        require_transition(self.name, current, &self.operation)?;
        let next = i64::try_from(actual)
            .ok()
            .and_then(|generation| generation.checked_add(1))
            .ok_or(Error::Limit("reference generation exhausted"))?;
        Ok((before, next))
    }
}

fn require_transition(
    name: &RefName,
    before: Option<(RefValue, RefClass)>,
    operation: &RefOperation,
) -> Result<()> {
    require_tag_transition(name, before.is_some(), operation)?;
    let class = before.map(|(_, class)| class);
    match operation {
        RefOperation::RefreshGit { .. } if class != Some(RefClass::Git) => {
            return Err(Error::NotGitUpstream(name.clone()));
        }
        _ if class == Some(RefClass::Git)
            && !matches!(operation, RefOperation::RefreshGit { .. }) =>
        {
            return Err(Error::GitUpstreamRequiresFetch(name.clone()));
        }
        RefOperation::Retire { revision } if !matches!(before, Some((v, RefClass::Native)) if v.revision == *revision) =>
        {
            return Err(invalid(
                "retirement requires the exact live native reference",
            ));
        }
        RefOperation::Reopen { revision } if !matches!(before, Some((v, RefClass::Retired)) if v.revision == *revision) =>
        {
            return Err(invalid(
                "reopen requires the exact retired native reference",
            ));
        }
        _ if class == Some(RefClass::Retired)
            && !matches!(operation, RefOperation::Reopen { .. }) =>
        {
            return Err(Error::ReferenceRetired(name.clone()));
        }
        _ => {}
    }
    Ok(())
}

fn require_tag_transition(
    name: &RefName,
    has_before: bool,
    operation: &RefOperation,
) -> Result<()> {
    if name.is_tag() {
        if has_before {
            return Err(invalid("tag already exists and cannot move"));
        }
        if !matches!(
            operation,
            RefOperation::CreateTag { .. }
                | RefOperation::ImportGitTag { .. }
                | RefOperation::SyncHistory { .. }
        ) {
            return Err(invalid(
                "use ref tag or verified native transfer to create a tag",
            ));
        }
    } else if matches!(
        operation,
        RefOperation::CreateTag { .. } | RefOperation::ImportGitTag { .. }
    ) {
        return Err(invalid("tag names require the tags/ namespace"));
    }
    Ok(())
}

// The birth index enumerates names, not historical transitions. The correlated
// maximum and final join both seek the full generation index in one snapshot.
const LIST: &str = "SELECT birth.ref_name, latest.after_ref_revision, latest.after_ref_generation
    FROM operations AS birth
    JOIN operations AS latest ON latest.ref_name = birth.ref_name
      AND latest.after_ref_generation = (SELECT MAX(tip.after_ref_generation) FROM operations AS tip WHERE tip.ref_name = birth.ref_name)
    WHERE birth.before_ref_generation IS NULL AND birth.ref_name > ?1 AND latest.kind != 'ref-retire'
    ORDER BY birth.ref_name LIMIT ?2";

impl Repository {
    /// Metadata only: a reference does not certify its target's payload health.
    pub fn reference(&self, name: &RefName) -> Result<Option<RefValue>> {
        match self.reference_state(name)? {
            RefState::Absent => Ok(None),
            RefState::Live(value) => Ok(Some(value)),
            RefState::Retired(_) => Err(Error::ReferenceRetired(name.clone())),
        }
    }

    /// Inspect a name without confusing a retained retirement with absence.
    pub fn reference_state(&self, name: &RefName) -> Result<RefState> {
        self.ensure_idle()?;
        Ok(RefState::from_current(current(&self.connection, name)?))
    }

    /// Read one existing regular or executable file at an exact name lease.
    /// Check the lease at the initial observation, then verify the complete
    /// immutable revision closure. A later ref move does not change the proof;
    /// the lease still needs rechecking at publication. No checkout is read.
    pub fn prove_ref_file(
        &self,
        name: &RefName,
        expected: RefValue,
        path: &[Vec<u8>],
    ) -> Result<RefFileProof> {
        let (engine, revision) = self.proof_revision(name, expected, path)?;
        let Entry::File { blob, .. } = engine.read(revision.root, path)? else {
            return Err(invalid(
                "file proof requires an existing file at the exact path",
            ));
        };
        let Object::Blob(bytes) = engine.object(blob)? else {
            return Err(invalid("file proof requires a blob"));
        };
        Ok(RefFileProof {
            map_payloads: engine.prove_file_path(revision.root, path)?,
            revision,
            bytes: bytes.clone(),
        })
    }

    /// Prove a missing component at an exact name lease. As for a file
    /// proof, the holder checks the full retained revision, not merely the
    /// returned path. Conflict and non-directory traversal are errors.
    pub fn prove_ref_absence(
        &self,
        name: &RefName,
        expected: RefValue,
        path: &[Vec<u8>],
    ) -> Result<RefAbsenceProof> {
        let (engine, revision) = self.proof_revision(name, expected, path)?;
        Ok(RefAbsenceProof {
            map_payloads: engine.prove_absent_path(revision.root, path)?,
            revision,
        })
    }

    fn proof_revision(
        &self,
        name: &RefName,
        expected: RefValue,
        path: &[Vec<u8>],
    ) -> Result<(Engine, Revision)> {
        if path.is_empty() {
            return Err(invalid("path proof requires a nonempty path"));
        }
        crate::validate_path(path)?;
        RefLease::Exact(expected).check(name, self.reference_state(name)?)?;
        let revision = self.revision(expected.revision)?;
        self.verify(expected.revision)?;
        let engine = self.load_root(revision.root)?;
        Ok((engine, revision))
    }

    /// The binding and most recent accepted snapshot, from one SQL snapshot.
    /// This does not contact Git or certify live ref state or payload health.
    pub fn git_upstream(&self, name: &RefName) -> Result<Option<TrackedGit>> {
        self.ensure_idle()?;
        read_upstream(&self.connection, name)
    }

    /// Count revisions only reachable from the authored head (ahead) or
    /// from this name (behind). This is a local metadata query; opaque Git
    /// parents do not count and remote state is not contacted or inferred.
    pub fn compare_reference(&self, name: &RefName) -> Result<RefComparison> {
        self.ensure_idle()?;
        let tx = self.connection.unchecked_transaction()?;
        let head = selection(&tx, self.worktree)?.revision;
        let observed = match RefState::from_current(current(&tx, name)?) {
            RefState::Live(observed) => observed,
            RefState::Absent => return Err(invalid("no such reference")),
            RefState::Retired(_) => return Err(invalid("reference is retired")),
        };
        tx.commit()?;
        let (ahead, behind) = self.history_distance(head, observed.revision)?;
        Ok(RefComparison {
            head,
            observed,
            ahead,
            behind,
        })
    }

    /// A bounded, byte-ordered page from one SQL read snapshot.
    pub fn references(&self, after: Option<&RefName>, limit: usize) -> Result<Vec<NamedRef>> {
        self.ensure_idle()?;
        if limit > MAX_OBJECTS {
            return Err(Error::Limit("reference records"));
        }
        let mut statement = self.connection.prepare(LIST)?;
        let mut rows = statement.query(params![after.map_or("", RefName::as_str), limit as i64])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            result.push(NamedRef {
                name: name.parse()?,
                value: decode_value(row.get(1)?, row.get(2)?)?,
            });
        }
        Ok(result)
    }

    /// Create a stable name after verifying the exact authored history, including
    /// any Git origin claims. This does not select, materialize or publish it.
    pub fn create_tag(
        &mut self,
        name: &RefName,
        revision: Id,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let update = RefUpdate {
            name,
            lease: RefLease::Generation(0),
            key: request_key,
            operation: RefOperation::CreateTag { revision },
        };
        if let Some(prior) = update.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        update.check_before(&self.connection)?;
        self.verify_authored_history(revision)?;
        self.publish_reference(update, |_| Ok(revision))
    }

    /// CAS only this name. Exact retries recover the original transition before
    /// stale checks or target validation, without consulting the selection.
    pub fn set_reference(
        &mut self,
        name: &RefName,
        revision: Id,
        expected_generation: u64,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        self.publish_reference(
            RefUpdate {
                name,
                lease: RefLease::Generation(expected_generation),
                key: request_key,
                operation: RefOperation::Set { revision },
            },
            |tx| {
                // Metadata-only, not the accumulated history or foreign-origin records.
                history::read_revision(tx, revision)?;
                Ok(revision)
            },
        )
    }

    /// Withdraw an exact mutable native name without deleting its history.
    pub fn retire_reference(
        &mut self,
        name: &RefName,
        expected: RefValue,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        self.publish_reference(
            RefUpdate {
                name,
                key: request_key,
                lease: RefLease::Exact(expected),
                operation: RefOperation::Retire {
                    revision: expected.revision,
                },
            },
            |_| Ok(expected.revision),
        )
    }

    /// Restore the exact retained revision of a retired native name.
    pub fn reopen_reference(
        &mut self,
        name: &RefName,
        expected: RefValue,
        request_key: &str,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request_key)?;
        let update = RefUpdate {
            name,
            key: request_key,
            lease: RefLease::Retired(expected),
            operation: RefOperation::Reopen {
                revision: expected.revision,
            },
        };
        if let Some(prior) = update.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        if let Err(error) = update
            .check_before(&self.connection)
            .and_then(|_| self.verify_authored_history(expected.revision))
        {
            return update.recover_committed(&self.connection)?.ok_or(error);
        }
        self.publish_reference(update, |_| Ok(expected.revision))
    }

    pub(super) fn publish_reference(
        &mut self,
        update: RefUpdate<'_>,
        admit: impl FnOnce(&Connection) -> Result<Id>,
    ) -> Result<RefReceipt> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = update.recover(&tx)? {
            tx.rollback()?;
            durability_fence(&self.connection)?;
            return Ok(prior);
        }
        let result = Self::insert_reference(&tx, update, admit)?;
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn insert_reference(
        tx: &Connection,
        update: RefUpdate<'_>,
        admit: impl FnOnce(&Connection) -> Result<Id>,
    ) -> Result<RefReceipt> {
        let (before, next) = update.check_before(tx)?;
        let revision = admit(tx)?;
        let (kind, oid, upstream) = match &update.operation {
            RefOperation::CreateTag { .. } => ("tag-create", None, None),
            RefOperation::ImportGitTag { commit } => {
                ("import-git-tag", Some(commit.to_bytes()), None)
            }
            RefOperation::Set { .. } => ("ref-set", None, None),
            RefOperation::Retire { .. } => ("ref-retire", None, None),
            RefOperation::Reopen { .. } => ("ref-reopen", None, None),
            RefOperation::ReceiveHistory { .. } => ("receive-history", None, None),
            RefOperation::SyncHistory { .. } => ("sync-history", None, None),
            RefOperation::FetchGit { commit } => ("fetch-git", Some(commit.to_bytes()), None),
            RefOperation::TrackGit { commit, upstream } => {
                ("track-git", Some(commit.to_bytes()), Some(upstream))
            }
            RefOperation::RefreshGit { commit } => ("refresh-git", Some(commit.to_bytes()), None),
        };
        tx.execute(
            "INSERT INTO operations (request_key, kind, ref_name, before_ref_generation, after_ref_generation, after_ref_revision, git_commit, git_remote, git_branch) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![update.key, kind, update.name.as_str(), before.map(|value| value.generation as i64), next, revision.to_bytes()?.as_slice(), oid.as_ref().map(|bytes| bytes.as_slice()), upstream.map(GitUpstream::remote), upstream.map(GitUpstream::branch)],
        )?;
        Ok(RefReceipt {
            request_key: update.key.to_owned(),
            name: update.name.clone(),
            before,
            after: RefValue {
                revision,
                generation: next as u64,
            },
            operation: update.operation,
        })
    }
}

pub(super) fn read_upstream(connection: &Connection, name: &RefName) -> Result<Option<TrackedGit>> {
    let row = connection.query_row(
        "SELECT birth.git_remote, birth.git_branch, tip.after_ref_revision, tip.after_ref_generation, tip.git_commit, tip.kind
        FROM operations AS birth JOIN operations AS tip ON tip.ref_name = birth.ref_name
            AND tip.after_ref_generation = (SELECT MAX(after_ref_generation) FROM operations WHERE ref_name = birth.ref_name)
        WHERE birth.ref_name = ?1 AND birth.after_ref_generation = 1 AND birth.kind = 'track-git'",
        [name.as_str()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get::<_, Vec<u8>>(4)?, r.get::<_, String>(5)?)),
    ).optional()?;
    row.map(|(remote, branch, revision, generation, commit, kind)| {
        if classify(&kind)? != RefClass::Git {
            return Err(invalid("untracked transition on Git upstream"));
        }
        Ok(TrackedGit {
            upstream: GitUpstream::new(&remote, &branch)?,
            tip: decode_value(revision, generation)?,
            commit: GitOid::from_bytes(&commit)?,
        })
    })
    .transpose()
}

pub(super) fn decode_value(revision: Vec<u8>, generation: i64) -> Result<RefValue> {
    let revision = Id::from_bytes(&revision)?;
    if revision.kind != crate::REVISION_KIND || generation <= 0 {
        return Err(invalid("reference value"));
    }
    Ok(RefValue {
        revision,
        generation: generation as u64,
    })
}

pub(super) fn current(
    connection: &Connection,
    name: &RefName,
) -> Result<Option<(RefValue, RefClass)>> {
    let row = connection.query_row(
        "SELECT after_ref_revision, after_ref_generation, kind FROM operations WHERE ref_name = ?1 ORDER BY after_ref_generation DESC LIMIT 1",
        [name.as_str()], |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
    ).optional()?;
    row.map(|(revision, generation, kind)| {
        Ok((decode_value(revision, generation)?, classify(&kind)?))
    })
    .transpose()
}

pub(super) type StoredRefReceipt = (String, Option<i64>, i64, Vec<u8>);

pub(super) fn decode_receipt(
    connection: &Connection,
    key: &str,
    (name, before_generation, after_generation, after_revision): StoredRefReceipt,
    kind: &str,
    git_commit: Option<GitOid>,
    upstream: Option<GitUpstream>,
) -> Result<RefReceipt> {
    let name: RefName = name.parse()?;
    let after = decode_value(after_revision, after_generation)?;
    if before_generation.unwrap_or(0).checked_add(1) != Some(after_generation) {
        return Err(invalid("reference receipt generation step"));
    }
    let operation = match (kind, git_commit, upstream) {
        ("tag-create", None, None) => RefOperation::CreateTag {
            revision: after.revision,
        },
        ("ref-set", None, None) => RefOperation::Set {
            revision: after.revision,
        },
        ("ref-retire", None, None) => RefOperation::Retire {
            revision: after.revision,
        },
        ("ref-reopen", None, None) => RefOperation::Reopen {
            revision: after.revision,
        },
        ("receive-history", None, None) => RefOperation::ReceiveHistory {
            revision: after.revision,
        },
        ("sync-history", None, None) => RefOperation::SyncHistory {
            revision: after.revision,
        },
        ("import-git-tag", Some(commit), None) => RefOperation::ImportGitTag { commit },
        ("fetch-git", Some(commit), None) => RefOperation::FetchGit { commit },
        ("track-git", Some(commit), Some(upstream)) if before_generation.is_none() => {
            RefOperation::TrackGit { commit, upstream }
        }
        ("refresh-git", Some(commit), None) if before_generation.is_some() => {
            RefOperation::RefreshGit { commit }
        }
        _ => return Err(invalid("reference receipt operation metadata")),
    };
    let previous = before_generation.map(|generation| {
        let (revision, previous_kind): (Vec<u8>, String) = connection.query_row(
            "SELECT after_ref_revision, kind FROM operations WHERE ref_name = ?1 AND after_ref_generation = ?2",
            params![name.as_str(), generation], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| invalid("missing reference receipt predecessor"))?;
        Ok::<_, Error>((decode_value(revision, generation)?, classify(&previous_kind)?))
    }).transpose()?;
    require_transition(&name, previous, &operation)?;
    let before = previous.map(|(value, _)| value);
    Ok(RefReceipt {
        request_key: key.to_owned(),
        name,
        before,
        after,
        operation,
    })
}

#[cfg(test)]
#[path = "reference_tests.rs"]
mod tests;
