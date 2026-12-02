//! Durable inputs for one saved stop in a same-folder replay.
use super::*;
use restack::{MAX_WORKSPACE_REPLAY, ReplayCheckpoint};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayGitPin {
    pub upstream: RefName,
    pub observed: RefValue,
    pub projected_base: Option<crate::git::GitOid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayDraft {
    pub git: Option<ReplayGitPin>,
    pub checkpoint: ReplayCheckpoint,
    pub previous: Option<String>,
}

impl ReplayDraft {
    pub(super) fn kind(&self) -> branch_switch::DraftKind {
        if self.git.is_some() {
            branch_switch::DraftKind::GitRebase
        } else {
            branch_switch::DraftKind::Restack
        }
    }

    pub(super) fn require_pin(&self, connection: &Connection) -> Result<()> {
        if let Some(git) = &self.git
            && !references::read_upstream(connection, &git.upstream)?
                .is_some_and(|tracked| tracked.tip == git.observed)
        {
            return Err(invalid(
                "upstream observation changed; cancel the replay and start again",
            ));
        }
        Ok(())
    }

    pub(super) fn verify(&self, connection: &Connection, before: Selection) -> Result<()> {
        let checkpoint = &self.checkpoint;
        let bad = || invalid("invalid replay checkpoint");
        if checkpoint.base == checkpoint.onto || checkpoint.prefix.len() >= MAX_WORKSPACE_REPLAY {
            return Err(bad());
        }
        restack::verify_checkpoint(connection, checkpoint, before.revision.ok_or_else(bad)?)?;
        if let Some(git) = &self.git {
            let pinned: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE ref_name = ?1 AND after_ref_generation = ?2 AND after_ref_revision = ?3 AND kind IN ('track-git', 'refresh-git'))",
                params![git.upstream.as_str(), git.observed.generation as i64, git.observed.revision.to_bytes()?.as_slice()],
                |row| row.get(0),
            )?;
            if !pinned {
                return Err(bad());
            }
            git_update::verify_replay_observation(
                connection,
                checkpoint.base,
                checkpoint.onto,
                git.observed.revision,
                git.projected_base.map(git_update::GitReplayBase::Corridor),
            )?;
        }
        Ok(())
    }

    pub(super) fn verify_successor(
        &self,
        prior: &Self,
        connection: &Connection,
        root: Id,
    ) -> Result<()> {
        if self.git != prior.git {
            return Err(invalid("replay continuation changed its Git observation"));
        }
        prior.checkpoint.verify_continuation(
            connection,
            self.checkpoint.base,
            self.checkpoint.onto,
            &self.checkpoint.prefix,
            root,
        )
    }

    pub(super) fn insert(&self, connection: &Connection, key: &str) -> Result<()> {
        let mut prefix = Vec::with_capacity(66 * self.checkpoint.prefix.len());
        for pair in &self.checkpoint.prefix {
            prefix.extend(pair.before.to_bytes()?);
            prefix.extend(pair.after.to_bytes()?);
        }
        let observed = self
            .git
            .as_ref()
            .map(|pin| pin.observed.revision.to_bytes())
            .transpose()?;
        connection.execute(
            "INSERT INTO replay_drafts (request_key, upstream, generation, observed, projected_base, base, onto, prefix, blocked, previous) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![key,
                self.git.as_ref().map(|pin| pin.upstream.as_str()),
                self.git.as_ref().map(|pin| pin.observed.generation as i64),
                observed.as_ref().map(|id| id.as_slice()),
                self.git.as_ref().and_then(|pin| pin.projected_base.map(|oid| oid.to_bytes())),
                self.checkpoint.base.to_bytes()?.as_slice(), self.checkpoint.onto.to_bytes()?.as_slice(), prefix, self.checkpoint.blocked.to_bytes()?.as_slice(), self.previous],
        )?;
        Ok(())
    }

    pub(super) fn read(connection: &Connection, key: &str) -> Result<Self> {
        let mut statement = connection.prepare(
            "SELECT upstream, generation, observed, projected_base, base, onto, prefix, blocked, previous FROM replay_drafts WHERE request_key = ?1",
        )?;
        let mut rows = statement.query([key])?;
        let row = rows
            .next()?
            .ok_or_else(|| invalid("missing replay checkpoint"))?;
        let prefix = row
            .get_ref(6)?
            .as_blob()
            .map_err(|_| invalid("invalid replay prefix"))?;
        let (pairs, remainder) = prefix.as_chunks::<66>();
        if !remainder.is_empty() || pairs.len() >= MAX_WORKSPACE_REPLAY {
            return Err(invalid("invalid replay checkpoint framing"));
        }
        let prefix = pairs
            .iter()
            .map(|pair| {
                Ok(RevisionRewrite {
                    before: Id::from_bytes(&pair[..33])?,
                    after: Id::from_bytes(&pair[33..])?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let read_id = |index| -> Result<Id> { Ok(Id::from_bytes(&row.get::<_, Vec<u8>>(index)?)?) };
        let projected_base = row
            .get::<_, Option<Vec<u8>>>(3)?
            .as_deref()
            .map(crate::git::GitOid::from_bytes)
            .transpose()?;
        let git = match (
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, Option<Vec<u8>>>(2)?,
        ) {
            (Some(upstream), Some(generation), Some(observed)) if generation > 0 => {
                Some(ReplayGitPin {
                    upstream: upstream.parse()?,
                    observed: RefValue {
                        generation: generation as u64,
                        revision: Id::from_bytes(&observed)?,
                    },
                    projected_base,
                })
            }
            (None, None, None) if projected_base.is_none() => None,
            _ => return Err(invalid("incomplete replay Git observation")),
        };
        Ok(Self {
            git,
            checkpoint: ReplayCheckpoint {
                base: read_id(4)?,
                onto: read_id(5)?,
                prefix,
                blocked: read_id(7)?,
            },
            previous: row.get(8)?,
        })
    }
}
