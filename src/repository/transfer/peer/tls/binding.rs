use super::*;

/// One explicit repository-wide default. No credential bytes are stored here.
pub struct NativePeerBinding {
    pub endpoint: String,
    pub config: PathBuf,
    pub store: String,
    pub reference: RefName,
}

impl NativePeerBinding {
    pub fn connect(&self) -> Result<TlsPeer> {
        TlsPeer::new(&self.endpoint, &self.config)?.bind_store(&self.store)
    }

    /// Rebinding to another store or ref must not reuse the old incoming lease.
    pub fn incoming(&self) -> RefName {
        let mut hash = blake3::Hasher::new_derive_key("avc native peer incoming v1");
        hash.update(self.store.as_bytes()); // fixed-width lowercase hex
        hash.update(self.reference.as_str().as_bytes());
        format!("incoming/native/{}", hash.finalize())
            .parse()
            .unwrap()
    }
}

impl ProjectPin {
    pub(super) fn peer_binding(&self) -> Result<Option<NativePeerBinding>> {
        let repo = self.open(false)?;
        let raw: Option<(String, String, String, String)> = repo
            .connection
            .query_row(
                "SELECT endpoint, config, store, reference FROM native_peer WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        raw.map(|(endpoint, config, store, reference)| {
            check_store(&store)?;
            let config = PathBuf::from(config);
            if !config.is_absolute() {
                return Err(invalid("native peer TLS config is not an absolute path"));
            }
            Ok(NativePeerBinding {
                endpoint,
                config,
                store,
                reference: reference.parse()?,
            })
        })
        .transpose()
    }

    pub(super) fn add_peer(
        &self,
        endpoint: &str,
        config: &Path,
        reference: &RefName,
    ) -> Result<NativePeerBinding> {
        if self.peer_binding()?.is_some() {
            return Err(invalid(
                "a native peer is already configured; inspect or remove it first",
            ));
        }
        let config = config.canonicalize()?;
        let path = config
            .to_str()
            .ok_or_else(|| invalid("native peer TLS config path must be UTF-8"))?;
        let (store, _) = TlsPeer::new(endpoint, &config)?.observe(reference)?;
        if store == self.store {
            return Err(invalid("the native peer is the same store as this project"));
        }
        let repo = self.open(true)?;
        let added = repo.connection.execute(
            "INSERT INTO native_peer(singleton, endpoint, config, store, reference) VALUES (1, ?1, ?2, ?3, ?4) ON CONFLICT(singleton) DO NOTHING",
            params![endpoint, path, store, reference.as_str()],
        )?;
        if added != 1 {
            return Err(invalid("another native peer was configured during setup"));
        }
        Ok(NativePeerBinding {
            endpoint: endpoint.into(),
            config,
            store,
            reference: reference.clone(),
        })
    }

    pub(super) fn remove_peer(&self) -> Result<bool> {
        Ok(self
            .open(true)?
            .connection
            .execute("DELETE FROM native_peer WHERE singleton = 1", [])?
            != 0)
    }
}
