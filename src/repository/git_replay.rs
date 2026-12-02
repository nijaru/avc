//! Durable input for one saved stop in a same-folder Git replay.
use super::*;
use restack::{MAX_WORKSPACE_REPLAY, ReplayCheckpoint};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitReplayDraft {
    pub upstream: RefName,
    pub pin: RefValue,
    pub projected_base: Option<crate::git::GitOid>,
    pub checkpoint: ReplayCheckpoint,
    pub previous: Option<String>,
}

impl GitReplayDraft {
    pub(super) fn require_pin(&self, connection: &Connection) -> Result<()> {
        if !references::read_upstream(connection, &self.upstream)?
            .is_some_and(|observed| observed.tip == self.pin)
        {
            return Err(invalid(
                "upstream observation changed; cancel the replay and start again",
            ));
        }
        Ok(())
    }

    pub(super) fn verify(&self, connection: &Connection, before: Selection) -> Result<()> {
        let checkpoint = &self.checkpoint;
        let bad = || invalid("invalid Git replay checkpoint");
        if checkpoint.base == checkpoint.onto || checkpoint.prefix.len() >= MAX_WORKSPACE_REPLAY {
            return Err(bad());
        }
        let pinned: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE ref_name = ?1 AND after_ref_generation = ?2 AND after_ref_revision = ?3 AND kind IN ('track-git', 'refresh-git'))",
            params![self.upstream.as_str(), self.pin.generation as i64, self.pin.revision.to_bytes()?.as_slice()],
            |row| row.get(0),
        )?;
        if !pinned {
            return Err(bad());
        }
        restack::verify_checkpoint(connection, checkpoint, before.revision.ok_or_else(bad)?)?;
        git_update::verify_replay_observation(
            connection,
            checkpoint.base,
            checkpoint.onto,
            self.pin.revision,
            self.projected_base,
        )
    }

    pub(super) fn verify_successor(
        &self,
        prior: &Self,
        connection: &Connection,
        root: Id,
    ) -> Result<()> {
        if self.upstream != prior.upstream
            || self.pin != prior.pin
            || self.projected_base != prior.projected_base
            || self.checkpoint.base != prior.checkpoint.base
            || self.checkpoint.onto != prior.checkpoint.onto
        {
            return Err(invalid("Git replay continuation changed its pinned base"));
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
        connection.execute(
            "INSERT INTO git_replay_drafts (request_key, upstream, generation, observed, projected_base, base, onto, prefix, blocked, previous) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![key, self.upstream.as_str(), self.pin.generation as i64, self.pin.revision.to_bytes()?.as_slice(), self.projected_base.map(|oid| oid.to_bytes()), self.checkpoint.base.to_bytes()?.as_slice(), self.checkpoint.onto.to_bytes()?.as_slice(), prefix, self.checkpoint.blocked.to_bytes()?.as_slice(), self.previous],
        )?;
        Ok(())
    }

    pub(super) fn read(connection: &Connection, key: &str) -> Result<Self> {
        let mut statement = connection.prepare(
            "SELECT upstream, generation, observed, projected_base, base, onto, prefix, blocked, previous FROM git_replay_drafts WHERE request_key = ?1",
        )?;
        let mut rows = statement.query([key])?;
        let row = rows
            .next()?
            .ok_or_else(|| invalid("missing Git replay checkpoint"))?;
        let generation: i64 = row.get(1)?;
        let prefix = row
            .get_ref(6)?
            .as_blob()
            .map_err(|_| invalid("invalid Git replay prefix"))?;
        let (pairs, remainder) = prefix.as_chunks::<66>();
        if !remainder.is_empty() || pairs.len() >= MAX_WORKSPACE_REPLAY || generation <= 0 {
            return Err(invalid("invalid Git replay checkpoint framing"));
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
        Ok(Self {
            upstream: row.get::<_, String>(0)?.parse()?,
            pin: RefValue {
                generation: generation as u64,
                revision: read_id(2)?,
            },
            projected_base: row
                .get::<_, Option<Vec<u8>>>(3)?
                .as_deref()
                .map(crate::git::GitOid::from_bytes)
                .transpose()?,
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
