//! At most one publication attempt per durably reserved key. A pending intent
//! can only be observed on retry, never submitted again.
use super::{references::read_upstream, *};
use crate::git::{
    BarePush, GitHttpsOptions, GitOid, GitPlan, GitUpstream, StagedGit, StagedHttpsPush,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitPushReceipt {
    pub request_key: String,
    pub name: RefName,
    /// The bound upstream whose observed tip qualified the candidate.
    pub upstream: GitUpstream,
    /// For creation, the distinct destination on the same endpoint.
    pub new_branch: Option<GitUpstream>,
    pub generation: u64,
    pub expected: GitOid,
    pub revision: Id,
    pub candidate: GitOid,
    pub acknowledged: bool,
}

impl GitPushReceipt {
    fn target(&self) -> &GitUpstream {
        self.new_branch.as_ref().unwrap_or(&self.upstream)
    }

    fn lease(&self) -> Option<GitOid> {
        self.new_branch.is_none().then_some(self.expected)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GitPushObservation {
    Candidate,
    Other(GitOid),
    Missing,
    Unavailable,
}

#[derive(Debug)]
pub enum GitPushResult {
    Acknowledged(GitPushReceipt),
    Pending {
        receipt: GitPushReceipt,
        observation: GitPushObservation,
        issue: Option<Error>,
    },
}

pub struct GitPushRequest<'a> {
    pub key: &'a str,
    pub name: &'a RefName,
    pub generation: u64,
    pub expected: GitOid,
    pub revision: Id,
    /// Exact absent destination (`refs/heads/NAME`); `None` advances the bound branch.
    pub create: Option<&'a str>,
}

impl GitPushRequest<'_> {
    fn prior(&self, connection: &Connection) -> Result<Option<GitPushReceipt>> {
        match receipt(connection, self.key, None)? {
            None => Ok(None),
            Some(Receipt::GitPush(prior))
                if prior.name == *self.name
                    && prior.generation == self.generation
                    && prior.expected == self.expected
                    && prior.revision == self.revision
                    && prior.new_branch.as_ref().map(GitUpstream::branch) == self.create =>
            {
                Ok(Some(prior))
            }
            Some(_) => Err(Error::RequestKeyReuse(self.key.to_owned())),
        }
    }

    fn upstream(&self, connection: &Connection) -> Result<GitUpstream> {
        let tracked = read_upstream(connection, self.name)?
            .ok_or_else(|| Error::NotGitUpstream(self.name.clone()))?;
        if tracked.tip.generation != self.generation {
            return Err(Error::StaleReference {
                name: self.name.clone(),
                expected: self.generation,
                actual: tracked.tip.generation,
            });
        }
        if tracked.commit != self.expected {
            return Err(invalid(&format!(
                "Git push expected tip differs from last upstream observation {}",
                tracked.commit
            )));
        }
        Ok(tracked.upstream)
    }
}

fn new_branch(upstream: &GitUpstream, create: Option<&str>) -> Result<Option<GitUpstream>> {
    create
        .map(|branch| {
            if branch == upstream.branch() {
                return Err(invalid(
                    "Git branch creation requires a destination distinct from the base branch",
                ));
            }
            GitUpstream::new(upstream.remote(), branch)
        })
        .transpose()
}

enum Attempt {
    Local {
        endpoint: BarePush,
        plan: Box<GitPlan>,
    },
    Https(StagedHttpsPush),
}

impl Attempt {
    fn publish(self, intent: &GitPushReceipt, https: &GitHttpsOptions) -> Result<()> {
        match self {
            Self::Local { endpoint, plan } => {
                endpoint.publish(&plan, intent.lease(), intent.candidate)
            }
            Self::Https(staged) => {
                staged.publish(intent.target(), intent.lease(), intent.candidate, https)
            }
        }
    }
}

impl Repository {
    /// Publish an explicit native revision as a fast-forward of an existing
    /// branch in a trusted local bare Git repository. No native name or
    /// selected source/head advances. Retrying cannot repeat the external write.
    pub fn push_git(
        &mut self,
        name: &RefName,
        expected_generation: u64,
        expected: GitOid,
        revision: Id,
        request_key: &str,
    ) -> Result<GitPushResult> {
        self.push_git_with_https(
            name,
            expected_generation,
            expected,
            revision,
            request_key,
            &GitHttpsOptions::default(),
        )
    }

    /// Publish using the immutable bound endpoint, authenticating HTTPS with
    /// transient credentials. Replay never requires credentials for an ACK.
    pub fn push_git_with_https(
        &mut self,
        name: &RefName,
        expected_generation: u64,
        expected: GitOid,
        revision: Id,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<GitPushResult> {
        self.publish_git(
            GitPushRequest {
                key: request_key,
                name,
                generation: expected_generation,
                expected,
                revision,
                create: None,
            },
            https,
        )
    }

    /// Advance the bound branch or publish a distinct, previously absent
    /// branch on the same endpoint. The pinned base must be in the candidate's
    /// verified Git ancestry. An exact retry never sends a second write.
    pub fn publish_git(
        &mut self,
        request: GitPushRequest<'_>,
        https: &GitHttpsOptions,
    ) -> Result<GitPushResult> {
        self.ensure_idle()?;
        let GitPushRequest {
            key,
            name,
            generation,
            expected,
            revision,
            create,
        } = request;
        check_request_key(key)?;
        if let Some(prior) = request.prior(&self.connection)? {
            return self.retry_git_push(prior, https);
        }

        // No target writes or native locks during private qualification.
        let prepared = (|| -> Result<_> {
            let upstream = request.upstream(&self.connection)?;
            let destination = new_branch(&upstream, create)?;
            if upstream.is_https() {
                if !https.has_auth() {
                    return Err(invalid(
                        "fresh Git HTTPS push requires explicit authentication",
                    ));
                }
                let staged = StagedGit::fetch(&upstream, expected, https, true)?;
                let actual = staged.inspect_https(&upstream, https)?;
                if actual != Some(expected) {
                    let actual = actual.map_or_else(|| "missing".to_owned(), |oid| oid.to_string());
                    return Err(invalid(&format!(
                        "stale Git push target: expected {expected}, found {actual}"
                    )));
                }
                if let Some(target) = &destination
                    && staged.inspect_https(target, https)?.is_some()
                {
                    return Err(invalid("Git branch already exists; nothing was published"));
                }
                let prepared = self.prepare_git_export(&staged.store, revision)?;
                prepared.plan.write(&staged.store)?;
                if destination.is_some() {
                    staged.store.verify_based_on(expected, prepared.commit)?;
                } else {
                    staged
                        .store
                        .verify_fast_forward(expected, prepared.commit)?;
                }
                Ok((prepared.commit, Attempt::Https(staged.into_https_push()?)))
            } else {
                if !https.is_empty() {
                    return Err(invalid(
                        "HTTPS options cannot be used with a local Git endpoint",
                    ));
                }
                let base = BarePush::open(&upstream)?;
                base.require_tip(expected)?;
                let endpoint = if let Some(target) = &destination {
                    let endpoint = BarePush::open(target)?;
                    endpoint.require_absent_ref()?;
                    endpoint
                } else {
                    base
                };
                let staged = StagedGit::init()?;
                let prepared = self.prepare_git_export(&staged.store, revision)?;
                endpoint.verify_native_candidate(
                    staged,
                    &prepared.plan,
                    expected,
                    prepared.commit,
                    destination.is_some(),
                )?;
                Ok((
                    prepared.commit,
                    Attempt::Local {
                        endpoint,
                        plan: Box::new(prepared.plan),
                    },
                ))
            }
        })();
        let (candidate, attempt) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return match request.prior(&self.connection)? {
                    Some(prior) => self.retry_git_push(prior, https),
                    None => Err(error),
                };
            }
        };

        // Only the process which COMMITs the fresh intent may proceed. Do not
        // leave a SQLite transaction open across Git writes or readback.
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = request.prior(&tx)? {
            tx.rollback()?;
            return self.retry_git_push(prior, https);
        }
        let upstream = request.upstream(&tx)?;
        let destination = new_branch(&upstream, create)?;
        tx.execute(
            "INSERT INTO operations (request_key, kind, push_name, push_generation, push_revision, push_oid, push_create_branch) VALUES (?1, 'push-git', ?2, ?3, ?4, ?5, ?6)",
            params![key, name.as_str(), generation as i64, revision.to_bytes()?.as_slice(), candidate.to_bytes().as_slice(), create],
        )?;
        tx.commit()?;
        let mut intent = GitPushReceipt {
            request_key: key.to_owned(),
            name: name.clone(),
            upstream,
            new_branch: destination,
            generation,
            expected,
            revision,
            candidate,
            acknowledged: false,
        };
        let result = attempt.publish(&intent, https).and_then(|()| {
            self.connection
                .execute("INSERT INTO git_push_acks VALUES (?1)", [key])?;
            Ok(())
        });
        match result {
            Ok(()) => {
                intent.acknowledged = true;
                Ok(GitPushResult::Acknowledged(intent))
            }
            Err(error) => Ok(observe(intent, https, Some(error))),
        }
    }

    /// Recover an existing intent by key without ever starting a publication.
    pub fn resume_git_push(
        &self,
        request_key: &str,
        https: &GitHttpsOptions,
    ) -> Result<GitPushResult> {
        match self.receipt(request_key)? {
            Some(Receipt::GitPush(prior)) => self.retry_git_push(prior, https),
            _ => Err(invalid("no Git push intent for this request key")),
        }
    }

    fn retry_git_push(
        &self,
        prior: GitPushReceipt,
        https: &GitHttpsOptions,
    ) -> Result<GitPushResult> {
        durability_fence(&self.connection)?;
        if prior.acknowledged {
            return Ok(GitPushResult::Acknowledged(prior));
        }
        Ok(observe(prior, https, None))
    }
}

