//! Durable outcomes for exactly one authenticated principal and client key.
use super::*;
use crate::repository::references::decode_value;

#[cfg(test)]
mod tests;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Published(RefReceipt),
    Stale { name: RefName, observed: RefState },
}

pub(super) struct Publication<'a> {
    pub principal: &'a [u8; 32],
    pub key: &'a str,
    pub name: &'a RefName,
    pub revision: Id,
    pub expected: Option<RefValue>,
}

impl Repository {
    pub(super) fn receive_publication(
        &mut self,
        file: File,
        request: &Publication<'_>,
        format: Format,
    ) -> Result<Outcome> {
        self.ensure_idle()?;
        request.validate()?;
        let (header, staged) = history_stream::Import::read_staged(file, format)?;
        staged.receive_publication(self, header, request)
    }

    pub(super) fn receive_publication_delta(
        &mut self,
        file: File,
        request: &Publication<'_>,
        format: Format,
    ) -> Result<Outcome> {
        self.ensure_idle()?;
        request.validate()?;
        let base = request
            .expected
            .ok_or_else(|| invalid("publication delta needs an exact lease"))?;
        history_stream::delta::Delta::read(file, base.revision, request.revision, format)?
            .publish(self, request)
    }

    pub(super) fn publication_status(
        &self,
        principal: &[u8; 32],
        key: &str,
    ) -> Result<Option<Outcome>> {
        self.ensure_idle()?;
        check_request_key(key)?;
        let row = read(&self.connection, principal, key)?;
        if row.is_some() {
            durability_fence(&self.connection)?;
        }
        Ok(row.map(|(_, outcome)| outcome))
    }
}

impl Publication<'_> {
    fn validate(&self) -> Result<()> {
        check_request_key(self.key)?;
        if self.revision.kind != crate::REVISION_KIND
            || self.expected.is_some_and(|v| {
                v.revision.kind != crate::REVISION_KIND
                    || v.generation == 0
                    || v.generation > i64::MAX as u64
            })
        {
            return Err(invalid("invalid native publication lease or revision"));
        }
        Ok(())
    }

    fn lease(&self) -> RefLease {
        self.expected
            .map_or(RefLease::Generation(0), RefLease::Exact)
    }

    pub(super) fn intent(&self, digest: blake3::Hash) -> Result<blake3::Hash> {
        let mut hash = blake3::Hasher::new_derive_key("AVC native publication intent v1");
        let name = self.name.as_str().as_bytes();
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(&self.revision.to_bytes()?);
        hash.update(&self.expected.map_or(0, |v| v.generation).to_le_bytes());
        if let Some(value) = self.expected {
            hash.update(&value.revision.to_bytes()?);
        }
        hash.update(digest.as_bytes());
        Ok(hash.finalize())
    }

    pub(super) fn recover(
        &self,
        repo: &Repository,
        intent: blake3::Hash,
    ) -> Result<Option<Outcome>> {
        let prior = self.lookup(&repo.connection, intent)?;
        if prior.is_some() {
            durability_fence(&repo.connection)?;
        }
        Ok(prior)
    }

    fn lookup(&self, connection: &Connection, intent: blake3::Hash) -> Result<Option<Outcome>> {
        let Some((stored, prior)) = read(connection, self.principal, self.key)? else {
            return Ok(None);
        };
        if stored.as_slice() != intent.as_bytes() {
            return Err(Error::RequestKeyReuse(self.key.into()));
        }
        let matches = match &prior {
            Outcome::Published(receipt) => {
                receipt.name == *self.name
                    && receipt.before == self.expected
                    && receipt.after.revision == self.revision
            }
            Outcome::Stale { name, observed } => {
                *name == *self.name && !self.lease().matches(*observed)
            }
        };
        if !matches {
            return Err(invalid(
                "native publication result disagrees with its bound intent",
            ));
        }
        Ok(Some(prior))
    }

    pub(super) fn finish(
        &self,
        repo: &mut Repository,
        intent: blake3::Hash,
        admit: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Outcome> {
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = self.lookup(&tx, intent)? {
            tx.rollback()?;
            durability_fence(&repo.connection)?;
            return Ok(prior);
        }
        // Capture the losing observed tip and its result in the same write
        // transaction that would otherwise publish. No network work here.
        let observed = RefState::from_current(references::current(&tx, self.name)?);
        if !self.lease().matches(observed) {
            let value = observed.value();
            let revision = value.map(|v| v.revision.to_bytes()).transpose()?;
            tx.execute(
                "INSERT INTO native_publications (principal, client_key, intent, name, stale_revision, stale_generation, stale_retired) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![self.principal.as_slice(), self.key, intent.as_bytes().as_slice(), self.name.as_str(), revision.as_ref().map(|r| r.as_slice()), value.map(|v| v.generation as i64), matches!(observed, RefState::Retired(_))],
            )?;
            tx.commit()?;
            return Ok(Outcome::Stale {
                name: self.name.clone(),
                observed,
            });
        }
        // Only the remote table resolves the client key. A private, random
        // journal key prevents collisions with local receipt names.
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let key = format!("native-publication-{}", blake3::Hash::from_bytes(random));
        let mut result = Repository::insert_reference(
            &tx,
            RefUpdate {
                name: self.name,
                lease: self.lease(),
                key: &key,
                operation: RefOperation::SyncHistory {
                    revision: self.revision,
                },
            },
            |tx| {
                admit(tx)?;
                Ok(self.revision)
            },
        )?;
        tx.execute(
            "INSERT INTO native_publications (principal, client_key, intent, name, accepted_key) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![self.principal.as_slice(), self.key, intent.as_bytes().as_slice(), self.name.as_str(), key],
        )?;
        tx.commit()?;
        result.request_key = self.key.into();
        Ok(Outcome::Published(result))
    }
}

fn read(
    connection: &Connection,
    principal: &[u8; 32],
    key: &str,
) -> Result<Option<(Vec<u8>, Outcome)>> {
    let row = connection.query_row(
        "SELECT intent, name, accepted_key, stale_revision, stale_generation, stale_retired FROM native_publications WHERE principal = ?1 AND client_key = ?2",
        params![principal.as_slice(), key], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<Vec<u8>>>(3)?, row.get::<_, Option<i64>>(4)?, row.get::<_, i64>(5)?)),
    ).optional()?;
    let Some((intent, name, accepted, revision, generation, retired)) = row else {
        return Ok(None);
    };
    let name: RefName = name.parse()?;
    let result = match (accepted, revision, generation, retired) {
        (Some(journal_key), None, None, 0) => match receipt(connection, &journal_key, None)? {
            Some(Receipt::Ref(mut prior))
                if prior.name == name
                    && matches!(prior.operation, RefOperation::SyncHistory { .. }) =>
            {
                prior.request_key = key.into();
                Outcome::Published(prior)
            }
            _ => return Err(invalid("missing native publication journal result")),
        },
        (None, revision, generation, retired) => {
            let observed = match (revision, generation, retired) {
                (Some(revision), Some(generation), 0) => {
                    RefState::Live(decode_value(revision, generation)?)
                }
                (Some(revision), Some(generation), 1) => {
                    RefState::Retired(decode_value(revision, generation)?)
                }
                (None, None, 0) => RefState::Absent,
                _ => return Err(invalid("incomplete native publication observation")),
            };
            Outcome::Stale { name, observed }
        }
        _ => return Err(invalid("invalid native publication journal result")),
    };
    Ok(Some((intent, result)))
}
