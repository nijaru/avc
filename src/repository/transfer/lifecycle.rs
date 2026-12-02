//! Authenticated ref lifecycle receipts, separate from publication grants and keys.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum LifecycleAction {
    Retire,
    Reopen,
}

impl LifecycleAction {
    pub(super) fn state(self, value: RefValue) -> RefState {
        match self {
            Self::Retire => RefState::Retired(value),
            Self::Reopen => RefState::Live(value),
        }
    }

    pub(super) fn operation(self, revision: Id) -> RefOperation {
        match self {
            Self::Retire => RefOperation::Retire { revision },
            Self::Reopen => RefOperation::Reopen { revision },
        }
    }
}

pub(super) struct LifecycleRequest<'a> {
    pub principal: &'a [u8; 32],
    pub key: &'a str,
    pub name: &'a RefName,
    pub action: LifecycleAction,
    pub expected: RefValue,
}

impl LifecycleRequest<'_> {
    fn update<'a>(&'a self, journal_key: &'a str) -> RefUpdate<'a> {
        RefUpdate {
            name: self.name,
            key: journal_key,
            lease: match self.action {
                LifecycleAction::Retire => RefLease::Exact(self.expected),
                LifecycleAction::Reopen => RefLease::Retired(self.expected),
            },
            operation: self.action.operation(self.expected.revision),
        }
    }

    fn lookup(&self, conn: &Connection) -> Result<Option<RefReceipt>> {
        let key: Option<String> = conn
            .query_row(
                "SELECT accepted_key FROM native_ref_lifecycle WHERE principal = ?1 AND client_key = ?2",
                params![self.principal.as_slice(), self.key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(key) = key else { return Ok(None) };
        let mut prior = match self.update(&key).recover(conn) {
            Ok(Some(prior)) => prior,
            Ok(None) => return Err(invalid("missing native ref lifecycle receipt")),
            Err(Error::RequestKeyReuse(_)) => return Err(Error::RequestKeyReuse(self.key.into())),
            Err(error) => return Err(error),
        };
        prior.request_key = self.key.into();
        Ok(Some(prior))
    }

    fn recover_committed(&self, conn: &Connection) -> Result<Option<RefReceipt>> {
        let prior = self.lookup(conn)?;
        if prior.is_some() {
            durability_fence(conn)?;
        }
        Ok(prior)
    }
}

impl Repository {
    pub(super) fn change_native_ref(
        &mut self,
        request: &LifecycleRequest<'_>,
    ) -> Result<RefReceipt> {
        self.ensure_idle()?;
        check_request_key(request.key)?;
        if let Some(prior) = request.recover_committed(&self.connection)? {
            return Ok(prior);
        }
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let key = format!("native-lifecycle-{}", blake3::Hash::from_bytes(random));
        let update = request.update(&key);
        if request.action == LifecycleAction::Reopen {
            // Verify the exact retained authored history outside the writer
            // transaction. The final admission checks the lease again.
            if let Err(error) = update
                .check_before(&self.connection)
                .and_then(|_| self.verify_authored_history(request.expected.revision))
            {
                return request.recover_committed(&self.connection)?.ok_or(error);
            }
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(prior) = request.lookup(&tx)? {
            tx.rollback()?;
            durability_fence(&self.connection)?;
            return Ok(prior);
        }
        let mut result = Self::insert_reference(&tx, update, |_| Ok(request.expected.revision))?;
        tx.execute(
            "INSERT INTO native_ref_lifecycle (principal, client_key, accepted_key) VALUES (?1, ?2, ?3)",
            params![request.principal.as_slice(), request.key, key],
        )?;
        tx.commit()?;
        result.request_key = request.key.into();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_receipt_is_atomic_and_reopen_checks_retained_custody() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let mut repo = Repository::init(&path).unwrap();
        fs::write(path.join("file"), b"historical data").unwrap();
        let scope = CaptureScope::recursive(&path, vec![vec![b"file".to_vec()]]).unwrap();
        let draft = repo.capture(&scope, 0, "capture").unwrap().after;
        let revision = repo
            .commit("Ada", "authored", draft.generation, "commit")
            .unwrap()
            .after
            .revision
            .unwrap();
        let name = "topic".parse().unwrap();
        let live = repo
            .set_reference(&name, revision, 0, "topic")
            .unwrap()
            .after;
        let close = LifecycleRequest {
            principal: &[1; 32],
            key: "close",
            name: &name,
            action: LifecycleAction::Retire,
            expected: live,
        };
        repo.connection.execute_batch("CREATE TEMP TRIGGER deny_receipt BEFORE INSERT ON native_ref_lifecycle BEGIN SELECT RAISE(ABORT, 'denied lifecycle receipt'); END;").unwrap();
        let error = repo.change_native_ref(&close).unwrap_err();
        assert!(error.to_string().contains("denied lifecycle receipt"));
        assert_eq!(repo.reference_state(&name).unwrap(), RefState::Live(live));
        assert!(close.lookup(&repo.connection).unwrap().is_none());
        repo.connection
            .execute_batch("DROP TRIGGER deny_receipt")
            .unwrap();
        let closed = repo.change_native_ref(&close).unwrap();
        assert_eq!(closed.after.generation, live.generation + 1);
        assert_eq!(closed.request_key, close.key);
        let missing = Id::hash(crate::BLOB_KIND, b"historical data").unwrap();
        repo.connection
            .execute_batch("DROP TRIGGER objects_no_delete")
            .unwrap();
        assert_eq!(
            repo.connection
                .execute(
                    "DELETE FROM objects WHERE id = ?1",
                    [missing.to_bytes().unwrap().as_slice()]
                )
                .unwrap(),
            1
        );
        let reopen = LifecycleRequest {
            action: LifecycleAction::Reopen,
            key: "reopen",
            expected: closed.after,
            ..close
        };
        assert!(
            matches!(repo.change_native_ref(&reopen), Err(Error::MissingObject(id)) if id == missing)
        );
        assert_eq!(
            repo.reference_state(&name).unwrap(),
            RefState::Retired(closed.after)
        );
        assert!(reopen.lookup(&repo.connection).unwrap().is_none());
        assert_eq!(repo.change_native_ref(&close).unwrap(), closed);
    }
}