fn observe(
    receipt: GitPushReceipt,
    https: &GitHttpsOptions,
    issue: Option<Error>,
) -> GitPushResult {
    let upstream = receipt.target();
    let current = if upstream.is_https() {
        StagedGit::init().and_then(|staged| staged.inspect_https(upstream, https))
    } else {
        BarePush::open(upstream).and_then(|endpoint| endpoint.tip())
    };
    let observation = match current {
        Ok(Some(oid)) if oid == receipt.candidate => GitPushObservation::Candidate,
        Ok(Some(oid)) => GitPushObservation::Other(oid),
        Ok(None) => GitPushObservation::Missing,
        Err(_) => GitPushObservation::Unavailable,
    };
    GitPushResult::Pending {
        receipt,
        observation,
        issue,
    }
}

pub(super) fn read_receipt(connection: &Connection, key: &str) -> Result<GitPushReceipt> {
    type Stored = (
        String,
        i64,
        Vec<u8>,
        Vec<u8>,
        Vec<u8>,
        String,
        String,
        Option<String>,
        bool,
    );
    let (name, generation, revision, candidate, old, endpoint, branch, create, acknowledged): Stored = connection.query_row(
        "SELECT intent.push_name, intent.push_generation, intent.push_revision, intent.push_oid, observed.git_commit, binding.git_remote, binding.git_branch, intent.push_create_branch,
                EXISTS(SELECT 1 FROM git_push_acks WHERE request_key = intent.request_key)
         FROM operations AS intent
         JOIN operations AS observed ON observed.ref_name = intent.push_name AND observed.after_ref_generation = intent.push_generation AND observed.kind IN ('track-git', 'refresh-git')
         JOIN operations AS binding ON binding.ref_name = intent.push_name AND binding.after_ref_generation = 1 AND binding.kind = 'track-git'
         WHERE intent.request_key = ?1 AND intent.kind = 'push-git'",
        [key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
    ).optional()?.ok_or_else(|| invalid("missing Git push intent or upstream observation"))?;
    let revision = Id::from_bytes(&revision)?;
    let candidate = GitOid::from_bytes(&candidate)?;
    let expected = GitOid::from_bytes(&old)?;
    if generation <= 0
        || revision.kind != crate::REVISION_KIND
        || (create.is_none() && candidate == expected)
    {
        return Err(invalid("Git push intent metadata"));
    }
    let upstream = GitUpstream::new(&endpoint, &branch)?;
    let destination = new_branch(&upstream, create.as_deref())?;
    Ok(GitPushReceipt {
        request_key: key.to_owned(),
        name: name.parse()?,
        upstream,
        new_branch: destination,
        generation: generation as u64,
        expected,
        revision,
        candidate,
        acknowledged,
    })
}
