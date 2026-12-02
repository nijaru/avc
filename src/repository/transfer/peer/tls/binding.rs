use super::*;

/// One local branch's explicit default. No credential bytes are stored here.
pub struct NativePeerBinding {
    pub branch: BranchName,
    pub endpoint: String,
    pub config: PathBuf,
    pub store: String,
    pub reference: RefName,
}

impl NativePeerBinding {
    pub fn connect(&self) -> Result<TlsPeer> {
        TlsPeer::new(&self.endpoint, &self.config)?.bind_store(&self.store)
    }

    /// Incoming refs track a remote identity, independently of local names.
    pub fn incoming(&self) -> RefName {
        let mut hash = blake3::Hasher::new_derive_key("avc native peer incoming v1");
        hash.update(self.store.as_bytes()); // fixed-width lowercase hex
        hash.update(self.reference.as_str().as_bytes());
        format!("incoming/native/{}", hash.finalize())
            .parse()
            .unwrap()
    }
}

fn read_binding(connection: &Connection, branch: BranchName) -> Result<Option<NativePeerBinding>> {
    let raw: Option<(String, String, String, String)> = connection
        .query_row(
            "SELECT endpoint, config, store, reference FROM native_peer WHERE local_branch = ?1",
            [branch.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    raw.map(|(endpoint, config, store, reference)| {
        check_store(&store)?;
        let config = PathBuf::from(config);
        if !config.is_absolute() {
            return Err(invalid("native peer TLS config is not an absolute path"));
        }
        let reference: RefName = reference.parse()?;
        if reference.is_tag() {
            return Err(invalid("native branch peers cannot bind to tags"));
        }
        Ok(NativePeerBinding {
            branch,
            endpoint,
            config,
            store,
            reference,
        })
    })
    .transpose()
}

impl ProjectPin {
    pub(super) fn configured_peer(
        &self,
        pull: Option<&BranchAdvanceBasis>,
    ) -> Result<Option<(Selection, NativePeerBinding)>> {
        let repo = self.open(false)?;
        let tx = repo.connection.unchecked_transaction()?;
        let from = selection(&tx, repo.worktree)?;
        let Some(branch) = branch::attached(&tx, repo.worktree)? else {
            if pull.is_some() {
                return Err(invalid("the branch changed while starting pull"));
            }
            return Ok(None);
        };
        if let Some(pull) = pull {
            pull.require_receiver(self.database, repo.worktree, from, &branch)?;
        }
        if from.revision.is_none() {
            return Err(invalid("attached branch has no authored revision"));
        }
        let binding = read_binding(&tx, branch)?;
        tx.commit()?;
        Ok(binding.map(|binding| (from, binding)))
    }

    pub(super) fn add_peer(
        &self,
        endpoint: &str,
        config: &Path,
        reference: Option<&RefName>,
    ) -> Result<NativePeerBinding> {
        let repo = self.open(false)?;
        let (from, branch) = repo.branch_context()?;
        let worktree = repo.worktree;
        let branch = branch.ok_or_else(|| invalid("attach a branch before configuring a peer"))?;
        if read_binding(&repo.connection, branch.clone())?.is_some() {
            return Err(invalid(
                "a native peer is already configured for this branch; inspect or remove it first",
            ));
        }
        drop(repo);
        let reference = reference.cloned().unwrap_or(branch.as_str().parse()?);
        if reference.is_tag() {
            return Err(invalid("native branch peers cannot bind to tags"));
        }
        let config = config.canonicalize()?;
        let path = config
            .to_str()
            .ok_or_else(|| invalid("native peer TLS config path must be UTF-8"))?;
        let (store, _) = TlsPeer::new(endpoint, &config)?.observe(&reference)?;
        if store == self.store {
            return Err(invalid("the native peer is the same store as this project"));
        }
        let mut repo = self.open(true)?;
        let tx = repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if repo.worktree != worktree
            || selection(&tx, worktree)? != from
            || branch::attached(&tx, worktree)?.as_ref() != Some(&branch)
        {
            return Err(invalid("the branch or selection changed during peer setup"));
        }
        let added = tx.execute(
            "INSERT INTO native_peer(local_branch, endpoint, config, store, reference) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(local_branch) DO NOTHING",
            params![branch.as_str(), endpoint, path, store, reference.as_str()],
        )?;
        if added != 1 {
            return Err(invalid("another native peer was configured during setup"));
        }
        self.check()?;
        tx.commit()?;
        Ok(NativePeerBinding {
            branch,
            endpoint: endpoint.into(),
            config,
            store,
            reference,
        })
    }

    pub(super) fn remove_peer(&self) -> Result<bool> {
        let repo = self.open(true)?;
        Ok(repo.connection.execute(
            "DELETE FROM native_peer WHERE local_branch = (SELECT name FROM branches WHERE worktree = ?1)",
            [repo.worktree],
        )? != 0)
    }
}
